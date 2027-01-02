//! OS-side graphics ownership and task-context device service.
#![no_std]
#![feature(allocator_ext)]

extern crate alloc;

mod fence;
mod registry;
mod sync;
mod timeline;

pub use fence::{Fence, FenceAllocError, FenceFailure, FenceSignal, FenceWaitError};
pub use registry::{DeviceId, Registry};
pub use timeline::{Timeline, TimelineError, TimelinePoint, TimelineSignal};

mod backing;
mod boot_framebuffer;
mod console;
pub use console::{ConsoleLease, request_console};
mod firmware;
mod native_boot;
pub use firmware::init_firmware_display;
mod session;
mod shared_framebuffer;

use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::{
    cell::Cell,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use ax_driver::display::GraphicsOwner;
use ax_lazyinit::LazyInit;
pub use backing::MappableBacking;
pub use boot_framebuffer::{
    BootPixels, BootWriter, DisplayInfo, boot_framebuffer_info, shared_boot_framebuffer,
    with_boot_framebuffer,
};
use dma_api::DeviceDma;
use irq_framework::IrqId;
use native_boot::BootPath;
pub use rdif_display;
pub use rdif_image;
pub use session::{
    DisplayOperation, DisplayPresentation, DisplayRetirement, DisplaySession, RenderSession,
};
pub use shared_framebuffer::SharedFramebuffer;
use sync::{Mutex, WaitQueue};
pub use virtio_gpu::render;
use virtio_gpu::render::{GpuError, GpuIdentity};

/// Prepared device and its DMA domain supplied by platform discovery.
pub struct GpuRegistration {
    /// Open device owner taken from the platform probe of this controller.
    pub device: Box<dyn GraphicsOwner>,
    /// DMA domain the device reaches memory through; boot framebuffer
    /// allocations are bound to it.
    pub dma: DeviceDma,
    /// Interrupt the platform resolved for this device, absent when it has none.
    pub irq: Option<IrqId>,
}

struct GpuRuntime {
    device: Box<dyn GraphicsOwner>,
    dma: Option<DeviceDma>,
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
    Gpu(
        /// Error reported by the render device.
        #[from]
        GpuError,
    ),
}

impl GpuRuntime {
    fn ensure_running(&self) -> Result<(), GpuError> {
        match self.boot_path {
            // Closing admission does not prove that device DMA has stopped.
            BootPath::Stopping => Err(GpuError::Io),
            BootPath::Stopped => Err(GpuError::DeviceLost),
            _ => Ok(()),
        }
    }
}

struct RegisteredGraphics {
    writing: AtomicBool,
    leased: AtomicBool,
    restore: AtomicBool,
    devices: Registry<RegisteredGpu>,
    boot: DeviceId,
    default_render: Option<DeviceId>,
}

/// One registration, with task-context ownership kept apart from its IRQ endpoint.
pub struct RegisteredGpu {
    control: Mutex<GpuRuntime>,
    irq: Option<IrqId>,
    work_pending: AtomicBool,
    completion_wait: WaitQueue,
    completion_notify: LazyInit<fn()>,
}

static GRAPHICS: LazyInit<RegisteredGraphics> = LazyInit::new();

fn default_display() -> Option<Arc<RegisteredGpu>> {
    let graphics = GRAPHICS.get()?;
    graphics.devices.get(graphics.boot)
}

/// Whether any graphics registration requires task service.
pub fn has_graphics_device() -> bool {
    GRAPHICS.is_inited()
}
static GPU_WORK_NOTIFY: LazyInit<fn()> = LazyInit::new();

/// Selects the boot framebuffer consumer for the current kernel.
#[derive(Clone, Copy)]
pub enum BootDisplay {
    /// Install a native boot framebuffer that only the kernel may access.
    Native,
    /// Provide a framebuffer exported to userspace without exclusive CPU borrows.
    NativeMappable,
    /// Select native transactions without installing a boot framebuffer.
    NativeSession,
}

/// Register platform-discovered devices and select the boot rendering owner.
/// Its framebuffer is separate from the availability of any rendering engine.
pub fn init_gpu(devices: impl IntoIterator<Item = GpuRegistration>, boot_display: BootDisplay) {
    drop(init_gpu_with_frame(devices, boot_display, None));
}

/// Render the first image before binding. A returned writer delays publication
/// of the boot output to clients until its owner has finished all updates.
pub fn init_gpu_with_frame(
    devices: impl IntoIterator<Item = GpuRegistration>,
    boot_display: BootDisplay,
    mut paint: Option<&mut dyn FnMut(&mut BootPixels<'_>)>,
) -> Option<BootWriter> {
    let mut devices = devices.into_iter().peekable();
    let Some(mut registration) = devices.next() else {
        log::warn!("No GPU device found");
        return None;
    };
    if devices.peek().is_some() {
        // The native default is not proof of firmware output identity.
        paint = None;
    }
    let boot_can_render = registration.device.gpu().is_some();
    log::info!(
        "Use graphics device for startup: {}",
        registration.device.name()
    );
    let path = select_boot_path(&mut registration, boot_display, &mut paint);
    let writer = match &path {
        BootPath::Native {
            boot: Some(boot), ..
        } if paint.is_some() => Some(BootWriter {
            retained: false,
            memory: boot.memory.clone(),
            info: boot.info,
        }),
        _ => None,
    };
    let mut registry = Registry::new();
    let boot = register_gpu(&mut registry, registration, path);
    let mut default_render = boot_can_render.then_some(boot);
    for mut registration in devices {
        let can_render = registration.device.gpu().is_some();
        let path = select_boot_path(&mut registration, BootDisplay::NativeSession, &mut None);
        let id = register_gpu(&mut registry, registration, path);
        if can_render && default_render.is_none() {
            default_render = Some(id);
        }
    }
    GRAPHICS.init_once(RegisteredGraphics {
        leased: AtomicBool::new(false),
        restore: AtomicBool::new(false),
        writing: AtomicBool::new(writer.is_some()),
        devices: registry,
        boot,
        default_render,
    });
    writer
}

fn select_boot_path(
    registration: &mut GpuRegistration,
    mode: BootDisplay,
    paint: &mut Option<&mut dyn FnMut(&mut BootPixels<'_>)>,
) -> BootPath {
    let owner = registration.device.as_mut();
    if let Err(error) = owner.select_native_display() {
        log::warn!("native display unavailable: {error}");
        return BootPath::NoOutput;
    }
    let boot = if matches!(mode, BootDisplay::NativeSession) {
        None
    } else {
        let storage = if matches!(mode, BootDisplay::NativeMappable) {
            native_boot::BootStorage::Mappable(&registration.dma)
        } else {
            native_boot::BootStorage::Exclusive
        };
        match native_boot::NativeBoot::create(owner, storage, paint) {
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
    registration: GpuRegistration,
    boot_path: BootPath,
) -> DeviceId {
    register_owner(
        registry,
        registration.device,
        Some(registration.dma),
        registration.irq,
        boot_path,
    )
}

fn register_owner(
    registry: &mut Registry<RegisteredGpu>,
    device: Box<dyn GraphicsOwner>,
    dma: Option<DeviceDma>,
    irq: Option<IrqId>,
    boot_path: BootPath,
) -> DeviceId {
    registry
        .register(RegisteredGpu {
            control: Mutex::new(GpuRuntime {
                device,
                dma,
                boot_path,
            }),
            irq,
            work_pending: AtomicBool::new(false),
            completion_wait: WaitQueue::new(),
            completion_notify: LazyInit::new(),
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

/// Enumerates actual registered owners without holding any device lock
/// while taking another device's lock.
pub fn device_identities() -> Vec<GpuIdentity> {
    registered_gpu_devices()
        .into_iter()
        .map(|(_, identity)| identity)
        .collect()
}

/// Lists the registered owners that expose a rendering engine, each with the
/// identity it advertises.
///
/// The result is empty before initialization. Each device lock is taken only
/// for its own identity query, so no two device locks are held at once.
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
///   `RenderSession` caller) can always take the selected rendering device lock between two checks:
///   progress never depends on the waiter. A woken waiter re-takes the lock
///   and re-checks, so there is no lock-order inversion —
///   [`RegisteredGpu::notify_completions`] runs after releasing the device lock, and the
///   wait queue detects notifications racing with parking.
/// * The condition observes device state through the driver's polling
///   queries (`fence_completed`), which deliver the accumulated batch and
///   pump completions themselves: the probe drives its own progress exactly
///   like an IRQ-driven environment. In a polling-only environment a waiter
///   that reaches the sleep phase depends on another task's access for its
///   wake — known limitation; every shipping configuration has completion
///   IRQs or concurrent pollers.
///
/// `cond` runs once per wake-up under the selected rendering device lock: it must not sleep, must
/// not re-enter this crate, and should only use the device's query methods.
pub(crate) fn wait_gpu_condition(
    owner: Arc<RegisteredGpu>,
    timeout: Duration,
    cond: impl Fn(&mut GpuRuntime) -> Result<bool, GpuError>,
) -> Result<(), GpuError> {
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
    let timed_out = owner.completion_wait.wait_timeout_until(timeout, || {
        match cond(&mut owner.control.lock()) {
            Ok(done) => done,
            Err(error) => {
                cond_failed.set(Some(error));
                true
            }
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

pub(crate) fn service_pending_for_access(owner: &RegisteredGpu, runtime: &mut GpuRuntime) {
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

/// Rebind the boot image after a modeset, or refresh only if it is still active.
pub fn update_boot_scanout(restore: bool) -> Result<(), DisplayError> {
    if GRAPHICS.is_inited() && GRAPHICS.writing.load(Ordering::Acquire) {
        return Err(DisplayError::Busy);
    }
    submit_boot_scanout(restore, rdif_image::Damage::Full)
}

fn submit_boot_scanout(restore: bool, damage: rdif_image::Damage) -> Result<(), DisplayError> {
    submit_scanout(false, restore, damage)
}

fn submit_scanout(
    console: bool,
    restore: bool,
    damage: rdif_image::Damage,
) -> Result<(), DisplayError> {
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
                let (boot, restore) = if console {
                    let console = boot.console.as_ref().ok_or(DisplayError::NotAvailable)?;
                    let restore = GRAPHICS.restore.swap(false, Ordering::AcqRel);
                    (console, restore)
                } else {
                    if restore && GRAPHICS.leased.load(Ordering::Acquire) {
                        return Err(DisplayError::Busy);
                    }
                    (&*boot, restore)
                };
                let Some(request) = boot.transaction(display, restore, damage) else {
                    return Ok(());
                };
                // Selecting the boot image and admitting its refresh happen
                // under the same lock, so a KMS flip cannot change the image
                // between the check and the subsequent command.
                events
                    .submit(&owner, display, request, None)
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
pub(crate) fn service_owner(owner: &RegisteredGpu) -> bool {
    let display = service_native_owner(owner);
    let mut runtime = owner.control.lock();
    let retiring = runtime
        .device
        .gpu()
        .is_some_and(|gpu| gpu.service_retirements());
    let mut reclaimed = false;
    while let Some(resource) = runtime
        .device
        .gpu()
        .and_then(|gpu| gpu.take_reclaimed_resource())
    {
        reclaimed = true;
        // Dropping an imported backing can release another graphics object.
        drop(runtime);
        drop(resource);
        runtime = owner.control.lock();
    }
    drop(runtime);
    if display.is_some() || retiring || reclaimed {
        owner.notify_completions();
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
    for (_, owner) in GRAPHICS.devices.iter() {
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
            Ok(true) => owner.notify_completions(),
            Err(error) => {
                owner.notify_completions();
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
        .filter_map(|(_, owner)| Some((owner.irq?, owner)))
        .collect()
}

impl RegisteredGpu {
    // Called only after releasing the device lock.
    fn notify_completions(&self) {
        self.completion_wait.notify_all();
        if let Some(notify) = self.completion_notify.get() {
            notify();
        }
    }

    /// Called in task context after the platform enabled this device's IRQ action.
    pub fn enable_irq_source(&self) {
        let mut runtime = self.control.lock();
        if runtime.ensure_running().is_ok() {
            runtime.device.enable_irq_source();
        }
    }

    /// Transfers the destructive interrupt reader to a non-reentrant action.
    /// Only setup takes the task lock. The action owns its endpoint and never
    /// accesses queue memory, even when the owner is stopping the device.
    pub fn take_irq_action(self: &Arc<Self>) -> Option<impl FnMut() -> bool + Send + 'static> {
        let mut endpoint = self.control.lock().device.take_irq_endpoint()?;
        let owner = Arc::clone(self);
        Some(move || {
            let event = endpoint.handle_irq();
            if event.work_pending {
                owner.work_pending.store(true, Ordering::Release);
                if GPU_WORK_NOTIFY.is_inited() {
                    (*GPU_WORK_NOTIFY)();
                }
            }
            event.handled
        })
    }
}
