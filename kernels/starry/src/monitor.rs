//! Bounded, receive-only AX210 subscriptions for verified station frames.

use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use ax_lazyinit::OnceLock;
use ax_net::InterfaceId;
use axpoll::IoEvents;
use axpoll_set::PollSet;

use crate::{
    Errno, StarryError, StarryResult,
    monitor_queue::FrameQueue,
    sync::{Mutex, RawSpinRwLock},
    task::{future::IrqNotify, kernel_thread_builder},
};

const MAX_FRAME: usize = 4096;
const CAPACITY: usize = 64 * 1024;
const MAX_READERS: usize = 4;
static LINK: OnceLock<InterfaceId> = OnceLock::new();
static CONFIG: Mutex<()> = Mutex::new(());
static NOTIFY: IrqNotify = IrqNotify::new();
static WORKER: OnceLock<()> = OnceLock::new();
static PACKETS: AtomicU64 = AtomicU64::new(0);
static BYTES: AtomicU64 = AtomicU64::new(0);
static DROPPED: AtomicU64 = AtomicU64::new(0);

struct Link {
    up: bool,
    readers: [Option<Arc<Reader>>; MAX_READERS],
}

static RX: RawSpinRwLock<Link> = RawSpinRwLock::new(Link {
    up: false,
    readers: [const { None }; MAX_READERS],
});

/// Attach the callback before the station obtains its RX observer.
pub fn prepare() {
    ax_driver::net::ax210_pcap::install_monitor(receive);
}

/// Publish the link only after the AX210 station has been registered.
pub fn publish() -> StarryResult<()> {
    let parent = ax_net::interface_by_name("wlan0").ok_or(StarryError::NoSuchDevice)?;
    LINK.get_or_try_init(|| ax_net::register_wifi_monitor(parent.id, "mon0"))?;
    Ok(())
}

pub(crate) fn id() -> Option<InterfaceId> {
    LINK.get().copied()
}

pub(crate) fn set_up(id: InterfaceId, up: bool) -> StarryResult<()> {
    if Some(id) != self::id() {
        return Err(StarryError::NoSuchDevice);
    }
    let readers = {
        let _control = CONFIG.lock();
        ax_net::set_monitor_up(id, up)?;
        let mut rx = RX.write();
        if rx.up == up {
            return Ok(());
        }
        rx.up = up;
        if up {
            return Ok(());
        }
        for reader in rx.readers.iter().flatten() {
            if let Some(frames) = reader.frames.get() {
                frames.clear();
            }
            reader.link_error.store(true, Ordering::Release);
        }
        rx.readers.clone()
    };
    for reader in readers.into_iter().flatten() {
        ax_net::defer_poll_wake(reader.ready.clone(), IoEvents::IN | IoEvents::ERR);
    }
    Ok(())
}

// One subscription per open socket description, shared by dup and fork.
// Always acquire RX before frames. Only bound readers own queue storage.
pub(crate) struct Reader {
    pub(crate) ready: Arc<PollSet>,
    frames: OnceLock<FrameQueue>,
    pending: AtomicBool,
    // Socket error is independent of queue readiness and survives a quick up.
    link_error: AtomicBool,
    // One atomic exchange resets both halves of PACKET_STATISTICS.
    counters: AtomicU64,
}

impl Reader {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            ready: Arc::new(PollSet::new()),
            frames: OnceLock::new(),
            pending: AtomicBool::new(false),
            link_error: AtomicBool::new(false),
            counters: AtomicU64::new(0),
        })
    }

    pub(crate) fn bind(self: &Arc<Self>) -> StarryResult<()> {
        let _config = CONFIG.lock();
        let rx = RX.read();
        if rx.readers.iter().flatten().any(|r| Arc::ptr_eq(r, self)) {
            return Ok(());
        }
        let slot = rx
            .readers
            .iter()
            .position(Option::is_none)
            .ok_or(StarryError::from(Errno::EBUSY))?;
        drop(rx);
        // Start the single consumer before publishing the first subscription.
        // A failed spawn leaves the slot free and a later bind can retry.
        WORKER.get_or_try_init(|| {
            kernel_thread_builder("mon0-notify".into())
                .spawn(notify_readers)
                .map(|_| ())
                .map_err(|_| StarryError::WouldBlock)
        })?;
        self.frames
            .get_or_try_init(|| FrameQueue::try_new(CAPACITY))
            .map_err(|_| StarryError::NoMemory)?;
        let mut rx = RX.write();
        rx.readers[slot] = Some(self.clone());
        if !rx.up {
            self.link_error.store(true, Ordering::Release);
            drop(rx);
            drop(_config);
            ax_net::defer_poll_wake(self.ready.clone(), IoEvents::IN | IoEvents::ERR);
        }
        Ok(())
    }

    pub(crate) fn release(self: &Arc<Self>) {
        let mut rx = RX.write();
        if let Some(slot) = rx
            .readers
            .iter_mut()
            .find(|slot| slot.as_ref().is_some_and(|r| Arc::ptr_eq(r, self)))
        {
            *slot = None;
        }
    }

    fn enqueue(&self, first: &[u8], second: &[u8]) -> bool {
        let delivered = self
            .frames
            .get()
            .is_some_and(|frames| frames.enqueue(first, second));
        // RX is the sole producer. The other operation is an atomic reset.
        let _ = self
            .counters
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                let packets = ((value >> 32) as u32).wrapping_add(1);
                let drops = (value as u32).wrapping_add(u32::from(!delivered));
                Some((u64::from(packets) << 32) | u64::from(drops))
            });
        delivered
    }

    pub(crate) fn take_stats(&self) -> [u32; 2] {
        let value = self.counters.swap(0, Ordering::Relaxed);
        [(value >> 32) as u32, value as u32]
    }

    // SO_ERROR and receive compete for the same one-shot indication.
    pub(crate) fn take_error(&self) -> Option<Errno> {
        self.link_error
            .swap(false, Ordering::AcqRel)
            .then_some(Errno::ENETDOWN)
    }

    pub(crate) fn poll(&self) -> IoEvents {
        let _rx = RX.read();
        let mut events = IoEvents::empty();
        events.set(IoEvents::ERR, self.link_error.load(Ordering::Acquire));
        events.set(
            IoEvents::IN,
            self.frames.get().is_some_and(|frames| !frames.is_empty()),
        );
        events
    }

    pub(crate) fn read_frame(&self, peek: bool) -> StarryResult<Vec<u8>> {
        let mut data = Vec::new();
        data.try_reserve_exact(MAX_FRAME)
            .map_err(|_| StarryError::NoMemory)?;
        let _rx = RX.read();
        if let Some(error) = self.take_error() {
            return Err(StarryError::from(error));
        }
        if !self
            .frames
            .get()
            .is_some_and(|frames| frames.read(&mut data, peek))
        {
            return Err(StarryError::WouldBlock);
        }
        Ok(data)
    }
}

fn receive(first: &[u8], second: &[u8]) {
    let len = first.len().saturating_add(second.len());
    if !(24..=MAX_FRAME).contains(&len) {
        return;
    }
    let Some(rx) = RX.try_read() else {
        DROPPED.fetch_add(1, Ordering::Relaxed);
        return;
    };
    if !rx.up {
        return;
    }
    PACKETS.fetch_add(1, Ordering::Relaxed);
    BYTES.fetch_add(len as u64, Ordering::Relaxed);
    let mut delivered = false;
    let mut attempted = false;
    for reader in rx.readers.iter().flatten() {
        attempted = true;
        if reader.enqueue(first, second) {
            reader.pending.store(true, Ordering::Release);
            delivered = true;
        }
    }
    drop(rx);
    // The caller can still hold the device queue spin lock. The network
    // wake queue takes a sleeping mutex, even after RX has been released.
    if delivered {
        NOTIFY.notify();
    } else if attempted {
        DROPPED.fetch_add(1, Ordering::Relaxed);
    }
}

fn notify_readers() {
    loop {
        NOTIFY.wait();
        // The exchange consumes only earlier publications. Later frames
        // set pending again and leave another notification for this worker.
        let wake = RX.read().readers.each_ref().map(|slot| {
            let reader = slot.as_ref()?;
            reader
                .pending
                .swap(false, Ordering::Acquire)
                .then(|| reader.ready.clone())
        });
        for ready in wake.into_iter().flatten() {
            ax_net::defer_poll_wake(ready, IoEvents::IN);
        }
    }
}

pub(crate) fn stats() -> Option<ax_net::NetDevStats> {
    Some(ax_net::NetDevStats {
        interface_id: id()?,
        name: "mon0".into(),
        rx_packets: PACKETS.load(Ordering::Relaxed),
        rx_bytes: BYTES.load(Ordering::Relaxed),
        rx_dropped: DROPPED.load(Ordering::Relaxed),
        rx_errors: 0,
        tx_bytes: 0,
        tx_packets: 0,
        tx_errors: 0,
        tx_dropped: 0,
    })
}
