//! Native display operations and observations over one registered owner.
//!
//! The device lock serializes admission, registration of the result slots
//! and event draining. Publication uses one-shot cells; the worker wakes
//! waiters after releasing the device lock.

use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{sync::atomic::Ordering, time::Duration};

use ax_lazyinit::OnceLock;
use rdif_display::transaction::{
    CommitId, DisplayController, DisplayError, DisplayEvent, DisplayEventSink, DisplayImageId,
    DisplayState, DisplayTopology, DisplayTransaction, ImageCandidate, ImageLayout, ImageUseId,
    LayerConfig, LayerId, OperationId, PipelineId, PresentationCapability, PresentationInfo,
    Submission, SubmitError,
};
use virtio_gpu::render::BufferHandle;

use super::{
    DeviceId, GPU_WAIT_QUEUE, GPU_WORK_NOTIFY, GRAPHICS, RegisteredGpu, native_boot::BootPath,
};

/// A native display session for the lifetime of a single registered device.
#[derive(Clone)]
pub struct DisplaySession {
    id: DeviceId,
    owner: Arc<RegisteredGpu>,
}

type ResultCell<T> = OnceLock<Result<T, DisplayError>>;

/// Result of one accepted operation, independent of wait timeouts.
#[must_use = "an accepted display operation must be observed by its caller"]
pub struct DisplayOperation<T> {
    result: Arc<ResultCell<T>>,
}

impl<T: Copy> DisplayOperation<T> {
    pub fn result(&self) -> Option<Result<T, DisplayError>> {
        self.result.get().copied()
    }

    /// Returns `None` on timeout without changing the operation or giving
    /// permission to release memory or replay the request.
    pub fn wait(&self, timeout: Duration) -> Option<Result<T, DisplayError>> {
        GPU_WAIT_QUEUE.wait_timeout_until(timeout, || self.result().is_some());
        self.result()
    }
}

/// Observation of the retirement of one confirmed layer use.
#[must_use = "retirement, not commit completion, releases a previous use"]
pub struct DisplayRetirement {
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
        GPU_WAIT_QUEUE.wait_timeout_until(timeout, || self.is_retired());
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
        DisplayOperation { result }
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
        Ok(self.track(submission, result, OperationResult::Commit))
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

    /// Pure transaction validation of handles that have already been imported.
    pub fn check(&self, request: &DisplayTransaction) -> Result<(), DisplayError> {
        let mut runtime = self.owner.control.lock();
        runtime.session_events()?;
        runtime
            .device
            .native_display()
            .ok_or(DisplayError::Unsupported)?
            .check(request)
    }

    /// Pure transaction validation against a resource that has no published
    /// image view. No view is created, registered or retained, so a caller can
    /// validate exactly what a commit of that resource would bind.
    pub fn check_candidate(
        &self,
        request: &DisplayTransaction,
        candidate: &ImageCandidate,
    ) -> Result<(), DisplayError> {
        let mut runtime = self.owner.control.lock();
        runtime.session_events()?;
        runtime
            .device
            .native_display()
            .ok_or(DisplayError::Unsupported)?
            .check_candidate(request, candidate)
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
            return Ok(Some(DisplayRetirement { usage, retired }));
        }
        events
            .retirement
            .try_reserve(1)
            .map_err(|_| DisplayError::OutOfMemory)?;
        let retired = Arc::new(OnceLock::new());
        events.retirement.push((usage, Arc::downgrade(&retired)));
        Ok(Some(DisplayRetirement { usage, retired }))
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
        let tracked = events.submit(display, request, presentation);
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
                .track(value, result, OperationResult::Release)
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
