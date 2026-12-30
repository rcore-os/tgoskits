//! VirtIO 1.2 §5.1.6.5 control virtqueue and device-wide register ownership.

use alloc::boxed::Box;
use core::{
    marker::PhantomData,
    num::NonZeroU16,
    sync::atomic::{AtomicBool, Ordering},
};

use ax_virtio_queue::RingRegions;
use rd_net::NetOwnerStartupProgress;
use virtio_spec::net::{Ctrl, ctrl::Mq};

use super::{
    Buffer, CoherentArray, DeviceDma, DeviceStatus, Features, NetError, ResetState, SplitRing,
    Transport, VirtIoError, map_net_error,
};

const CONTROL_DEPTH: usize = 4;
const CTRL_TIMEOUT: u64 = 1_000_000_000;
const CTRL_RETRY: u64 = 100_000;

pub(super) fn features(offered: Features, legacy: bool) -> Features {
    let required = Features::MQ | Features::CTRL_VQ;
    if !legacy && offered.contains(required) {
        required
    } else {
        Features::empty()
    }
}

#[derive(Clone, Copy)]
pub(super) struct Layout {
    pub pairs: u16,
    control_index: u16,
}

impl Layout {
    pub fn read(
        transport: &impl Transport,
        features: Features,
        limit: NonZeroU16,
    ) -> Result<Self, VirtIoError> {
        let maximum = if features.contains(Features::MQ) {
            let bytes: [u8; 2] = transport.read_consistent(|| transport.read_config_space(8))?;
            u16::from_le_bytes(bytes)
        } else {
            1
        };
        Self::new(maximum, limit)
    }

    fn command(self) -> [u8; 5] {
        let [lo, hi] = self.pairs.to_le_bytes();
        // VIRTIO_NET_CTRL_MQ / VQ_PAIRS_SET / pairs / invalid initial ACK.
        [Ctrl::Mq.into(), Mq::VqPairsSet.into(), lo, hi, 0xff]
    }

    fn new(maximum: u16, limit: NonZeroU16) -> Result<Self, VirtIoError> {
        // The control queue follows ALL offered pairs, not the active subset.
        let control_index = maximum
            .checked_mul(2)
            .filter(|i| *i != 0)
            .ok_or(VirtIoError::InvalidParam)?;
        Ok(Self {
            pairs: maximum.min(limit.get()),
            control_index,
        })
    }
}

pub(super) struct PendingControl {
    regions: RingRegions<CONTROL_DEPTH>,
    command: CoherentArray<u8>,
    layout: Layout,
}

impl PendingControl {
    pub fn allocate(
        transport: &mut impl Transport,
        dma: &DeviceDma,
        layout: Layout,
    ) -> Result<Option<Self>, VirtIoError> {
        if layout.pairs == 1 {
            return Ok(None);
        }
        let regions = SplitRing::allocate(transport, layout.control_index, dma)?;
        let mut command = dma
            .coherent_array_zero::<u8>(5)
            .map_err(|_| VirtIoError::DmaError)?;
        command.copy_from_slice_cpu(&layout.command());
        Ok(Some(Self {
            regions,
            command,
            layout,
        }))
    }

    pub(super) fn program(self, transport: &mut impl Transport) -> Control {
        // SAFETY: allocated for this transport. Registers retains the command
        // and ring through completion and until device reset is confirmed.
        let ring = unsafe { SplitRing::program(transport, self.regions) };
        ring.set_driver_notify(false);
        Control {
            ring,
            command: self.command,
            layout: self.layout,
            request: None,
        }
    }
}

pub(super) struct Control {
    ring: SplitRing<CONTROL_DEPTH>,
    command: CoherentArray<u8>,
    layout: Layout,
    request: Option<(u16, u64)>,
}

impl Control {
    fn advance(
        &mut self,
        transport: &mut impl Transport,
        now: u64,
    ) -> Result<NetOwnerStartupProgress, NetError> {
        let (token, deadline) = if let Some(req) = self.request {
            req
        } else {
            let address = self.command.dma_addr();
            let ack = address.checked_add(4).ok_or(NetError::InvalidParts)?;
            let buffers = [
                Buffer::new(address, 4, false).map_err(map_net_error)?,
                Buffer::new(ack, 1, true).map_err(map_net_error)?,
            ];
            // SAFETY: this command is submitted once and cannot be released
            // or accessed by the CPU before completion or confirmed reset.
            let token = unsafe { self.ring.add(&buffers) }.map_err(map_net_error)?;
            let req = (token, now.saturating_add(CTRL_TIMEOUT));
            self.request = Some(req);
            self.ring.order_before_notify();
            transport.notify(self.layout.control_index);
            req
        };
        let progress = completion(
            self.ring.reclaim(token, Some(1)),
            || self.command.read_cpu(4),
            now,
            deadline,
        )?;
        if progress == NetOwnerStartupProgress::Ready {
            log::info!(
                "virtio-net: activated {} queue pairs (control queue {})",
                self.layout.pairs,
                self.layout.control_index
            );
        }
        Ok(progress)
    }
}

// Load the DMA status byte only after ownership has returned to the driver.
fn completion(
    used: Result<u32, VirtIoError>,
    ack: impl FnOnce() -> Option<u8>,
    now: u64,
    deadline: u64,
) -> Result<NetOwnerStartupProgress, NetError> {
    match used {
        Ok(1) if ack() == Some(0) => Ok(NetOwnerStartupProgress::Ready),
        Err(VirtIoError::NotReady) if now < deadline => Ok(NetOwnerStartupProgress::RetryAt {
            deadline_nanos: now.saturating_add(CTRL_RETRY).min(deadline),
        }),
        _ => Err(NetError::InvalidParts),
    }
}

/// Execution-context policy supplied by the adapter.
///
/// # Safety
/// Each instance must retain exactly its initial register state, invoke each
/// operation once under exclusive access (or return None on contention), and
/// never exchange state between devices. Reset confirmation protects DMA.
pub unsafe trait RegisterLock<T: Transport> {
    /// Bind the window once at probe.
    fn new(registers: Registers<T>) -> Self;
    /// Serialize a short task-side transaction.
    fn with<R>(&self, f: impl FnOnce(&mut Registers<T>) -> R) -> R;
    /// Attempt one bounded IRQ transaction without waiting.
    fn try_with<R>(&self, f: impl FnOnce(&mut Registers<T>) -> R) -> Option<R>;
}

/// Transport registers and the sole control command, opaque to the adapter.
pub struct Registers<T: Transport> {
    transport: T,
    control: Option<Control>,
    started: bool,
    state: ResetState,
}

// Distinct cache lines keep notifications on separate CPUs independent.
#[derive(Default)]
#[repr(align(128))]
struct Doorbell(AtomicBool);

struct Notifications {
    ready: AtomicBool,
    doorbells: Box<[Doorbell]>,
}

impl Notifications {
    fn new(pairs: u16) -> Self {
        Self {
            ready: AtomicBool::new(false),
            doorbells: (0..pairs).map(|_| Doorbell::default()).collect(),
        }
    }

    // The pair owner is the only writer of this slot. Sequential consistency
    // guarantees either reset sees the in-flight notification or the notifier
    // sees ready cleared. Reset never waits for the owner under the register lock.
    fn notify(&self, pair: u16, notify: impl FnOnce()) {
        let active = &self.doorbells[usize::from(pair)].0;
        active.store(true, Ordering::SeqCst);
        if self.ready.load(Ordering::SeqCst) {
            notify();
            // Publish completion of this MMIO write before reset on another CPU.
            mbarrier::mb();
        }
        active.store(false, Ordering::Release);
    }

    fn quiesce(&self) -> bool {
        self.ready.store(false, Ordering::SeqCst);
        self.doorbells
            .iter()
            .all(|active| !active.0.load(Ordering::SeqCst))
    }
}

/// Shared transport operations. Data queue memory is pair-local.
pub struct Device<T: Transport, L: RegisterLock<T>> {
    lock: L,
    notifications: Notifications,
    transport: PhantomData<fn() -> T>,
}

impl<T: Transport, L: RegisterLock<T>> Device<T, L> {
    pub(super) fn new(transport: T, control: Option<Control>, pairs: u16) -> Self {
        Self {
            lock: L::new(Registers {
                transport,
                control,
                started: false,
                state: ResetState::Running,
            }),
            notifications: Notifications::new(pairs),
            transport: PhantomData,
        }
    }

    pub(super) fn running(&self) -> bool {
        self.notifications.ready.load(Ordering::Acquire)
    }

    /// Start once for all pairs. Owner timers bound the single control request.
    pub fn start(&self, now: u64) -> Result<NetOwnerStartupProgress, NetError> {
        self.lock.with(|r| {
            if r.state != ResetState::Running {
                return Err(NetError::Stopped);
            }
            if self.running() {
                return Ok(NetOwnerStartupProgress::Ready);
            }
            if !r.started {
                if r.transport.requires_legacy_layout() {
                    r.transport.set_status(
                        DeviceStatus::ACKNOWLEDGE | DeviceStatus::DRIVER | DeviceStatus::DRIVER_OK,
                    );
                } else {
                    r.transport.finish_init();
                }
                r.started = true;
            }
            let status = r.transport.get_status();
            if !status.contains(DeviceStatus::DRIVER_OK)
                || status.intersects(DeviceStatus::FAILED | DeviceStatus::DEVICE_NEEDS_RESET)
            {
                // A failed mandatory transport is not an absent optional port.
                r.state = ResetState::Resetting;
                r.transport.set_status(DeviceStatus::empty());
                return Err(NetError::InvalidParts);
            }
            if let Some(control) = &mut r.control {
                match control.advance(&mut r.transport, now) {
                    Ok(NetOwnerStartupProgress::Ready) => {}
                    Ok(wait) => return Ok(wait),
                    Err(err) => {
                        r.state = ResetState::Resetting;
                        r.transport.set_status(DeviceStatus::empty());
                        return Err(err);
                    }
                }
            }
            self.notifications.ready.store(true, Ordering::Release);
            Ok(NetOwnerStartupProgress::Ready)
        })
    }

    /// Only the first shared-line endpoint acknowledges the destructive ISR.
    pub fn try_ack(&self) -> bool {
        self.lock
            .try_with(|r| {
                r.transport.ack_interrupt();
                // The destructive ISR read must precede every shared used-index check.
                mbarrier::mb();
            })
            .is_some()
    }

    pub(super) fn notify_direct(&self, pair: u16, notify: impl FnOnce()) {
        self.notifications.notify(pair, notify);
    }

    pub(super) fn notify(&self, index: u16) {
        self.lock.with(|r| {
            if self.running() {
                r.transport.notify(index)
            }
        })
    }

    pub(super) fn observe_reset(&self) -> bool {
        self.lock.with(|r| {
            if r.state == ResetState::Running {
                r.state = ResetState::Stopping;
            }
            if r.state == ResetState::Stopping {
                if !self.notifications.quiesce() {
                    return false;
                }
                r.state = ResetState::Resetting;
                r.transport.set_status(DeviceStatus::empty());
            }
            if r.state == ResetState::Resetting && r.transport.get_status().is_empty() {
                r.state = ResetState::Stopped;
            }
            r.state == ResetState::Stopped
        })
    }
}

impl<T: Transport> Drop for Registers<T> {
    fn drop(&mut self) {
        if self.started && self.state != ResetState::Stopped {
            core::mem::forget(self.control.take());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn legacy_keeps_the_short_header_even_if_high_features_are_visible() {
        use crate::{negotiated_header_len, select_features};
        let offered = Features::MAC
            | Features::VERSION_1
            | Features::CTRL_VQ
            | Features::MQ
            | Features::HOST_TSO4;
        let legacy = select_features(offered, true);
        assert_eq!(legacy, Features::MAC);
        assert_eq!(negotiated_header_len(legacy), 10);
        let modern = select_features(offered, false);
        assert_eq!(modern, offered & !Features::HOST_TSO4);
        assert_eq!(negotiated_header_len(modern), 12);
    }

    #[test]
    fn control_follows_the_offered_pairs_even_when_only_a_subset_is_active() {
        let both = Features::MQ | Features::CTRL_VQ;
        assert_eq!(features(both, true), Features::empty());
        assert_eq!(features(Features::MQ, false), Features::empty());
        assert_eq!(features(Features::CTRL_VQ, false), Features::empty());
        assert_eq!(features(both, false), both);
        let limit = NonZeroU16::new(4).unwrap();
        let layout = Layout::new(8, limit).unwrap();
        assert_eq!((layout.pairs, layout.control_index), (4, 16));
        assert_eq!(layout.command(), [4, 0, 4, 0, 0xff]);
        assert!(Layout::new(0, limit).is_err());
        assert!(Layout::new(0x8000, limit).is_err());
    }

    #[test]
    fn only_a_completed_successful_control_request_opens_the_data_path() {
        let not_owned = || panic!("ACK still belongs to device");
        assert_eq!(
            completion(Err(VirtIoError::NotReady), not_owned, 4, 5).unwrap(),
            NetOwnerStartupProgress::RetryAt { deadline_nanos: 5 }
        );
        assert!(completion(Err(VirtIoError::NotReady), not_owned, 5, 5).is_err());
        assert!(completion(Err(VirtIoError::WrongToken), not_owned, 4, 5).is_err());
        assert!(completion(Ok(0), not_owned, 4, 5).is_err());
        assert!(completion(Ok(1), || Some(1), 4, 5).is_err());
        assert!(completion(Ok(1), || Some(0xff), 4, 5).is_err());
        assert_eq!(
            completion(Ok(1), || Some(0), 4, 5).unwrap(),
            NetOwnerStartupProgress::Ready
        );
    }

    #[test]
    fn reset_waits_for_inflight_doorbells_and_prevents_new_ones() {
        let notifications = Notifications::new(2);
        notifications.ready.store(true, Ordering::Release);
        let mut notified = false;
        notifications.notify(1, || {
            notified = true;
            assert!(!notifications.quiesce());
            notifications.notify(0, || panic!("a new doorbell raced with reset"));
        });
        assert!(notified);
        assert!(notifications.quiesce());
        notifications.notify(1, || panic!("device already stopped"));
    }
}
