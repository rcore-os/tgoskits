//! Owned boot display and task-context completion for the native framebuffer.

use alloc::vec;
use core::{num::NonZeroUsize, time::Duration};

use ax_driver::display::GraphicsOwner;
use dma_api::DmaMapping;
use rdif_display::{
    OutputId,
    transaction::{
        self as tx, BlendMode, CommitId, CommitPolicy, Composition, ConnectionState, Crop, Damage,
        DisplayEvent, DisplayEventSink, DisplayImageId, DisplayTransaction, LayerCapabilities,
        LayerChange, LayerId, Mode, OperationId, OutputChange, PipelineChange, PipelineId,
        Submission, SubmitError, SurfaceChange, SurfaceGeometry, SurfaceState,
    },
};
use rdif_image::{FourCc, ImageFormat, ImageLayout, ImageMapping, PlaneLayout, Point, Rect, Size};

use super::{DisplayError, DisplayInfo, GPU_WAIT_TIMEOUT, GpuError, PixelFormat};
use crate::{Fence, FenceFailure, FenceSignal, FenceWaitError};

struct Route {
    output: OutputId,
    pipeline: PipelineId,
    layer: LayerId,
    mode: Mode,
}

pub(super) enum BootPath {
    Compatibility,
    Session(super::session::SessionEvents),
    NoOutput,
    Active(NativeBoot),
    Stopping,
    Stopped,
}

pub(super) struct ServiceProgress {
    pub(super) timer_needed: bool,
    pub(super) wake: Option<(FenceSignal, Result<(), FenceFailure>)>,
}

pub(super) struct NativeBoot {
    route: Route,
    image: DisplayImageId,
    pub(super) memory: DmaMapping,
    pub(super) info: DisplayInfo,
    pending: Option<(OperationId, FenceSignal)>,
    lost: bool,
}

impl NativeBoot {
    /// Bootstrap is exclusive and happens before the IRQ worker is running.
    pub(super) fn create(owner: &mut dyn GraphicsOwner) -> Result<Self, DisplayError> {
        let display = owner.native_display().ok_or(DisplayError::NotAvailable)?;
        let topology = display.topology();
        let format = ImageFormat::linear(FourCc::XRGB8888);
        let (route, size) = topology
            .outputs
            .iter()
            .filter(|output| output.connection == ConnectionState::Connected)
            .find_map(|output| {
                let mode = output.modes.iter().find(|mode| mode.preferred).or_else(|| output.modes.first())?.mode;
                let size = match mode {
                    Mode::Virtual(mode) => mode.size,
                    Mode::Timed(mode) => Size { width: mode.horizontal.active, height: mode.vertical.active },
                };
                let pipeline = output.possible_pipelines.iter().find(|pipeline| {
                    topology.pipelines.iter().any(|p| p.id == **pipeline && p.modes.contains(&mode))
                })?;
                let layer = topology.layers.iter().find(|layer| {
                    layer.possible_pipelines.contains(pipeline)
                        && matches!(&layer.capabilities, LayerCapabilities::Primary(caps) if caps.formats.contains(&format))
                })?;
                Some((Route { output: output.id, pipeline: *pipeline, layer: layer.id, mode }, size))
            })
            .ok_or(DisplayError::NotAvailable)?;
        let stride = size
            .width
            .checked_mul(4)
            .ok_or(DisplayError::InvalidState)?;
        let bytes = (stride as usize)
            .checked_mul(size.height as usize)
            .and_then(NonZeroUsize::new)
            .ok_or(DisplayError::InvalidState)?;
        // Source dimensions have to fit a 16.16 crop, not just u32 pixels.
        if u16::try_from(size.width).is_err() || u16::try_from(size.height).is_err() {
            return Err(DisplayError::InvalidState);
        }
        let memory = owner
            .allocate_display_mapping(bytes, 64)
            .map_err(display_error)?;
        let request = ImageMapping {
            layout: ImageLayout {
                size,
                format,
                planes: vec![PlaneLayout {
                    memory_index: 0,
                    offset: 0,
                    stride,
                }],
            },
            memories: vec![memory.clone()],
        };
        let display = owner.native_display().ok_or(DisplayError::NotAvailable)?;
        let submission = display.import_image(request).map_err(rejection)?;
        let image = wait_exclusive(display, submission, |event| match event {
            DisplayEvent::ImageImported(result) => Some(result),
            _ => None,
        })?;
        let boot = Self {
            route,
            image,
            memory,
            info: DisplayInfo {
                width: size.width,
                height: size.height,
                stride: stride as usize,
                format: PixelFormat::Xrgb8888,
                fb_size: bytes.get(),
            },
            pending: None,
            lost: false,
        };
        let submission = display.submit(boot.bind()).map_err(rejection)?;
        wait_exclusive(display, submission, commit_event)?;
        Ok(boot)
    }

    fn bind(&self) -> DisplayTransaction {
        let Route {
            output,
            pipeline,
            layer,
            mode,
        } = self.route;
        let size = Size {
            width: self.info.width,
            height: self.info.height,
        };
        DisplayTransaction {
            outputs: vec![OutputChange::Bind { output, pipeline }],
            pipelines: vec![PipelineChange::SetMode { pipeline, mode }],
            layers: vec![LayerChange::Surface {
                layer,
                change: SurfaceChange::Set {
                    state: SurfaceState {
                        pipeline,
                        image: self.image,
                        geometry: SurfaceGeometry {
                            source: Crop {
                                x: 0,
                                y: 0,
                                width: size.width << 16,
                                height: size.height << 16,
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
        }
    }

    pub(super) fn is_live(&self) -> bool {
        !self.lost
    }

    pub(super) fn submit(
        &mut self,
        owner: &mut dyn GraphicsOwner,
        restore: bool,
    ) -> Result<Option<Fence>, DisplayError> {
        if self.lost {
            return Err(DisplayError::Io);
        }
        if self.pending.is_some() {
            return Err(DisplayError::Busy);
        }
        let display = owner.native_display().ok_or(DisplayError::NotAvailable)?;
        let request = if restore {
            self.bind()
        } else {
            if !display.state().layers.iter().any(|layer| {
                layer.layer == self.route.layer
                    && matches!(layer.config, tx::LayerConfig::Surface { state, .. } if state.image == self.image)
            }) {
                return Ok(None);
            }
            DisplayTransaction {
                outputs: vec![],
                pipelines: vec![],
                layers: vec![LayerChange::Surface {
                    layer: self.route.layer,
                    change: SurfaceChange::Refresh(Damage::Full),
                }],
                policy: CommitPolicy::Ordered,
            }
        };
        match display.submit(request).map_err(rejection)? {
            Submission::Complete(_) => Ok(None),
            Submission::Pending(operation) => {
                let (fence, signal) = Fence::pair();
                self.pending = Some((operation, signal));
                Ok(Some(fence))
            }
        }
    }

    /// Returns a wake action so no waiters are notified under the owner lock.
    pub(super) fn service(&mut self, owner: &mut dyn GraphicsOwner) -> ServiceProgress {
        let mut events = CommitEvents {
            operation: self.pending.as_ref().map(|(operation, _)| *operation),
            result: None,
            lost: false,
        };
        if let Some(display) = owner.native_display() {
            if display.service(&mut events).is_err() {
                events.lost = true;
            }
        } else {
            events.lost = true;
        }
        if events.lost && !self.lost {
            self.lost = true;
            owner.request_native_display_stop();
        }
        let result = events
            .result
            .map(|result| result.map_err(|_| FenceFailure::Device))
            .or_else(|| self.lost.then_some(Err(FenceFailure::DeviceLost)));
        let wake =
            result.and_then(|result| self.pending.take().map(|(_, signal)| (signal, result)));
        ServiceProgress {
            timer_needed: self.pending.is_some() || (self.lost && !owner.native_display_stopped()),
            wake,
        }
    }
}

struct CommitEvents {
    operation: Option<OperationId>,
    result: Option<Result<(), tx::DisplayError>>,
    lost: bool,
}

impl DisplayEventSink for CommitEvents {
    fn publish(&mut self, event: DisplayEvent) {
        self.lost |= matches!(event, DisplayEvent::DeviceLost);
        if let DisplayEvent::CommitCompleted(result) = event
            && self.operation == Some(result.operation)
        {
            self.result = Some(result.result.map(|_| ()));
        }
    }
}

struct ExclusiveResult<T, F> {
    id: OperationId,
    parse: F,
    result: Option<Result<T, tx::DisplayError>>,
    lost: bool,
}

impl<T, F: Fn(DisplayEvent) -> Option<tx::Completion<T, tx::DisplayError>>> DisplayEventSink
    for ExclusiveResult<T, F>
{
    fn publish(&mut self, event: DisplayEvent) {
        self.lost |= matches!(event, DisplayEvent::DeviceLost);
        if let Some(result) = (self.parse)(event)
            && result.operation == self.id
        {
            self.result = Some(result.result);
        }
    }
}

fn wait_exclusive<T>(
    display: &mut dyn tx::DisplayController,
    submission: Submission<T>,
    parse: impl Fn(DisplayEvent) -> Option<tx::Completion<T, tx::DisplayError>>,
) -> Result<T, DisplayError> {
    let id = match submission {
        Submission::Complete(result) => return Ok(result),
        Submission::Pending(id) => id,
    };
    let mut sink = ExclusiveResult {
        id,
        parse,
        result: None,
        lost: false,
    };
    let deadline = ax_hal::time::monotonic_time().saturating_add(GPU_WAIT_TIMEOUT);
    loop {
        display.service(&mut sink).map_err(display_error)?;
        if let Some(result) = sink.result.take() {
            return result.map_err(display_error);
        }
        if sink.lost {
            return Err(DisplayError::Io);
        }
        if ax_hal::time::monotonic_time() >= deadline {
            return Err(GpuError::TimedOut.into());
        }
        ax_hal::time::busy_wait(Duration::from_micros(50));
    }
}

fn commit_event(event: DisplayEvent) -> Option<tx::Completion<CommitId, tx::DisplayError>> {
    match event {
        DisplayEvent::CommitCompleted(result) => Some(result),
        _ => None,
    }
}

fn rejection<R>(error: SubmitError<R, tx::DisplayError>) -> DisplayError {
    match error {
        SubmitError::Busy(_) => DisplayError::Busy,
        SubmitError::Rejected { error, .. } => display_error(error),
    }
}

fn display_error(error: tx::DisplayError) -> DisplayError {
    match error {
        tx::DisplayError::Unsupported => DisplayError::Unsupported,
        tx::DisplayError::InvalidObject
        | tx::DisplayError::InvalidImage
        | tx::DisplayError::InvalidState => DisplayError::InvalidState,
        tx::DisplayError::Busy => DisplayError::Busy,
        tx::DisplayError::OutOfMemory => GpuError::OutOfMemory.into(),
        // The old DisplayError::DeviceLost implies stopped access. Do not
        // claim this for an asynchronous failure.
        tx::DisplayError::DeviceLost | tx::DisplayError::Io => DisplayError::Io,
    }
}

pub(super) fn wait_commit(fence: Fence) -> Result<(), DisplayError> {
    fence.wait(GPU_WAIT_TIMEOUT).map_err(|error| match error {
        FenceWaitError::Timeout => GpuError::TimedOut.into(),
        FenceWaitError::Failed(_) => DisplayError::Io,
    })
}
