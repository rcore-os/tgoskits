extern crate std;

use core::{
    alloc::Layout,
    assert_matches,
    sync::atomic::{AtomicU8, AtomicU32, AtomicUsize},
};
use std::sync::{Mutex, MutexGuard};

use ax_virtio_transport::{
    Config, Doorbell, InterruptSource, Notify, QueueAddresses, Registers, VERSION_1,
};
use dma_api::{
    BufferHandoffState, DmaAllocHandle, DmaAllocation, DmaBinding, DmaCache, DmaConstraints,
    DmaDeviceInfo, DmaError, DmaMapHandle, DmaStreaming,
};

use super::*;

/// A header the device writes when it offers no offload to the driver.
const ZERO_HEADER: [u8; HEADER_PREFIX] = [0; HEADER_PREFIX];

#[test]
fn a_completion_is_a_frame_only_when_it_covers_the_header_inside_the_buffer() {
    assert_eq!(
        received_frame_len(&ZERO_HEADER, 24, BUFFER_SIZE, HEADER_LEN_LEGACY),
        Some(14)
    );
    // The modern layout reserves `num_buffers`, so the same completion
    // carries a frame two bytes shorter.
    assert_eq!(
        received_frame_len(&ZERO_HEADER, 24, BUFFER_SIZE, HEADER_LEN_MODERN),
        Some(12)
    );
    // The header alone carries no frame.
    assert_eq!(
        received_frame_len(&ZERO_HEADER, 12, BUFFER_SIZE, HEADER_LEN_MODERN),
        None
    );
    // A report that does not cover the header cannot describe one.
    assert_eq!(
        received_frame_len(&ZERO_HEADER, 4, BUFFER_SIZE, HEADER_LEN_LEGACY),
        None
    );
    // A report past the published buffer is not inside the space the device
    // was given, even when the pool would have room for it.
    assert_eq!(
        received_frame_len(
            &ZERO_HEADER,
            (BUFFER_SIZE + 1) as u32,
            BUFFER_SIZE,
            HEADER_LEN_LEGACY
        ),
        None
    );
    assert_eq!(
        received_frame_len(&ZERO_HEADER, 24, HEADER_LEN_LEGACY + 13, HEADER_LEN_LEGACY),
        None
    );
}

#[test]
fn a_header_that_asks_for_an_unnegotiated_offload_is_not_a_packet() {
    // `VIRTIO_NET_HDR_F_NEEDS_CSUM` is a partial-checksum request this driver
    // never accepted, whatever the reported length says.
    let mut needs_csum = ZERO_HEADER;
    needs_csum[0] = 1;
    assert_eq!(
        received_frame_len(&needs_csum, 64, BUFFER_SIZE, HEADER_LEN_MODERN),
        None
    );

    // A GSO type without any segmentation feature is the same kind of claim.
    let mut segmented = ZERO_HEADER;
    segmented[1] = 1;
    assert_eq!(
        received_frame_len(&segmented, 64, BUFFER_SIZE, HEADER_LEN_MODERN),
        None
    );
}

#[test]
fn inflight_rejects_reusing_an_undrained_slot_token() {
    let dma = test_dma();
    let pool = dma_api::ContiguousBufferPool::new_fixed(
        dma,
        Layout::from_size_align(BUFFER_SIZE, 64).unwrap(),
        DmaDirection::Bidirectional,
        2,
    )
    .unwrap();
    let mut inflight = Inflight::new();
    let first = DmaBuffer::new(pool.alloc().unwrap(), 64).unwrap();
    let second = DmaBuffer::new(pool.alloc().unwrap(), 64).unwrap();

    assert!(inflight.try_insert(3, first).is_ok());
    assert_eq!(inflight.in_flight_len(), 1);
    let rejected = inflight.try_insert(3, second).unwrap_err();
    assert_eq!(inflight.in_flight_len(), 1);
    assert!(inflight.take(3).is_some());
    assert!(inflight.try_insert(3, rejected).is_ok());
    assert_eq!(inflight.in_flight_len(), 1);
    assert!(inflight.take(3).is_some());
}

#[test]
fn inflight_complete_after_stop_and_unpublished_rollback_return_clean_tokens() {
    let dev = test_dma();
    let pool = dma_api::ContiguousBufferPool::new_fixed(
        dev,
        Layout::from_size_align(64, 64).unwrap(),
        dma_api::DmaDirection::Bidirectional,
        1,
    )
    .unwrap();

    let unpublished = DmaBuffer::new(pool.alloc().unwrap(), 64).unwrap();
    unpublished.prepare_for_device().unwrap();
    unpublished.mark_in_flight().unwrap();
    assert_eq!(unpublished.handoff_state(), BufferHandoffState::InFlight);
    // SAFETY: simulated `add()` failure before descriptor publication.
    unsafe { unpublished.rollback_unpublished_to_cpu() };
    assert_eq!(unpublished.handoff_state(), BufferHandoffState::CpuOwned);
    drop(unpublished);

    let stopped = DmaBuffer::new(pool.alloc().unwrap(), 64).unwrap();
    stopped.prepare_for_device().unwrap();
    stopped.mark_in_flight().unwrap();
    let mut inflight = Inflight::new();
    assert!(inflight.try_insert(0, stopped).is_ok());
    // SAFETY: test simulates confirmed device reset before draining inflight table.
    unsafe { inflight.complete_after_stop() };
    assert!(pool.alloc().is_ok());
    assert_eq!(pool.stats().leaked_in_flight_drops, 0);
}

#[test]
fn a_published_token_collision_keeps_both_buffers_until_confirmed_stop() {
    let (net, dma, hardware) = new_fake_device();
    let pool = dma_api::ContiguousBufferPool::new_fixed(
        dma,
        Layout::from_size_align(BUFFER_SIZE, BUFFER_ALIGN).unwrap(),
        DmaDirection::ToDevice,
        2,
    )
    .unwrap();
    let mut owner = net.group.task.lock().unwrap();
    owner.start().unwrap();
    let stale = DmaBuffer::new(pool.alloc().unwrap(), 64).unwrap();
    let stale_addr = stale.bus_addr();
    stale.prepare_and_mark_in_flight().unwrap();
    // A fresh ring publishes its first chain at token zero. Inject a stale
    // owner at that slot without touching any DMA-visible descriptors.
    let backing = owner.backing.as_mut().unwrap();
    assert!(backing.tx_inflight.try_insert(0, stale).is_ok());
    let packet = DmaBuffer::new(pool.alloc().unwrap(), 64).unwrap();
    let packet_addr = packet.bus_addr();
    assert!(owner.submit_tx(packet).is_ok(), "publication consumed it");
    assert!(owner.state == RunState::Faulted);
    let backing = owner.backing.as_ref().unwrap();
    assert_eq!(
        backing.tx_inflight.slots[0].as_ref().unwrap().bus_addr(),
        stale_addr
    );
    assert_eq!(backing.orphan.as_ref().unwrap().bus_addr(), packet_addr);

    hardware.hold_reset.store(true, Ordering::Relaxed);
    let stopped = owner.stop();
    let blocked = pool.alloc().is_err();
    hardware.status.store(0, Ordering::Relaxed);
    hardware.hold_reset.store(false, Ordering::Relaxed);
    owner.stop().unwrap();
    assert_matches!(stopped, Err(NetError::DmaShutdownUnconfirmed));
    assert!(blocked);
    let first = pool.alloc().unwrap();
    let second = pool.alloc().unwrap();
    assert_eq!(pool.stats().leaked_in_flight_drops, 0);
    drop((first, second));
}

#[test]
fn rearm_never_consumes_isr_and_remasks_for_queue_work_or_a_racing_irq() {
    let (net, _, hardware) = new_fake_device();
    let group = Arc::clone(&net.group);
    let mut parts = Box::new(net)
        .into_parts()
        .unwrap()
        .poll_groups
        .pop()
        .unwrap();
    assert_eq!(hardware.status.load(Ordering::Relaxed) & DRIVER_OK, 0);
    assert_matches!(
        parts.owner_startup.as_mut().unwrap().start(0),
        Ok(NetOwnerStartupProgress::Ready)
    );
    assert_eq!(
        hardware.status.load(Ordering::Relaxed) & DRIVER_OK,
        DRIVER_OK
    );

    // A pending interrupt on the shared line is not read or cleared by rearm.
    hardware
        .pending
        .store(InterruptStatus::QUEUE_INTERRUPT.bits(), Ordering::Relaxed);
    assert_eq!(
        parts.irq_control.rearm_and_check(0).unwrap(),
        NetRearmResult::Idle
    );
    assert_eq!(hardware.acknowledgements.load(Ordering::Relaxed), 0);
    assert_mask(&group, false);

    let pending = {
        let _owner = group.task.lock().unwrap();
        group.arm_and_check(|| {
            // Deliver the move-only hard endpoint after notification enable,
            // while the task mutex remains held as in production.
            assert_mask(&group, false);
            assert_eq!(
                parts.irq_endpoints[0].handle_irq(),
                NetHardIrqResult::Schedule(NetIrqSnapshot::all_queue_work())
            );
            false
        })
    };
    assert_eq!(
        pending,
        NetRearmResult::WorkPending(NetIrqSnapshot::all_queue_work())
    );
    assert_mask(&group, true);
    assert_eq!(hardware.acknowledgements.load(Ordering::Relaxed), 1);

    // Model a device completion already visible without an ISR notification.
    // Only the owner reads the used index, and the ISR count cannot change.
    {
        let owner = group.task.lock().unwrap();
        let rx = &owner.backing.as_ref().unwrap().rx;
        // SAFETY: this test is the only device writer. The split used index
        // follows its aligned flags word, and the ring allocation is live.
        unsafe {
            AtomicU16::from_ptr(rx.device_area().cast::<u16>().add(1))
                .store(1_u16.to_le(), Ordering::Release);
        }
    }
    assert_eq!(
        parts.irq_control.rearm_and_check(0).unwrap(),
        NetRearmResult::WorkPending(NetIrqSnapshot::all_queue_work())
    );
    assert_eq!(hardware.acknowledgements.load(Ordering::Relaxed), 1);
    assert_mask(&group, true);
    parts.irq_control.shutdown().unwrap();
}

#[test]
fn config_only_irq_wakes_the_idle_owner_and_stops_a_reset_requested_device() {
    let (net, _, hardware) = new_fake_device();
    let group = Arc::clone(&net.group);
    let mut parts = Box::new(net)
        .into_parts()
        .unwrap()
        .poll_groups
        .pop()
        .unwrap();
    parts.owner_startup.as_mut().unwrap().start(0).unwrap();
    assert_eq!(
        parts.irq_control.rearm_and_check(0).unwrap(),
        NetRearmResult::Idle
    );
    hardware
        .status
        .fetch_or(DEVICE_NEEDS_RESET, Ordering::Relaxed);
    hardware.pending.store(
        InterruptStatus::DEVICE_CONFIGURATION_INTERRUPT.bits(),
        Ordering::Relaxed,
    );

    assert_eq!(
        parts.irq_endpoints[0].handle_irq(),
        NetHardIrqResult::Schedule(NetIrqSnapshot::ERROR)
    );
    assert_mask(&group, true);
    assert_ne!(hardware.status.load(Ordering::Relaxed), 0);
    // The first step of the scheduled poll handles the fault, not a second ISR
    // read in task context or a later device teardown.
    assert_matches!(parts.irq_control.quiesce(), Err(NetError::Stopped));
    assert_eq!(hardware.status.load(Ordering::Relaxed), 0);
    assert_eq!(hardware.acknowledgements.load(Ordering::Relaxed), 1);
}

#[test]
fn oversized_rx_completion_is_not_reclaimed_before_reset_readback() {
    let (net, dma, hardware) = new_fake_device();
    let group = Arc::clone(&net.group);
    let mut parts = Box::new(net)
        .into_parts()
        .unwrap()
        .poll_groups
        .pop()
        .unwrap();
    parts.owner_startup.as_mut().unwrap().start(0).unwrap();
    let pool = dma_api::ContiguousBufferPool::new_fixed(
        dma,
        Layout::from_size_align(BUFFER_SIZE, BUFFER_ALIGN).unwrap(),
        DmaDirection::FromDevice,
        1,
    )
    .unwrap();
    let packet = DmaBuffer::new(pool.alloc().unwrap(), BUFFER_SIZE).unwrap();
    parts.queues.rx.submit(packet).unwrap();

    // A short, nonzero packet is malformed but within the descriptor, so its
    // token is still recyclable and the next completion can use the same pool.
    publish_rx_completion(&group, 0, 1);
    assert!(parts.queues.rx.reclaim().is_none());
    assert_eq!(
        group
            .task
            .lock()
            .unwrap()
            .backing
            .as_ref()
            .unwrap()
            .rx
            .used_count(),
        0
    );

    hardware.hold_reset.store(true, Ordering::Relaxed);
    let reset_requests = hardware.reset_requests.load(Ordering::Relaxed);
    publish_rx_completion(&group, 1, BUFFER_SIZE as u32 + 1);
    assert!(parts.queues.rx.reclaim().is_none());
    assert_eq!(
        group
            .task
            .lock()
            .unwrap()
            .backing
            .as_ref()
            .unwrap()
            .rx
            .used_count(),
        1
    );
    assert_eq!(
        hardware.reset_requests.load(Ordering::Relaxed),
        reset_requests + 1
    );
    assert!(pool.alloc().is_err());
    assert_matches!(
        parts.irq_control.shutdown(),
        Err(NetError::DmaShutdownUnconfirmed)
    );
    assert!(pool.alloc().is_err());
    assert_matches!(parts.irq_control.rearm_and_check(0), Err(NetError::Stopped));

    // Release the simulated device's delayed reset acknowledgement without
    // restarting it. Only a later confirmed readback makes the pool reusable.
    hardware.status.store(0, Ordering::Relaxed);
    parts.irq_control.shutdown().unwrap();
    assert!(pool.alloc().is_ok());
    assert_eq!(pool.stats().leaked_in_flight_drops, 0);
}

fn publish_rx_completion(group: &PollGroup<HostNetLocks>, slot: u16, len: u32) {
    let owner = group.task.lock().unwrap();
    let backing = owner.backing.as_ref().unwrap();
    let token = (0..QUEUE_SIZE as u16)
        .find(|token| backing.rx_inflight.owns(*token))
        .expect("test has exactly one posted buffer");
    // SAFETY: the fake is the only device writer, and slots 0 and 1 are within
    // the live used-ring allocation. Publish the handoff after both fields.
    unsafe {
        let used = backing.rx.device_area();
        let entry = used.add(4 + usize::from(slot) * 8).cast::<u32>();
        entry.write_volatile(u32::from(token).to_le());
        entry.add(1).write_volatile(len.to_le());
        AtomicU16::from_ptr(used.cast::<u16>().add(1)).store((slot + 1).to_le(), Ordering::Release);
    }
}

#[test]
fn platform_irq_gate_follows_owner_start_and_stop() {
    for refuse_unmask in [false, true] {
        let calls = Arc::new(Mutex::new(alloc::vec::Vec::new()));
        let (net, _, hardware) = fake_device_with_gate(|hardware| {
            let calls = Arc::clone(&calls);
            let hardware = Arc::clone(hardware);
            Some(Box::new(move |masked| {
                // Both unmask and the subsequent mask must precede reset.
                assert_ne!(hardware.status.load(Ordering::Relaxed) & DRIVER_OK, 0);
                calls.lock().unwrap().push(masked);
                if !masked && refuse_unmask {
                    Err(NetError::IrqUnavailable)
                } else {
                    Ok(())
                }
            }))
        });
        let mut parts = Box::new(net)
            .into_parts()
            .unwrap()
            .poll_groups
            .pop()
            .unwrap();
        assert!(calls.lock().unwrap().is_empty());

        let startup = parts.owner_startup.as_mut().unwrap();
        let started = startup.start(0);
        assert_eq!(calls.lock().unwrap().as_slice(), &[false]);
        if refuse_unmask {
            assert_matches!(started, Err(NetError::IrqUnavailable));
            assert_matches!(parts.irq_control.rearm_and_check(0), Err(NetError::Stopped));
            startup.cancel().unwrap();
        } else {
            assert_matches!(started, Ok(NetOwnerStartupProgress::Ready));
            parts.irq_control.quiesce().unwrap();
            assert_eq!(calls.lock().unwrap().as_slice(), &[false]);
            parts.irq_control.shutdown().unwrap();
        }
        assert_eq!(calls.lock().unwrap().as_slice(), &[false, true]);
        assert_eq!(hardware.status.load(Ordering::Relaxed), 0);
    }
}

fn new_fake_device() -> (VirtioNet<HostNetLocks>, DeviceDma, Arc<FakeHardware>) {
    fake_device_with_gate(|_| None)
}

fn fake_device_with_gate(
    make_gate: impl FnOnce(&Arc<FakeHardware>) -> Option<TaskIrqMask>,
) -> (VirtioNet<HostNetLocks>, DeviceDma, Arc<FakeHardware>) {
    let hardware = Arc::new(FakeHardware::default());
    let irq_mask = make_gate(&hardware);
    // SAFETY: this fixture uniquely owns a simulated function. Its one IRQ
    // endpoint clears the atomic ISR, and the fake never performs real DMA.
    let device = unsafe {
        Device::new(
            DeviceType::Network,
            false,
            Box::new(FakeRegisters(Arc::clone(&hardware))),
            Box::new(FakeInterrupt(Arc::clone(&hardware))),
        )
    };
    let bind = |mode| {
        assert_eq!(mode, DmaAddressing::GuestPhysical);
        Ok::<_, core::convert::Infallible>(test_dma())
    };
    // SAFETY: the fixture only accesses its own identity-mapped host buffers.
    let (net, dma) = unsafe { VirtioNet::<HostNetLocks>::new(device, irq_mask, bind) }.unwrap();
    (net, dma, hardware)
}

fn assert_mask(group: &PollGroup<HostNetLocks>, masked: bool) {
    for flag in group.irq.notifications.0 {
        // SAFETY: group owns both aligned flag words until this read returns.
        let value = unsafe { AtomicU16::from_ptr(flag.as_ptr()) }.load(Ordering::Acquire);
        assert_eq!(u16::from_le(value) & 1 != 0, masked);
    }
}

fn test_dma() -> DeviceDma {
    static DMA: HostDma = HostDma;
    DeviceDma::new(
        DmaDeviceInfo::new(
            DmaDomainId::Direct,
            DmaCoherency::Coherent,
            DmaConstraints::new(u64::MAX),
        ),
        &DMA,
    )
}

const DRIVER_OK: u8 = 4;
const DEVICE_NEEDS_RESET: u8 = 64;

#[derive(Default)]
struct FakeHardware {
    status: AtomicU8,
    pending: AtomicU32,
    acknowledgements: AtomicUsize,
    reset_requests: AtomicUsize,
    hold_reset: AtomicBool,
}

struct FakeRegisters(Arc<FakeHardware>);

impl Registers for FakeRegisters {
    fn status(&self) -> u8 {
        self.0.status.load(Ordering::Relaxed)
    }

    fn set_status(&mut self, value: u8) {
        if value == 0 {
            self.0.reset_requests.fetch_add(1, Ordering::Relaxed);
        }
        if value != 0 || !self.0.hold_reset.load(Ordering::Relaxed) {
            self.0.status.store(value, Ordering::Relaxed);
        }
    }

    fn features(&mut self) -> u64 {
        VERSION_1 | FEATURE_MAC
    }

    fn set_features(&mut self, _value: u64) {}

    fn generation(&self) -> u32 {
        0
    }

    fn read(&self, offset: usize, width: Config) -> ax_virtio_transport::Result<u32> {
        let mac = [2_u8, 0, 0, 0, 0, 1];
        if width != Config::U8 {
            return Err(Error::InvalidParam);
        }
        mac.get(offset)
            .copied()
            .map(u32::from)
            .ok_or(Error::ConfigSpaceTooSmall)
    }

    fn write(&mut self, _: usize, _: Config, _: u32) -> ax_virtio_transport::Result<()> {
        Err(Error::Unsupported)
    }

    fn prepare_queue(&mut self, _: u16, _: u16) -> ax_virtio_transport::Result<Doorbell> {
        Ok(Box::new(FakeDoorbell))
    }

    unsafe fn enable_queue(&mut self, _: u16, _: u16, _: QueueAddresses) {}
}

struct FakeInterrupt(Arc<FakeHardware>);

impl InterruptSource for FakeInterrupt {
    fn ack(&mut self) -> InterruptStatus {
        self.0.acknowledgements.fetch_add(1, Ordering::Relaxed);
        InterruptStatus::from_bits_truncate(self.0.pending.swap(0, Ordering::Relaxed))
    }
}

struct FakeDoorbell;

impl Notify for FakeDoorbell {
    fn notify(&self) {}
}

struct HostDma;
// SAFETY: the fixture allocates and releases from the same host allocator
// and exposes identity-mapped addresses only to its simulated device.
unsafe impl DmaAllocation for HostDma {
    fn page_size(&self) -> usize {
        4096
    }
    unsafe fn alloc_contiguous(
        &self,
        _: DmaConstraints,
        layout: Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        let ptr = NonNull::new(unsafe { alloc::alloc::alloc_zeroed(layout) })
            .ok_or(DmaError::NoMemory)?;
        Ok(unsafe { DmaAllocHandle::new(ptr, ptr, (ptr.as_ptr() as usize as u64).into(), layout) })
    }
    unsafe fn dealloc_contiguous(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
        unsafe { alloc::alloc::dealloc(handle.as_ptr().as_ptr(), handle.layout()) };
        Ok(())
    }
    unsafe fn alloc_coherent(
        &self,
        c: DmaConstraints,
        layout: Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        unsafe { self.alloc_contiguous(c, layout) }
    }
    unsafe fn dealloc_coherent(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
        unsafe { self.dealloc_contiguous(handle) }
    }
}
// SAFETY: streaming mappings borrow their supplied, already live host range;
// identity mapping introduces no separate resource to unmap.
unsafe impl DmaStreaming for HostDma {
    unsafe fn map_streaming(
        &self,
        _: DmaConstraints,
        addr: NonNull<u8>,
        size: NonZeroUsize,
        _: DmaDirection,
    ) -> Result<DmaMapHandle, DmaError> {
        let layout = Layout::from_size_align(size.get(), 1)?;
        Ok(
            unsafe {
                DmaMapHandle::new(addr, (addr.as_ptr() as usize as u64).into(), layout, None)
            },
        )
    }
    unsafe fn unmap_streaming(&self, _: DmaMapHandle) -> Result<(), DmaError> {
        Ok(())
    }
}
impl DmaBinding for HostDma {}
impl DmaCache for HostDma {}

struct HostNetLocks;

impl NetLocks for HostNetLocks {
    type Mutex<T: Send + 'static> = Mutex<T>;
}

impl<T: Send + 'static> TaskMutex<T> for Mutex<T> {
    type Guard<'a> = MutexGuard<'a, T>;

    fn new(value: T) -> Self {
        Mutex::new(value)
    }

    fn lock(&self) -> Self::Guard<'_> {
        Mutex::lock(self).unwrap()
    }
}

mod host_sync;
