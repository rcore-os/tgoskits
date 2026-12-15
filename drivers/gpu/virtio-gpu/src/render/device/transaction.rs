//! Transactional display capability of the VirtIO GPU owner.

use alloc::{
    collections::{BTreeMap, VecDeque},
    vec,
    vec::Vec,
};
use core::num::{NonZeroU64, NonZeroUsize};

use dma_api::DmaAccessPool;
use rdif_display::{
    OutputId, OutputKind,
    transaction::{
        BlendMode, CommitId, Completion, ConnectionState, DisplayController, DisplayError,
        DisplayEvent, DisplayEventSink, DisplayImageId, DisplayState, DisplayTopology,
        DisplayTransaction, ImageCandidate, ImageFormat, ImageMapping, ImageUseId,
        LayerCapabilities, LayerConfig, LayerId, LayerInfo, LayerState, Mode, ModeInfo,
        OperationId, OutputInfo, OutputState, PipelineConfig, PipelineId, PipelineInfo,
        PipelineState, PresentationCapability, Size, Submission, SubmitError, SurfaceCapabilities,
        VirtualMode,
    },
};
use rdif_image::FourCc;
use virtio_drivers::{Hal, transport::Transport};

use super::{OutputSnapshot, Resource, ResourceKind, VirtIoGpuDevice, new_token};
use crate::{
    ControlToken, CursorCommand, CursorSubmission, DisplayControl, Error, ResetUnconfirmed,
    VirtIoGpu,
};

mod cursor;
mod image;
mod plan;

const DISPLAY_TIMEOUT_NS: u64 = 5_000_000_000;
// At most one uploading primary per scanout; keep retention bounded even
// when a transport reports more outputs than can upload concurrently.
pub(super) const DISPLAY_LEASE_LIMIT: NonZeroUsize = NonZeroUsize::new(16).unwrap();
const PRIMARY: u8 = 1;
const CURSOR: u8 = 2;
const ROUTE: u8 = 4;

#[derive(Clone, Copy)]
struct Image {
    resource: u64,
    size: Size,
    format: ImageFormat,
    source: ImageSource,
}

#[derive(Clone, Copy)]
enum ImageSource {
    Legacy2d {
        byte_len: usize,
    },
    Imported2d {
        byte_len: usize,
    },
    Texture,
    Blob {
        format: u32,
        stride: u32,
        offset: u32,
    },
}

#[derive(Clone, Copy)]
struct Scanout {
    output: OutputState,
    pipeline: PipelineState,
    primary: LayerState,
    cursor: Option<LayerState>,
}

impl Scanout {
    fn merge(&mut self, lanes: u8, target: Self) {
        if lanes & ROUTE != 0 {
            self.output = target.output;
            self.pipeline = target.pipeline;
        }
        if lanes & PRIMARY != 0 {
            self.primary = target.primary;
        }
        if lanes & CURSOR != 0 {
            self.cursor = target.cursor;
        }
    }

    fn reset_bindings(&mut self) {
        self.output.pipeline = None;
        self.pipeline.config = PipelineConfig::Disabled;
        self.primary.config = LayerConfig::Disabled;
        if let Some(cursor) = &mut self.cursor {
            cursor.config = LayerConfig::Disabled;
        }
    }

    fn image(self) -> Option<DisplayImageId> {
        match self.primary.config {
            LayerConfig::Surface { state, .. } => Some(state.image),
            _ => None,
        }
    }

    fn usage(self) -> Option<ImageUseId> {
        match self.primary.config {
            LayerConfig::Surface { usage, .. } => Some(usage),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
enum Step {
    Control(DisplayControl),
    Upload {
        resource: u64,
        byte_len: usize,
        control: DisplayControl,
    },
    AttachImport {
        image: Image,
        resource_id: u32,
    },
    DetachImport(u32),
    Cursor(CursorCommand),
}

enum Waiting {
    Control(ControlToken),
    DetachImport(ControlToken),
    Cursor {
        submission: CursorSubmission,
        consumed: bool,
    },
}

struct Pending {
    operation: OperationId,
    plan: Plan,
    waiting: Option<Waiting>,
    upload: Option<image::UploadLease>,
    deadline: u64,
}

struct Plan {
    index: usize,
    lanes: u8,
    target: Scanout,
    commands: VecDeque<Step>,
    uploads: [Option<u64>; 2],
    new_use: bool,
    new_cursor_use: bool,
}

pub(super) struct Engine {
    device: NonZeroU64,
    topology: DisplayTopology,
    confirmed: DisplayState,
    images: BTreeMap<DisplayImageId, Image>,
    image_jobs: Vec<image::ImageJob>,
    pending: Vec<Pending>,
    reported_lost: bool,
    unconfirmed_stop: Option<ResetUnconfirmed>,
}

impl Engine {
    fn new(device: NonZeroU64, outputs: &[OutputSnapshot], has_cursor: bool) -> Self {
        let mut topology = DisplayTopology::default();
        let mut confirmed = DisplayState::default();
        for (index, output) in outputs.iter().enumerate() {
            let id = index as u64;
            let pipeline = PipelineId::new(id);
            let primary = LayerId::new(id * 2);
            let modes: Vec<_> = output
                .size
                .filter(|(width, height)| {
                    (1..=0xffff).contains(width) && (1..=0xffff).contains(height)
                })
                .into_iter()
                .map(|(width, height)| {
                    Mode::Virtual(VirtualMode {
                        size: Size { width, height },
                        refresh_millihertz: None,
                    })
                })
                .collect();
            let output_id = OutputId::new(index as u32);
            topology.outputs.push(OutputInfo {
                id: output_id,
                connection: if output.connected {
                    ConnectionState::Connected
                } else {
                    ConnectionState::Disconnected
                },
                kind: OutputKind::Virtual,
                modes: modes
                    .iter()
                    .map(|&mode| ModeInfo {
                        mode,
                        preferred: true,
                    })
                    .collect(),
                possible_pipelines: vec![pipeline],
            });
            topology.pipelines.push(PipelineInfo {
                id: pipeline,
                modes,
                presentation: PresentationCapability::None,
            });
            topology.layers.push(LayerInfo {
                id: primary,
                possible_pipelines: vec![pipeline],
                capabilities: LayerCapabilities::Primary(SurfaceCapabilities {
                    formats: vec![
                        ImageFormat::linear(FourCc::XRGB8888),
                        ImageFormat::linear(FourCc::ARGB8888),
                    ],
                    source_width: 1..=0xffff,
                    source_height: 1..=0xffff,
                    destination_width: 1..=0xffff,
                    destination_height: 1..=0xffff,
                    scaling: false,
                    blending: vec![BlendMode::Opaque],
                }),
            });
            confirmed.outputs.push(OutputState {
                output: output_id,
                pipeline: None,
            });
            confirmed.pipelines.push(PipelineState {
                pipeline,
                config: PipelineConfig::Disabled,
            });
            confirmed.layers.push(LayerState {
                layer: primary,
                config: LayerConfig::Disabled,
            });
        }
        if has_cursor {
            for index in 0..outputs.len() {
                let (layer, state) = cursor::layer(index);
                topology.layers.push(layer);
                confirmed.layers.push(state);
            }
        }
        Self {
            device,
            topology,
            confirmed,
            images: BTreeMap::new(),
            image_jobs: Vec::with_capacity(image::IMAGE_JOB_LIMIT),
            pending: Vec::with_capacity(outputs.len() * 2),
            reported_lost: false,
            unconfirmed_stop: None,
        }
    }

    fn scanout(&self, index: usize) -> Scanout {
        Scanout {
            output: self.confirmed.outputs[index],
            pipeline: self.confirmed.pipelines[index],
            primary: self.confirmed.layers[index],
            cursor: self
                .confirmed
                .layers
                .get(index + self.confirmed.outputs.len())
                .copied(),
        }
    }

    fn operation(&self, sequence: NonZeroU64) -> OperationId {
        OperationId {
            device: self.device,
            generation: NonZeroU64::MIN,
            sequence,
        }
    }

    fn apply(&mut self, index: usize, lanes: u8, state: Scanout) {
        if lanes & ROUTE != 0 {
            self.confirmed.outputs[index] = state.output;
            self.confirmed.pipelines[index] = state.pipeline;
        }
        if lanes & PRIMARY != 0 {
            self.confirmed.layers[index] = state.primary;
        }
        if lanes & CURSOR != 0
            && let Some(cursor) = state.cursor
        {
            self.confirmed.layers[index + self.confirmed.outputs.len()] = cursor;
        }
    }

    pub(super) fn holds_resource(&self, key: u64) -> bool {
        self.images.values().any(|image| image.resource == key)
    }

    fn image_in_use(&self, id: DisplayImageId) -> bool {
        self.confirmed
            .layers
            .iter()
            .any(|layer| match layer.config {
                LayerConfig::Surface { state, .. } => state.image == id,
                LayerConfig::Cursor { state, .. } => state.image == id,
                LayerConfig::Disabled => false,
            })
            || self.pending.iter().any(|job| {
                let target = job.plan.target;
                (job.plan.lanes & PRIMARY != 0 && target.image() == Some(id))
                    || (job.plan.lanes & CURSOR != 0
                        && cursor::usage(target.cursor).is_some_and(|(image, _)| image == id))
            })
    }
}

impl<H: Hal + 'static, T: Transport + Send + 'static> VirtIoGpuDevice<H, T> {
    /// Binds cursor retirement semantics to this owner before transactional
    /// display is selected. Without this binding the cursor plane is omitted.
    ///
    /// Returns `Unsupported` without a usable cursor queue, `Busy` after
    /// transactional display selection, or `DeviceLost` after stop or loss.
    ///
    /// # Safety
    ///
    /// The caller must verify that this exact device instance, for the whole
    /// owner lifetime, applies each cursor command before returning its used
    /// descriptor. In particular, a replacement must finish reading the new
    /// image, and replacement or hide must end all access by that scanout's
    /// cursor to the old image, before returning the descriptor. This includes
    /// accesses deferred to a display frontend or to a migration destination.
    /// The driver uses that guarantee to release the old image use. PCI IDs,
    /// negotiated features and the mere existence of a doorbell do not prove it.
    pub unsafe fn bind_cursor_copy_completion(&mut self) -> Result<(), DisplayError> {
        if self.lost || self.raw.is_reset() {
            return Err(DisplayError::DeviceLost);
        }
        if self.transactions.is_some() {
            return Err(DisplayError::Busy);
        }
        if !self.raw.has_cursor_queue() {
            return Err(DisplayError::Unsupported);
        }
        self.cursor_copy_completion = true;
        Ok(())
    }

    /// Whether this owner permanently selected transactional display, even
    /// if the device has since been stopped or lost.
    pub fn transaction_display_selected(&self) -> bool {
        self.transactions.is_some()
    }

    /// Selects the transactional display face before creating render resources. This selection is permanent for this device owner.
    /// Schedule display service after acceptance and thereafter on queue
    /// notifications (and a deadline wakeup if the device ceases responding).
    pub fn enable_transaction_display(
        &mut self,
    ) -> Result<&mut dyn DisplayController, DisplayError> {
        self.transaction_ready_for_enable()?;
        if self.transactions.is_none() {
            let id = new_token().map_err(|_| DisplayError::OutOfMemory)?;
            self.transactions = Some(Engine::new(
                id,
                &self.outputs,
                self.cursor_copy_completion && self.raw.has_cursor_queue(),
            ));
        }
        Ok(self)
    }

    fn transaction_ready_for_enable(&self) -> Result<(), DisplayError> {
        if self.lost || self.raw.is_reset() {
            return Err(DisplayError::DeviceLost);
        }
        if self.transactions.is_none() && !self.resources.is_empty() {
            return Err(DisplayError::Busy);
        }
        Ok(())
    }

    /// Earliest pending display deadline on the device's monotonic clock.
    /// The runtime should schedule service at this deadline even without IRQs.
    pub fn display_work_deadline_ns(&self) -> Option<u64> {
        let engine = self.transactions.as_ref()?;
        engine
            .pending
            .iter()
            .map(|job| job.deadline)
            .chain(engine.image_jobs.iter().map(|job| job.deadline))
            .chain(self.resource_teardown_deadline_ns())
            .min()
    }

    /// Whether the task owner must service display work without relying on
    /// an IRQ. Initial loss publication and unconfirmed reset both need work
    /// even if the failing command never entered the display queue.
    pub fn display_has_deferred_work(&self) -> bool {
        self.transactions.as_ref().is_some_and(|engine| {
            self.display_work_deadline_ns().is_some()
                || (self.lost && (!engine.reported_lost || !self.raw.is_reset()))
        })
    }

    /// Ends admission for the transactional face. Run display service to
    /// publish pending outcomes, attempt reset, and retire proven uses.
    pub fn request_display_stop(&mut self) -> Result<(), DisplayError> {
        if self.transactions.is_none() {
            return Err(DisplayError::Unsupported);
        }
        self.lost = true;
        if let Some(pool) = self.display_dma.as_mut() {
            pool.close();
        }
        Ok(())
    }

    /// Whether whole-device reset has been confirmed by transport readback.
    pub fn display_stop_confirmed(&self) -> bool {
        self.raw.is_reset()
    }

    /// Last failed stop readback, if any. `None` is not stop evidence;
    /// keep the owner and its mappings until [`Self::display_stop_confirmed`].
    pub fn display_stop_unconfirmed(&self) -> Option<ResetUnconfirmed> {
        self.transactions.as_ref()?.unconfirmed_stop
    }

    fn display_ready(&self) -> Result<(), DisplayError> {
        if self.lost || self.raw.is_reset() {
            Err(DisplayError::DeviceLost)
        } else if self.transactions.is_none() {
            Err(DisplayError::Unsupported)
        } else {
            Ok(())
        }
    }
}

impl<H: Hal + 'static, T: Transport + Send + 'static> DisplayController for VirtIoGpuDevice<H, T> {
    fn topology(&self) -> &DisplayTopology {
        static EMPTY: DisplayTopology = DisplayTopology {
            outputs: Vec::new(),
            pipelines: Vec::new(),
            layers: Vec::new(),
        };
        self.transactions
            .as_ref()
            .map_or(&EMPTY, |engine| &engine.topology)
    }

    fn state(&self) -> &DisplayState {
        static EMPTY: DisplayState = DisplayState {
            outputs: Vec::new(),
            pipelines: Vec::new(),
            layers: Vec::new(),
        };
        self.transactions
            .as_ref()
            .map_or(&EMPTY, |engine| &engine.confirmed)
    }

    fn import_image(
        &mut self,
        request: ImageMapping,
    ) -> Result<Submission<DisplayImageId>, SubmitError<ImageMapping, DisplayError>> {
        self.import_display_image(request)
    }

    fn release_image(&mut self, image: DisplayImageId) -> Result<Submission<()>, DisplayError> {
        self.release_display_image(image)
    }

    fn check(&self, txn: &DisplayTransaction) -> Result<(), DisplayError> {
        self.display_ready()?;
        self.transactions
            .as_ref()
            .ok_or(DisplayError::Unsupported)?
            .plan(txn, plan::Planning::Check, &self.resources)
            .map(|_| ())
    }

    fn check_candidate(
        &self,
        txn: &DisplayTransaction,
        candidate: &ImageCandidate,
    ) -> Result<(), DisplayError> {
        self.display_ready()?;
        let engine = self
            .transactions
            .as_ref()
            .ok_or(DisplayError::Unsupported)?;
        let resource = self
            .resources
            .get(&candidate.resource)
            .ok_or(DisplayError::InvalidImage)?;
        // The candidate is described exactly like a view of this resource; no
        // table entry is created and nothing is retained.
        let image = image::resource_image(candidate.resource, resource, &candidate.layout)?;
        engine
            .plan_candidate(txn, &self.resources, image)
            .map(|_| ())
    }

    fn submit(
        &mut self,
        request: DisplayTransaction,
    ) -> Result<Submission<CommitId>, SubmitError<DisplayTransaction, DisplayError>> {
        if let Err(error) = self.display_ready() {
            return Err(SubmitError::Rejected { request, error });
        }
        let engine = self
            .transactions
            .as_mut()
            .expect("transaction face is active");
        let mut plan = match engine.plan(&request, plan::Planning::Admit, &self.resources) {
            Ok(plan) => plan,
            Err(DisplayError::Busy) => return Err(SubmitError::Busy(request)),
            Err(error) => return Err(SubmitError::Rejected { request, error }),
        };
        let Ok(sequence) = new_token() else {
            return Err(SubmitError::Rejected {
                request,
                error: DisplayError::OutOfMemory,
            });
        };
        if plan.commands.is_empty() {
            return Ok(Submission::Complete(CommitId::new(sequence.get())));
        }
        if plan.new_use
            && let LayerConfig::Surface { usage, .. } = &mut plan.target.primary.config
        {
            *usage = ImageUseId::new(sequence.get());
        }
        if plan.new_cursor_use
            && let Some(LayerState {
                config: LayerConfig::Cursor { usage, .. },
                ..
            }) = &mut plan.target.cursor
        {
            let Ok(id) = new_token() else {
                return Err(SubmitError::Rejected {
                    request,
                    error: DisplayError::OutOfMemory,
                });
            };
            *usage = ImageUseId::new(id.get());
        }
        let upload = match plan.reserve_upload(&self.resources, self.display_dma.as_mut()) {
            Ok(upload) => upload,
            Err(DisplayError::Busy) => return Err(SubmitError::Busy(request)),
            Err(error) => return Err(SubmitError::Rejected { request, error }),
        };
        let operation = engine.operation(sequence);
        let mut pending = Pending {
            operation,
            plan,
            waiting: None,
            upload,
            deadline: self.raw.ctrl.now_ns().saturating_add(DISPLAY_TIMEOUT_NS),
        };
        if let Err(error) = advance(
            &mut pending,
            &self.resources,
            self.display_dma.as_mut(),
            &mut self.raw,
        ) {
            log::warn!("virtio-gpu: starting display commit {operation:?}: {error}");
            self.lost = true;
        }
        engine.pending.push(pending);
        Ok(Submission::Pending(operation))
    }

    fn service(&mut self, sink: &mut dyn DisplayEventSink) -> Result<(), DisplayError> {
        let engine = self
            .transactions
            .as_mut()
            .ok_or(DisplayError::Unsupported)?;
        if !self.lost {
            self.lost = self.raw.is_reset() || self.raw.pump_completions().is_err();
            super::teardown::advance(&mut self.teardowns, &mut self.raw, &mut self.lost);
            if !self.lost && self.raw.ack_interrupt().display_changed {
                // A routing change invalidates checked plans; this generation
                // cannot keep programming the old routes.
                for output in &mut engine.topology.outputs {
                    output.connection = ConnectionState::Unknown;
                    output.modes.clear();
                }
                for pipeline in &mut engine.topology.pipelines {
                    pipeline.modes.clear();
                }
                sink.publish(DisplayEvent::TopologyChanged);
                self.lost = true;
            }
            if !self.lost && engine.topology.layers.len() > engine.topology.outputs.len() {
                self.lost = drain_cursor(&mut engine.pending, &mut self.raw).is_err();
            }
            if !self.lost
                && let Err(error) = engine.service_images(&mut self.raw, &mut self.resources, sink)
            {
                log::warn!("virtio-gpu: servicing display image: {error}");
                self.lost = true;
            }
            let mut index = 0;
            while !self.lost && index < engine.pending.len() {
                let job = &mut engine.pending[index];
                match advance(
                    job,
                    &self.resources,
                    self.display_dma.as_mut(),
                    &mut self.raw,
                ) {
                    Ok(false) => index += 1,
                    Ok(true) => {
                        let job = engine.pending.swap_remove(index);
                        let before = engine.scanout(job.plan.index);
                        engine.apply(job.plan.index, job.plan.lanes, job.plan.target);
                        sink.publish(DisplayEvent::CommitCompleted(Completion {
                            operation: job.operation,
                            result: Ok(CommitId::new(job.operation.sequence.get())),
                        }));
                        // The old primary is no longer bound: changing it
                        // required a successful fenced SET_SCANOUT(_BLOB).
                        // Any transient guest upload was detached separately.
                        if let Some(old) = before.usage()
                            && job.plan.lanes & PRIMARY != 0
                            && Some(old) != job.plan.target.usage()
                        {
                            sink.publish(DisplayEvent::Retired(old));
                        }
                        // A cursor plane exists only for a bound backend.
                        // Its matching UPDATE/HIDE used element, already
                        // consumed by advance(), also proves the old cursor
                        // access has ended. A Move preserves the use.
                        if job.plan.lanes & CURSOR != 0
                            && let Some((_, old)) = cursor::usage(before.cursor)
                            && cursor::usage(job.plan.target.cursor).map(|(_, usage)| usage)
                                != Some(old)
                        {
                            sink.publish(DisplayEvent::Retired(old));
                        }
                    }
                    Err(error) => {
                        log::warn!(
                            "virtio-gpu: advancing display commit {:?}: {error}",
                            job.operation
                        );
                        self.lost = true;
                    }
                }
            }
        }
        if self.lost {
            if let Some(pool) = self.display_dma.as_mut() {
                pool.quarantine();
            }
            if !engine.reported_lost {
                engine.reported_lost = true;
                sink.publish(DisplayEvent::DeviceLost);
            }
            // Task owners drive service with the control lock held. Read
            // reset status once; the runtime retries outside the lock.
            let stop = self.raw.poll_stop().err();
            if let Some(error) = stop
                && engine.unconfirmed_stop.is_none()
                && let Some(pool) = self.display_dma.as_ref()
                && pool.records().len() != 0
            {
                log::warn!(
                    "virtio-gpu: {error}; retaining {} quarantined display DMA lease(s)",
                    pool.records().len()
                );
            }
            engine.unconfirmed_stop = stop;
            engine.fail_images(&mut self.raw, sink);
            for job in engine.pending.drain(..) {
                if let Some(Waiting::Control(token) | Waiting::DetachImport(token)) = job.waiting {
                    let _ = self.raw.take_display_result(token);
                }
                sink.publish(DisplayEvent::CommitCompleted(Completion {
                    operation: job.operation,
                    result: Err(DisplayError::DeviceLost),
                }));
            }
            if engine.unconfirmed_stop.is_none() {
                if let Some(pool) = self.display_dma.as_mut() {
                    image::retire_stopped_pool(&self.raw, pool);
                }
                for index in 0..engine.confirmed.outputs.len() {
                    let mut scanout = engine.scanout(index);
                    if let Some(usage) = scanout.usage() {
                        sink.publish(DisplayEvent::Retired(usage));
                    }
                    if let Some((_, usage)) = cursor::usage(scanout.cursor) {
                        sink.publish(DisplayEvent::Retired(usage));
                    }
                    scanout.reset_bindings();
                    engine.apply(index, PRIMARY | CURSOR | ROUTE, scanout);
                }
                engine.images.clear();
                self.resources.clear();
                self.confirm_resource_teardown_stop();
            }
        }
        Ok(())
    }
}

fn drain_cursor<H: Hal, T: Transport>(
    jobs: &mut [Pending],
    raw: &mut VirtIoGpu<H, T>,
) -> Result<(), Error> {
    while let Some(completed) = raw.cursor_reclaim()? {
        let consumed = jobs
            .iter_mut()
            .find_map(|job| match &mut job.waiting {
                Some(Waiting::Cursor {
                    submission,
                    consumed,
                }) if *submission == completed && !*consumed => Some(consumed),
                _ => None,
            })
            .ok_or(Error::InvalidResponse)?;
        *consumed = true;
    }
    Ok(())
}

/// Advances one operation by at most one hardware submission per service pass.
fn advance<H: Hal, T: Transport>(
    job: &mut Pending,
    resources: &BTreeMap<u64, Resource>,
    pool: Option<&mut DmaAccessPool>,
    raw: &mut VirtIoGpu<H, T>,
) -> Result<bool, Error> {
    let ready = match job.waiting {
        Some(Waiting::Control(token)) => raw.take_display_result(token)?.is_some(),
        Some(Waiting::DetachImport(token)) => {
            if raw.take_display_result(token)?.is_none() {
                false
            } else {
                let lease = job.upload.take().ok_or(Error::InvalidParam)?;
                lease.retire_after_detach(pool.ok_or(Error::InvalidParam)?)?;
                true
            }
        }
        Some(Waiting::Cursor { consumed, .. }) => consumed,
        None => true,
    };
    if ready {
        job.waiting = None;
        if job.plan.commands.is_empty() {
            return Ok(true);
        }
    }
    if raw.ctrl.now_ns() >= job.deadline {
        return Err(Error::TimedOut);
    }
    if !ready {
        return Ok(false);
    }
    let step = *job
        .plan
        .commands
        .front()
        .expect("checked nonempty command list");
    let token = match step {
        Step::Cursor(command) => {
            match raw.cursor_submit(command) {
                Ok(submission) => {
                    job.plan.commands.pop_front();
                    job.waiting = Some(Waiting::Cursor {
                        submission,
                        consumed: false,
                    });
                }
                Err(Error::QueueBusy) => (),
                Err(error) => return Err(error),
            }
            return Ok(false);
        }
        Step::Upload {
            resource,
            byte_len,
            control,
        } => {
            resources
                .get(&resource)
                .and_then(|r| r.backing.as_ref())
                .ok_or(Error::InvalidParam)?
                .sync_for_device(0..byte_len)
                .map_err(|_| Error::NotReady)?;
            raw.submit_display_control(control)
        }
        Step::Control(control) => raw.submit_display_control(control),
        Step::AttachImport { resource_id, .. } => {
            let lease = job.upload.as_ref().ok_or(Error::InvalidParam)?;
            // SAFETY: the pool owns this read lease and its CPU exclusion.
            // It retires only after this sequence's detach or device stop.
            unsafe { raw.enqueue_display_attach(resource_id, lease.memory) }
        }
        Step::DetachImport(resource_id) => raw.enqueue_display_detach(resource_id),
    };
    match token {
        Ok(token) => {
            job.plan.commands.pop_front();
            job.waiting = Some(match step {
                Step::DetachImport(_) => Waiting::DetachImport(token),
                _ => Waiting::Control(token),
            });
            raw.ctrl_notify();
        }
        Err(Error::QueueBusy) => (),
        Err(error) => return Err(error),
    }
    Ok(false)
}
