//! OS-side graphics ownership and task-context device service.
#![no_std]
#![feature(allocator_ext)]

extern crate alloc;

mod fence;
mod registry;
mod timeline;

pub use fence::{Fence, FenceAllocError, FenceFailure, FenceSignal, FenceWaitError};
pub use registry::{DeviceId, Registry};
pub use timeline::{Timeline, TimelineError, TimelinePoint, TimelineSignal};

mod backing;
mod boot_framebuffer;
mod native_boot;
mod session;
mod shared_framebuffer;

use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::{
    cell::Cell,
    num::NonZeroUsize,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use ax_driver::display::GraphicsOwner;
use ax_lazyinit::LazyInit;
use ax_task::sync::{Mutex, WaitQueue};
use backing::DmaFramebuffer;
pub use boot_framebuffer::{
    DisplayInfo, boot_framebuffer_info, shared_boot_framebuffer, with_boot_framebuffer,
};
use dma_api::DeviceDma;
use irq_framework::IrqId;
use native_boot::BootPath;
pub use rdif_display;
pub use rdif_image;
pub use session::{DisplayOperation, DisplayPresentation, DisplayRetirement, DisplaySession};
pub use shared_framebuffer::SharedFramebuffer;
pub use virtio_gpu::render;
use virtio_gpu::render::{
    Backing, Completion, CompletionStatus, GpuCapabilities, GpuError, GpuIdentity, GpuIrqEndpoint,
    PixelFormat, RenderDevice,
};

/// Prepared device and its DMA domain supplied by platform discovery.
pub struct GpuRegistration {
    pub device: Box<dyn GraphicsOwner>,
    pub dma: DeviceDma,
    pub irq: Option<IrqId>,
}

struct GpuRuntime {
    device: Box<dyn GraphicsOwner>,
    dma: DeviceDma,
    boot_path: BootPath,
}

/// Failures exposed by the boot framebuffer API.
#[derive(thiserror::Error, Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayError {
    /// No connected boot framebuffer.
    #[error("display is not available")]
    NotAvailable,
    /// The display worker has not started.
    #[error("display is not ready")]
    NotReady,
    /// The memory or image layout is not supported.
    #[error("unsupported framebuffer operation")]
    Unsupported,
    /// The framebuffer geometry is invalid.
    #[error("invalid framebuffer state")]
    InvalidState,
    /// A conflicting operation is in flight.
    #[error("framebuffer is busy")]
    Busy,
    /// The device failed to service an operation.
    #[error("display I/O failed")]
    Io,
    /// The render device failed.
    #[error(transparent)]
    Gpu(#[from] GpuError),
}

impl GpuRuntime {
    fn ensure_running(&self) -> Result<(), GpuError> {
        match self.boot_path {
            BootPath::Stopping | BootPath::Stopped => Err(GpuError::DeviceLost),
            _ => Ok(()),
        }
    }
}

/// OS mapping information for an allocation from the registered GPU's DMA
/// domain. `physical` names CPU physical pages; the RDIF backing's segments
/// may instead contain translated device addresses.
pub struct MappableBacking {
    backing: Arc<DmaFramebuffer>,
    physical: ax_memory_addr::PhysAddrRange,
}

impl MappableBacking {
    fn new(backing: Arc<DmaFramebuffer>) -> Self {
        let physical = backing.physical_range();
        Self { backing, physical }
    }

    /// Share the DMA allocation with a device resource. A caller that
    /// submitted a device-to-guest write waits for its completion before
    /// requesting CPU access to these bytes.
    pub fn backing(&self) -> Arc<dyn Backing> {
        self.backing.clone()
    }

    pub fn physical(&self) -> ax_memory_addr::PhysAddrRange {
        self.physical
    }

    /// Copies bytes from a CPU-mappable backing under the GPU control lock.
    /// A prior device write must have reached its completion token first.
    pub fn read_at(&self, output: &mut [u8], offset: usize) -> Result<usize, GpuError> {
        with_gpu(|_| self.backing.read_at(output, offset))
    }

    /// Copies bytes to a CPU-mappable backing under the GPU control lock.
    /// It may race with userspace's own mmap writes, as framebuffer writes do.
    pub fn write_at(&self, input: &[u8], offset: usize) -> Result<usize, GpuError> {
        with_gpu(|_| self.backing.write_at(input, offset))?
    }
}

struct RegisteredGraphics {
    devices: Registry<RegisteredGpu>,
    boot: DeviceId,
    default_render: Option<DeviceId>,
}

/// One registration, with task-context ownership kept apart from its IRQ endpoint.
pub struct RegisteredGpu {
    control: Mutex<GpuRuntime>,
    irq: Option<IrqId>,
    endpoint: Option<Box<dyn GpuIrqEndpoint>>,
    work_pending: AtomicBool,
}

static GRAPHICS: LazyInit<RegisteredGraphics> = LazyInit::new();

fn default_render() -> Option<Arc<RegisteredGpu>> {
    let graphics = GRAPHICS.get()?;
    graphics.devices.get(graphics.default_render?)
}

fn default_display() -> Option<Arc<RegisteredGpu>> {
    let graphics = GRAPHICS.get()?;
    graphics.devices.get(graphics.boot)
}

/// Whether any graphics registration requires task service.
pub fn has_graphics_device() -> bool {
    GRAPHICS.is_inited()
}
static GPU_WORK_NOTIFY: LazyInit<fn()> = LazyInit::new();
static GPU_COMPLETION_NOTIFY: LazyInit<fn()> = LazyInit::new();

/// Task-context waiters for GPU completion progress, woken by
/// [`notify_completions`] after every completion pump. Waiters re-check
/// their condition under the default rendering device lock on every wake; see
/// [`wait_gpu_condition`].
static GPU_WAIT_QUEUE: WaitQueue = WaitQueue::new();

/// Selects the boot framebuffer consumer for the current kernel.
#[derive(Clone, Copy)]
pub enum BootDisplay {
    Native,
    /// Provide a framebuffer exported to userspace without exclusive CPU borrows.
    NativeMappable,
    /// Select native transactions without installing a boot framebuffer.
    NativeSession,
}

/// Register platform-discovered devices and select the boot rendering owner.
/// Its framebuffer is separate from the availability of any rendering engine.
pub fn init_gpu(devices: impl IntoIterator<Item = GpuRegistration>, boot_display: BootDisplay) {
    let mut devices = devices.into_iter();
    let Some(mut registration) = devices.next() else {
        log::warn!("No GPU device found");
        return;
    };
    let boot_can_render = registration.device.gpu().is_some();
    log::info!(
        "Use graphics device for startup: {}",
        registration.device.name()
    );
    let path = select_boot_path(&mut registration, boot_display);
    let mut registry = Registry::new();
    let boot = register_gpu(&mut registry, registration, path);
    let mut default_render = boot_can_render.then_some(boot);
    for mut registration in devices {
        let can_render = registration.device.gpu().is_some();
        let path = select_boot_path(&mut registration, BootDisplay::NativeSession);
        let id = register_gpu(&mut registry, registration, path);
        if can_render && default_render.is_none() {
            default_render = Some(id);
        }
    }
    GRAPHICS.init_once(RegisteredGraphics {
        devices: registry,
        boot,
        default_render,
    });
}

fn select_boot_path(registration: &mut GpuRegistration, mode: BootDisplay) -> BootPath {
    let owner = registration.device.as_mut();
    if let Err(error) = owner.select_native_display() {
        log::warn!("native display unavailable: {error}");
        return BootPath::NoOutput;
    }
    let boot = if matches!(mode, BootDisplay::NativeSession) {
        None
    } else {
        let shared = matches!(mode, BootDisplay::NativeMappable).then_some(&registration.dma);
        match native_boot::NativeBoot::create(owner, shared) {
            Ok(boot) => Some(Box::new(boot)),
            Err(DisplayError::NotAvailable) => None,
            Err(error) => {
                log::warn!("native boot display initialization failed: {error}");
                owner.request_native_display_stop();
                return BootPath::Stopping;
            }
        }
    };
    BootPath::Native {
        boot,
        events: session::SessionEvents::default(),
    }
}

fn register_gpu(
    registry: &mut Registry<RegisteredGpu>,
    mut registration: GpuRegistration,
    boot_path: BootPath,
) -> DeviceId {
    let endpoint = registration.device.take_irq_endpoint();
    registry
        .register(RegisteredGpu {
            control: Mutex::new(GpuRuntime {
                device: registration.device,
                dma: registration.dma,
                boot_path,
            }),
            irq: registration.irq,
            endpoint,
            work_pending: AtomicBool::new(false),
        })
        .unwrap_or_else(|_| panic!("could not reserve a graphics registry entry"))
}

/// Whether a GPU was registered, including a headless rendering device.
pub fn has_gpu() -> bool {
    GRAPHICS
        .get()
        .is_some_and(|owner| owner.default_render.is_some())
}

/// Identity of the selected rendering registration, without opening an
/// unrelated display device or relying on enumeration order.
pub fn default_render_id() -> Option<DeviceId> {
    GRAPHICS.get()?.default_render
}

/// Identity of the boot display registration, if one was registered.
///
/// Display consumers open the boot owner through
/// [`DisplaySession::open`] with this identity; the runtime never re-selects
/// the display generation for them.
pub fn boot_display_id() -> Option<DeviceId> {
    GRAPHICS.get().map(|graphics| graphics.boot)
}

/// Whether the active GPU exposes a display controller with output slots.
/// A boot framebuffer is optional and does not determine KMS capability.
pub fn has_display_controller() -> bool {
    let Some(owner) = default_display() else {
        return false;
    };
    let mut runtime = owner.control.lock();
    if let BootPath::Native { events, .. } = &runtime.boot_path {
        return !events.lost
            && runtime
                .device
                .native_display()
                .is_some_and(|display| !display.topology().outputs.is_empty());
    }
    false
}

/// Enumerates actual registered owners without holding any device lock
/// while taking another device's lock.
pub fn device_identities() -> Vec<GpuIdentity> {
    registered_gpu_devices()
        .into_iter()
        .map(|(_, identity)| identity)
        .collect()
}

pub fn registered_gpu_devices() -> Vec<(DeviceId, GpuIdentity)> {
    if !GRAPHICS.is_inited() {
        return Vec::new();
    }
    GRAPHICS
        .devices
        .iter()
        .filter_map(|(id, device)| {
            let identity = device.control.lock().device.gpu()?.identity();
            Some((id, identity))
        })
        .collect()
}

/// Identity of the default rendering device.
pub fn identity() -> Option<GpuIdentity> {
    default_render().and_then(|device| Some(device.control.lock().device.gpu()?.identity()))
}

/// Negotiated capabilities of the default rendering device.
pub fn capabilities() -> Option<GpuCapabilities> {
    default_render().and_then(|device| Some(device.control.lock().device.gpu()?.capabilities()))
}

/// Accesses a selected GPU in task context. Deferred service only advances
/// that device. The callback must not re-enter its owner or retain a borrow.
pub fn with_registered_gpu<R>(
    id: DeviceId,
    access: impl FnOnce(&mut dyn RenderDevice) -> R,
) -> Result<R, GpuError> {
    if !GRAPHICS.is_inited() {
        return Err(GpuError::NotAvailable);
    }
    let device = GRAPHICS.devices.get(id).ok_or(GpuError::NotAvailable)?;
    if Some(id) == GRAPHICS.default_render {
        return with_gpu(access);
    }
    let mut runtime = device.control.lock();
    runtime.ensure_running()?;
    // Explicit legacy accesses can drive render completions for a device
    // with no platform IRQ. The native worker owns display events.
    let is_native = matches!(runtime.boot_path, BootPath::Native { .. });
    if is_native {
        service_pending(&device, &mut runtime)?;
    }
    let gpu = runtime.device.gpu().ok_or(GpuError::NotAvailable)?;
    if !is_native {
        gpu.service_pending()?;
    }
    let result = access(gpu);
    let drive_display = runtime.device.native_display_work_pending();
    drop(runtime);
    if drive_display && GPU_WORK_NOTIFY.is_inited() {
        session::kick_worker(&device);
    }
    Ok(result)
}

/// Allocates a CPU-mappable buffer in the active GPU's DMA domain.
/// Its ownership can be shared with a GPU resource or a userspace mapping.
pub fn allocate_backing(len: NonZeroUsize) -> Result<Arc<dyn Backing>, GpuError> {
    Ok(allocate_mappable_backing(len)?.backing())
}

/// Allocates a DMA backing and retains its CPU physical mapping for mmap.
pub fn allocate_mappable_backing(len: NonZeroUsize) -> Result<Arc<MappableBacking>, GpuError> {
    if !has_gpu() {
        return Err(GpuError::NotAvailable);
    }
    let owner = default_render().expect("default graphics owner is registered");
    let runtime = owner.control.lock();
    runtime.ensure_running()?;
    let backing = Arc::new(DmaFramebuffer::allocate(&runtime.dma, len)?);
    Ok(Arc::new(MappableBacking::new(backing)))
}

/// Accesses GPU resources under the default rendering device lock.
/// The closure must not recursively enter `ax-graphics` or retain device borrows.
pub fn with_gpu<R>(access: impl FnOnce(&mut dyn RenderDevice) -> R) -> Result<R, GpuError> {
    if !has_gpu() {
        return Err(GpuError::NotAvailable);
    }
    let owner = default_render().expect("default graphics owner is registered");
    let mut runtime = owner.control.lock();
    let result = service_pending(&owner, &mut runtime).and_then(|_| {
        runtime
            .device
            .gpu()
            .map(access)
            .ok_or(GpuError::NotAvailable)
    });
    let drive_display = runtime.device.native_display_work_pending();
    drop(runtime);
    if drive_display && GPU_WORK_NOTIFY.is_inited() {
        // Rendering cleanup can publish a native owner job without producing
        // an immediate interrupt. Arm the worker before waiting on a result.
        session::kick_worker(&owner);
    }
    // The access may have pumped completions through its own queries
    // (`fence_completed` and friends deliver and pump), which the
    // IRQ-worker-only notify would miss in a polling environment — a
    // sleeping waiter cannot self-pump, so it would ride its deadline.
    // Wake here too; near-free when nobody waits.
    notify_completions();
    result
}

/// Close a render handle and transfer its backing and BAR lease to the
/// worker. Rejected requests keep their owners until a retry or confirmed stop.
///
/// # Safety
/// The handle must be live on the default rendering device. The caller must
/// have retired all uses and must transfer the actual reservation of any
/// mapped blob, as required by [`RenderDevice::release_buffer`].
pub unsafe fn retire_buffer(mut request: render::ResourceTeardownRequest) {
    let owner = default_render().expect("a published buffer retains its graphics registration");
    loop {
        let mut runtime = owner.control.lock();
        let device = &mut runtime.device;
        let gpu = device.gpu().expect("registered render device");
        // SAFETY: The caller owns the final use. Every retry below carries
        // the original request, and only a rejection permits another attempt.
        match unsafe { gpu.release_buffer(request) } {
            Ok(()) => {
                drop(runtime);
                if GPU_WORK_NOTIFY.is_inited() {
                    session::kick_worker(&owner);
                } else {
                    // Registration rollback can run before the task worker.
                    while service_owner(&owner) {
                        GPU_WAIT_QUEUE.wait_timeout(Duration::from_millis(1));
                    }
                }
                return;
            }
            Err((error, rejected)) => {
                request = rejected;
                if !matches!(error, GpuError::Busy | GpuError::OutOfMemory) {
                    device.request_native_display_stop();
                    if device.try_stop_dma() {
                        return;
                    }
                }
            }
        }
        drop(runtime);
        // Keep the worker available for a full queue even if this final
        // reference was itself dropped by the completion worker.
        service_owner(&owner);
        GPU_WAIT_QUEUE.wait_timeout(Duration::from_millis(1));
    }
}

/// Allows resource teardown while deferred device work reports an error.
/// Callers must only complete or release resources, never start new work.
pub fn with_gpu_for_cleanup<R>(
    access: impl FnOnce(&mut dyn RenderDevice) -> R,
) -> Result<R, GpuError> {
    if !has_gpu() {
        return Err(GpuError::NotAvailable);
    }
    let owner = default_render().expect("default graphics owner is registered");
    let mut runtime = owner.control.lock();
    runtime.ensure_running()?;
    service_pending_for_access(&owner, &mut runtime);
    let result = runtime
        .device
        .gpu()
        .map(access)
        .ok_or(GpuError::NotAvailable);
    let drive_display = runtime.device.native_display_work_pending();
    drop(runtime);
    if drive_display && GPU_WORK_NOTIFY.is_inited() {
        // Rendering cleanup can publish a native owner job without producing
        // an immediate interrupt. Arm the worker before waiting on a result.
        session::kick_worker(&owner);
    }
    notify_completions();
    result
}

/// How long a lock-free GPU completion wait trusts the host before reporting
/// [`GpuError::TimedOut`] — the same bound the driver applies to its own
/// in-lock spins (`WAIT_TIMEOUT_NS`).
pub const GPU_WAIT_TIMEOUT: Duration = Duration::from_secs(5);

/// Probe rounds before sleeping: the virtual device services the virtqueue
/// kick synchronously inside the MMIO write and the observed fence latency
/// of this stack spans from the idle low hundreds of microseconds up to
/// tens of milliseconds when the host is backlogged with earlier batches —
/// a per-frame wait that outlives the probe budget pays one sleep-wake hop,
/// which showed up as -40..-80% on the heaviest glmark2 scenes at a 4096
/// budget. Each probe re-takes and drops the lock, so producers and the IRQ
/// worker interleave freely; the bound only matters on a genuinely stalled
/// host, which falls through to the sleep after a bounded burn.
const WAIT_PROBE_ROUNDS: usize = 32768;

/// Waits for `cond` to hold on the GPU runtime, sleeping outside the device
/// lock — the stack's `wait_event` equivalent, with a bounded adaptive
/// probe in front.
///
/// Timeout semantics: `timeout` bounds the *sleep* phase (measured from the
/// moment the sleep starts). The probe phase in front of it is bounded
/// separately, by the fixed [`WAIT_PROBE_ROUNDS`] round budget, so the
/// caller's worst-case wait is *probe burn + timeout*; with short timeouts
/// the probe budget can dominate. Every in-tree caller passes
/// [`GPU_WAIT_TIMEOUT`], against which the probe burn is noise.
///
/// Three correctness arguments carry the whole design:
///
/// * The probe phase self-pumps under per-round locking, so progress that
///   is already observable resolves without any wake chain; the budget
///   cannot wedge a producer because every round releases the lock.
/// * The waiter sleeps only after the condition was checked under and the
///   lock has been released, so the completion pump (the IRQ worker or any
///   `with_gpu` caller) can always take the default rendering device lock between two checks:
///   progress never depends on the waiter. A woken waiter re-takes the lock
///   and re-checks, so there is no lock-order inversion —
///   [`notify_completions`] runs after releasing the device lock, and the
///   wait queue detects notifications racing with parking.
/// * The condition observes device state through the driver's polling
///   queries (`fence_completed`), which deliver the accumulated batch and
///   pump completions themselves: the probe drives its own progress exactly
///   like an IRQ-driven environment. In a polling-only environment a waiter
///   that reaches the sleep phase depends on another task's access for its
///   wake — known limitation; every shipping configuration has completion
///   IRQs or concurrent pollers.
///
/// `cond` runs once per wake-up under the default rendering device lock: it must not sleep, must
/// not re-enter this crate, and should only use the device's query methods.
fn wait_gpu_condition(
    timeout: Duration,
    cond: impl Fn(&mut GpuRuntime) -> Result<bool, GpuError>,
) -> Result<(), GpuError> {
    let owner = default_render().ok_or(GpuError::NotAvailable)?;
    let cond = |runtime: &mut GpuRuntime| {
        runtime.ensure_running()?;
        cond(runtime)
    };
    for _ in 0..WAIT_PROBE_ROUNDS {
        // The query pumps its own queue. Leave the pending IRQ flag for the
        // worker, so a concurrent query does not steal another waiter's wake.
        match cond(&mut owner.control.lock()) {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(error) => return Err(error),
        }
    }
    let cond_failed: Cell<Option<GpuError>> = Cell::new(None);
    let timed_out =
        GPU_WAIT_QUEUE.wait_timeout_until(timeout, || match cond(&mut owner.control.lock()) {
            Ok(done) => done,
            Err(error) => {
                cond_failed.set(Some(error));
                true
            }
        });
    if let Some(error) = cond_failed.take() {
        return Err(error);
    }
    if timed_out {
        log::warn!(
            "ax-graphics: completion wait timed out after {timeout:?} (waiter retried or gave up)"
        );
        return Err(GpuError::TimedOut);
    }
    Ok(())
}

/// Waits, outside the device control lock, for the virgl fence `fence` and
/// everything submitted before it to complete. The virgl-scoped counterpart
/// of [`wait_completion`]: a submit fence only exists on a 3D device, so the
/// query goes through [`VirtGpuRender::fence_completed`]. Task context only. A
/// stalled host returns [`GpuError::TimedOut`] and stays usable; the caller
/// may retry.
///
/// `timeout` bounds the sleep phase; the probe phase in front of it is a
/// separate fixed budget (see `wait_gpu_condition`), so the worst case is
/// probe burn + `timeout`.
pub fn virgl_wait_fence(fence: u64, timeout: Duration) -> Result<(), GpuError> {
    wait_gpu_condition(timeout, |runtime| {
        match runtime.device.gpu().ok_or(GpuError::NotAvailable)?.render() {
            Some(virgl) => virgl.fence_completed(fence),
            None => Err(GpuError::Unsupported),
        }
    })
}

/// Waits, outside the device control lock, for a fenced fire-and-forget
/// completion (`submit`, `transfer_from_host`, `release_buffer`) to be
/// observed. Capability-independent: the fenced command completes on the
/// control queue like every other one, so this works on a plain 2D device
/// without virgl just as on a 3D one. A stalled host returns
/// [`GpuError::TimedOut`] and stays usable; the caller may retry. The
/// virgl-scoped counterpart for a raw submit fence is [`virgl_wait_fence`].
///
/// `timeout` bounds the sleep phase; the probe phase in front of it is a
/// separate fixed budget (see `wait_gpu_condition`), so the worst case is
/// probe burn + `timeout`.
pub fn wait_completion(completion: Completion, timeout: Duration) -> Result<(), GpuError> {
    match completion {
        Completion::Complete => Ok(()),
        Completion::Pending(fence) => wait_gpu_condition(timeout, |runtime| {
            Ok(matches!(
                runtime
                    .device
                    .gpu()
                    .ok_or(GpuError::NotAvailable)?
                    .completion_status(Completion::Pending(fence))?,
                CompletionStatus::Complete
            ))
        }),
    }
}

fn service_pending_for_access(owner: &RegisteredGpu, runtime: &mut GpuRuntime) {
    // A display event query may fail while resource cleanup still needs the
    // device. Keep the event pending for the IRQ worker without blocking access.
    if let Err(error) = service_pending(owner, runtime) {
        log::debug!("GPU event service deferred: {error}");
    }
}

fn service_pending(owner: &RegisteredGpu, runtime: &mut GpuRuntime) -> Result<bool, GpuError> {
    if let BootPath::Native { events, .. } = &runtime.boot_path {
        // Native display service owns IRQ drainage and publishes typed results.
        return if events.lost {
            Err(GpuError::DeviceLost)
        } else {
            Ok(false)
        };
    }
    let pending = owner.work_pending.swap(false, Ordering::AcqRel);
    runtime.ensure_running()?;
    if !pending {
        return Ok(false);
    }
    let Some(gpu) = runtime.device.gpu() else {
        return Ok(false);
    };
    if let Err(error) = gpu.service_pending() {
        if error != GpuError::DeviceLost {
            owner.work_pending.store(true, Ordering::Release);
        }
        return Err(error);
    }
    Ok(true)
}

/// Installs a task worker notification after the scheduler is online.
/// The callback must be safe in hard IRQ context and must not take the GPU lock.
pub fn set_irq_work_notifier(notify: fn()) {
    GPU_WORK_NOTIFY.init_once(notify);
}

/// Installs the completion notifier (once, after the scheduler is online).
/// It runs in task context after default-device completion progress. The
/// callback does not run under the device control lock.
pub fn set_completion_notifier(notify: fn()) {
    GPU_COMPLETION_NOTIFY.init_once(notify);
}

fn notify_completions() {
    GPU_WAIT_QUEUE.notify_all();
    if GPU_COMPLETION_NOTIFY.is_inited() {
        (*GPU_COMPLETION_NOTIFY)();
    }
}

/// Rebind the boot image after a modeset, or refresh only if it is still active.
pub fn update_boot_scanout(restore: bool) -> Result<(), DisplayError> {
    let owner = default_display().ok_or(DisplayError::NotAvailable)?;
    let operation = {
        let mut runtime = owner.control.lock();
        match &mut *runtime {
            GpuRuntime {
                boot_path:
                    BootPath::Native {
                        boot: Some(boot),
                        events,
                    },
                device,
                ..
            } => {
                if !GPU_WORK_NOTIFY.is_inited() {
                    return Err(DisplayError::NotReady);
                }
                if events.lost {
                    return Err(DisplayError::Io);
                }
                let Some(display) = device.native_display() else {
                    return Err(DisplayError::NotAvailable);
                };
                let Some(request) = boot.transaction(display, restore) else {
                    return Ok(());
                };
                // Selecting the boot image and admitting its refresh happen
                // under the same lock, so a KMS flip cannot change the image
                // between the check and the subsequent command.
                events
                    .submit(display, request, None)
                    .map_err(native_boot::rejection)
            }
            _ => Err(DisplayError::NotAvailable),
        }
    };
    session::kick_worker(&owner);
    operation.and_then(|operation| {
        operation
            .wait(GPU_WAIT_TIMEOUT)
            .ok_or_else(|| DisplayError::from(GpuError::TimedOut))?
            .map(|_| ())
            .map_err(native_boot::display_error)
    })
}

/// Services native display completions. Pending operations and unconfirmed
/// reset both need timer progress even when no device IRQ is delivered.
pub fn service_native_display() -> bool {
    let Some(graphics) = GRAPHICS.get() else {
        return false;
    };
    let mut timer_needed = false;
    for (_, owner) in graphics.devices.iter() {
        timer_needed |= service_owner(&owner);
    }
    timer_needed
}

// A synchronous close must make progress on its own device even if another
// device has pending work or is waiting indefinitely for reset confirmation.
fn service_owner(owner: &RegisteredGpu) -> bool {
    let display = service_native_owner(owner);
    let mut runtime = owner.control.lock();
    let retiring = runtime
        .device
        .gpu()
        .is_some_and(|gpu| gpu.service_retirements());
    while let Some(resource) = runtime
        .device
        .gpu()
        .and_then(|gpu| gpu.take_reclaimed_resource())
    {
        // Dropping an imported backing can release another graphics object.
        drop(runtime);
        drop(resource);
        runtime = owner.control.lock();
    }
    drop(runtime);
    if display.is_some() {
        notify_completions();
    }
    retiring || display.unwrap_or(false)
}

/// Returns `None` when no native owner work ran, or whether service needs a
/// timer for accepted work or reset readback. Waiters are notified by the
/// caller after the lock has been released.
fn service_native_owner(owner: &RegisteredGpu) -> Option<bool> {
    use rdif_display::transaction::{DisplayEvent, DisplayEventSink};

    struct FailedBootstrap;
    impl DisplayEventSink for FailedBootstrap {
        fn publish(&mut self, _: DisplayEvent) {
            // The exclusive boot call already delivered an error. There are
            // no published image/commit handles to notify.
        }
    }

    {
        let mut runtime = owner.control.lock();
        let GpuRuntime {
            boot_path, device, ..
        } = &mut *runtime;
        match boot_path {
            BootPath::Native { events, .. } => {
                let irq = owner.work_pending.swap(false, Ordering::AcqRel);
                let needs_service = events.pending()
                    || device.native_display_work_pending()
                    || (events.lost && !device.native_display_stopped());
                if !irq && !needs_service {
                    return None;
                }
                let was_lost = events.lost;
                if let Some(display) = device.native_display()
                    && display.service(events).is_err()
                {
                    events.lost = true;
                }
                if events.lost && !was_lost {
                    device.request_native_display_stop();
                }
                Some(
                    events.pending()
                        || device.native_display_work_pending()
                        || (events.lost && !device.native_display_stopped()),
                )
            }
            BootPath::Stopping => {
                owner.work_pending.swap(false, Ordering::AcqRel);
                if let Some(display) = device.native_display() {
                    let _ = display.service(&mut FailedBootstrap);
                }
                if device.native_display_stopped() {
                    *boot_path = BootPath::Stopped;
                }
                Some(matches!(boot_path, BootPath::Stopping))
            }
            _ => None,
        }
    }
}

/// Advances only registrations whose hard IRQ recorded pending work.
pub fn service_irq_work() -> Result<(), GpuError> {
    if !GRAPHICS.is_inited() {
        return Ok(());
    }
    let mut first_error = None;
    for (id, owner) in GRAPHICS.devices.iter() {
        if !owner.work_pending.load(Ordering::Acquire) {
            continue;
        }
        let result = {
            let mut runtime = owner.control.lock();
            if matches!(
                runtime.boot_path,
                BootPath::Native { .. } | BootPath::Stopping | BootPath::Stopped
            ) {
                continue;
            }
            if runtime.ensure_running().is_err() {
                owner.work_pending.swap(false, Ordering::AcqRel);
                continue;
            }
            service_pending(&owner, &mut runtime)
        };
        match result {
            Ok(true) if Some(id) == GRAPHICS.default_render => notify_completions(),
            Err(error) => {
                if Some(id) == GRAPHICS.default_render {
                    notify_completions();
                }
                first_error.get_or_insert(error);
            }
            _ => {}
        }
    }
    first_error.map_or(Ok(()), Err)
}

/// Return stable references so the platform IRQ callback never performs
/// registry lookups or takes the device task lock.
pub fn irq_sources() -> Vec<(IrqId, Arc<RegisteredGpu>)> {
    if !GRAPHICS.is_inited() {
        return Vec::new();
    }
    GRAPHICS
        .devices
        .iter()
        .filter_map(|(_, owner)| {
            let irq = owner.irq?;
            owner.endpoint.as_ref()?;
            Some((irq, owner))
        })
        .collect()
}

impl RegisteredGpu {
    /// Called in task context after the platform enabled this device's IRQ action.
    pub fn enable_irq_source(&self) {
        let mut runtime = self.control.lock();
        if runtime.ensure_running().is_ok() {
            runtime.device.enable_irq_source();
        }
    }

    /// Hard IRQ entry: acknowledges only this source and wakes deferred work.
    pub fn handle_irq(&self) -> bool {
        let Some(endpoint) = self.endpoint.as_ref() else {
            return false;
        };
        let event = endpoint.handle_irq();
        if event.work_pending {
            self.work_pending.store(true, Ordering::Release);
            if GPU_WORK_NOTIFY.is_inited() {
                (*GPU_WORK_NOTIFY)();
            }
        }
        event.handled
    }
}
