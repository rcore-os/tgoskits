//! Host component tests with a synchronous device driving the real split rings.

extern crate std;

use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};
use core::{
    cell::Cell,
    ptr::NonNull,
    sync::atomic::{AtomicU16, Ordering},
};
use std::{
    alloc::{Layout, alloc_zeroed, dealloc},
    sync::Mutex,
};

use rdif_audio::{
    Control, ControlStep, DataGroup, Error, Finish, HardIrq, Progress, Run, StreamId,
    locking::HostAudioLocks,
};
use virtio_drivers::{
    BufferDirection, PhysAddr,
    transport::{DeviceStatus, InterruptStatus},
};

use crate::{
    ConfigurationAccess, DeviceFunction, Hal, MapError, Pcm, Session,
    pci::Pci,
    protocol::{CONFIG, INFO_BYTES, PCM_STATUS, PERIOD_BYTES, PERIOD_FRAMES},
    queue::Addresses,
    transport::{InterruptSource, Irq, QueueIndex, Shared, TaskTransport},
};

struct HostDma;

static LIVE_DMA: Mutex<BTreeMap<PhysAddr, usize>> = Mutex::new(BTreeMap::new());

// SAFETY: Test DMA uses host pointers as bus addresses. Allocations are aligned and
// zeroed, and the device simulator accesses them synchronously through the ring.
unsafe impl Hal for HostDma {
    fn dma_alloc(
        pages: usize,
        _: BufferDirection,
        access_platform: bool,
    ) -> (PhysAddr, NonNull<u8>) {
        assert!(!access_platform);
        // SAFETY: Each nonzero page count produces a valid host allocation layout.
        let ptr = unsafe { alloc_zeroed(page_layout(pages)) };
        let phys = ptr as PhysAddr;
        assert!(LIVE_DMA.lock().unwrap().insert(phys, pages).is_none());
        (phys, NonNull::new(ptr).unwrap())
    }

    unsafe fn dma_dealloc(
        phys: PhysAddr,
        ptr: NonNull<u8>,
        pages: usize,
        access_platform: bool,
    ) -> i32 {
        assert!(!access_platform);
        assert_eq!(LIVE_DMA.lock().unwrap().remove(&phys), Some(pages));
        // SAFETY: The queue passes the original pointer and page count after reset.
        unsafe { dealloc(ptr.as_ptr(), page_layout(pages)) };
        0
    }

    unsafe fn mmio_phys_to_virt(_: PhysAddr, _: usize) -> NonNull<u8> {
        unreachable!("fake transport has no MMIO")
    }

    unsafe fn share(_: NonNull<[u8]>, _: BufferDirection, _: bool) -> PhysAddr {
        unreachable!("coherent queue never shares arbitrary buffers")
    }

    unsafe fn unshare(_: PhysAddr, _: NonNull<[u8]>, _: BufferDirection, _: bool) {
        unreachable!("coherent queue never shares arbitrary buffers")
    }
}

fn page_layout(pages: usize) -> Layout {
    Layout::from_size_align(pages * virtio_drivers::PAGE_SIZE, virtio_drivers::PAGE_SIZE).unwrap()
}

#[derive(Clone, Copy)]
struct Descriptor {
    address: usize,
    len: usize,
    flags: u16,
    next: u16,
}

impl Descriptor {
    fn read(address: usize) -> Self {
        // SAFETY: A published available head and its links identify initialized
        // 16-byte entries within the live, aligned descriptor table.
        unsafe {
            Self {
                address: u64::from_le((address as *const u64).read()) as usize,
                len: u32::from_le(((address + 8) as *const u32).read()) as usize,
                flags: u16::from_le(((address + 12) as *const u16).read()),
                next: u16::from_le(((address + 14) as *const u16).read()),
            }
        }
    }

    fn word(self, offset: usize) -> u32 {
        assert!(self.flags & 2 == 0 && offset + 4 <= self.len);
        // SAFETY: This initialized device-readable range belongs to an in-flight packet.
        u32::from_le(unsafe { ((self.address + offset) as *const u32).read_unaligned() })
    }

    fn write(self, offset: usize, bytes: &[u8]) {
        assert!(self.flags & 2 != 0 && offset + bytes.len() <= self.len);
        // SAFETY: The descriptor bounds a live device-writable range in the in-flight slot.
        unsafe {
            (self.address as *mut u8)
                .add(offset)
                .copy_from_nonoverlapping(bytes.as_ptr(), bytes.len())
        };
    }
}

#[derive(Default)]
struct DeviceQueue {
    ring: Option<Addresses>,
    avail: u16,
    used: u16,
    packets: BTreeMap<u16, Vec<Descriptor>>,
}

impl DeviceQueue {
    fn take_avail(&mut self) {
        let ring = self.ring.as_ref().unwrap();
        // SAFETY: The real queue placed atomics at these aligned index addresses.
        let avail = unsafe { AtomicU16::from_ptr((ring.avail as usize + 2) as *mut u16) };
        let published = u16::from_le(avail.load(Ordering::Acquire));
        while self.avail != published {
            let entry = ring.avail as usize + 4 + usize::from(self.avail) % 32 * 2;
            // SAFETY: The available index has published this aligned ring entry.
            let head = u16::from_le(unsafe { (entry as *const u16).read() });
            let mut next = head;
            let mut chain = Vec::new();
            loop {
                let desc = Descriptor::read(ring.desc as usize + usize::from(next) * 16);
                chain.push(desc);
                if desc.flags & 1 == 0 {
                    break;
                }
                next = desc.next;
            }
            assert!(self.packets.insert(head, chain).is_none());
            self.avail = self.avail.wrapping_add(1);
        }
    }

    fn complete(&mut self, head: u16, payload: &[u8], status: u32) {
        let chain = self.packets.remove(&head).unwrap();
        let output = *chain.last().unwrap();
        output.write(0, payload);
        output.write(payload.len(), &status.to_le_bytes());
        let len = if chain[0].len == 4 {
            output.write(payload.len() + 4, &[0; 4]);
            payload.len() + PCM_STATUS
        } else {
            payload.len() + 4
        };
        self.publish(head, len);
    }

    fn publish(&mut self, head: u16, bytes: usize) {
        let used = self.ring.as_ref().unwrap().used as usize;
        let entry = used + 4 + usize::from(self.used) % 32 * 8;
        // SAFETY: The device owns this aligned entry until it updates the used index.
        unsafe {
            (entry as *mut u32).write(u32::from(head).to_le());
            ((entry + 4) as *mut u32).write((bytes as u32).to_le());
        }
        self.used = self.used.wrapping_add(1);
        // SAFETY: The queue placed a shared atomic at this aligned used index.
        let index = unsafe { AtomicU16::from_ptr((used + 2) as *mut u16) };
        index.store(self.used.to_le(), Ordering::Release);
    }
}

#[derive(Default)]
struct Device {
    queues: [DeviceQueue; 4],
    commands: Vec<(u32, u32)>,
    masked: bool,
    refuses_reset: bool,
    stall_control: bool,
    reset_count: usize,
}

impl Device {
    fn handle_control(&mut self) {
        let queue = &mut self.queues[QueueIndex::Control as usize];
        let head = *queue.packets.keys().next().unwrap();
        let request = queue.packets[&head][0];
        let response = queue.packets[&head][1];
        let command = request.word(0);
        let target = request.word(4);
        self.commands.push((command, target));
        response.write(0, &0x8000u32.to_le_bytes());
        let len = if command == 0x0100 {
            assert!(self.masked);
            let mut info = [0; INFO_BYTES];
            info[8..16].copy_from_slice(&(1u64 << 5).to_le_bytes());
            info[16..24].copy_from_slice(&(1u64 << 7).to_le_bytes());
            info[25] = 1;
            info[26] = 2;
            for stream in 0..4 {
                info[24] = u8::from(stream >= 2);
                response.write(4 + stream * INFO_BYTES, &info);
            }
            4 + 4 * INFO_BYTES
        } else {
            assert!(!self.masked);
            if command == 0x0103 {
                let index = if target < 2 {
                    QueueIndex::Tx
                } else {
                    QueueIndex::Rx
                };
                let data = &mut self.queues[index as usize];
                let heads: Vec<_> = data
                    .packets
                    .iter()
                    .filter_map(|(&head, chain)| (chain[0].word(0) == target).then_some(head))
                    .collect();
                for head in heads {
                    data.complete(head, &[], 0x8000);
                }
            }
            4
        };
        let queue = &mut self.queues[QueueIndex::Control as usize];
        queue.packets.remove(&head).unwrap();
        queue.publish(head, len);
    }
}

struct Transport(Arc<Mutex<Device>>);

impl TaskTransport for Transport {
    fn negotiate(&mut self) -> Result<u32, Error> {
        Ok(4)
    }
    fn setup_queue(&mut self, index: QueueIndex, addresses: Addresses) -> Result<(), Error> {
        self.0.lock().unwrap().queues[index as usize].ring = Some(addresses);
        Ok(())
    }
    fn driver_ok(&mut self) {}
    fn status(&self) -> DeviceStatus {
        DeviceStatus::DRIVER_OK
    }
    fn notify(&mut self, index: QueueIndex) {
        let mut device = self.0.lock().unwrap();
        device.queues[index as usize].take_avail();
        if matches!(index, QueueIndex::Control) && !device.stall_control {
            device.handle_control();
        }
    }
    fn set_irq_mask(&mut self, masked: bool) -> Result<(), Error> {
        self.0.lock().unwrap().masked = masked;
        Ok(())
    }
    fn reset(&mut self) -> bool {
        let mut device = self.0.lock().unwrap();
        device.reset_count += 1;
        !device.refuses_reset
    }
}

std::thread_local! {
    static NOW_NS: Cell<u64> = const { Cell::new(0) };
}

const NS_IN_SECOND: u64 = 1_000_000_000;

fn now_ns() -> u64 {
    NOW_NS.with(Cell::get)
}

type HostPcm = Pcm<HostDma, HostAudioLocks>;
type HostShared = Shared<HostAudioLocks>;

fn fixture() -> (Arc<Mutex<Device>>, Arc<HostShared>, HostPcm) {
    let device = Arc::new(Mutex::new(Device {
        masked: true,
        ..Device::default()
    }));
    let shared = Shared::new(Transport(Arc::clone(&device)));
    let pcm = Pcm::new(&shared, now_ns).unwrap();
    (device, shared, pcm)
}

fn complete_control(pcm: &mut HostPcm, shared: &HostShared) {
    shared.signals.publish(QueueIndex::Control);
    assert!(pcm.control.service().unwrap());
}

fn configure(pcm: &mut HostPcm, shared: &HostShared, stream: StreamId) -> Run {
    for _ in 0..2 {
        assert_eq!(
            pcm.control.configure(stream, CONFIG),
            Ok(ControlStep::WaitIrq)
        );
        complete_control(pcm, shared);
    }
    let ControlStep::Ready(run) = pcm.control.configure(stream, CONFIG).unwrap() else {
        panic!("PREPARE did not finish")
    };
    run
}

fn start(pcm: &mut HostPcm, shared: &HostShared, run: Run) {
    if run.stream().0 >= 2 {
        assert!(matches!(
            pcm.control.start(run),
            Ok(ControlStep::RetryAfter(_))
        ));
        assert!(pcm.capture.service().unwrap());
    }
    assert_eq!(pcm.control.start(run), Ok(ControlStep::WaitIrq));
    complete_control(pcm, shared);
    assert_eq!(pcm.control.start(run), Ok(ControlStep::Ready(())));
}

#[test]
fn out_of_order_completion_and_release_preserve_each_runs_frames() {
    let (device, shared, mut pcm) = fixture();
    let a = configure(&mut pcm, &shared, StreamId(0));
    let b = configure(&mut pcm, &shared, StreamId(1));
    let capture = configure(&mut pcm, &shared, StreamId(2));
    let peer_capture = configure(&mut pcm, &shared, StreamId(3));
    let pcm_bytes = [0x5a; PERIOD_BYTES];
    assert_eq!(pcm.playback.write(a, &pcm_bytes), Ok(PERIOD_FRAMES as u32));
    assert_eq!(pcm.playback.write(b, &pcm_bytes), Ok(PERIOD_FRAMES as u32));
    start(&mut pcm, &shared, b);
    start(&mut pcm, &shared, capture);
    start(&mut pcm, &shared, peer_capture);
    assert_eq!(pcm.control.start(a), Ok(ControlStep::WaitIrq));

    device.lock().unwrap().queues[QueueIndex::Tx as usize].complete(12, &[], 0x8000);
    shared.signals.publish(QueueIndex::Tx);
    assert!(pcm.playback.service().unwrap());
    assert_eq!(pcm.playback.progress(a).unwrap().hw_frames, 0);
    assert_eq!(
        pcm.playback.progress(b).unwrap().hw_frames,
        PERIOD_FRAMES as u64
    );

    assert_eq!(
        pcm.control.finish(a, Finish::Abort),
        Ok(ControlStep::WaitIrq)
    );
    assert_eq!(pcm.playback.write(a, &pcm_bytes), Err(Error::BadState));
    complete_control(&mut pcm, &shared); // START response.
    assert_eq!(
        pcm.control.finish(a, Finish::Abort),
        Ok(ControlStep::WaitIrq)
    );
    complete_control(&mut pcm, &shared);
    assert_eq!(
        pcm.control.finish(a, Finish::Abort),
        Ok(ControlStep::WaitIrq)
    );
    complete_control(&mut pcm, &shared);
    assert!(matches!(
        pcm.control.finish(a, Finish::Abort),
        Ok(ControlStep::RetryAfter(_))
    ));
    assert_eq!(pcm.control.configure(StreamId(0), CONFIG), Err(Error::Busy));
    assert!(!pcm.playback.service().unwrap());
    shared.signals.publish(QueueIndex::Tx);
    assert!(pcm.playback.service().unwrap());
    assert_eq!(
        pcm.control.finish(a, Finish::Abort),
        Ok(ControlStep::Ready(()))
    );
    assert!(
        device
            .lock()
            .unwrap()
            .commands
            .ends_with(&[(0x0105, 0), (0x0103, 0)])
    );
    let reopened = configure(&mut pcm, &shared, StreamId(0));
    assert_ne!(a, reopened);
    assert_eq!(pcm.playback.write(a, &pcm_bytes), Err(Error::Invalid));
    assert_eq!(pcm.playback.progress(reopened).unwrap().hw_frames, 0);
    assert_eq!(
        pcm.playback.progress(b).unwrap().hw_frames,
        PERIOD_FRAMES as u64
    );

    // Return the second capture period before the first, with short frame-aligned payloads.
    device.lock().unwrap().queues[QueueIndex::Rx as usize].complete(3, &[0x22; 4], 0x8000);
    shared.signals.publish(QueueIndex::Rx);
    assert!(pcm.capture.service().unwrap());
    assert_eq!(
        pcm.capture.progress(capture),
        Ok(Progress {
            hw_frames: 1,
            available_frames: 0
        })
    );
    device.lock().unwrap().queues[QueueIndex::Rx as usize].complete(0, &[0x11; 8], 0x8000);
    shared.signals.publish(QueueIndex::Rx);
    assert!(pcm.capture.service().unwrap());
    let mut recorded = [0x7f; 16];
    assert_eq!(pcm.capture.read(capture, &mut recorded), Ok(3));
    assert_eq!(
        recorded,
        [
            0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x22, 0x22, 0x22, 0x22, 0x7f, 0x7f,
            0x7f, 0x7f
        ]
    );

    // A malformed RX length faults its own stream. Another stream sharing RX still advances.
    {
        let mut device = device.lock().unwrap();
        let rx = &mut device.queues[QueueIndex::Rx as usize];
        rx.complete(6, &[0x99; 3], 0x8000);
        rx.complete(12, &[0x33; 4], 0x8000);
    }
    shared.signals.publish(QueueIndex::Rx);
    assert!(pcm.capture.service().unwrap());
    assert_eq!(pcm.capture.progress(capture), Err(Error::Xrun));
    assert_eq!(
        pcm.capture.progress(peer_capture),
        Ok(Progress {
            hw_frames: 1,
            available_frames: 1
        })
    );

    device.lock().unwrap().queues[QueueIndex::Rx as usize].complete(15, &[0x44; 4], 0x8003);
    shared.signals.publish(QueueIndex::Rx);
    assert!(pcm.capture.service().unwrap());
    assert_eq!(pcm.capture.progress(peer_capture), Err(Error::Xrun));

    // A partial playback packet stays staged until Drain exposes the actual tail.
    assert_eq!(pcm.playback.write(b, &pcm_bytes[..12]), Ok(3));
    assert!(
        device.lock().unwrap().queues[QueueIndex::Tx as usize]
            .packets
            .is_empty()
    );
    assert!(matches!(
        pcm.control.finish(b, Finish::Drain),
        Ok(ControlStep::RetryAfter(_))
    ));
    assert!(pcm.playback.service().unwrap());
    {
        let mut device = device.lock().unwrap();
        let tx = &mut device.queues[QueueIndex::Tx as usize];
        assert_eq!(tx.packets[&12][1].len, 12);
        tx.complete(12, &[], 0x8000);
    }
    shared.signals.publish(QueueIndex::Tx);
    assert!(pcm.playback.service().unwrap());
    assert_eq!(
        pcm.playback.progress(b).unwrap().hw_frames,
        PERIOD_FRAMES as u64 + 3
    );
    for _ in 0..2 {
        assert_eq!(
            pcm.control.finish(b, Finish::Drain),
            Ok(ControlStep::WaitIrq)
        );
        complete_control(&mut pcm, &shared);
    }
    assert_eq!(
        pcm.control.finish(b, Finish::Drain),
        Ok(ControlStep::Ready(()))
    );
    assert_eq!(
        pcm.playback.progress(b),
        Ok(Progress {
            hw_frames: PERIOD_FRAMES as u64 + 3,
            available_frames: 0
        })
    );
}

#[test]
fn delayed_old_generation_cannot_reclaim_a_reopened_runs_slot_count() {
    let stream = StreamId(0);
    let old = Run::new(stream).unwrap();
    let current = Run::new(stream).unwrap();
    let mut state = Session {
        run: Some(current),
        outstanding: 1,
        ..Session::default()
    };
    assert_eq!(state.reclaim(old), Ok(false));
    assert_eq!(state.outstanding, 1);
    assert_eq!(state.reclaim(current), Ok(true));
    assert_eq!(state.outstanding, 0);
}

struct TestIsr;

impl InterruptSource for TestIsr {
    fn ack(&mut self) -> InterruptStatus {
        InterruptStatus::QUEUE_INTERRUPT
    }
}

#[test]
fn dropping_irq_masks_intx_and_unconfirmed_reset_quarantines_all_dma() {
    let (device, shared, pcm) = fixture();
    let mut irq = Irq {
        isr: TestIsr,
        shared: Arc::clone(&shared),
    };
    shared.enable_irqs().unwrap();
    assert!(!device.lock().unwrap().masked);
    let ack = irq.ack();
    assert!(ack.handled && ack.control_work);
    assert!(ack.groups.contains(pcm.playback.id()));
    assert!(ack.groups.contains(pcm.capture.id()));
    for queue in [
        QueueIndex::Control,
        QueueIndex::Event,
        QueueIndex::Tx,
        QueueIndex::Rx,
    ] {
        assert!(shared.signals.take(queue));
    }
    let Pcm {
        mut control,
        playback,
        capture,
        ..
    } = pcm;
    let regions = {
        let mut device = device.lock().unwrap();
        device.refuses_reset = true;
        device
            .queues
            .each_ref()
            .map(|queue| queue.ring.as_ref().unwrap().desc)
    };
    drop(irq);
    assert!(device.lock().unwrap().masked);
    assert_eq!(device.lock().unwrap().reset_count, 0);
    assert_eq!(control.configure(StreamId(0), CONFIG), Err(Error::Gone));
    drop(playback);
    assert_eq!(control.shutdown(), Err(Error::ShutdownUnconfirmed));
    assert_eq!(device.lock().unwrap().reset_count, 1);
    drop(control);
    drop(capture);
    for phys in regions {
        let pages = *LIVE_DMA
            .lock()
            .unwrap()
            .get(&phys)
            .expect("DMA escaped quarantine");
        // SAFETY: No real device exists, and the fake will make no more DMA accesses.
        // Reclaim the deliberately quarantined test allocation after observing it.
        unsafe { HostDma::dma_dealloc(phys, NonNull::new(phys as *mut u8).unwrap(), pages, false) };
    }
}

#[test]
fn unanswered_control_command_resets_at_its_deadline_and_remains_terminal() {
    let (device, shared, mut pcm) = fixture();
    let first = configure(&mut pcm, &shared, StreamId(0));
    let stream = StreamId(1);
    device.lock().unwrap().stall_control = true;
    assert_eq!(
        pcm.control.configure(stream, CONFIG),
        Ok(ControlStep::WaitIrq)
    );
    NOW_NS.with(|now| now.set(NS_IN_SECOND - 1));
    assert_eq!(
        pcm.control.configure(stream, CONFIG),
        Ok(ControlStep::WaitIrq)
    );
    NOW_NS.with(|now| now.set(NS_IN_SECOND));
    assert_eq!(pcm.control.service(), Err(Error::TimedOut));
    assert_eq!(pcm.control.configure(stream, CONFIG), Err(Error::TimedOut));
    assert_eq!(pcm.playback.progress(first), Err(Error::Gone));
    let device = device.lock().unwrap();
    assert!(device.masked);
    assert_eq!(device.reset_count, 1);
}

#[test]
fn unclaimed_control_response_does_not_keep_another_stream_busy() {
    let (device, shared, mut pcm) = fixture();
    let first = configure(&mut pcm, &shared, StreamId(0));
    assert_eq!(pcm.control.start(first), Ok(ControlStep::WaitIrq));
    complete_control(&mut pcm, &shared);

    let before_deadline = NS_IN_SECOND - 1;
    NOW_NS.with(|now| now.set(before_deadline));
    assert_eq!(pcm.control.start(first), Ok(ControlStep::Ready(())));
    assert_eq!(device.lock().unwrap().reset_count, 0);

    let abandoned = StreamId(1);
    assert_eq!(
        pcm.control.configure(abandoned, CONFIG),
        Ok(ControlStep::WaitIrq)
    );
    complete_control(&mut pcm, &shared);
    // The device has completed SET_PARAMS, but its caller never collects the result.
    NOW_NS.with(|now| now.set(before_deadline + NS_IN_SECOND + 1));
    assert_eq!(
        pcm.control.configure(StreamId(2), CONFIG),
        Err(Error::TimedOut)
    );
    assert_eq!(
        pcm.control.configure(abandoned, CONFIG),
        Err(Error::TimedOut)
    );
    assert_eq!(pcm.playback.progress(first), Err(Error::Gone));
    let device = device.lock().unwrap();
    assert!(device.masked);
    assert_eq!(device.reset_count, 1);
}

#[derive(Clone)]
struct TestConfig(Arc<Mutex<ConfigSpace>>);

struct ConfigSpace {
    words: [u32; 64],
    writes: usize,
}

impl ConfigurationAccess for TestConfig {
    fn read_word(&self, _: DeviceFunction, offset: u8) -> u32 {
        self.0.lock().unwrap().words[usize::from(offset) / 4]
    }

    fn write_word(&mut self, _: DeviceFunction, offset: u8, data: u32) {
        let mut config = self.0.lock().unwrap();
        config.writes += 1;
        config.words[usize::from(offset) / 4] = data;
    }

    unsafe fn unsafe_clone(&self) -> Self {
        self.clone()
    }
}

#[test]
fn pci_probe_uses_assigned_bars_without_writing_config_space() {
    let mut words = [0; 64];
    words[0] = 0x1059_1af4;
    words[1] = 0x0010_0402;
    words[0x24 / 4] = 4; // An unrelated BAR5 encoding which cannot be sized as 64-bit.
    words[0x34 / 4] = 0x40;
    words[0x40 / 4..0x50 / 4].copy_from_slice(&[0x0110_5009, 0, 0, 56]);
    words[0x50 / 4..0x64 / 4].copy_from_slice(&[0x0214_6409, 0, 0x100, 8, 2]);
    words[0x64 / 4..0x74 / 4].copy_from_slice(&[0x0310_7409, 0, 0x200, 1]);
    words[0x74 / 4..0x84 / 4].copy_from_slice(&[0x0410_0009, 0, 0x300, 12]);
    let space = Arc::new(Mutex::new(ConfigSpace { words, writes: 0 }));
    let config = TestConfig(Arc::clone(&space));
    let bdf = DeviceFunction {
        bus: 0,
        device: 1,
        function: 0,
    };
    let bars = [Some((0x1000, 0x1000)), None, None, None, None, None];
    let result = Pci::new(config, bdf, bars, |base, len| {
        assert_eq!((base.as_usize(), len), (0x1000, 0x1000));
        Err(MapError::Busy)
    });
    assert!(matches!(result, Err(Error::Busy)));
    let config = space.lock().unwrap();
    assert_eq!(config.writes, 0);
    assert_eq!(config.words, words);
}

#[test]
fn select_pci_features_rejects_access_platform_and_legacy() {
    use virtio_drivers::device::common::Feature;

    use crate::transport::select_pci_features;

    let version_1 = Feature::VERSION_1.bits();
    let order_platform = Feature::ORDER_PLATFORM.bits();
    let access_platform = Feature::ACCESS_PLATFORM.bits();

    assert!(matches!(
        select_pci_features(version_1 | access_platform),
        Err(Error::Unsupported)
    ));
    assert!(matches!(
        select_pci_features(version_1 | order_platform | access_platform),
        Err(Error::Unsupported)
    ));
    assert!(matches!(
        select_pci_features(order_platform),
        Err(Error::Unsupported)
    ));
    assert_eq!(select_pci_features(version_1).unwrap(), Feature::VERSION_1);
    assert_eq!(
        select_pci_features(version_1 | order_platform).unwrap(),
        Feature::VERSION_1 | Feature::ORDER_PLATFORM
    );
}
