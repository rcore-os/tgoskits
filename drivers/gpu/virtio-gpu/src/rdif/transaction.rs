//! Transactional display capability of the VirtIO GPU owner.

use alloc::{
    collections::{BTreeMap, VecDeque},
    vec,
    vec::Vec,
};
use core::num::NonZeroU64;

use rdif_display::transaction::{
    BlendMode, CommitId, CommitPolicy, Completion, ConnectionState, Damage, DisplayController,
    DisplayError, DisplayEvent, DisplayEventSink, DisplayImageId, DisplayState, DisplayTopology,
    DisplayTransaction, ImageFormat, ImageMapping, ImageUseId, LayerCapabilities, LayerChange,
    LayerConfig, LayerId, LayerInfo, LayerState, Mode, ModeInfo, OperationId, OutputChange,
    OutputInfo, OutputState, PipelineChange, PipelineConfig, PipelineId, PipelineInfo,
    PipelineState, PresentationCapability, Size, Submission, SubmitError, SurfaceCapabilities,
    SurfaceChange, VirtualMode,
};
use rdif_gpu::{BufferDescriptor, BufferHandle, PixelFormat};
use rdif_image::{FourCc, ImageLayout};
use virtio_drivers::{Hal, transport::Transport};

use super::{Resource, ResourceKind, VirtIoGpuDevice, new_token};
use crate::{ControlToken, DisplayControl, Error, Rect, VirtIoGpu};

#[derive(Clone, Copy)]
struct Image {
    resource: u64,
    size: Size,
    format: ImageFormat,
    byte_len: usize,
}

#[derive(Clone, Copy)]
struct Scanout {
    output: OutputState,
    pipeline: PipelineState,
    primary: LayerState,
}

impl Scanout {
    fn reset_bindings(&mut self) {
        self.output.pipeline = None;
        self.pipeline.config = PipelineConfig::Disabled;
        self.primary.config = LayerConfig::Disabled;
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

struct Pending {
    operation: OperationId,
    plan: Plan,
    waiting: Option<ControlToken>,
    started: bool,
}

struct Plan {
    index: usize,
    target: Scanout,
    commands: VecDeque<DisplayControl>,
    sync: Option<Image>,
    new_use: bool,
}

pub(super) struct Engine {
    device: NonZeroU64,
    topology: DisplayTopology,
    confirmed: DisplayState,
    images: BTreeMap<DisplayImageId, Image>,
    pending: Vec<Pending>,
    reported_lost: bool,
}

impl Engine {
    fn new(device: NonZeroU64, outputs: &[super::DisplayOutputInfo]) -> Self {
        let mut topology = DisplayTopology::default();
        let mut confirmed = DisplayState::default();
        for (index, output) in outputs.iter().enumerate() {
            let id = index as u64;
            let pipeline = PipelineId::new(id);
            let primary = LayerId::new(id * 2);
            let modes: Vec<_> = output
                .modes
                .iter()
                .filter(|mode| {
                    (1..=0xffff).contains(&mode.width) && (1..=0xffff).contains(&mode.height)
                })
                .map(|mode| {
                    Mode::Virtual(VirtualMode {
                        size: Size {
                            width: mode.width,
                            height: mode.height,
                        },
                        refresh_millihertz: None,
                    })
                })
                .collect();
            topology.outputs.push(OutputInfo {
                id: output.id,
                connection: if output.connected {
                    ConnectionState::Connected
                } else {
                    ConnectionState::Disconnected
                },
                kind: output.kind,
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
                output: output.id,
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
        Self {
            device,
            topology,
            confirmed,
            images: BTreeMap::new(),
            pending: Vec::with_capacity(outputs.len()),
            reported_lost: false,
        }
    }

    fn scanout(&self, index: usize) -> Scanout {
        Scanout {
            output: self.confirmed.outputs[index],
            pipeline: self.confirmed.pipelines[index],
            primary: self.confirmed.layers[index],
        }
    }

    fn apply(&mut self, index: usize, state: Scanout) {
        self.confirmed.outputs[index] = state.output;
        self.confirmed.pipelines[index] = state.pipeline;
        self.confirmed.layers[index] = state.primary;
    }

    pub(super) fn holds_resource(&self, key: u64) -> bool {
        self.images.values().any(|image| image.resource == key)
    }

    fn image_in_use(&self, id: DisplayImageId) -> bool {
        self.confirmed.layers.iter().any(
            |layer| matches!(layer.config, LayerConfig::Surface { state, .. } if state.image == id),
        ) || self
            .pending
            .iter()
            .any(|job| job.plan.target.image() == Some(id))
    }

    fn plan(
        &self,
        txn: &DisplayTransaction,
        resources: &BTreeMap<u64, Resource>,
    ) -> Result<Plan, DisplayError> {
        if txn.policy != CommitPolicy::Ordered {
            return Err(DisplayError::Unsupported);
        }
        txn.validate_intent()
            .map_err(|_| DisplayError::InvalidState)?;
        let index = self.transaction_index(txn)?;
        if self.pending.iter().any(|job| job.plan.index == index) {
            return Err(DisplayError::Busy);
        }
        let before = self.scanout(index);
        let mut target = before;
        let mut dirty = None;
        if let Some(change) = txn.outputs.first() {
            target.output.pipeline = match *change {
                OutputChange::Bind { pipeline, .. } if pipeline == before.pipeline.pipeline => {
                    Some(pipeline)
                }
                OutputChange::Bind { .. } => return Err(DisplayError::Unsupported),
                OutputChange::Unbind(_) => None,
            };
        }
        if let Some(change) = txn.pipelines.first() {
            target.pipeline.config = match *change {
                PipelineChange::Disable(_) => PipelineConfig::Disabled,
                PipelineChange::SetMode { mode, .. }
                    if self.topology.pipelines[index].modes.contains(&mode) =>
                {
                    PipelineConfig::Active { mode }
                }
                PipelineChange::SetMode { .. } => return Err(DisplayError::Unsupported),
            };
        }
        if matches!(txn.outputs.first(), Some(OutputChange::Unbind(_)))
            || matches!(txn.pipelines.first(), Some(PipelineChange::Disable(_)))
        {
            target.reset_bindings();
        }
        for change in &txn.layers {
            match change {
                LayerChange::Disable(_) => target.primary.config = LayerConfig::Disabled,
                LayerChange::Cursor { .. } => return Err(DisplayError::Unsupported),
                LayerChange::Surface {
                    change: SurfaceChange::Set { state, damage },
                    ..
                } => {
                    target.primary.config = LayerConfig::Surface {
                        state: *state,
                        // Filled in only when accepting the validated plan.
                        usage: before.usage().unwrap_or(ImageUseId::new(0)),
                    };
                    dirty = Some(damage);
                }
                LayerChange::Surface { change, .. } => {
                    let LayerConfig::Surface { state, .. } = &mut target.primary.config else {
                        return Err(DisplayError::InvalidState);
                    };
                    match change {
                        SurfaceChange::Refresh(damage) => dirty = Some(damage),
                        SurfaceChange::Geometry(geometry) => state.geometry = *geometry,
                        SurfaceChange::Composition(composition) => state.composition = *composition,
                        SurfaceChange::Set { .. } => unreachable!("handled above"),
                    }
                }
            }
        }
        let mut commands = VecDeque::new();
        let mut sync = None;
        let new_use = target.image().is_some() && target.image() != before.image();
        match (
            target.primary.config,
            target.pipeline.config,
            target.output.pipeline,
        ) {
            (LayerConfig::Disabled, PipelineConfig::Disabled, None) => {
                if before.image().is_some() {
                    commands.push_back(DisplayControl::SetScanout {
                        rect: Rect::default(),
                        scanout_id: index as u32,
                        resource_id: 0,
                    });
                }
            }
            (
                LayerConfig::Surface { state, .. },
                PipelineConfig::Active {
                    mode: Mode::Virtual(mode),
                },
                Some(pipeline),
            ) => {
                if pipeline != state.pipeline
                    || pipeline != target.pipeline.pipeline
                    || self.topology.outputs[index].connection != ConnectionState::Connected
                {
                    return Err(DisplayError::InvalidState);
                }
                let image = self
                    .images
                    .get(&state.image)
                    .ok_or(DisplayError::InvalidImage)?;
                validate_surface(state, image, mode.size, dirty)?;
                let resource = resources
                    .get(&image.resource)
                    .ok_or(DisplayError::InvalidImage)?
                    .id;
                let rect = Rect {
                    x: 0,
                    y: 0,
                    width: image.size.width,
                    height: image.size.height,
                };
                let upload = new_use || dirty.is_some_and(|d| !matches!(d, Damage::Unchanged));
                if upload {
                    sync = Some(*image);
                    commands.push_back(DisplayControl::Transfer2d {
                        rect,
                        offset: 0,
                        resource_id: resource,
                    });
                }
                if new_use {
                    commands.push_back(DisplayControl::SetScanout {
                        rect,
                        scanout_id: index as u32,
                        resource_id: resource,
                    });
                }
                if upload {
                    commands.push_back(DisplayControl::Flush {
                        rect,
                        resource_id: resource,
                    });
                }
            }
            _ => return Err(DisplayError::InvalidState),
        }
        if let Some(image) = sync
            && self
                .pending
                .iter()
                .any(|job| job.plan.sync.is_some_and(|p| p.resource == image.resource))
        {
            return Err(DisplayError::Busy);
        }
        Ok(Plan {
            index,
            target,
            commands,
            sync,
            new_use,
        })
    }

    fn transaction_index(&self, txn: &DisplayTransaction) -> Result<usize, DisplayError> {
        let mut index = None;
        let mut select = |i: Option<usize>| {
            let i = i.ok_or(DisplayError::InvalidObject)?;
            if index.is_some_and(|previous| previous != i) {
                return Err(DisplayError::Unsupported);
            }
            index = Some(i);
            Ok(())
        };
        for change in &txn.outputs {
            select(
                self.confirmed
                    .outputs
                    .iter()
                    .position(|s| s.output == change.output()),
            )?;
        }
        for change in &txn.pipelines {
            select(
                self.confirmed
                    .pipelines
                    .iter()
                    .position(|s| s.pipeline == change.pipeline()),
            )?;
        }
        for change in &txn.layers {
            select(
                self.confirmed
                    .layers
                    .iter()
                    .position(|s| s.layer == change.layer()),
            )?;
        }
        index.ok_or(DisplayError::InvalidState)
    }
}

fn validate_surface(
    state: rdif_display::transaction::SurfaceState,
    image: &Image,
    mode: Size,
    damage: Option<&Damage>,
) -> Result<(), DisplayError> {
    let geometry = state.geometry;
    if !matches!(image.format.fourcc, FourCc::XRGB8888 | FourCc::ARGB8888)
        || image.size != mode
        || geometry.source.x != 0
        || geometry.source.y != 0
        || geometry.source.width != mode.width << 16
        || geometry.source.height != mode.height << 16
        || geometry.destination.origin.x != 0
        || geometry.destination.origin.y != 0
        || geometry.destination.size != mode
        || state.composition.blend != BlendMode::Opaque
        || state.composition.alpha != u16::MAX
        || state.composition.z_order != 0
    {
        return Err(DisplayError::Unsupported);
    }
    if let Some(Damage::Regions(regions)) = damage {
        for rect in regions {
            if rect.origin.x < 0
                || rect.origin.y < 0
                || rect.size.width == 0
                || rect.size.height == 0
                || rect.end().is_none_or(|end| {
                    end.x as u32 > image.size.width || end.y as u32 > image.size.height
                })
            {
                return Err(DisplayError::InvalidState);
            }
        }
    }
    Ok(())
}

impl<H: Hal + 'static, T: Transport + Send + 'static> VirtIoGpuDevice<H, T> {
    /// Selects the transactional display face before any legacy display commit
    /// or resource creation. This selection is permanent for this device owner.
    /// Schedule display service after acceptance and thereafter on queue
    /// notifications (and a deadline wakeup if the device ceases responding).
    pub fn enable_transaction_display(
        &mut self,
    ) -> Result<&mut dyn DisplayController, DisplayError> {
        self.transaction_ready_for_enable()?;
        if self.transactions.is_none() {
            let id = new_token().map_err(|_| DisplayError::OutOfMemory)?;
            self.transactions = Some(Engine::new(id, &self.outputs));
        }
        Ok(self)
    }

    fn transaction_ready_for_enable(&self) -> Result<(), DisplayError> {
        if self.lost || self.raw.is_reset() {
            return Err(DisplayError::DeviceLost);
        }
        if self.transactions.is_none()
            && (self.states.iter().any(Option::is_some) || !self.resources.is_empty())
        {
            return Err(DisplayError::Busy);
        }
        Ok(())
    }

    /// Makes an image view of an exact packed 2D resource from this owner.
    /// Release the view before releasing the resource itself.
    pub fn display_image_from_resource(
        &mut self,
        buffer: BufferHandle,
        layout: &ImageLayout,
    ) -> Result<DisplayImageId, DisplayError> {
        self.display_ready()?;
        let key = buffer.id().get();
        let resource = self.resources.get(&key).ok_or(DisplayError::InvalidImage)?;
        let ResourceKind::TwoD(BufferDescriptor::Image2d {
            width,
            height,
            stride,
            format,
        }) = resource.kind
        else {
            return Err(DisplayError::Unsupported);
        };
        let format = ImageFormat::linear(match format {
            PixelFormat::Xrgb8888 => FourCc::XRGB8888,
            PixelFormat::Argb8888 => FourCc::ARGB8888,
            _ => return Err(DisplayError::Unsupported),
        });
        let size = Size { width, height };
        let [plane] = layout.planes.as_slice() else {
            return Err(DisplayError::InvalidImage);
        };
        if !resource.attached
            || layout.size != size
            || layout.format != format
            || plane.offset != 0
            || plane.stride != stride
            || plane.memory_index != 0
        {
            return Err(DisplayError::InvalidImage);
        }
        let byte_len = usize::try_from(u64::from(stride) * u64::from(height))
            .map_err(|_| DisplayError::InvalidImage)?;
        let engine = self
            .transactions
            .as_mut()
            .ok_or(DisplayError::Unsupported)?;
        if engine.holds_resource(key) {
            return Err(DisplayError::Busy);
        }
        let id = DisplayImageId::new(new_token().map_err(|_| DisplayError::OutOfMemory)?.get());
        engine.images.insert(
            id,
            Image {
                resource: key,
                size,
                format,
                byte_len,
            },
        );
        Ok(id)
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
        let error = self
            .display_ready()
            .err()
            .unwrap_or(DisplayError::Unsupported);
        Err(SubmitError::Rejected { request, error })
    }

    fn release_image(&mut self, image: DisplayImageId) -> Result<Submission<()>, DisplayError> {
        self.display_ready()?;
        let engine = self
            .transactions
            .as_mut()
            .ok_or(DisplayError::Unsupported)?;
        if engine.image_in_use(image) {
            return Err(DisplayError::Busy);
        }
        engine
            .images
            .remove(&image)
            .ok_or(DisplayError::InvalidImage)?;
        Ok(Submission::Complete(()))
    }

    fn check(&self, txn: &DisplayTransaction) -> Result<(), DisplayError> {
        self.display_ready()?;
        self.transactions
            .as_ref()
            .ok_or(DisplayError::Unsupported)?
            .plan(txn, &self.resources)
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
        let mut plan = match engine.plan(&request, &self.resources) {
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
        let operation = OperationId {
            device: engine.device,
            generation: NonZeroU64::MIN,
            sequence,
        };
        engine.pending.push(Pending {
            operation,
            plan,
            waiting: None,
            started: false,
        });
        Ok(Submission::Pending(operation))
    }

    fn service(&mut self, sink: &mut dyn DisplayEventSink) -> Result<(), DisplayError> {
        let engine = self
            .transactions
            .as_mut()
            .ok_or(DisplayError::Unsupported)?;
        if !self.lost {
            self.lost = self.raw.is_reset() || self.raw.pump_completions().is_err();
            if !self.lost && self.raw.ack_interrupt().display_changed {
                // A routing change invalidates checked plans; this generation
                // cannot keep programming the old routes.
                sink.publish(DisplayEvent::TopologyChanged);
                self.lost = true;
            }
            let mut index = 0;
            while !self.lost && index < engine.pending.len() {
                let job = &mut engine.pending[index];
                match advance(job, &self.resources, &mut self.raw) {
                    Ok(false) => index += 1,
                    Ok(true) => {
                        let job = engine.pending.swap_remove(index);
                        let old = engine.scanout(job.plan.index).usage();
                        engine.apply(job.plan.index, job.plan.target);
                        sink.publish(DisplayEvent::CommitCompleted(Completion {
                            operation: job.operation,
                            result: Ok(CommitId::new(job.operation.sequence.get())),
                        }));
                        if let Some(old) = old
                            && Some(old) != job.plan.target.usage()
                        {
                            sink.publish(DisplayEvent::Retired(old));
                        }
                    }
                    Err(_) => self.lost = true,
                }
            }
        }
        if self.lost {
            if !engine.reported_lost {
                engine.reported_lost = true;
                sink.publish(DisplayEvent::DeviceLost);
            }
            let stopped = self.raw.try_stop().is_ok();
            for job in engine.pending.drain(..) {
                if let Some(token) = job.waiting {
                    let _ = self.raw.take_display_result(token);
                }
                sink.publish(DisplayEvent::CommitCompleted(Completion {
                    operation: job.operation,
                    result: Err(DisplayError::DeviceLost),
                }));
            }
            if stopped {
                for index in 0..engine.confirmed.outputs.len() {
                    let mut scanout = engine.scanout(index);
                    if let Some(usage) = scanout.usage() {
                        sink.publish(DisplayEvent::Retired(usage));
                    }
                    scanout.reset_bindings();
                    engine.apply(index, scanout);
                }
                engine.images.clear();
                self.resources.clear();
            }
        }
        Ok(())
    }
}

/// Advances one operation by at most one hardware submission per service pass.
fn advance<H: Hal, T: Transport>(
    job: &mut Pending,
    resources: &BTreeMap<u64, Resource>,
    raw: &mut VirtIoGpu<H, T>,
) -> Result<bool, Error> {
    if let Some(token) = job.waiting {
        if raw.take_display_result(token)?.is_none() {
            return Ok(false);
        }
        job.waiting = None;
    }
    if !job.started {
        if let Some(image) = job.plan.sync {
            resources
                .get(&image.resource)
                .and_then(|r| r.backing.as_ref())
                .ok_or(Error::InvalidParam)?
                .sync_for_device(0..image.byte_len)
                .map_err(|_| Error::NotReady)?;
        }
        job.started = true;
    }
    let Some(&command) = job.plan.commands.front() else {
        return Ok(true);
    };
    match raw.submit_display_control(command) {
        Ok(token) => {
            job.plan.commands.pop_front();
            job.waiting = Some(token);
            raw.ctrl_notify();
        }
        Err(Error::QueueBusy) => (),
        Err(error) => return Err(error),
    }
    Ok(false)
}
