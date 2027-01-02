//! Protocol-backed tests for the RDIF display transaction boundary.
//!
//! The fake host drains the available batch when notified. Fenced replies
//! identify the command that finished. A stalled host leaves the backing
//! pinned until teardown completes or the transport confirms reset.

extern crate std;

use alloc::{boxed::Box, sync::Arc, vec, vec::Vec};
use core::{
    cell::Cell,
    mem::size_of,
    num::NonZeroUsize,
    sync::atomic::{AtomicU16, AtomicU64, Ordering},
};
use std::sync::Mutex;

use ax_virtio_transport::{
    Config, Device, DeviceType, Doorbell, Error as TransportError, InterruptSource,
    InterruptStatus, Notify, PAGE_SIZE, QueueAddresses as TransportQueueAddresses, Registers,
    Result as TransportResult, VERSION_1,
};
use dma_api::{DmaAccessError, DmaAccessPool, DmaDirection, DmaMapping};
use rdif_display::transaction::{DisplayError, Submission};
use rdif_image::{FourCc, ImageFormat, ImageLayout, PlaneLayout, Size};

use crate::{
    VirtIoGpu,
    render::{
        self, BlobDescriptor, BufferDescriptor, Completion, CompletionStatus, ContextHandle,
        GpuError, PixelFormat, RenderDevice, Resource3d, Transfer3d, TransferBox, VirtGpuRender,
        VirtIoGpuDevice,
    },
    test_dma::{observed_test_dma, test_dma},
    wire::{Command, GPU_FLAG_FENCE, GPU_FLAG_INFO_RING_IDX, RespDisplayInfo},
};

const WIDTH: u32 = 64;
const HEIGHT: u32 = 32;
/// Control-queue depth negotiated with the fake device; must match the
/// driver's `CTRL_QUEUE_SIZE`.
const QUEUE_SIZE: usize = 64;
// A synchronous fault and Drop may each spend one transport reset budget.
// On the next read the fake returns zero so an unbounded implementation
// terminates and fails the assertions instead of hanging the test harness.
const MAX_FAULT_RESET_READS: usize = 2 * 1024;

std::thread_local! {
    // Count actual visits (including idle ones if a full scan is restored),
    // not the size of either work set. Tests run on independent threads.
    static RENDER_EPOCH_VISITS: Cell<usize> = const { Cell::new(0) };
}

pub(crate) fn record_render_epoch_visit() {
    RENDER_EPOCH_VISITS.with(|visits| visits.set(visits.get() + 1));
}

fn take_render_epoch_visits() -> usize {
    RENDER_EPOCH_VISITS.with(|visits| visits.replace(0))
}

/// Clock that never advances: the bounded waits' deadlines are never reached,
/// so a host that processes on every kick behaves like an unbounded one.
fn frozen_clock() -> u64 {
    0
}

/// Monotonic clock advancing one second per read, for deterministic timeout
/// tests: the 5 s wait deadline is crossed after six reads.
fn ticking_clock() -> u64 {
    static NOW: AtomicU64 = AtomicU64::new(0);
    NOW.fetch_add(1_000_000_000, Ordering::Relaxed)
}

fn test_backing(dma: &dma_api::DeviceDma) -> DmaMapping {
    DmaAccessPool::new(dma.clone(), NonZeroUsize::MIN)
        .unwrap()
        .allocate_mapping(
            NonZeroUsize::new((WIDTH * HEIGHT * 4) as usize).unwrap(),
            PAGE_SIZE,
            DmaDirection::Bidirectional,
        )
        .unwrap()
}

#[derive(Clone, Copy, Default)]
struct QueueAddresses {
    descriptors: usize,
    available: usize,
    used: usize,
}

struct DeferredReply {
    head: u16,
    pointer: usize,
    bytes: Vec<u8>,
}

#[derive(Default)]
struct Host {
    queue: QueueAddresses,
    avail_seen: u16,
    cursor: QueueAddresses,
    cursor_kicks: usize,
    status: u8,
    device_features: u64,
    reset_readback: bool,
    hold_reset_readback: bool,
    fault_reset_reads: Option<usize>,
    dma_releases: usize,
    premature_dma_releases: usize,
    commands: Vec<u32>,
    submit_headers: Vec<(u32, u8)>,
    created_formats: Vec<u32>,
    width: Option<u32>,
    events_read: u32,
    interrupt_status: InterruptStatus,
    /// One-shot: the next synchronous reply omits the fence echo, so the
    /// response cannot be attributed to the request that caused it.
    strip_sync_fence: bool,
    /// While set, the host never processes delivered commands: every drain
    /// times out, which is the async model's ambiguity trigger.
    stall: bool,
    // A single step leaves the next descriptor pending when testing a
    // backing shared between more than one in-flight command.
    response_budget: Option<usize>,
    reject_next_detach: bool,
    defer_next_reply: bool,
    deferred: Option<DeferredReply>,
}

impl Host {
    fn process_queue(&mut self) {
        if self.stall {
            return;
        }
        let queue = self.queue;
        assert_ne!(queue.descriptors, 0);
        // The driver's boundary notify delivers a whole batch; drain every
        // available entry, like one host main-loop pass over the avail ring.
        // SAFETY: queue_set supplies three live, aligned VirtQueue allocations.
        // notify is synchronous; the driver cannot revoke or mutate its chains
        // until this method publishes their used elements below.
        unsafe {
            loop {
                let available_index = &*(queue.available.wrapping_add(2) as *const AtomicU16);
                if available_index.load(Ordering::Acquire) == self.avail_seen
                    || self.response_budget == Some(0)
                {
                    return;
                }
                if let Some(budget) = &mut self.response_budget {
                    *budget -= 1;
                }
                let slot = usize::from(self.avail_seen) % QUEUE_SIZE;
                self.avail_seen = self.avail_seen.wrapping_add(1);
                let head = (queue.available.wrapping_add(4 + 2 * slot) as *const u16).read();
                let mut index = head;
                let mut request = Vec::new();
                let mut response_pointer = None;
                loop {
                    let descriptor = queue.descriptors.wrapping_add(index as usize * 16);
                    let address = (descriptor as *const u64).read();
                    let length = (descriptor.wrapping_add(8) as *const u32).read() as usize;
                    let flags = (descriptor.wrapping_add(12) as *const u16).read();
                    let next = (descriptor.wrapping_add(14) as *const u16).read();
                    assert_eq!(
                        flags & 4,
                        0,
                        "test queue does not negotiate indirect descriptors"
                    );
                    if flags & 2 != 0 {
                        assert!(response_pointer.is_none());
                        response_pointer = Some((address as *mut u8, length));
                    } else {
                        request.extend_from_slice(core::slice::from_raw_parts(
                            address as *const u8,
                            length,
                        ));
                    }
                    if flags & 1 == 0 {
                        break;
                    }
                    index = next;
                }
                let response = self.reply(&request);
                let (pointer, capacity) = response_pointer.expect("response descriptor");
                assert!(response.len() <= capacity);
                let reply = DeferredReply {
                    head,
                    pointer: pointer as usize,
                    bytes: response,
                };
                if core::mem::take(&mut self.defer_next_reply) {
                    assert!(self.deferred.is_none());
                    self.deferred = Some(reply);
                } else {
                    self.publish_reply(reply);
                }
            }
        }
    }

    fn reply(&mut self, request: &[u8]) -> Vec<u8> {
        let command = word(request, 0);
        self.commands.push(command);
        if command == Command::SUBMIT_3D.0 {
            self.submit_headers.push((word(request, 4), request[20]));
        }
        if command == Command::TRANSFER_TO_HOST_3D.0 {
            assert_ne!(
                word(request, 4) & 1,
                0,
                "guest upload requires a wire fence"
            );
        }
        if command == Command::CTX_DETACH_RESOURCE.0
            && core::mem::take(&mut self.reject_next_detach)
        {
            return self.response(request, 0x1203 /* ERR_INVALID_RESOURCE_ID */, 24);
        }
        if command == Command::RESOURCE_CREATE_2D.0 {
            self.created_formats.push(word(request, 28));
        }
        if command == Command::GET_DISPLAY_INFO.0 {
            let mut reply = self.response(
                request,
                Command::OK_DISPLAY_INFO.0,
                size_of::<RespDisplayInfo>(),
            );
            set_word(&mut reply, 24 + 8, self.width.unwrap_or(WIDTH));
            set_word(&mut reply, 24 + 12, HEIGHT);
            set_word(&mut reply, 24 + 16, 1);
            if self.strip_sync_fence {
                self.strip_sync_fence = false;
                set_word(&mut reply, 4, 0);
            }
            return reply;
        }
        self.response(request, 0x1100 /* OK_NODATA */, 24)
    }

    fn response(&self, request: &[u8], command: u32, len: usize) -> Vec<u8> {
        let mut reply = vec![0; len];
        set_word(&mut reply, 0, command);
        set_word(&mut reply, 4, word(request, 4) & 1);
        if word(request, 4) & 1 != 0 {
            // QEMU echoes the fence ID and context on fenced responses.
            reply[8..20].copy_from_slice(&request[8..20]);
        }
        reply
    }

    /// # Safety
    /// The saved descriptors must still belong to this live queue. This
    /// must run under the fake host's lock, before reset or a prior reply.
    unsafe fn publish_reply(&mut self, reply: DeferredReply) {
        // SAFETY: the caller owns the device-writable response chain and
        // queue memory. The used index publishes both writes to the driver.
        unsafe {
            let used_index = &*(self.queue.used.wrapping_add(2) as *const AtomicU16);
            let used = used_index.load(Ordering::Relaxed);
            let offset = 4 + 8 * (usize::from(used) % QUEUE_SIZE);
            core::ptr::copy_nonoverlapping(
                reply.bytes.as_ptr(),
                reply.pointer as *mut u8,
                reply.bytes.len(),
            );
            let entry = self.queue.used.wrapping_add(offset);
            (entry as *mut u32).write(u32::from(reply.head));
            (entry.wrapping_add(4) as *mut u32).write(reply.bytes.len() as u32);
            used_index.store(used.wrapping_add(1), Ordering::Release);
        }
    }

    fn finish_deferred(&mut self) {
        let reply = self.deferred.take().expect("host retained a reply");
        // SAFETY: The host still owns this pending chain on the live queue.
        // Reset clears the saved reply before queue memory can be released.
        unsafe { self.publish_reply(reply) };
    }
}

fn word(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn set_word(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn make_device(host: &Arc<Mutex<Host>>, clock: fn() -> u64) -> VirtIoGpuDevice {
    let raw = VirtIoGpu::new(test_device(host), clock, false, test_dma).unwrap();
    VirtIoGpuDevice::new(raw, VirtIoGpuDevice::virtual_identity()).unwrap()
}

fn test_device(host: &Arc<Mutex<Host>>) -> Device {
    // SAFETY: one fixture owns both endpoints and the synthetic host retains
    // no raw DMA access once it reports a successful reset.
    unsafe {
        Device::new(
            DeviceType::GPU,
            false,
            Box::new(TestRegisters(Arc::clone(host))),
            Box::new(TestInterrupt(Arc::clone(host))),
        )
    }
}

struct TestRegisters(Arc<Mutex<Host>>);

impl Registers for TestRegisters {
    fn status(&self) -> u8 {
        let mut host = self.0.lock().unwrap();
        if host.status == 0 && !host.reset_readback {
            if let Some(reads) = &mut host.fault_reset_reads {
                *reads += 1;
                if *reads <= MAX_FAULT_RESET_READS {
                    return 4;
                }
            }
            if host.hold_reset_readback {
                return 4; // DRIVER_OK remains visible until reset completes.
            }
            host.queue = QueueAddresses::default();
            host.cursor = QueueAddresses::default();
            host.deferred = None;
            host.reset_readback = true;
        }
        host.status
    }

    fn set_status(&mut self, status: u8) {
        let mut host = self.0.lock().unwrap();
        host.status = status;
        if status == 0 {
            host.reset_readback = false;
        }
    }

    fn features(&mut self) -> u64 {
        self.0.lock().unwrap().device_features | VERSION_1
    }

    fn set_features(&mut self, _features: u64) {}

    fn generation(&self) -> u32 {
        0
    }

    fn read(&self, offset: usize, width: Config) -> TransportResult<u32> {
        match (offset, width) {
            (0, Config::U32) => Ok(self.0.lock().unwrap().events_read),
            (8, Config::U32) => Ok(1), // One scanout.
            _ => Err(TransportError::ConfigSpaceTooSmall),
        }
    }

    fn write(&mut self, offset: usize, width: Config, value: u32) -> TransportResult<()> {
        if matches!((offset, width), (4, Config::U32)) {
            self.0.lock().unwrap().events_read &= !value;
            Ok(())
        } else {
            Err(TransportError::ConfigSpaceTooSmall)
        }
    }

    fn prepare_queue(&mut self, index: u16, size: u16) -> TransportResult<Doorbell> {
        let queues = self.0.lock().unwrap();
        let (max, addresses) = match index {
            0 => (QUEUE_SIZE, queues.queue),
            1 => (16, queues.cursor),
            _ => return Err(TransportError::BadQueue),
        };
        if usize::from(size) > max {
            return Err(TransportError::BadQueue);
        }
        if addresses.descriptors != 0 {
            return Err(TransportError::AlreadyUsed);
        }
        Ok(Box::new(TestDoorbell(Arc::clone(&self.0), index)))
    }

    unsafe fn enable_queue(&mut self, index: u16, size: u16, addresses: TransportQueueAddresses) {
        let mut host = self.0.lock().unwrap();
        let queue = match (index, usize::from(size)) {
            (0, QUEUE_SIZE) => &mut host.queue,
            (1, 16) => &mut host.cursor,
            _ => panic!("unexpected queue layout"),
        };
        *queue = QueueAddresses {
            descriptors: addresses.descriptors.as_u64() as usize,
            available: addresses.driver.as_u64() as usize,
            used: addresses.device.as_u64() as usize,
        };
    }
}

struct TestDoorbell(Arc<Mutex<Host>>, u16);

impl Notify for TestDoorbell {
    fn notify(&self) {
        let mut host = self.0.lock().unwrap();
        match self.1 {
            0 => host.process_queue(),
            1 => host.cursor_kicks += 1,
            _ => panic!("unexpected queue"),
        }
    }
}

struct TestInterrupt(Arc<Mutex<Host>>);

impl InterruptSource for TestInterrupt {
    fn ack(&mut self) -> InterruptStatus {
        core::mem::take(&mut self.0.lock().unwrap().interrupt_status)
    }
}

fn release(device: &mut VirtIoGpuDevice, resource: render::BufferHandle) {
    // SAFETY: The tests retire only unmapped resources after their last use.
    unsafe {
        device.release_buffer(render::ResourceTeardownRequest {
            resource,
            bar_reservation: None,
        })
    }
    .unwrap();
    use rdif_display::transaction::{DisplayController, DisplayEvent, DisplayEventSink};
    struct NoDisplayEvents;
    impl DisplayEventSink for NoDisplayEvents {
        fn publish(&mut self, _: DisplayEvent) {
            panic!("render retirement emitted a display event");
        }
    }
    for _ in 0..3 {
        if device.transaction_display_selected() {
            DisplayController::service(device, &mut NoDisplayEvents).unwrap();
        } else {
            device.service_retirements();
        }
        if let Some(owner) = device.take_reclaimed_resource() {
            assert_eq!(
                owner.proof(),
                render::ResourceReclaimProof::CommandsCompleted
            );
            return;
        }
    }
    panic!("the synchronous host did not acknowledge detach and unref");
}

fn resource_3d(format: u32) -> Resource3d {
    Resource3d {
        target: 2,
        format,
        bind: 0,
        width: WIDTH,
        height: HEIGHT,
        depth: 1,
        array_size: 1,
        last_level: 0,
        samples: 0,
        flags: 0,
    }
}

#[test]
fn drop_releases_queue_only_after_reset_confirmation() {
    let host = Arc::new(Mutex::new(Host::default()));
    let observer_host = Arc::clone(&host);
    let mut raw = VirtIoGpu::new(test_device(&host), frozen_clock, false, || {
        observed_test_dma(move || {
            let mut host = observer_host.lock().unwrap();
            host.dma_releases += 1;
            if !host.reset_readback {
                host.premature_dma_releases += 1;
            }
        })
    })
    .unwrap();
    {
        let mut host = host.lock().unwrap();
        assert_ne!(host.queue.descriptors, 0);
        host.hold_reset_readback = true;
    }

    let stop = raw.try_stop();
    let (releases, readback) = {
        let mut host = host.lock().unwrap();
        host.hold_reset_readback = false;
        (host.dma_releases, host.reset_readback)
    };
    assert!(stop.is_err());
    assert!(!readback);
    assert_eq!(releases, 0);

    drop(raw);
    let host = host.lock().unwrap();
    assert!(host.reset_readback);
    assert_eq!(host.queue.descriptors, 0);
    assert_ne!(host.dma_releases, 0);
    assert_eq!(host.premature_dma_releases, 0);
}

/// D2 hardening of the synchronous path: a reply whose fence echo does not
/// match the request cannot be attributed to that request, so the device is
/// reset (stopping all DMA) instead of trusting the response.
#[test]
fn output_probe_failure_returns_and_requires_reset_proof_to_release_dma() {
    let host = Arc::new(Mutex::new(Host {
        strip_sync_fence: true,
        ..Host::default()
    }));
    let raw = VirtIoGpu::new(test_device(&host), frozen_clock, false, test_dma).unwrap();
    // The first output read issues the stripped-fence `GET_DISPLAY_INFO`.
    let result = VirtIoGpuDevice::new(raw, VirtIoGpuDevice::virtual_identity());
    assert!(
        matches!(result, Err(crate::Error::DeviceLost)),
        "an unattributable reply must fail construction as device loss"
    );
    let host = host.lock().unwrap();
    assert_eq!(host.status, 0);
    assert!(host.reset_readback);
    assert_eq!(host.queue.descriptors, 0);

    let stalled = Arc::new(Mutex::new(Host::default()));
    let observer_host = Arc::clone(&stalled);
    let raw = VirtIoGpu::new(test_device(&stalled), ticking_clock, false, || {
        observed_test_dma(move || observer_host.lock().unwrap().dma_releases += 1)
    })
    .unwrap();
    {
        let mut host = stalled.lock().unwrap();
        host.stall = true;
        host.fault_reset_reads = Some(0);
    }
    let result = VirtIoGpuDevice::new(raw, VirtIoGpuDevice::virtual_identity());
    assert!(matches!(result, Err(crate::Error::DeviceLost)));
    let stalled = stalled.lock().unwrap();
    assert!(
        stalled
            .fault_reset_reads
            .is_some_and(|reads| reads != 0 && reads <= MAX_FAULT_RESET_READS)
    );
    assert!(
        !stalled.reset_readback,
        "the probe must return without stop proof"
    );
    assert_ne!(stalled.queue.descriptors, 0);
    assert_eq!(
        stalled.dma_releases, 0,
        "the timed-out command still owns DMA"
    );
}

#[test]
fn context_close_releases_attachments_after_drain() {
    let host = Arc::new(Mutex::new(Host {
        device_features: 1,
        ..Host::default()
    }));
    let mut device = make_device(&host, frozen_clock);
    let backing = test_backing(device.test_dma_scope());
    let resource = device
        .create_resource_3d(resource_3d(2), Some(backing.clone()))
        .unwrap();
    let context = device.create_context("close", 0).unwrap();
    device.attach_resource(context, resource).unwrap();

    device.destroy_context(context).unwrap();
    release(&mut device, resource);
    assert_eq!(backing.with_cpu_bytes(|bytes| bytes[0]).unwrap(), 0);
    let (detached, destroyed, unreferenced) = {
        let host = host.lock().unwrap();
        (
            host.commands.contains(&Command::CTX_DETACH_RESOURCE.0),
            host.commands.contains(&Command::CTX_DESTROY.0),
            host.commands.contains(&Command::RESOURCE_UNREF.0),
        )
    };
    assert!(detached);
    assert!(destroyed);
    assert!(unreferenced);
}

#[test]
fn rejected_context_detach_keeps_the_resource_in_the_submission_access_set() {
    let host = Arc::new(Mutex::new(Host {
        device_features: crate::wire::Features::VIRGL.bits(),
        ..Host::default()
    }));
    let mut device = make_device(&host, frozen_clock);
    let backing = test_backing(device.test_dma_scope());
    let resource = device
        .create_resource_3d(resource_3d(2), Some(backing.clone()))
        .unwrap();
    let context = device.create_context("rejected detach", 0).unwrap();
    device.attach_resource(context, resource).unwrap();

    host.lock().unwrap().reject_next_detach = true;
    assert_eq!(
        device.detach_resource(context, resource),
        Err(GpuError::InvalidHandle)
    );
    backing
        .with_cpu_bytes(|_| {
            assert_eq!(device.submit(context, &[]), Err(GpuError::Busy));
        })
        .unwrap();
    assert!(
        !host
            .lock()
            .unwrap()
            .commands
            .contains(&Command::SUBMIT_3D.0)
    );
    let completion = device.submit(context, &[]).unwrap();
    assert!(matches!(
        backing.with_cpu_bytes(|_| ()),
        Err(DmaAccessError::Busy)
    ));
    assert_eq!(
        device.completion_status(completion).unwrap(),
        CompletionStatus::Complete
    );
    device.detach_resource(context, resource).unwrap();
    release(&mut device, resource);
}

#[test]
fn context_rejects_views_it_cannot_lease_together() {
    let host = Arc::new(Mutex::new(Host {
        device_features: crate::wire::Features::VIRGL.bits(),
        ..Host::default()
    }));
    let mut device = make_device(&host, frozen_clock);
    let backing = test_backing(device.test_dma_scope());
    let desc = resource_3d(2);
    let primary = device
        .create_resource_3d(desc, Some(backing.clone()))
        .unwrap();
    let alias = device
        .create_resource_3d(desc, Some(backing.clone()))
        .unwrap();
    let buffer = device
        .create_buffer(
            BufferDescriptor::Image2d {
                width: WIDTH,
                height: HEIGHT,
                stride: WIDTH * 4,
                format: PixelFormat::Xrgb8888,
            },
            backing,
        )
        .unwrap();
    let context = device.create_context("view limits", 0).unwrap();
    assert_eq!(
        device.attach_resource(context, buffer),
        Err(GpuError::Unsupported)
    );
    device.attach_resource(context, primary).unwrap();
    assert_eq!(
        device.attach_resource(context, alias),
        Err(GpuError::Unsupported)
    );
    device.detach_resource(context, primary).unwrap();
    device.attach_resource(context, alias).unwrap();
    device.detach_resource(context, alias).unwrap();
    for resource in [primary, alias, buffer] {
        release(&mut device, resource);
    }
}

/// An ambiguous context teardown may release backing only with stop proof.
#[test]
fn unconfirmed_context_destroy_resets_before_releasing_backing() {
    for reset_confirms in [true, false] {
        let host = Arc::new(Mutex::new(Host {
            device_features: 1,
            ..Host::default()
        }));
        let observer_host = Arc::clone(&host);
        let raw = VirtIoGpu::new(test_device(&host), ticking_clock, false, || {
            observed_test_dma(move || observer_host.lock().unwrap().dma_releases += 1)
        })
        .unwrap();
        let mut device = VirtIoGpuDevice::new(raw, VirtIoGpuDevice::virtual_identity()).unwrap();
        let backing = test_backing(device.test_dma_scope());
        let resource = device
            .create_resource_3d(resource_3d(2), Some(backing.clone()))
            .unwrap();
        let context = device.create_context("close", 0).unwrap();
        device.attach_resource(context, resource).unwrap();

        let releases_before_fault = {
            let mut host = host.lock().unwrap();
            host.stall = true;
            host.fault_reset_reads = (!reset_confirms).then_some(0);
            host.dma_releases
        };
        assert!(matches!(
            device.submit(context, &[]),
            Ok(Completion::Pending(_))
        ));
        assert!(matches!(
            backing.with_cpu_bytes(|_| ()),
            Err(DmaAccessError::Busy)
        ));

        let result = device.destroy_context(context);
        if reset_confirms {
            assert_eq!(result, Err(GpuError::DeviceLost));
            assert!(host.lock().unwrap().reset_readback);
            assert_eq!(backing.with_cpu_bytes(|bytes| bytes[0]).unwrap(), 0);
        } else {
            assert_eq!(result, Err(GpuError::Io));
            assert!(matches!(
                backing.with_cpu_bytes(|_| ()),
                Err(DmaAccessError::Busy)
            ));
            drop(device);
            assert!(backing.is_quarantined());
            let host = host.lock().unwrap();
            assert!(
                host.fault_reset_reads
                    .is_some_and(|reads| reads != 0 && reads <= MAX_FAULT_RESET_READS)
            );
            assert!(!host.reset_readback);
            assert_ne!(host.queue.descriptors, 0);
            assert_eq!(host.dma_releases, releases_before_fault);
        }
    }
}

#[test]
fn resource_creation_passes_the_format_through() {
    let host = Arc::new(Mutex::new(Host::default()));
    let mut device = make_device(&host, frozen_clock);
    let descriptor = |format| BufferDescriptor::Image2d {
        width: WIDTH,
        height: HEIGHT,
        stride: WIDTH * 4,
        format,
    };

    // The domain and coherency match, but a mapping from a different device
    // must be rejected before publishing any resource commands.
    assert_eq!(
        device.create_buffer(
            descriptor(PixelFormat::Argb8888),
            test_backing(&test_dma().unwrap()),
        ),
        Err(GpuError::InvalidArgument),
    );
    assert!(host.lock().unwrap().created_formats.is_empty());

    let argb = device
        .create_buffer(
            descriptor(PixelFormat::Argb8888),
            test_backing(device.test_dma_scope()),
        )
        .unwrap();
    let xrgb = device
        .create_buffer(
            descriptor(PixelFormat::Xrgb8888),
            test_backing(device.test_dma_scope()),
        )
        .unwrap();
    release(&mut device, argb);
    release(&mut device, xrgb);
    // The device-side formats arrive in ring order: B8G8R8A8 (1) for ARGB8888,
    // B8G8R8X8 (2) for XRGB8888.
    assert_eq!(host.lock().unwrap().created_formats, [1, 2]);
}

#[test]
fn display_change_refreshes_modes_without_losing_the_current_route() {
    use rdif_display::transaction::{
        CommitPolicy, DisplayEvent, DisplayEventSink, DisplayTransaction, Mode, OutputChange,
        PipelineChange, PipelineConfig,
    };

    struct Changes(usize);
    impl DisplayEventSink for Changes {
        fn publish(&mut self, event: DisplayEvent) {
            assert!(matches!(event, DisplayEvent::TopologyChanged));
            self.0 += 1;
        }
    }

    let host = Arc::new(Mutex::new(Host::default()));
    let mut device = make_device(&host, frozen_clock);
    let mut irq = device.take_irq_endpoint().unwrap();
    let display = device.enable_transaction_display().unwrap();
    let pipeline = display.topology().pipelines[0].id;
    let output = display.topology().outputs[0].id;
    let mode = display.topology().pipelines[0].modes[0];
    display
        .submit(DisplayTransaction {
            outputs: vec![OutputChange::Bind { output, pipeline }],
            pipelines: vec![PipelineChange::SetMode { pipeline, mode }],
            layers: vec![],
            policy: CommitPolicy::Ordered,
        })
        .unwrap();
    {
        let mut host = host.lock().unwrap();
        host.width = Some(WIDTH * 2);
        host.events_read = 1;
        host.interrupt_status = InterruptStatus::DEVICE_CONFIGURATION_INTERRUPT;
    }
    let mut changes = Changes(0);
    // Task service must not acknowledge a destructive ISR that belongs to
    // the interrupt handler. The config event remains until the IRQ is acked.
    display.service(&mut changes).unwrap();
    assert_eq!(changes.0, 0);
    assert_eq!(host.lock().unwrap().events_read, 1);
    let event = irq.handle_irq();
    assert!(event.handled && event.work_pending);
    assert!(!irq.handle_irq().handled);
    display.service(&mut changes).unwrap();
    assert_eq!(changes.0, 1);
    assert_eq!(host.lock().unwrap().events_read, 0);
    assert_eq!(
        display.state().pipelines[0].config,
        PipelineConfig::Active { mode }
    );
    let new_mode = display.topology().pipelines[0].modes[0];
    assert!(matches!(new_mode, Mode::Virtual(m) if m.size.width == WIDTH * 2));
    assert_eq!(display.topology().outputs[0].modes[0].mode, new_mode);
}

#[test]
fn blank_modeset_and_disable_publish_the_confirmed_route() {
    use rdif_display::transaction::{
        CommitPolicy, DisplayController, DisplayTransaction, OutputChange, PipelineChange,
        PipelineConfig,
    };

    let host = Arc::new(Mutex::new(Host::default()));
    let mut device = make_device(&host, frozen_clock);
    device.enable_transaction_display().unwrap();
    let topology = device.topology();
    let output = topology.outputs[0].id;
    let pipeline = topology.pipelines[0].id;
    let mode = topology.pipelines[0].modes[0];
    let request = DisplayTransaction {
        outputs: vec![OutputChange::Bind { output, pipeline }],
        pipelines: vec![PipelineChange::SetMode { pipeline, mode }],
        layers: vec![],
        policy: CommitPolicy::Ordered,
    };
    assert!(matches!(
        DisplayController::submit(&mut device, request),
        Ok(Submission::Complete(_))
    ));
    assert_eq!(device.state().outputs[0].pipeline, Some(pipeline));
    assert_eq!(
        device.state().pipelines[0].config,
        PipelineConfig::Active { mode }
    );

    let disable = DisplayTransaction {
        outputs: vec![],
        pipelines: vec![PipelineChange::Disable(pipeline)],
        layers: vec![],
        policy: CommitPolicy::Ordered,
    };
    assert!(matches!(
        DisplayController::submit(&mut device, disable),
        Ok(Submission::Complete(_))
    ));
    assert_eq!(device.state().outputs[0].pipeline, None);
    assert_eq!(device.state().pipelines[0].config, PipelineConfig::Disabled);
}

#[test]
fn scanout_view_checks_texture_layout_and_holds_the_resource_until_release() {
    let host = Arc::new(Mutex::new(Host {
        device_features: 1, // VIRTIO_GPU_F_VIRGL
        ..Host::default()
    }));
    let mut device = make_device(&host, frozen_clock);
    device.enable_transaction_display().unwrap();
    let layout = ImageLayout {
        size: Size {
            width: WIDTH,
            height: HEIGHT,
        },
        format: ImageFormat::linear(FourCc::XRGB8888),
        planes: alloc::vec![PlaneLayout {
            memory_index: 0,
            offset: 0,
            stride: WIDTH * 4
        }],
    };
    for texture in [
        resource_3d(1),
        Resource3d {
            width: WIDTH + 1,
            ..resource_3d(2)
        },
    ] {
        let handle = device.create_resource_3d(texture, None).unwrap();
        assert_eq!(
            device.display_image_from_resource(handle, &layout),
            Err(DisplayError::InvalidImage)
        );
        release(&mut device, handle);
    }
    let handle = device.create_resource_3d(resource_3d(2), None).unwrap();
    let image = device.display_image_from_resource(handle, &layout).unwrap();
    // SAFETY: No external users or BAR mapping exist. The driver's own
    // view must reject retirement before taking the request.
    let request = render::ResourceTeardownRequest {
        resource: handle,
        bar_reservation: None,
    };
    assert!(matches!(
        unsafe { device.release_buffer(request) },
        Err((GpuError::Busy, _))
    ));
    assert!(device.buffer_backing(handle).is_ok());
    assert!(matches!(
        rdif_display::transaction::DisplayController::release_image(&mut device, image),
        Ok(Submission::Complete(()))
    ));
    release(&mut device, handle);
}

#[test]
fn stalled_release_keeps_backing_until_detach_and_unref() {
    let host = Arc::new(Mutex::new(Host::default()));
    let mut device = make_device(&host, frozen_clock);
    let descriptor = BufferDescriptor::Image2d {
        width: WIDTH,
        height: HEIGHT,
        stride: WIDTH * 4,
        format: PixelFormat::Xrgb8888,
    };
    let backing = test_backing(device.test_dma_scope());
    let buffer = device.create_buffer(descriptor, backing.clone()).unwrap();
    backing.with_cpu_bytes(|bytes| bytes[0] = 42).unwrap();

    host.lock().unwrap().stall = true;
    // SAFETY: The resource has no CPU, context, display or BAR users.
    unsafe {
        device.release_buffer(render::ResourceTeardownRequest {
            resource: buffer,
            bar_reservation: None,
        })
    }
    .unwrap();
    assert!(device.service_retirements());
    assert!(device.take_reclaimed_resource().is_none());
    // Detaching an idle address registration doesn't need a DMA reservation.
    assert_eq!(backing.with_cpu_bytes(|bytes| bytes[0]).unwrap(), 42);
    {
        let mut host = host.lock().unwrap();
        host.stall = false;
        host.process_queue();
        assert!(!host.commands.contains(&Command::RESOURCE_UNREF.0));
    }
    assert!(device.service_retirements());
    assert!(device.take_reclaimed_resource().is_none());
    drop(backing);
    assert!(!device.service_retirements());
    let owner = device.take_reclaimed_resource().unwrap();
    assert_eq!(
        owner.proof(),
        render::ResourceReclaimProof::CommandsCompleted
    );
    assert!(device.take_reclaimed_resource().is_none());
    assert_eq!(
        owner
            .test_backing()
            .unwrap()
            .with_cpu_bytes(|bytes| bytes[0])
            .unwrap(),
        42
    );
}

#[test]
fn legacy_scanout_upload_releases_guest_bytes_after_the_transfer() {
    use rdif_display::transaction::{
        BlendMode, CommitPolicy, Composition, Crop, Damage, DisplayController, DisplayEvent,
        DisplayEventSink, DisplayTransaction, LayerChange, OutputChange, PipelineChange, Point,
        Rect, SurfaceChange, SurfaceGeometry, SurfaceState,
    };

    struct Commit(bool);
    impl DisplayEventSink for Commit {
        fn publish(&mut self, event: DisplayEvent) {
            let DisplayEvent::CommitCompleted(completion) = event else {
                panic!("unexpected event {event:?}");
            };
            assert!(completion.result.is_ok());
            self.0 = true;
        }
    }

    let host = Arc::new(Mutex::new(Host::default()));
    let mut device = make_device(&host, frozen_clock);
    device.enable_transaction_display().unwrap();
    let backing = test_backing(device.test_dma_scope());
    let buffer = device
        .create_buffer(
            BufferDescriptor::Image2d {
                width: WIDTH,
                height: HEIGHT,
                stride: WIDTH * 4,
                format: PixelFormat::Xrgb8888,
            },
            backing.clone(),
        )
        .unwrap();
    let size = Size {
        width: WIDTH,
        height: HEIGHT,
    };
    let image = device
        .display_image_from_resource(
            buffer,
            &ImageLayout {
                size,
                format: ImageFormat::linear(FourCc::XRGB8888),
                planes: vec![PlaneLayout {
                    memory_index: 0,
                    stride: WIDTH * 4,
                    offset: 0,
                }],
            },
        )
        .unwrap();
    let topology = device.topology();
    let pipeline = topology.pipelines[0].id;
    let request = DisplayTransaction {
        outputs: vec![OutputChange::Bind {
            output: topology.outputs[0].id,
            pipeline,
        }],
        pipelines: vec![PipelineChange::SetMode {
            pipeline,
            mode: topology.pipelines[0].modes[0],
        }],
        layers: vec![LayerChange::Surface {
            layer: topology.layers[0].id,
            change: SurfaceChange::Set {
                state: SurfaceState {
                    pipeline,
                    image,
                    geometry: SurfaceGeometry {
                        source: Crop {
                            x: 0,
                            y: 0,
                            width: WIDTH << 16,
                            height: HEIGHT << 16,
                        },
                        destination: Rect {
                            origin: Point { x: 0, y: 0 },
                            size,
                        },
                    },
                    composition: Composition {
                        z_order: 0,
                        alpha: u16::MAX,
                        blend: BlendMode::Opaque,
                    },
                },
                damage: Damage::Full,
            },
        }],
        policy: CommitPolicy::Ordered,
    };
    host.lock().unwrap().stall = true;
    assert!(matches!(
        DisplayController::submit(&mut device, request),
        Ok(Submission::Pending(_))
    ));
    assert!(matches!(
        backing.with_cpu_bytes(|_| ()),
        Err(DmaAccessError::Busy)
    ));
    {
        let mut host = host.lock().unwrap();
        host.stall = false;
        host.response_budget = Some(1);
        host.process_queue();
    }
    let mut commit = Commit(false);
    device.service(&mut commit).unwrap();
    assert!(!commit.0);
    assert!(backing.with_cpu_bytes(|_| ()).is_ok());
    {
        let mut host = host.lock().unwrap();
        host.response_budget = None;
        host.process_queue();
    }
    device.service(&mut commit).unwrap();
    device.service(&mut commit).unwrap();
    assert!(commit.0);
}

#[test]
fn render_backing_excludes_cpu_access_until_every_user_has_completed() {
    let host = Arc::new(Mutex::new(Host {
        device_features: crate::wire::Features::VIRGL.bits(),
        ..Host::default()
    }));
    let mut device = make_device(&host, frozen_clock);
    for _ in 0..16 {
        device
            .create_resource_3d(resource_3d(2), Some(test_backing(device.test_dma_scope())))
            .unwrap();
    }
    let backing = test_backing(device.test_dma_scope());
    let resource = device
        .create_resource_3d(resource_3d(2), Some(backing.clone()))
        .unwrap();
    let context = device.create_context("epoch", 0).unwrap();
    let unrelated = device.create_context("no guest backing", 0).unwrap();
    device.attach_resource(context, resource).unwrap();
    device.service_pending().unwrap();
    take_render_epoch_visits();
    assert_eq!(device.submit(context, &[0]), Err(GpuError::InvalidArgument));
    backing.with_cpu_bytes(|bytes| bytes[0] = 7).unwrap();
    let unrelated = device.submit(unrelated, &[]).unwrap();
    assert_eq!(
        device.completion_status(unrelated).unwrap(),
        CompletionStatus::Complete
    );
    assert_eq!(take_render_epoch_visits(), 0);

    host.lock().unwrap().stall = true;
    let transfer = Transfer3d {
        resource,
        context,
        box_: TransferBox {
            x: 0,
            y: 0,
            z: 0,
            width: WIDTH,
            height: HEIGHT,
            depth: 1,
        },
        offset: 0,
        level: 0,
        stride: WIDTH * 4,
        layer_stride: WIDTH * HEIGHT * 4,
    };
    let upload = device.transfer_to_host(transfer).unwrap();
    assert!(matches!(upload, Completion::Pending(_)));
    let submit = device.submit_ring(context, &[], 2).unwrap();
    assert_eq!(
        device.completion_status(upload).unwrap(),
        CompletionStatus::Pending
    );
    assert!(matches!(
        backing.with_cpu_bytes(|_| ()),
        Err(DmaAccessError::Busy)
    ));

    {
        let mut host = host.lock().unwrap();
        host.stall = false;
        host.defer_next_reply = true;
        host.process_queue();
    }
    assert_eq!(
        device.completion_status(submit).unwrap(),
        CompletionStatus::Complete
    );
    assert_eq!(take_render_epoch_visits(), 1);
    assert_eq!(
        device.completion_status(upload).unwrap(),
        CompletionStatus::Pending
    );
    device.service_pending().unwrap();
    assert_eq!(take_render_epoch_visits(), 0);
    assert!(matches!(
        backing.with_cpu_bytes(|_| ()),
        Err(DmaAccessError::Busy)
    ));
    host.lock().unwrap().finish_deferred();
    device.service_pending().unwrap();
    assert_eq!(take_render_epoch_visits(), 1);
    assert_eq!(backing.with_cpu_bytes(|bytes| bytes[0]).unwrap(), 7);

    let Completion::Pending(readback) = device.transfer_from_host(transfer).unwrap() else {
        panic!("readback must carry its own fence");
    };
    device.wait_fence(readback.get()).unwrap();
    assert_eq!(take_render_epoch_visits(), 1);
    assert!(backing.with_cpu_bytes(|_| ()).is_ok());
    device.detach_resource(context, resource).unwrap();
    release(&mut device, resource);
}

#[test]
fn retirement_reaps_only_the_job_waiting_on_a_render_epoch() {
    let host = Arc::new(Mutex::new(Host {
        device_features: crate::wire::Features::VIRGL.bits(),
        ..Host::default()
    }));
    let mut device = make_device(&host, frozen_clock);
    let active = device
        .create_resource_3d(resource_3d(2), Some(test_backing(device.test_dma_scope())))
        .unwrap();
    let idle = device
        .create_resource_3d(resource_3d(2), Some(test_backing(device.test_dma_scope())))
        .unwrap();
    let context = device.create_context("retirement", 0).unwrap();
    device.attach_resource(context, active).unwrap();
    device.service_pending().unwrap();
    host.lock().unwrap().defer_next_reply = true;
    let completion = device.submit_ring(context, &[], 2).unwrap();
    device.detach_resource(context, active).unwrap();

    for resource in [idle, active] {
        // SAFETY: Neither resource has context, CPU, display or BAR users.
        // The accepted render is tracked by the driver, not a new external use.
        unsafe {
            device.release_buffer(render::ResourceTeardownRequest {
                resource,
                bar_reservation: None,
            })
        }
        .unwrap();
    }
    take_render_epoch_visits();

    // The idle job can detach and unref while the other job must wait.
    for _ in 0..3 {
        assert!(device.service_retirements());
    }
    assert_eq!(
        device.completion_status(completion).unwrap(),
        CompletionStatus::Pending
    );
    take_render_epoch_visits();

    host.lock().unwrap().finish_deferred();
    assert_eq!(
        device.completion_status(completion).unwrap(),
        CompletionStatus::Complete
    );
    assert_eq!(take_render_epoch_visits(), 1);
    assert_eq!(
        device.take_reclaimed_resource().unwrap().proof(),
        render::ResourceReclaimProof::CommandsCompleted
    );
    assert!(device.take_reclaimed_resource().is_none());
    assert!(device.service_retirements());
    assert!(device.service_retirements());
    assert!(!device.service_retirements());
    assert_eq!(
        device.take_reclaimed_resource().unwrap().proof(),
        render::ResourceReclaimProof::CommandsCompleted
    );
    assert_eq!(take_render_epoch_visits(), 0);
}

#[test]
fn enqueue_failure_and_unconfirmed_reset_keep_an_accepted_epoch_reserved() {
    let host = Arc::new(Mutex::new(Host {
        device_features: crate::wire::Features::VIRGL.bits(),
        ..Host::default()
    }));
    let mut device = make_device(&host, frozen_clock);
    let backing = test_backing(device.test_dma_scope());
    let resource = device
        .create_resource_3d(resource_3d(2), Some(backing.clone()))
        .unwrap();
    let unused_backing = test_backing(device.test_dma_scope());
    let unused = device
        .create_resource_3d(resource_3d(2), Some(unused_backing.clone()))
        .unwrap();
    let context = device.create_context("in flight", 0).unwrap();
    let retry = device.create_context("mixed render epochs", 0).unwrap();
    let filler = device.create_context("fill queue", 0).unwrap();
    device.attach_resource(context, resource).unwrap();
    device.attach_resource(retry, resource).unwrap();
    device.attach_resource(retry, unused).unwrap();
    device.ctrl_notify();

    host.lock().unwrap().stall = true;
    let accepted = device.submit(context, &[]).unwrap();
    assert!(matches!(accepted, Completion::Pending(_)));
    let saturated = (0..4 * QUEUE_SIZE).any(|_| match device.submit(filler, &[]) {
        Err(GpuError::Busy) => true,
        Ok(Completion::Pending(_)) => false,
        other => panic!("unexpected queue admission: {other:?}"),
    });
    assert!(
        saturated,
        "the stalled fake queue and its parking FIFO must fill"
    );
    assert_eq!(device.submit(retry, &[]), Err(GpuError::Busy));
    assert!(unused_backing.with_cpu_bytes(|_| ()).is_ok());
    assert!(matches!(
        backing.with_cpu_bytes(|_| ()),
        Err(DmaAccessError::Busy)
    ));

    host.lock().unwrap().hold_reset_readback = true;
    let stop = device.try_stop_dma();
    let access = backing.with_cpu_bytes(|_| ());
    let status = device.completion_status(accepted);
    host.lock().unwrap().hold_reset_readback = false;
    assert!(stop.is_err());
    assert!(matches!(access, Err(DmaAccessError::Busy)));
    assert_eq!(status, Ok(CompletionStatus::Pending));
    device.try_stop_dma().unwrap();
    assert!(host.lock().unwrap().reset_readback);
    assert!(backing.with_cpu_bytes(|_| ()).is_ok());
    assert_eq!(
        device.completion_status(accepted),
        Err(GpuError::DeviceLost)
    );
}

#[test]
fn guest_blob_access_grows_beyond_the_old_resource_limit_and_retires() {
    let host = Arc::new(Mutex::new(Host {
        device_features: crate::wire::Features::RESOURCE_BLOB.bits(),
        ..Host::default()
    }));
    let mut device = make_device(&host, frozen_clock);
    let pool = DmaAccessPool::new(device.test_dma_scope().clone(), NonZeroUsize::MIN).unwrap();
    let desc = BlobDescriptor {
        memory: crate::BLOB_MEM_GUEST,
        flags: 0,
        size: PAGE_SIZE as u64,
        id: 0,
    };
    let mut blobs = Vec::new();
    for _ in 0..1025 {
        let backing = pool
            .allocate_mapping(
                NonZeroUsize::new(PAGE_SIZE).unwrap(),
                PAGE_SIZE,
                DmaDirection::Bidirectional,
            )
            .unwrap();
        let blob = device
            .create_blob(None, desc, Some(backing.clone()), &[], &mut None)
            .unwrap();
        blobs.push((blob, backing));
        // Drain the control queue without retiring the persistent resources:
        // the resource limit under test must not be confused with queue depth.
        device.service_pending().unwrap();
    }
    for (blob, backing) in blobs.into_iter().rev() {
        assert!(matches!(
            backing.with_cpu_bytes(|_| ()),
            Err(DmaAccessError::Busy)
        ));
        release(&mut device, blob);
        assert!(backing.with_cpu_bytes(|_| ()).is_ok());
    }
}

#[test]
fn blob_initial_ticket_is_available_on_success_and_later_enqueue_failure() {
    for queue_full in [false, true] {
        let host = Arc::new(Mutex::new(Host {
            device_features: (crate::wire::Features::RESOURCE_BLOB | crate::wire::Features::VIRGL)
                .bits(),
            ..Host::default()
        }));
        let mut device = make_device(&host, frozen_clock);
        let context = device.create_context("blob initialization", 0).unwrap();
        let filler = device.create_context("fill blob command queue", 0).unwrap();
        device.ctrl_notify();
        host.lock().unwrap().stall = true;
        if queue_full {
            assert!(
                (0..4 * QUEUE_SIZE).any(|_| match device.submit(filler, &[]) {
                    Err(GpuError::Busy) => true,
                    Ok(Completion::Pending(_)) => false,
                    other => panic!("unexpected admission: {other:?}"),
                })
            );
            {
                let mut host = host.lock().unwrap();
                host.stall = false;
                host.response_budget = Some(1);
                host.process_queue();
            }
            device.service_pending().unwrap();
            // Exactly one parked command moved into the ring. Initialization
            // can occupy the free software slot, but CREATE_BLOB cannot.
            host.lock().unwrap().stall = true;
        }
        let mut initial = None;
        let result = device.create_blob(
            Some(context),
            BlobDescriptor {
                memory: crate::BLOB_MEM_HOST3D,
                flags: 0,
                size: PAGE_SIZE as u64,
                id: 1,
            },
            None,
            &[0; 4],
            &mut initial,
        );
        if queue_full {
            assert_eq!(result, Err(GpuError::Busy));
        } else {
            assert!(result.is_ok());
        }
        let ticket = initial.expect("the accepted initialization must have its own ticket");
        assert_eq!(
            device.completion_status(ticket).unwrap(),
            CompletionStatus::Pending
        );
        {
            let mut host = host.lock().unwrap();
            host.stall = false;
            host.response_budget = None;
            host.process_queue();
        }
        let Completion::Pending(ticket) = ticket else {
            panic!("missing initialization fence")
        };
        device.wait_fence(ticket.get()).unwrap();
        if let Ok(resource) = result {
            release(&mut device, resource);
        } else {
            assert!(
                !host
                    .lock()
                    .unwrap()
                    .commands
                    .contains(&Command::RESOURCE_CREATE_BLOB.0)
            );
        }
    }
}

/// Async submit semantics: `submit` returns a pending fence token, and the
/// completion becomes observable through `completion_status` itself — the
/// query delivers the accumulated batch and pumps, with no service path,
/// IRQ worker or polling loop in between.
///
/// Regression (registration-rollback release): the query used to be a pure
/// level read, so the exclusive rollback wait before `MAIN_GPU` is
/// published — where no service path exists — could never observe its own
/// fenced UNREF complete and always burned its whole budget.
#[test]
fn completion_status_delivers_and_pumps_before_reporting() {
    let host = Arc::new(Mutex::new(Host {
        device_features: 1,
        ..Host::default()
    }));
    let mut device = make_device(&host, frozen_clock);
    let context = device.create_context("submit", 0).unwrap();
    device.ctrl_notify();

    let completion = device.submit(context, &[0u8; 8]).unwrap();
    let Completion::Pending(fence) = completion else {
        panic!("submit must return a pending fence, got {completion:?}")
    };
    // The first query observes the completion by itself: delivery and the
    // completion pump happen inside it.
    assert_eq!(
        device.completion_status(completion).unwrap(),
        render::CompletionStatus::Complete
    );
    assert!(device.fence_completed(fence.get()).unwrap());

    // Ring zero is an explicit timeline, not the ordinary stream. Waiting
    // on each ring submit's own fence forces delivery.
    for ring in [0, 2] {
        let completion = device.submit_ring(context, &[0u8; 8], ring).unwrap();
        let Completion::Pending(fence) = completion else {
            panic!("ring submit must return a pending fence, got {completion:?}");
        };
        device.wait_fence(fence.get()).unwrap();
        assert_eq!(
            device.completion_status(completion).unwrap(),
            render::CompletionStatus::Complete
        );
    }
    assert_eq!(
        host.lock().unwrap().submit_headers.as_slice(),
        &[
            (GPU_FLAG_FENCE, 0),
            (GPU_FLAG_FENCE | GPU_FLAG_INFO_RING_IDX, 0),
            (GPU_FLAG_FENCE | GPU_FLAG_INFO_RING_IDX, 2),
        ]
    );
}

/// D3 reset×async: after the device was reset, every operation — including
/// the fence query the sync_file refresher drives — fails fast with
/// `DeviceLost` instead of touching the unregistered queue.
#[test]
fn lost_device_fails_every_operation_fast() {
    let host = Arc::new(Mutex::new(Host {
        device_features: 1,
        ..Host::default()
    }));
    let mut device = make_device(&host, ticking_clock);
    let context = device.create_context("lost", 0).unwrap();
    device.ctrl_notify();
    let completion = device.submit(context, &[0u8; 8]).unwrap();

    // Lose the device through an unconfirmable teardown drain.
    host.lock().unwrap().stall = true;
    let other = device.create_context("other", 0).unwrap();
    assert_eq!(device.destroy_context(other), Err(GpuError::DeviceLost));

    let Completion::Pending(fence) = completion else {
        panic!("submit must return a pending fence")
    };
    assert_eq!(
        device.create_buffer(
            BufferDescriptor::Image2d {
                width: WIDTH,
                height: HEIGHT,
                stride: WIDTH * 4,
                format: PixelFormat::Xrgb8888,
            },
            test_backing(device.test_dma_scope()),
        ),
        Err(GpuError::DeviceLost)
    );
    assert_eq!(device.submit(context, &[0u8; 8]), Err(GpuError::DeviceLost));
    assert_eq!(device.wait_fence(fence.get()), Err(GpuError::DeviceLost));
    assert_eq!(
        device.fence_completed(fence.get()),
        Err(GpuError::DeviceLost)
    );
    assert_eq!(device.service_pending(), Err(GpuError::DeviceLost));
}

/// A context handle from a lost-and-forgotten table is rejected, not reused.
#[test]
fn stale_context_handle_is_rejected() {
    let host = Arc::new(Mutex::new(Host {
        device_features: 1,
        ..Host::default()
    }));
    let mut device = make_device(&host, frozen_clock);
    let context: ContextHandle = device.create_context("stale", 0).unwrap();
    device.destroy_context(context).unwrap();
    assert_eq!(
        device.submit(context, &[0u8; 8]),
        Err(GpuError::InvalidHandle)
    );
}

#[test]
fn cursor_moves_reuse_the_ring_without_control_traffic() {
    let host = Arc::new(Mutex::new(Host::default()));
    let mut gpu = VirtIoGpu::new(test_device(&host), frozen_clock, true, test_dma).unwrap();
    let ring = host.lock().unwrap().cursor;
    let mut previous = None;
    for index in 0..32u16 {
        let token = gpu
            .cursor_submit(crate::CursorCommand::Move {
                scanout: 0,
                resource: 7.try_into().unwrap(),
                position: [index.into(), -1],
            })
            .unwrap();
        assert_ne!(previous, Some(token));
        previous = Some(token);
        assert_eq!(gpu.cursor_reclaim().unwrap(), None);
        // SAFETY: this synchronous host owns the published descriptor until
        // it advances used.idx. The queue remains live until the reset below.
        unsafe {
            let slot = usize::from(index % 16);
            let avail = ring.available as *const u16;
            assert_eq!(avail.add(1).read_volatile(), index + 1);
            let head = avail.add(2 + slot).read_volatile();
            assert!(head < 16);
            let desc = (ring.descriptors + usize::from(head) * 16) as *const u64;
            let addr = desc.read() as usize;
            assert!((ring.descriptors..=ring.descriptors + PAGE_SIZE - 56).contains(&addr));
            let command = core::slice::from_raw_parts(addr as *const u8, 56);
            assert_eq!(word(command, 0), 0x301);
            assert_eq!(word(command, 28), u32::from(index));
            assert_eq!(word(command, 32), u32::MAX);
            assert_eq!(word(command, 40), 7);
            let used = (ring.used + 4 + slot * 8) as *mut u32;
            used.write(u32::from(head));
            used.add(1).write(0);
            ((ring.used + 2) as *mut u16).write_volatile(index + 1);
        }
        assert_eq!(gpu.cursor_reclaim().unwrap(), Some(token));
    }
    gpu.try_stop().unwrap();
    let host = host.lock().unwrap();
    assert_eq!(host.cursor_kicks, 32);
    assert_eq!(host.cursor.descriptors, 0);
    assert!(host.commands.is_empty());
}
