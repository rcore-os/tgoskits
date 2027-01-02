//! Native display operations and observations over one registered owner.
//!
//! The device lock serializes admission, registration of the result slots
//! and event draining. Publication uses one-shot cells; the worker wakes
//! waiters after releasing the device lock.

use alloc::{
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{num::NonZeroUsize, sync::atomic::Ordering, time::Duration};

use ax_lazyinit::OnceLock;
use rdif_display::transaction::{
    CommitId, DisplayController, DisplayError, DisplayEvent, DisplayEventSink, DisplayImageId,
    DisplayState, DisplayTopology, DisplayTransaction, ImageCandidate, ImageLayout, ImageUseId,
    LayerConfig, LayerId, OperationId, PipelineId, PresentationCapability, PresentationInfo,
    Submission, SubmitError,
};
use virtio_gpu::render::{
    BufferHandle, Completion, CompletionStatus, GpuCapabilities, GpuError, GpuIdentity,
    RenderDevice,
};

use super::{
    DeviceId, GPU_WORK_NOTIFY, GRAPHICS, MappableBacking, RegisteredGpu, native_boot::BootPath,
    render, service_owner, service_pending_for_access, wait_gpu_condition,
};

/// A rendering session pinned to one registered GPU owner and generation.
/// Every operation holds this owner; no method consults the default device.
#[derive(Clone)]
pub struct RenderSession {
    id: DeviceId,
    owner: Arc<RegisteredGpu>,
}

impl RenderSession {
    pub fn open(id: DeviceId) -> Result<Self, GpuError> {
        if !GRAPHICS.is_inited() {
            return Err(GpuError::NotAvailable);
        }
        let owner = GRAPHICS.devices.get(id).ok_or(GpuError::NotAvailable)?;
        {
            let mut runtime = owner.control.lock();
            runtime.ensure_running()?;
            if runtime.device.gpu().is_none() {
                return Err(GpuError::NotAvailable);
            }
        }
        Ok(Self { id, owner })
    }

    pub fn device_id(&self) -> DeviceId {
        self.id
    }

    pub fn identity(&self) -> Result<GpuIdentity, GpuError> {
        let mut runtime = self.owner.control.lock();
        runtime.ensure_running()?;
        runtime
            .device
            .gpu()
            .map(|gpu| gpu.identity())
            .ok_or(GpuError::NotAvailable)
    }

    pub fn capabilities(&self) -> Result<GpuCapabilities, GpuError> {
        let mut runtime = self.owner.control.lock();
        runtime.ensure_running()?;
        runtime
            .device
            .gpu()
            .map(|gpu| gpu.capabilities())
            .ok_or(GpuError::NotAvailable)
    }

    pub fn dma(&self) -> Result<dma_api::DeviceDma, GpuError> {
        let runtime = self.owner.control.lock();
        runtime.ensure_running()?;
        runtime.dma.clone().ok_or(GpuError::NotAvailable)
    }

    pub fn allocate_mappable_backing(
        &self,
        len: NonZeroUsize,
    ) -> Result<Arc<MappableBacking>, GpuError> {
        let dma = self.dma()?;
        MappableBacking::allocate(&dma, len)
    }

    /// Installs the registration's task-context notification callback once.
    /// It is invoked after completion progress, outside the device lock.
    pub fn set_completion_notifier(&self, notify: fn()) {
        self.owner.completion_notify.init_once(notify);
    }

    pub fn with_device<R>(
        &self,
        access: impl FnOnce(&mut dyn RenderDevice) -> R,
    ) -> Result<R, GpuError> {
        let result = self.access(access);
        self.owner.notify_completions();
        result
    }

    /// Polls a token on this registration without requeuing its completion
    /// notifier. The completion worker uses this method to check its own work.
    pub fn completion_status(&self, completion: Completion) -> Result<CompletionStatus, GpuError> {
        let result = {
            let mut runtime = self.owner.control.lock();
            match runtime.boot_path {
                // Closing admission is not a completion or DMA stop proof.
                BootPath::Stopping => Ok(CompletionStatus::Pending),
                BootPath::Stopped => Err(GpuError::DeviceLost),
                _ => {
                    service_pending_for_access(&self.owner, &mut runtime);
                    let status = runtime
                        .device
                        .gpu()
                        .ok_or(GpuError::NotAvailable)
                        .and_then(|device| device.completion_status(completion));
                    let drive_display = runtime.device.native_display_work_pending();
                    drop(runtime);
                    if drive_display && GPU_WORK_NOTIFY.is_inited() {
                        kick_worker(&self.owner);
                    }
                    status
                }
            }
        };
        self.owner.completion_wait.notify_all();
        result
    }

    fn access<R>(&self, access: impl FnOnce(&mut dyn RenderDevice) -> R) -> Result<R, GpuError> {
        let mut runtime = self.owner.control.lock();
        runtime.ensure_running()?;
        service_pending_for_access(&self.owner, &mut runtime);
        let result = runtime
            .device
            .gpu()
            .map(access)
            .ok_or(GpuError::NotAvailable);
        let drive_display = runtime.device.native_display_work_pending();
        drop(runtime);
        if drive_display && GPU_WORK_NOTIFY.is_inited() {
            kick_worker(&self.owner);
        }
        result
    }

    pub fn wait_completion(
        &self,
        completion: Completion,
        timeout: Duration,
    ) -> Result<(), GpuError> {
        match completion {
            Completion::Complete => Ok(()),
            Completion::Pending(fence) => {
                wait_gpu_condition(self.owner.clone(), timeout, |runtime| {
                    Ok(matches!(
                        runtime
                            .device
                            .gpu()
                            .ok_or(GpuError::NotAvailable)?
                            .completion_status(Completion::Pending(fence))?,
                        CompletionStatus::Complete
                    ))
                })
            }
        }
    }

    pub fn virgl_wait_fence(&self, fence: u64, timeout: Duration) -> Result<(), GpuError> {
        wait_gpu_condition(self.owner.clone(), timeout, |runtime| {
            match runtime.device.gpu().ok_or(GpuError::NotAvailable)?.render() {
                Some(virgl) => virgl.fence_completed(fence),
                None => Err(GpuError::Unsupported),
            }
        })
    }

    /// Retires a resource through this session's owner and completion worker.
    ///
    /// # Safety
    /// The caller must have ended display, context and CPU uses and must not
    /// start new render work for `request.resource`. The device owner waits
    /// for its already accepted render work. Transfer any BAR reservation
    /// required by the resource teardown contract.
    pub unsafe fn retire_buffer(&self, mut request: render::ResourceTeardownRequest) {
        let started = ax_time::monotonic_time_nanos();
        let expired = || {
            ax_time::monotonic_time_nanos().saturating_sub(started)
                >= super::GPU_WAIT_TIMEOUT.as_nanos() as u64
        };
        loop {
            let mut runtime = self.owner.control.lock();
            let gpu = runtime.device.gpu().expect("registered render device");
            // SAFETY: The caller ended new uses and each rejection returned
            // the entire request, including the original BAR reservation.
            let Err((error, rejected)) = (unsafe { gpu.release_buffer(request) }) else {
                drop(runtime);
                if GPU_WORK_NOTIFY.is_inited() {
                    kick_worker(&self.owner);
                } else {
                    // The registered owner retains any unfinished retirement.
                    while service_owner(&self.owner) {
                        if expired() {
                            log::error!(
                                "GPU retirement still pending; retaining device-owned resources"
                            );
                            break;
                        }
                        self.owner
                            .completion_wait
                            .wait_timeout(Duration::from_millis(1));
                    }
                }
                return;
            };
            request = rejected;
            if !matches!(error, GpuError::Busy | GpuError::OutOfMemory) || expired() {
                runtime.device.request_native_display_stop();
                let stopped = runtime.device.try_stop_dma();
                drop(runtime);
                if !stopped {
                    // The device still holds the backing, but the rejected
                    // BAR guard belongs to us. Never recycle its address.
                    log::error!(
                        "GPU retirement rejected ({error}); isolating unconfirmed BAR reservation"
                    );
                    core::mem::forget(request);
                    if GPU_WORK_NOTIFY.is_inited() {
                        kick_worker(&self.owner);
                    }
                }
                return;
            }
            drop(runtime);
            service_owner(&self.owner);
            self.owner
                .completion_wait
                .wait_timeout(Duration::from_millis(1));
        }
    }
}

/// A native display session for the lifetime of a single registered device.
#[derive(Clone)]
pub struct DisplaySession {
    id: DeviceId,
    owner: Arc<RegisteredGpu>,
}

type ResultCell<T> = OnceLock<Result<T, DisplayError>>;

/// Result of one accepted operation, independent of wait timeouts.
#[must_use = "an accepted display operation must be observed by its caller"]
#[derive(Clone)]
pub struct DisplayOperation<T> {
    owner: Arc<RegisteredGpu>,
    result: Arc<ResultCell<T>>,
}

impl<T: Copy> DisplayOperation<T> {
    pub fn result(&self) -> Option<Result<T, DisplayError>> {
        self.result.get().copied()
    }

    /// Returns `None` on timeout without changing the operation or giving
    /// permission to release memory or replay the request.
    pub fn wait(&self, timeout: Duration) -> Option<Result<T, DisplayError>> {
        self.owner
            .completion_wait
            .wait_timeout_until(timeout, || self.result().is_some());
        self.result()
    }
}

/// Observation of the retirement of one confirmed layer use.
#[must_use = "retirement, not commit completion, releases a previous use"]
pub struct DisplayRetirement {
    owner: Arc<RegisteredGpu>,
    usage: ImageUseId,
    retired: Arc<OnceLock<()>>,
}

impl DisplayRetirement {
    pub fn usage(&self) -> ImageUseId {
        self.usage
    }

    pub fn is_retired(&self) -> bool {
        self.retired.is_initialized()
    }

    /// Returns false on timeout; only a matching retirement can return true.
    pub fn wait(&self, timeout: Duration) -> bool {
        self.owner
            .completion_wait
            .wait_timeout_until(timeout, || self.is_retired());
        self.is_retired()
    }
}

/// A presentation subscription for one pipeline of an accepted transaction.
/// A commit can fail or never be presented; inspect its operation separately.
#[must_use]
pub struct DisplayPresentation(Arc<OnceLock<PresentationInfo>>);

impl DisplayPresentation {
    pub fn result(&self) -> Option<PresentationInfo> {
        self.0.get().copied()
    }
}

struct PresentationWatch {
    commit: Arc<ResultCell<CommitId>>,
    pipeline: PipelineId,
    observation: Weak<OnceLock<PresentationInfo>>,
}

enum OperationResult {
    Commit(Arc<ResultCell<CommitId>>),
    Release(Arc<ResultCell<()>>),
}

#[derive(Default)]
pub(super) struct SessionEvents {
    accepted: Vec<(OperationId, OperationResult)>,
    retirement: Vec<(ImageUseId, Weak<OnceLock<()>>)>,
    presentation: Vec<PresentationWatch>,
    pub(super) lost: bool,
}

impl SessionEvents {
    fn track<T: Copy>(
        &mut self,
        owner: &Arc<RegisteredGpu>,
        submission: Submission<T>,
        result: Arc<ResultCell<T>>,
        slot: impl FnOnce(Arc<ResultCell<T>>) -> OperationResult,
    ) -> DisplayOperation<T> {
        match submission {
            Submission::Complete(value) => {
                result.call_once(|| Ok(value));
            }
            Submission::Pending(id) => self.accepted.push((id, slot(result.clone()))),
        }
        DisplayOperation {
            owner: owner.clone(),
            result,
        }
    }

    fn complete<T>(
        &mut self,
        id: OperationId,
        result: Result<T, DisplayError>,
        slot: impl FnOnce(&OperationResult) -> Option<&ResultCell<T>> + Copy,
    ) {
        if let Some(index) = self
            .accepted
            .iter()
            .position(|(key, value)| *key == id && slot(value).is_some())
        {
            let (_, value) = self.accepted.swap_remove(index);
            slot(&value)
                .expect("matching result slot")
                .call_once(|| result);
        }
    }

    pub(super) fn submit(
        &mut self,
        owner: &Arc<RegisteredGpu>,
        display: &mut dyn DisplayController,
        request: DisplayTransaction,
        presentation: Option<(PipelineId, Weak<OnceLock<PresentationInfo>>)>,
    ) -> Result<DisplayOperation<CommitId>, SubmitError<DisplayTransaction, DisplayError>> {
        if let Some((pipeline, _)) = presentation.as_ref() {
            let support = display
                .topology()
                .pipelines
                .iter()
                .find(|entry| entry.id == *pipeline);
            let error = match support.map(|entry| entry.presentation) {
                None => Some(DisplayError::InvalidObject),
                Some(PresentationCapability::None) => Some(DisplayError::Unsupported),
                _ => None,
            };
            if let Some(error) = error {
                return Err(SubmitError::Rejected { request, error });
            }
        }
        if let Err(error) = self.reserve_commit(presentation.is_some()) {
            return Err(SubmitError::Rejected { request, error });
        }
        let result = Arc::new(OnceLock::new());
        let submission = display.submit(request)?;
        if let Some((pipeline, observation)) = presentation {
            self.presentation.push(PresentationWatch {
                commit: result.clone(),
                pipeline,
                observation,
            });
        }
        Ok(self.track(owner, submission, result, OperationResult::Commit))
    }

    fn reserve_commit(&mut self, presentation: bool) -> Result<(), DisplayError> {
        // Reserve bookkeeping before the hardware can accept the request.
        self.accepted
            .try_reserve(1)
            .map_err(|_| DisplayError::OutOfMemory)?;
        if presentation {
            self.presentation
                .retain(|watch| watch.observation.strong_count() != 0);
            self.presentation
                .try_reserve(1)
                .map_err(|_| DisplayError::OutOfMemory)?;
        }
        Ok(())
    }

    pub(super) fn pending(&self) -> bool {
        !self.accepted.is_empty()
    }
}

impl DisplayEventSink for SessionEvents {
    fn publish(&mut self, event: DisplayEvent) {
        match event {
            DisplayEvent::CommitCompleted(value) => {
                self.complete(value.operation, value.result, |slot| match slot {
                    OperationResult::Commit(result) => Some(result),
                    _ => None,
                })
            }
            DisplayEvent::ImageReleased(value) => {
                self.complete(value.operation, value.result, |slot| match slot {
                    OperationResult::Release(result) => Some(result),
                    _ => None,
                })
            }
            DisplayEvent::Retired(usage) => self.retirement.retain(|(key, weak)| {
                let Some(slot) = weak.upgrade() else {
                    return false;
                };
                if *key == usage {
                    slot.call_once(|| ());
                    false
                } else {
                    true
                }
            }),
            DisplayEvent::DeviceLost => self.lost = true,
            DisplayEvent::Presented {
                commit,
                pipeline,
                info,
            } => {
                self.presentation.retain(|watch| {
                    let Some(slot) = watch.observation.upgrade() else {
                        return false;
                    };
                    match watch.commit.get() {
                        Some(Ok(id)) if *id == commit && watch.pipeline == pipeline => {
                            slot.call_once(|| info);
                            false
                        }
                        Some(Err(_)) => false,
                        _ => true,
                    }
                });
            }
            DisplayEvent::TopologyChanged => {
                // Readers fetch the changed topology under the owner lock.
            }
            DisplayEvent::ImageImported(_) => {
                log::error!("unexpected image import result in a render-view session");
            }
        }
    }
}

impl DisplaySession {
    /// Opens the native display selected at registration, after the worker has
    /// started. This does not switch an existing device to another interface.
    pub fn open(id: DeviceId) -> Result<Self, DisplayError> {
        if !GRAPHICS.is_inited() || !GPU_WORK_NOTIFY.is_inited() {
            return Err(DisplayError::Unsupported);
        }
        if GRAPHICS.boot == id && GRAPHICS.writing.load(Ordering::Acquire) {
            return Err(DisplayError::Busy);
        }
        let owner = GRAPHICS
            .devices
            .get(id)
            .ok_or(DisplayError::InvalidObject)?;
        {
            let mut runtime = owner.control.lock();
            runtime.session_events()?;
        }
        Ok(Self { id, owner })
    }

    pub fn device_id(&self) -> DeviceId {
        self.id
    }

    /// Name of the device that owns the native display.
    pub fn device_name(&self) -> String {
        self.owner.control.lock().device.name().into()
    }

    /// DMA binding of this registration, for importing memory into the
    /// same device that owns the session. No device lock escapes this call.
    pub fn dma(&self) -> Result<dma_api::DeviceDma, DisplayError> {
        let runtime = self.owner.control.lock();
        runtime
            .ensure_running()
            .map_err(|_| DisplayError::DeviceLost)?;
        runtime.dma.clone().ok_or(DisplayError::Unsupported)
    }

    /// Requests fail-closed recovery when a client can no longer reconcile
    /// an accepted hardware transaction with its published software state.
    ///
    /// This closes admission, notifies the worker and returns without
    /// waiting. It is not a stop receipt; retain uses until their matching
    /// retirement or until [`Self::is_stopped`] succeeds.
    pub fn stop_after_inconsistent_state(&self) {
        let mut runtime = self.owner.control.lock();
        let super::GpuRuntime {
            device, boot_path, ..
        } = &mut *runtime;
        let BootPath::Native { events, .. } = boot_path else {
            return;
        };
        if !events.lost {
            events.lost = true;
            device.request_native_display_stop();
        }
        drop(runtime);
        kick_worker(&self.owner);
    }

    /// Checks for a confirmed whole-device stop, even after operation loss.
    /// Losing a device or timing out a waiter does not set this result.
    pub fn is_stopped(&self) -> bool {
        self.owner.control.lock().device.native_display_stopped()
    }

    pub fn snapshot(&self) -> Result<(DisplayTopology, DisplayState), DisplayError> {
        let mut runtime = self.owner.control.lock();
        runtime.session_events()?;
        let display = runtime
            .device
            .native_display()
            .ok_or(DisplayError::Unsupported)?;
        Ok((display.topology().clone(), display.state().clone()))
    }

    /// Replace a departing primary with the leased text image on this pipeline.
    /// The boot owner keeps the image imported. The caller submits the binding
    /// through the usual checked path and retires its own views on completion.
    pub fn console_binding(&self, pipeline: PipelineId) -> Option<DisplayTransaction> {
        if self.id != GRAPHICS.boot {
            return None;
        }
        let runtime = self.owner.control.lock();
        let BootPath::Native {
            boot: Some(boot),
            events,
        } = &runtime.boot_path
        else {
            return None;
        };
        if events.lost || !GRAPHICS.leased.load(Ordering::Acquire) {
            return None;
        }
        boot.console_binding(pipeline)
    }

    /// Check the complete transaction without creating views or reserving slots.
    pub fn check(
        &self,
        request: &DisplayTransaction,
        candidates: &[ImageCandidate],
    ) -> Result<(), DisplayError> {
        let mut runtime = self.owner.control.lock();
        runtime.session_events()?;
        runtime
            .device
            .native_display()
            .ok_or(DisplayError::Unsupported)?
            .check(request, candidates)
    }

    /// Import retained shared pages into a CPU-driven output.
    pub fn cpu_image_view(
        &self,
        image: Arc<super::SharedFramebuffer>,
        layout: &ImageLayout,
    ) -> Result<DisplayImageId, DisplayError> {
        let mut runtime = self.owner.control.lock();
        runtime.session_events()?;
        runtime
            .device
            .native_display()
            .ok_or(DisplayError::Unsupported)?
            .import_cpu_image(image, layout)
    }

    /// Creates a view of a render resource on this exact owner. Not for use
    /// during a pure check. The caller must release the view before destroying
    /// the resource and keep it alive for every accepted use.
    pub fn render_image_view(
        &self,
        buffer: BufferHandle,
        layout: &ImageLayout,
    ) -> Result<DisplayImageId, DisplayError> {
        let mut runtime = self.owner.control.lock();
        runtime.session_events()?;
        runtime.device.render_image_view(buffer, layout)
    }

    /// Observes the current confirmed use of `layer`, if any. The observation
    /// is installed under the same lock as device completion, so even an
    /// immediate replacement cannot race its registration.
    pub fn observe_retirement(
        &self,
        layer: LayerId,
    ) -> Result<Option<DisplayRetirement>, DisplayError> {
        let mut runtime = self.owner.control.lock();
        runtime.session_events()?;
        let display = runtime
            .device
            .native_display()
            .ok_or(DisplayError::Unsupported)?;
        let config = display
            .state()
            .layers
            .iter()
            .find(|entry| entry.layer == layer)
            .ok_or(DisplayError::InvalidObject)?
            .config;
        let usage = match config {
            LayerConfig::Disabled => return Ok(None),
            LayerConfig::Surface { usage, .. } | LayerConfig::Cursor { usage, .. } => usage,
        };
        let events = runtime.session_events()?;
        events
            .retirement
            .retain(|(_, weak)| weak.strong_count() != 0);
        if let Some(retired) = events
            .retirement
            .iter()
            .find_map(|(key, slot)| (*key == usage).then(|| slot.upgrade()).flatten())
        {
            return Ok(Some(DisplayRetirement {
                owner: self.owner.clone(),
                usage,
                retired,
            }));
        }
        events
            .retirement
            .try_reserve(1)
            .map_err(|_| DisplayError::OutOfMemory)?;
        let retired = Arc::new(OnceLock::new());
        events.retirement.push((usage, Arc::downgrade(&retired)));
        Ok(Some(DisplayRetirement {
            owner: self.owner.clone(),
            usage,
            retired,
        }))
    }

    pub fn submit(
        &self,
        request: DisplayTransaction,
    ) -> Result<DisplayOperation<CommitId>, SubmitError<DisplayTransaction, DisplayError>> {
        self.submit_inner(request, None)
    }

    /// Subscribes to actual presentation on `pipeline` without treating
    /// operation success or earlier image retirement as presentation.
    pub fn submit_observed(
        &self,
        request: DisplayTransaction,
        pipeline: PipelineId,
    ) -> Result<
        (DisplayOperation<CommitId>, DisplayPresentation),
        SubmitError<DisplayTransaction, DisplayError>,
    > {
        let observation = Arc::new(OnceLock::new());
        let operation =
            self.submit_inner(request, Some((pipeline, Arc::downgrade(&observation))))?;
        Ok((operation, DisplayPresentation(observation)))
    }

    fn submit_inner(
        &self,
        request: DisplayTransaction,
        presentation: Option<(PipelineId, Weak<OnceLock<PresentationInfo>>)>,
    ) -> Result<DisplayOperation<CommitId>, SubmitError<DisplayTransaction, DisplayError>> {
        let mut runtime = self.owner.control.lock();
        let super::GpuRuntime {
            device, boot_path, ..
        } = &mut *runtime;
        let events = match boot_path.events() {
            Ok(events) => events,
            Err(error) => return Err(SubmitError::Rejected { request, error }),
        };
        let Some(display) = device.native_display() else {
            return Err(SubmitError::Rejected {
                request,
                error: DisplayError::Unsupported,
            });
        };
        let switches_image = request.layers.iter().any(|layer| {
            matches!(
                layer,
                rdif_display::transaction::LayerChange::Surface {
                    change: rdif_display::transaction::SurfaceChange::Set { .. },
                    ..
                }
            )
        });
        let tracked = events.submit(&self.owner, display, request, presentation);
        if switches_image && tracked.is_ok() && self.id == GRAPHICS.boot {
            // A later primary commit supersedes an older pending console restore.
            GRAPHICS.restore.store(false, Ordering::Release);
        }
        drop(runtime);
        kick_worker(&self.owner);
        tracked
    }

    pub fn release_image(
        &self,
        image: DisplayImageId,
    ) -> Result<DisplayOperation<()>, DisplayError> {
        let result = Arc::new(OnceLock::new());
        let mut runtime = self.owner.control.lock();
        runtime
            .session_events()?
            .accepted
            .try_reserve(1)
            .map_err(|_| DisplayError::OutOfMemory)?;
        let submission = runtime
            .device
            .native_display()
            .ok_or(DisplayError::Unsupported)?
            .release_image(image);
        let tracked = submission.map(|value| {
            runtime
                .session_events()
                .expect("stable under device lock")
                .track(&self.owner, value, result, OperationResult::Release)
        });
        drop(runtime);
        kick_worker(&self.owner);
        tracked
    }
}

impl super::GpuRuntime {
    fn session_events(&mut self) -> Result<&mut SessionEvents, DisplayError> {
        self.boot_path.events()
    }
}

impl BootPath {
    fn events(&mut self) -> Result<&mut SessionEvents, DisplayError> {
        match self {
            Self::Native { events, .. } if !events.lost => Ok(events),
            Self::Native { .. } => Err(DisplayError::DeviceLost),
            _ => Err(DisplayError::Unsupported),
        }
    }
}

pub(super) fn kick_worker(owner: &RegisteredGpu) {
    // An enqueue can discover terminal loss before leaving any pending
    // job. Force one service pass even when there is no device IRQ.
    owner.work_pending.store(true, Ordering::Release);
    (*GPU_WORK_NOTIFY)();
}
