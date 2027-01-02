//! Host component tests with a synchronous device driving the real split rings.

extern crate std;

use alloc::{boxed::Box, collections::BTreeMap, sync::Arc, vec::Vec};
use core::{
    cell::{Cell, RefCell},
    num::NonZeroUsize,
    ptr::NonNull,
    sync::atomic::{AtomicU16, AtomicU32, Ordering},
};
use std::{
    alloc::{Layout, alloc_zeroed, dealloc},
    sync::Mutex,
};

use ax_virtio_transport::{
    ACCESS_PLATFORM, Config, Device, DeviceType, Doorbell, Error as VirtioError, InterruptSource,
    InterruptStatus, Notify, PAGE_SIZE, QueueAddresses, Registers, Result as VirtioResult,
    VERSION_1,
};
use dma_api::{
    DeviceDma, DmaAllocHandle, DmaAllocation, DmaBinding, DmaCache, DmaCoherency, DmaConstraints,
    DmaDeviceInfo, DmaDirection, DmaDomainId, DmaError, DmaMapHandle, DmaStreaming,
};
use rdif_audio::{
    Control, ControlStep, DataGroup, Error, Finish, HardIrq, IrqAck, Progress, Run, StreamId,
    locking::HostAudioLocks,
};

use crate::{
    Pcm, Session, VirtioSound,
    protocol::{CONFIG, INFO_BYTES, PCM_STATUS, PERIOD_BYTES, PERIOD_FRAMES},
    transport::{Irq, QueueIndex},
};

#[test]
fn out_of_order_completion_and_release_preserve_each_runs_frames() {
    let (device, mut irq, mut pcm) = fixture();
    let a = configure(&mut pcm, &mut irq, StreamId(0));
    let b = configure(&mut pcm, &mut irq, StreamId(1));
    let capture = configure(&mut pcm, &mut irq, StreamId(2));
    let peer_capture = configure(&mut pcm, &mut irq, StreamId(3));
    let pcm_bytes = [0x5a; PERIOD_BYTES];
    assert_eq!(pcm.playback.write(a, &pcm_bytes), Ok(PERIOD_FRAMES as u32));
    assert_eq!(pcm.playback.write(b, &pcm_bytes), Ok(PERIOD_FRAMES as u32));
    start(&mut pcm, &mut irq, b);
    start(&mut pcm, &mut irq, capture);
    start(&mut pcm, &mut irq, peer_capture);

    // Clear earlier queue hints, then complete B while A remains in flight.
    assert!(!pcm.playback.service().unwrap());
    device.lock().unwrap().queues[QueueIndex::Tx as usize].complete_stream(1, 0, &[], 0x8000);
    assert!(!pcm.playback.service().unwrap());
    let ack = irq.ack();
    assert!(ack.handled && ack.control_work);
    assert!(ack.groups.contains(pcm.playback.id()));
    assert!(ack.groups.contains(pcm.capture.id()));
    assert!(pcm.playback.service().unwrap());
    assert_eq!(pcm.playback.progress(a).unwrap().hw_frames, 0);
    assert_eq!(
        pcm.playback.progress(b).unwrap().hw_frames,
        PERIOD_FRAMES as u64
    );

    assert_eq!(pcm.control.start(a), Ok(ControlStep::WaitIrq));

    assert_eq!(
        pcm.control.finish(a, Finish::Abort),
        Ok(ControlStep::WaitIrq)
    );
    assert_eq!(pcm.playback.write(a, &pcm_bytes), Err(Error::BadState));
    complete_control(&mut pcm, &mut irq); // START response.
    assert_eq!(
        pcm.control.finish(a, Finish::Abort),
        Ok(ControlStep::WaitIrq)
    );
    complete_control(&mut pcm, &mut irq);
    assert_eq!(
        pcm.control.finish(a, Finish::Abort),
        Ok(ControlStep::WaitIrq)
    );
    complete_control(&mut pcm, &mut irq);
    assert!(matches!(
        pcm.control.finish(a, Finish::Abort),
        Ok(ControlStep::RetryAfter(_))
    ));
    assert_eq!(pcm.control.configure(StreamId(0), CONFIG), Err(Error::Busy));
    // RELEASE completed after returning A's outstanding packet. Its IRQ was
    // already acknowledged by the control owner; TX consumes its own hint.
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
    let reopened = configure(&mut pcm, &mut irq, StreamId(0));
    assert_ne!(a, reopened);
    assert_eq!(pcm.playback.write(a, &pcm_bytes), Err(Error::Invalid));
    assert_eq!(pcm.playback.progress(reopened).unwrap().hw_frames, 0);
    assert_eq!(
        pcm.playback.progress(b).unwrap().hw_frames,
        PERIOD_FRAMES as u64
    );

    // Return the second capture period before the first, with short frame-aligned payloads.
    device.lock().unwrap().queues[QueueIndex::Rx as usize]
        .complete_stream(2, 1, &[0x22; 4], 0x8000);
    assert!(irq.ack().handled);
    assert!(pcm.capture.service().unwrap());
    assert_eq!(
        pcm.capture.progress(capture),
        Ok(Progress {
            hw_frames: 1,
            available_frames: 0
        })
    );
    device.lock().unwrap().queues[QueueIndex::Rx as usize]
        .complete_stream(2, 0, &[0x11; 8], 0x8000);
    assert!(irq.ack().handled);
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
        rx.complete_stream(2, 0, &[0x99; 3], 0x8000);
        rx.complete_stream(3, 0, &[0x33; 4], 0x8000);
    }
    assert!(irq.ack().handled);
    assert!(pcm.capture.service().unwrap());
    assert_eq!(pcm.capture.progress(capture), Err(Error::Xrun));
    assert_eq!(
        pcm.capture.progress(peer_capture),
        Ok(Progress {
            hw_frames: 1,
            available_frames: 1
        })
    );

    device.lock().unwrap().queues[QueueIndex::Rx as usize]
        .complete_stream(3, 0, &[0x44; 4], 0x8003);
    assert!(irq.ack().handled);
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
        assert_eq!(tx.packets[&tx.stream_head(1, 0)][1].len, 12);
        tx.complete_stream(1, 0, &[], 0x8000);
    }
    assert!(irq.ack().handled);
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
        complete_control(&mut pcm, &mut irq);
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

#[test]
fn dropping_irq_masks_intx_and_unconfirmed_reset_quarantines_all_dma() {
    let (device, mut irq, mut pcm) = fixture();
    let _ = configure(&mut pcm, &mut irq, StreamId(0));
    assert!(!device.lock().unwrap().masked);

    let Pcm {
        mut control,
        playback,
        capture,
        ..
    } = pcm;
    device.lock().unwrap().refuses_reset = true;
    let before = LIVE_DMA.with_borrow(Clone::clone);
    // Four rings with two modern regions each, and four packet allocations.
    assert_eq!(before.len(), 12);
    drop(irq);
    assert!(device.lock().unwrap().masked);
    assert_eq!(device.lock().unwrap().reset_count, 0);
    assert_eq!(control.configure(StreamId(0), CONFIG), Err(Error::Gone));
    drop(playback);
    assert_eq!(control.shutdown(), Err(Error::ShutdownUnconfirmed));
    assert_eq!(device.lock().unwrap().reset_count, 1);
    drop(control);
    drop(capture);
    LIVE_DMA.with_borrow_mut(|live| {
        // The emulator is synchronous; clear its references before cleaning up
        // intentionally quarantined host allocations, even if an assertion fails.
        device.lock().unwrap().queues = Default::default();
        EXPOSED_RINGS.with_borrow_mut(Vec::clear);
        let retained = core::mem::take(live);
        let all_retained = retained == before;
        for (addr, layout) in retained {
            // SAFETY: These still-live host allocations have their original
            // layouts, and no remaining endpoint or emulator can access them.
            unsafe { dealloc(addr as *mut u8, layout) };
        }
        assert!(
            all_retained,
            "a device-visible allocation escaped quarantine"
        );
    });
}

#[test]
fn unanswered_control_command_resets_at_its_deadline_and_remains_terminal() {
    let (device, mut irq, mut pcm) = fixture();
    let first = configure(&mut pcm, &mut irq, StreamId(0));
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
    let (device, mut irq, mut pcm) = fixture();
    let first = configure(&mut pcm, &mut irq, StreamId(0));
    assert_eq!(pcm.control.start(first), Ok(ControlStep::WaitIrq));
    complete_control(&mut pcm, &mut irq);

    let before_deadline = NS_IN_SECOND - 1;
    NOW_NS.with(|now| now.set(before_deadline));
    assert_eq!(pcm.control.start(first), Ok(ControlStep::Ready(())));
    assert_eq!(device.lock().unwrap().reset_count, 0);

    let abandoned = StreamId(1);
    assert_eq!(
        pcm.control.configure(abandoned, CONFIG),
        Ok(ControlStep::WaitIrq)
    );
    complete_control(&mut pcm, &mut irq);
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

#[test]
fn unsupported_transport_modes_never_publish_audio_queues() {
    for (legacy, offered) in [
        (false, VERSION_1 | ACCESS_PLATFORM),
        (true, VERSION_1),
        (false, 0),
    ] {
        let model = new_model(offered);
        assert!(matches!(probe(&model, legacy), Err(Error::Unsupported)));
        assert!(
            model
                .lock()
                .unwrap()
                .queues
                .iter()
                .all(|queue| queue.ring.is_none())
        );
        LIVE_DMA.with_borrow(|live| assert!(live.is_empty()));
    }
}

#[test]
fn partial_probe_resets_before_releasing_published_rings() {
    EARLY_RELEASES.with(|count| count.set(0));
    let model = new_model(VERSION_1);
    model.lock().unwrap().bad_queue = Some(QueueIndex::Rx as u16);

    assert!(matches!(probe(&model, false), Err(Error::Device)));

    let model = model.lock().unwrap();
    assert_eq!(model.reset_count, 2, "initial and rollback resets");
    EARLY_RELEASES.with(|count| assert_eq!(count.get(), 0));
    assert_eq!(model.status, 0);
    assert!(model.queues.iter().all(|queue| queue.ring.is_none()));
    LIVE_DMA.with_borrow(|live| assert!(live.is_empty()));
}

struct HostDma;

std::thread_local! {
    static LIVE_DMA: RefCell<BTreeMap<usize, Layout>> = const { RefCell::new(BTreeMap::new()) };
    static EXPOSED_RINGS: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
    static EARLY_RELEASES: Cell<usize> = const { Cell::new(0) };
    static NOW_NS: Cell<u64> = const { Cell::new(0) };
}

fn host_dma() -> DeviceDma {
    DeviceDma::new(
        DmaDeviceInfo::new(
            DmaDomainId::Direct,
            DmaCoherency::Coherent,
            DmaConstraints::new(u64::MAX),
        ),
        &HostDma,
    )
}

// SAFETY: Each allocation has a unique live handle. The emulator on the test
// thread uses its pointer as the device address only until reset.
unsafe impl DmaAllocation for HostDma {
    fn page_size(&self) -> usize {
        PAGE_SIZE
    }

    unsafe fn alloc_contiguous(
        &self,
        _: DmaConstraints,
        layout: Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        // SAFETY: The driver requested a nonempty allocation with valid alignment.
        let ptr = NonNull::new(unsafe { alloc_zeroed(layout) }).ok_or(DmaError::NoMemory)?;
        let addr = ptr.as_ptr() as usize;
        LIVE_DMA.with_borrow_mut(|live| assert!(live.insert(addr, layout).is_none()));
        // SAFETY: The emulator uses the exact CPU pointer as its device address.
        Ok(unsafe { DmaAllocHandle::new(ptr, ptr, (addr as u64).into(), layout) })
    }

    unsafe fn dealloc_contiguous(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
        let ptr = handle.as_ptr().as_ptr();
        let layout = handle.layout();
        if EXPOSED_RINGS.with_borrow(|rings| rings.contains(&(ptr as usize))) {
            EARLY_RELEASES.with(|count| count.set(count.get() + 1));
        }
        LIVE_DMA.with_borrow_mut(|live| assert_eq!(live.remove(&(ptr as usize)), Some(layout)));
        // SAFETY: The handle transfers the original allocation and exact layout.
        unsafe { dealloc(ptr, layout) };
        Ok(())
    }

    unsafe fn alloc_coherent(
        &self,
        _: DmaConstraints,
        _: Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        unreachable!("test device advertises coherent DMA")
    }

    unsafe fn dealloc_coherent(&self, _: DmaAllocHandle) -> Result<(), DmaError> {
        unreachable!("test device advertises coherent DMA")
    }
}

// SAFETY: This backend never installs a streaming mapping.
unsafe impl DmaStreaming for HostDma {
    unsafe fn map_streaming(
        &self,
        _: DmaConstraints,
        _: NonNull<u8>,
        _: NonZeroUsize,
        _: DmaDirection,
    ) -> Result<DmaMapHandle, DmaError> {
        Err(DmaError::MappingFailed)
    }

    unsafe fn unmap_streaming(&self, _: DmaMapHandle) -> Result<(), DmaError> {
        unreachable!()
    }
}

impl DmaBinding for HostDma {}
impl DmaCache for HostDma {}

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
    ring: Option<QueueAddresses>,
    avail: u16,
    used: u16,
    packets: BTreeMap<u16, Vec<Descriptor>>,
    pending_order: Vec<u16>,
    interrupt: Option<Arc<AtomicU32>>,
}

impl DeviceQueue {
    fn take_avail(&mut self) {
        let ring = self.ring.as_ref().unwrap();
        // SAFETY: The real queue placed atomics at these aligned index addresses.
        let avail = unsafe { AtomicU16::from_ptr((ring.driver.as_u64() as usize + 2) as *mut u16) };
        let published = u16::from_le(avail.load(Ordering::Acquire));
        while self.avail != published {
            let entry = ring.driver.as_u64() as usize + 4 + usize::from(self.avail) % 32 * 2;
            // SAFETY: The available index has published this aligned ring entry.
            let head = u16::from_le(unsafe { (entry as *const u16).read() });
            let mut next = head;
            let mut chain = Vec::new();
            loop {
                let desc =
                    Descriptor::read(ring.descriptors.as_u64() as usize + usize::from(next) * 16);
                chain.push(desc);
                if desc.flags & 1 == 0 {
                    break;
                }
                next = desc.next;
            }
            assert!(self.packets.insert(head, chain).is_none());
            self.pending_order.push(head);
            self.avail = self.avail.wrapping_add(1);
        }
    }

    fn complete(&mut self, head: u16, payload: &[u8], status: u32) {
        let chain = self.take_packet(head);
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

    fn take_packet(&mut self, head: u16) -> Vec<Descriptor> {
        self.pending_order.retain(|&pending| pending != head);
        self.packets.remove(&head).unwrap()
    }

    fn stream_head(&self, stream: u32, ordinal: usize) -> u16 {
        self.pending_order
            .iter()
            .copied()
            .filter(|head| self.packets[head][0].word(0) == stream)
            .nth(ordinal)
            .unwrap()
    }

    fn complete_stream(&mut self, stream: u32, ordinal: usize, payload: &[u8], status: u32) {
        self.complete(self.stream_head(stream, ordinal), payload, status);
    }

    fn publish(&mut self, head: u16, bytes: usize) {
        let used = self.ring.as_ref().unwrap().device.as_u64() as usize;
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
        let driver = self.ring.as_ref().unwrap().driver.as_u64() as usize;
        // SAFETY: This flag word is inside the live driver area.
        let flags = u16::from_le(unsafe { (driver as *const u16).read_volatile() });
        if flags & 1 == 0 {
            self.interrupt
                .as_ref()
                .unwrap()
                .fetch_or(InterruptStatus::QUEUE_INTERRUPT.bits(), Ordering::Release);
        }
    }
}

#[derive(Default)]
struct Model {
    status: u8,
    offered: u64,
    bad_queue: Option<u16>,
    interrupt: Arc<AtomicU32>,
    queues: [DeviceQueue; 4],
    commands: Vec<(u32, u32)>,
    masked: bool,
    refuses_reset: bool,
    stall_control: bool,
    reset_count: usize,
}

impl Model {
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
        queue.take_packet(head);
        queue.publish(head, len);
    }
}

struct TestRegisters(Arc<Mutex<Model>>);

impl Registers for TestRegisters {
    fn status(&self) -> u8 {
        self.0.lock().unwrap().status
    }

    fn set_status(&mut self, status: u8) {
        let mut model = self.0.lock().unwrap();
        if status == 0 {
            model.reset_count += 1;
            if model.refuses_reset {
                return;
            }
            model.queues = Default::default();
            EXPOSED_RINGS.with_borrow_mut(Vec::clear);
            model.interrupt.store(0, Ordering::Release);
        }
        model.status = status;
    }

    fn features(&mut self) -> u64 {
        self.0.lock().unwrap().offered
    }

    fn set_features(&mut self, features: u64) {
        assert_eq!(features, VERSION_1);
    }

    fn generation(&self) -> u32 {
        0
    }

    fn read(&self, offset: usize, width: Config) -> VirtioResult<u32> {
        assert_eq!((offset, width.bytes()), (4, 4));
        Ok(4)
    }

    fn write(&mut self, _: usize, _: Config, _: u32) -> VirtioResult<()> {
        Err(VirtioError::Unsupported)
    }

    fn prepare_queue(&mut self, index: u16, size: u16) -> VirtioResult<Doorbell> {
        assert_eq!(size, 32);
        if self.0.lock().unwrap().bad_queue == Some(index) {
            return Err(VirtioError::BadQueue);
        }
        Ok(Box::new(TestDoorbell {
            model: Arc::clone(&self.0),
            index,
        }))
    }

    unsafe fn enable_queue(&mut self, index: u16, size: u16, ring: QueueAddresses) {
        assert_eq!(size, 32);
        let mut model = self.0.lock().unwrap();
        let interrupt = Arc::clone(&model.interrupt);
        let queue = &mut model.queues[usize::from(index)];
        assert!(queue.ring.replace(ring).is_none());
        EXPOSED_RINGS.with_borrow_mut(|rings| {
            rings.extend([
                ring.descriptors.as_u64() as usize,
                ring.device.as_u64() as usize,
            ]);
        });
        queue.interrupt = Some(interrupt);
    }
}

struct TestDoorbell {
    model: Arc<Mutex<Model>>,
    index: u16,
}

impl Notify for TestDoorbell {
    fn notify(&self) {
        let mut model = self.model.lock().unwrap();
        model.queues[usize::from(self.index)].take_avail();
        if self.index == QueueIndex::Control as u16 && !model.stall_control {
            model.handle_control();
        }
    }
}

struct TestIsr(Arc<AtomicU32>);

impl InterruptSource for TestIsr {
    fn ack(&mut self) -> InterruptStatus {
        InterruptStatus::from_bits_truncate(self.0.swap(0, Ordering::AcqRel))
    }
}

const NS_IN_SECOND: u64 = 1_000_000_000;

fn now_ns() -> u64 {
    NOW_NS.with(Cell::get)
}

type HostPcm = Pcm<HostAudioLocks>;
type HostIrq = Irq<HostAudioLocks>;

fn fixture() -> (Arc<Mutex<Model>>, HostIrq, HostPcm) {
    NOW_NS.with(|now| now.set(0));
    let model = new_model(VERSION_1);
    let VirtioSound { pcm, irq } = probe(&model, false).unwrap();
    model.lock().unwrap().reset_count = 0;
    (model, irq, pcm)
}

fn new_model(offered: u64) -> Arc<Mutex<Model>> {
    Arc::new(Mutex::new(Model {
        masked: true,
        offered,
        ..Model::default()
    }))
}

fn probe(model: &Arc<Mutex<Model>>, legacy: bool) -> Result<VirtioSound<HostAudioLocks>, Error> {
    let isr = TestIsr(Arc::clone(&model.lock().unwrap().interrupt));
    // SAFETY: These exclusive emulated registers and read-clear status own one
    // model. enable_queue keeps only addresses supplied by the real queue.
    let device = unsafe {
        Device::new(
            DeviceType::Sound,
            legacy,
            Box::new(TestRegisters(Arc::clone(model))),
            Box::new(isr),
        )
    };
    let model = Arc::clone(model);
    // SAFETY: Only this emulated device interprets host pointers as DMA addresses.
    unsafe {
        VirtioSound::new(
            device,
            host_dma(),
            move |masked| {
                model.lock().unwrap().masked = masked;
                Ok(())
            },
            now_ns,
        )
    }
}

fn complete_control(pcm: &mut HostPcm, irq: &mut HostIrq) {
    let ack = irq.ack();
    assert!(ack.handled && ack.control_work);
    assert!(pcm.control.service().unwrap());
    assert_eq!(irq.ack(), IrqAck::NONE);
}

fn configure(pcm: &mut HostPcm, irq: &mut HostIrq, stream: StreamId) -> Run {
    for _ in 0..2 {
        assert_eq!(
            pcm.control.configure(stream, CONFIG),
            Ok(ControlStep::WaitIrq)
        );
        complete_control(pcm, irq);
    }
    let ControlStep::Ready(run) = pcm.control.configure(stream, CONFIG).unwrap() else {
        panic!("PREPARE did not finish")
    };
    run
}

fn start(pcm: &mut HostPcm, irq: &mut HostIrq, run: Run) {
    if run.stream().0 >= 2 {
        assert!(matches!(
            pcm.control.start(run),
            Ok(ControlStep::RetryAfter(_))
        ));
        assert!(pcm.capture.service().unwrap());
    }
    assert_eq!(pcm.control.start(run), Ok(ControlStep::WaitIrq));
    complete_control(pcm, irq);
    assert_eq!(pcm.control.start(run), Ok(ControlStep::Ready(())));
}
