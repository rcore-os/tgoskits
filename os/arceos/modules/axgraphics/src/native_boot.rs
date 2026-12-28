//! Owned boot display and task-context completion for the native framebuffer.

use alloc::{boxed::Box, sync::Arc, vec};
use core::{num::NonZeroUsize, time::Duration};

use ax_driver::display::GraphicsOwner;
use dma_api::{DeviceDma, DmaMapping};
use rdif_display::{
    OutputId,
    transaction::{
        self as tx, BlendMode, CommitId, CommitPolicy, Composition, ConnectionState, Crop,
        CursorChange, Damage, DisplayEvent, DisplayEventSink, DisplayImageId, DisplayTransaction,
        LayerCapabilities, LayerChange, LayerId, Mode, OperationId, OutputChange, PipelineChange,
        PipelineId, Submission, SubmitError, SurfaceChange, SurfaceGeometry, SurfaceState,
    },
};
use rdif_image::{FourCc, ImageFormat, ImageLayout, ImageMapping, PlaneLayout, Point, Rect, Size};
use virtio_gpu::render::PixelFormat;

use super::{DisplayError, DisplayInfo, GPU_WAIT_TIMEOUT, GpuError, SharedFramebuffer};

struct Route {
    output: OutputId,
    pipeline: PipelineId,
    layer: LayerId,
    mode: Mode,
}

#[derive(Clone, Copy)]
pub(super) enum BootStorage<'a> {
    Cpu,
    Exclusive,
    Mappable(&'a DeviceDma),
}

pub(super) enum BootPath {
    Native {
        boot: Option<Box<NativeBoot>>,
        events: super::session::SessionEvents,
    },
    NoOutput,
    Stopping,
    Stopped,
}

#[derive(Clone)]
pub(super) enum BootMemory {
    Exclusive(DmaMapping),
    Shared(Arc<SharedFramebuffer>),
}

pub(super) struct NativeBoot {
    pub(super) console: Option<Box<Self>>,
    route: Route,
    image: DisplayImageId,
    pub(super) memory: BootMemory,
    pub(super) info: DisplayInfo,
}

impl NativeBoot {
    /// Bootstrap is exclusive and happens before the IRQ worker is running.
    pub(super) fn create(
        owner: &mut dyn GraphicsOwner,
        storage: BootStorage<'_>,
        paint: &mut Option<&mut dyn FnMut(&mut super::BootPixels<'_>)>,
    ) -> Result<Self, DisplayError> {
        let mut boot = Self::import(owner, storage, paint)?;
        if cfg!(feature = "local-terminal") {
            let private = match storage {
                BootStorage::Cpu => BootStorage::Cpu,
                _ => BootStorage::Exclusive,
            };
            match Self::import(owner, private, &mut None) {
                Ok(console) => boot.console = Some(Box::new(console)),
                Err(DisplayError::NotAvailable | DisplayError::Unsupported) => {}
                Err(e) => return Err(e),
            }
        }
        let display = owner.native_display().ok_or(DisplayError::NotAvailable)?;
        let submission = display.submit(boot.bind()).map_err(rejection)?;
        wait_exclusive(display, submission, commit_event)?;
        Ok(boot)
    }

    fn import(
        owner: &mut dyn GraphicsOwner,
        storage: BootStorage<'_>,
        paint: &mut Option<&mut dyn FnMut(&mut super::BootPixels<'_>)>,
    ) -> Result<Self, DisplayError> {
        let display = owner.native_display().ok_or(DisplayError::NotAvailable)?;
        let topology = display.topology();
        if topology
            .outputs
            .iter()
            .filter(|o| o.connection == ConnectionState::Connected)
            .count()
            != 1
        {
            *paint = None;
        }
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
        let info = DisplayInfo {
            width: size.width,
            height: size.height,
            stride: stride as usize,
            format: PixelFormat::Xrgb8888,
            fb_size: bytes.get(),
        };
        let layout = ImageLayout {
            size,
            format,
            planes: vec![PlaneLayout {
                memory_index: 0,
                offset: 0,
                stride,
            }],
        };
        if matches!(storage, BootStorage::Cpu) {
            let storage = SharedFramebuffer::cpu_only(bytes)?;
            if let Some(draw) = paint {
                draw(&mut super::BootPixels::shared(&storage, info))
            }
            let image = display
                .import_cpu_image(storage.clone(), &layout)
                .map_err(display_error)?;
            return Ok(Self {
                console: None,
                route,
                image,
                memory: BootMemory::Shared(storage),
                info,
            });
        }
        let (memory, mapping) = if let BootStorage::Mappable(dma) = storage {
            let (storage, mapping) = SharedFramebuffer::allocate(dma, bytes, |storage| {
                if let Some(draw) = paint {
                    draw(&mut super::BootPixels::shared(storage, info));
                }
            })
            .map_err(|error| match error {
                tx::DisplayError::Unsupported => DisplayError::NotAvailable,
                error => display_error(error),
            })?;
            (BootMemory::Shared(storage), mapping)
        } else {
            let mapping = owner
                .allocate_display_mapping(bytes, 64)
                .map_err(display_error)?;
            if let Some(draw) = paint {
                mapping
                    .with_cpu_bytes(|bytes| draw(&mut super::BootPixels::exclusive(bytes, info)))
                    .map_err(|_| DisplayError::Busy)?;
            }
            (BootMemory::Exclusive(mapping.clone()), mapping)
        };
        let request = ImageMapping {
            layout,
            memories: vec![mapping],
        };
        let display = owner.native_display().ok_or(DisplayError::NotAvailable)?;
        let submission = display.import_image(request).map_err(rejection)?;
        let image = wait_exclusive(display, submission, |event| match event {
            DisplayEvent::ImageImported(result) => Some(result),
            _ => None,
        })?;
        Ok(Self {
            console: None,
            route,
            image,
            memory,
            info,
        })
    }

    pub(super) fn console_binding(&self, pipeline: PipelineId) -> Option<DisplayTransaction> {
        let console = self.console.as_ref()?;
        (console.route.pipeline == pipeline).then(|| console.bind())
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

    pub(super) fn visible(&self, display: &dyn tx::DisplayController) -> bool {
        display.state().layers.iter().any(|layer| {
            layer.layer == self.route.layer
                && matches!(layer.config, tx::LayerConfig::Surface { state, .. } if state.image == self.image)
        })
    }

    pub(super) fn transaction(
        &self,
        display: &dyn tx::DisplayController,
        restore: bool,
        damage: Damage,
    ) -> Option<DisplayTransaction> {
        if restore {
            let mut transaction = self.bind();
            // Restore also takes down any cursor currently routed to the
            // boot pipeline; it must not leave another client's cursor up.
            transaction
                .layers
                .extend(
                    display
                        .state()
                        .layers
                        .iter()
                        .filter_map(|layer| match layer.config {
                            tx::LayerConfig::Cursor { state, .. }
                                if state.pipeline == self.route.pipeline =>
                            {
                                Some(LayerChange::Cursor {
                                    layer: layer.layer,
                                    change: CursorChange::Hide,
                                })
                            }
                            _ => None,
                        }),
                );
            Some(transaction)
        } else if self.visible(display) {
            Some(DisplayTransaction {
                outputs: vec![],
                pipelines: vec![],
                layers: vec![LayerChange::Surface {
                    layer: self.route.layer,
                    change: SurfaceChange::Refresh(damage),
                }],
                policy: CommitPolicy::Ordered,
            })
        } else {
            None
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

pub(super) fn rejection<R>(error: SubmitError<R, tx::DisplayError>) -> DisplayError {
    match error {
        SubmitError::Busy(_) => DisplayError::Busy,
        SubmitError::Rejected { error, .. } => display_error(error),
    }
}

pub(super) fn display_error(error: tx::DisplayError) -> DisplayError {
    match error {
        tx::DisplayError::Unsupported => DisplayError::Unsupported,
        tx::DisplayError::InvalidObject
        | tx::DisplayError::InvalidImage
        | tx::DisplayError::InvalidState => DisplayError::InvalidState,
        tx::DisplayError::Busy => DisplayError::Busy,
        tx::DisplayError::OutOfMemory => GpuError::OutOfMemory.into(),
        tx::DisplayError::DeviceLost | tx::DisplayError::Io => DisplayError::Io,
    }
}
