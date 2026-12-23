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
use virtio_drivers::transport::Transport;

use super::{OutputSnapshot, Resource, ResourceKind, VirtIoGpuDevice, new_token};
use crate::{
    ControlToken, CursorCommand, CursorSubmission, DisplayControl, Error, ResetUnconfirmed,
    VirtIoGpu,
};

mod cursor;
mod image;
mod plan;

const DISPLAY_TIMEOUT_NS: u64 = 5_000_000_000;
// This bounds upload leases, not transactions: a primary upload and a cursor
// upload in the same commit reserve two slots. Admission returns Busy if the
// whole commit cannot fit, without leaving a partial reservation.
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
    FinishUpload(ControlToken, usize),
    Cursor {
        submission: CursorSubmission,
        consumed: bool,
    },
}

struct Pending {
    operation: OperationId,
    plan: Plan,
    waiting: Option<Waiting>,
    uploads: [Option<image::UploadLease>; 2],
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

impl OutputSnapshot {
    fn update(&self, topology: &mut DisplayTopology, index: usize) {
        let output = &mut topology.outputs[index];
        output.connection = if self.connected {
            ConnectionState::Connected
        } else {
            ConnectionState::Disconnected
        };
        let pipeline = &mut topology.pipelines[index];
        output.modes.clear();
        pipeline.modes.clear();
        if let Some((width, height)) = self.size {
            let mode = Mode::Virtual(VirtualMode {
                size: Size { width, height },
                refresh_millihertz: None,
            });
            output.modes.push(ModeInfo {
                mode,
                preferred: true,
            });
            pipeline.modes.push(mode);
        }
    }
}

impl Engine {
    fn new(device: NonZeroU64, outputs: &[OutputSnapshot], has_cursor: bool) -> Self {
        let mut topology = DisplayTopology::default();
        let mut confirmed = DisplayState::default();
        for (index, output) in outputs.iter().enumerate() {
            let id = index as u64;
            let pipeline = PipelineId::new(id);
            let primary = LayerId::new(id * 2);
            let output_id = OutputId::new(index as u32);
            topology.outputs.push(OutputInfo {
                id: output_id,
                connection: ConnectionState::Unknown,
                kind: OutputKind::Virtual,
                modes: Vec::new(),
                possible_pipelines: vec![pipeline],
            });
            topology.pipelines.push(PipelineInfo {
                id: pipeline,
                modes: Vec::new(),
                presentation: PresentationCapability::None,
            });
            output.update(&mut topology, index);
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

impl<T: Transport + Send + 'static> VirtIoGpuDevice<T> {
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

        self.display_dma.close();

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

impl<T: Transport + Send + 'static> DisplayController for VirtIoGpuDevice<T> {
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

    fn check(
        &self,
        txn: &DisplayTransaction,
        candidates: &[ImageCandidate],
    ) -> Result<(), DisplayError> {
        self.display_ready()?;
        self.transactions
            .as_ref()
            .ok_or(DisplayError::Unsupported)?
            .plan(txn, plan::Planning::Check(candidates), &self.resources)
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
            // A blank modeset changes routing without issuing a host command.
            engine.apply(plan.index, plan.lanes, plan.target);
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
        let uploads = match plan.reserve_uploads(&self.resources, &mut self.display_dma) {
            Ok(uploads) => uploads,
            Err(DisplayError::Busy) => return Err(SubmitError::Busy(request)),
            Err(error) => return Err(SubmitError::Rejected { request, error }),
        };
        let operation = engine.operation(sequence);
        let mut pending = Pending {
            operation,
            plan,
            waiting: None,
            uploads,
            deadline: self.raw.ctrl.now_ns().saturating_add(DISPLAY_TIMEOUT_NS),
        };
        if let Err(error) = advance(&mut pending, &mut self.display_dma, &mut self.raw) {
            log::warn!("virtio-gpu: starting display commit {operation:?}: {error}");
            self.lost = true;
        }
        engine.pending.push(pending);
        Ok(Submission::Pending(operation))
    }

    fn service(&mut self, sink: &mut dyn DisplayEventSink) -> Result<(), DisplayError> {
        if self.transactions.is_none() {
            return Err(DisplayError::Unsupported);
        }
        if !self.lost {
            self.lost = self.raw.is_reset() || self.raw.pump_completions().is_err();
            self.reap_render_completions();
            super::teardown::advance(&mut self.teardowns, &mut self.raw, &mut self.lost);
        }
        let engine = self
            .transactions
            .as_mut()
            .expect("transaction face is active");
        if !self.lost {
            if !self.lost && self.raw.ack_interrupt().display_changed {
                // A preferred mode change does not detach the current
                // scanout. Keep accepted work and its leases until the host
                // confirms an explicit replacement or disable.
                match super::read_outputs(&mut self.raw) {
                    Ok(outputs) if outputs != self.outputs => {
                        for (index, output) in outputs.iter().enumerate() {
                            output.update(&mut engine.topology, index);
                        }
                        self.outputs = outputs;
                        sink.publish(DisplayEvent::TopologyChanged);
                    }
                    Ok(_) => {}
                    Err(error) => {
                        log::warn!("virtio-gpu: reading changed scanouts: {error}");
                        self.lost = true;
                    }
                }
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
                match advance(job, &mut self.display_dma, &mut self.raw) {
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
            self.display_dma.quarantine();

            if !engine.reported_lost {
                engine.reported_lost = true;
                sink.publish(DisplayEvent::DeviceLost);
            }
            // Task owners drive service with the control lock held. Read
            // reset status once; the runtime retries outside the lock.
            let stop = self.raw.poll_stop().err();
            if let Some(error) = stop
                && engine.unconfirmed_stop.is_none()
                && self.display_dma.records().len() != 0
            {
                log::warn!(
                    "virtio-gpu: {error}; retaining {} quarantined display DMA lease(s)",
                    self.display_dma.records().len()
                );
            }
            engine.unconfirmed_stop = stop;
            engine.fail_images(&mut self.raw, sink);
            for job in engine.pending.drain(..) {
                if let Some(Waiting::Control(token) | Waiting::FinishUpload(token, _)) = job.waiting
                {
                    let _ = self.raw.take_display_result(token);
                }
                sink.publish(DisplayEvent::CommitCompleted(Completion {
                    operation: job.operation,
                    result: Err(DisplayError::DeviceLost),
                }));
            }
            if engine.unconfirmed_stop.is_none() {
                super::retire_stopped_pool(&self.raw, &mut self.display_dma);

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

fn drain_cursor<T: Transport>(jobs: &mut [Pending], raw: &mut VirtIoGpu<T>) -> Result<(), Error> {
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
fn advance<T: Transport>(
    job: &mut Pending,
    pool: &mut DmaAccessPool,
    raw: &mut VirtIoGpu<T>,
) -> Result<bool, Error> {
    let ready = match job.waiting {
        Some(Waiting::Control(token)) => raw.take_display_result(token)?.is_some(),
        Some(Waiting::FinishUpload(token, slot)) => {
            if raw.take_display_result(token)?.is_none() {
                false
            } else {
                let lease = job.uploads[slot].take().ok_or(Error::InvalidParam)?;
                // SAFETY: The matched fenced TRANSFER (registered backing)
                // or DETACH (imported backing) ended this exact upload.
                unsafe { lease.retire(pool) }?;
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
    let (token, finish_upload) = match step {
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
            resource, control, ..
        } => {
            let slot = job
                .uploads
                .iter()
                .position(|lease| {
                    lease
                        .as_ref()
                        .is_some_and(|lease| lease.resource == resource && lease.memory.is_none())
                })
                .ok_or(Error::InvalidParam)?;
            (raw.submit_display_control(control), Some(slot))
        }
        Step::Control(control) => (raw.submit_display_control(control), None),
        Step::AttachImport { resource_id, .. } => {
            let memory = job
                .uploads
                .iter()
                .flatten()
                .find_map(|lease| lease.memory)
                .ok_or(Error::InvalidParam)?;
            // SAFETY: the pool owns this read lease and its CPU exclusion.
            // It retires only after this sequence's detach or device stop.
            (
                unsafe { raw.enqueue_display_attach(resource_id, memory) },
                None,
            )
        }
        Step::DetachImport(resource_id) => {
            let slot = job
                .uploads
                .iter()
                .position(|lease| lease.as_ref().is_some_and(|lease| lease.memory.is_some()))
                .ok_or(Error::InvalidParam)?;
            (raw.enqueue_display_detach(resource_id), Some(slot))
        }
    };
    match token {
        Ok(token) => {
            job.plan.commands.pop_front();
            job.waiting = Some(match finish_upload {
                Some(slot) => Waiting::FinishUpload(token, slot),
                None => Waiting::Control(token),
            });
            raw.ctrl_notify();
        }
        Err(Error::QueueBusy) => (),
        Err(error) => return Err(error),
    }
    Ok(false)
}
