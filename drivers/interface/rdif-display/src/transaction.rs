//! Device-independent display topology and transaction intent.
//!
//! Topology describes possible routes; confirmed state describes the routes and
//! layer bindings that have actually taken effect. A transaction changes only
//! explicitly named state and does not itself claim any hardware completion.

use alloc::vec::Vec;
use core::ops::RangeInclusive;

pub use rdif_base::operation::{Completion, OperationId, Submission, SubmitError};
pub use rdif_image::{
    Damage, DmaMapping, ImageFormat, ImageLayout, ImageMapping, Point, Rect, Size,
};

use crate::OutputId;

macro_rules! scoped_ids {
    ($($name:ident),+ $(,)?) => {
        $(
            /// Identifier local to the display device instance that issued it.
            #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
            pub struct $name(u64);

            impl $name {
                /// Creates an identifier from its raw device-scoped value.
                pub const fn new(value: u64) -> Self {
                    Self(value)
                }

                /// Returns the raw device-scoped value.
                pub const fn get(self) -> u64 {
                    self.0
                }
            }
        )+
    };
}

scoped_ids!(PipelineId, LayerId, DisplayImageId, ImageUseId, CommitId);

/// Connection state of one display output as the driver last reported it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionState {
    /// A display is attached and the output can carry scanout.
    Connected,
    /// No display is attached to the output.
    Disconnected,
    /// The driver has not determined whether a display is attached.
    Unknown,
}

/// Complete set of routes an owner reports: its outputs, pipelines and layers.
///
/// Topology describes which routes exist, not which of them are in use;
/// the routes that have taken effect are reported as [`DisplayState`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DisplayTopology {
    /// Outputs the controller exposes.
    pub outputs: Vec<OutputInfo>,
    /// Scanout pipelines that can drive the outputs.
    pub pipelines: Vec<PipelineInfo>,
    /// Layers that can be bound to a pipeline.
    pub layers: Vec<LayerInfo>,
}

/// One display output and the routing and modes the driver offers for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputInfo {
    /// Device-scoped identifier used to address the output in transactions.
    pub id: OutputId,
    /// Last reported connection state of the output connector.
    pub connection: ConnectionState,
    /// Connector category of the output.
    pub kind: crate::OutputKind,
    /// Modes the output accepts, each with the driver's preference flag.
    pub modes: Vec<ModeInfo>,
    /// Pipelines that can be bound to this output.
    pub possible_pipelines: Vec<PipelineId>,
}

/// One display mode offered by an output or pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeInfo {
    /// Mode parameters offered by the output or pipeline.
    pub mode: Mode,
    /// Whether the driver recommends this mode as the output default.
    pub preferred: bool,
}

/// One scanout pipeline and the modes and presentation support it provides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipelineInfo {
    /// Device-scoped identifier used to address the pipeline in transactions.
    pub id: PipelineId,
    /// Modes the pipeline can be programmed with.
    pub modes: Vec<Mode>,
    /// Strongest presentation observation the pipeline can publish.
    pub presentation: PresentationCapability,
}

/// Kind of presentation observation a pipeline can publish for a commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentationCapability {
    /// The pipeline publishes no presentation event.
    None,
    /// The backend reports consumption itself, without a scanout frame clock.
    VirtualBackend,
    /// The pipeline counts scanout edges and timestamps the frame that shows an image.
    ScanEdge,
}

/// Scanout mode of a pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Untimed mode that fixes the visible size and an optional refresh rate.
    Virtual(
        /// Visible size and optional refresh rate of the virtual mode.
        VirtualMode,
    ),
    /// Mode with full video timing for a physical connector.
    Timed(
        /// Video timing to program for the mode.
        DisplayTiming,
    ),
}

/// Visible size and refresh rate of an untimed virtual mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtualMode {
    /// Visible area in pixels.
    pub size: Size,
    /// Nominal refresh rate in millihertz, or `None` when the driver reports none.
    pub refresh_millihertz: Option<u32>,
}

/// Video timing of one physical display mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayTiming {
    /// Pixel clock in hertz.
    pub pixel_clock_hz: u64,
    /// Horizontal timing of one line, counted in pixels.
    pub horizontal: AxisTiming,
    /// Vertical timing of one frame, counted in lines.
    pub vertical: AxisTiming,
    /// Whether fields alternate instead of full frames being scanned out.
    pub interlaced: bool,
}

/// Blanking and sync timing of one scan axis, in its own pixel or line unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AxisTiming {
    /// Visible pixels or lines.
    pub active: u32,
    /// Blank units between the active region and the sync pulse.
    pub front_porch: u32,
    /// Width of the sync pulse in the same unit.
    pub sync_width: u32,
    /// Blank units between the sync pulse and the next active region.
    pub back_porch: u32,
    /// Whether the sync pulse is active high.
    pub positive_sync: bool,
}

/// One layer the controller can bind to a pipeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayerInfo {
    /// Device-scoped identifier used to address the layer in transactions.
    pub id: LayerId,
    /// Pipelines this layer can be attached to.
    pub possible_pipelines: Vec<PipelineId>,
    /// Kind of content the layer carries and the limits it accepts.
    pub capabilities: LayerCapabilities,
}

/// Role of a layer and the limits it accepts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayerCapabilities {
    /// Plane that carries the pipeline's scanned-out image.
    Primary(
        /// Surface limits of the primary plane.
        SurfaceCapabilities,
    ),
    /// Plane composited over the primary plane.
    Overlay(
        /// Surface limits of the overlay plane.
        SurfaceCapabilities,
    ),
    /// Plane that shows a hardware cursor image.
    Cursor(
        /// Limits of the cursor plane.
        CursorCapabilities,
    ),
}

/// Formats, geometry range and composition support of a surface layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SurfaceCapabilities {
    /// Image formats the layer accepts for source images.
    pub formats: Vec<ImageFormat>,
    /// Accepted source widths in pixels, both ends inclusive.
    pub source_width: RangeInclusive<u32>,
    /// Accepted source heights in pixels, both ends inclusive.
    pub source_height: RangeInclusive<u32>,
    /// Accepted destination widths in pixels, both ends inclusive.
    pub destination_width: RangeInclusive<u32>,
    /// Accepted destination heights in pixels, both ends inclusive.
    pub destination_height: RangeInclusive<u32>,
    /// Whether source and destination sizes may differ.
    pub scaling: bool,
    /// Blend modes the layer can apply.
    pub blending: Vec<BlendMode>,
}

/// Cursor positions are relative to the pipeline. This value describes
/// whether the backend places the image itself or follows a host pointer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorPlacement {
    /// The backend places the image at the pipeline-relative position the caller set.
    OutputRelative,
    /// The backend places the cursor wherever its own host pointer is.
    HostPointer,
}

/// Formats, size range and placement support of a cursor layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorCapabilities {
    /// Image formats accepted for cursor images.
    pub formats: Vec<ImageFormat>,
    /// Accepted cursor image widths in pixels, both ends inclusive.
    pub width: RangeInclusive<u32>,
    /// Accepted cursor image heights in pixels, both ends inclusive.
    pub height: RangeInclusive<u32>,
    /// Whether the layer honors a hotspot inside the cursor image.
    pub hotspot: bool,
    /// How the backend positions the cursor image.
    pub placement: CursorPlacement,
    /// Whether cursor updates leave surface content untouched.
    pub independent_updates: bool,
}

/// Confirmed routes and layer bindings that have taken effect.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DisplayState {
    /// Confirmed route of each output.
    pub outputs: Vec<OutputState>,
    /// Confirmed configuration of each pipeline.
    pub pipelines: Vec<PipelineState>,
    /// Confirmed content of each layer.
    pub layers: Vec<LayerState>,
}

/// Confirmed route of one output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputState {
    /// Output this route describes.
    pub output: OutputId,
    /// Pipeline driving the output, or `None` when the output is unbound.
    pub pipeline: Option<PipelineId>,
}

/// Confirmed configuration of one pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PipelineState {
    /// Pipeline this entry describes.
    pub pipeline: PipelineId,
    /// Whether the pipeline is disabled or scans out a mode.
    pub config: PipelineConfig,
}

/// Confirmed configuration of a pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipelineConfig {
    /// The pipeline is off and drives no scanout.
    Disabled,
    /// The pipeline scans out its primary surface using `mode`.
    Active {
        /// Mode programmed on the pipeline.
        mode: Mode,
    },
}

/// Confirmed configuration of one layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayerState {
    /// Layer this entry describes.
    pub layer: LayerId,
    /// Content bound to the layer.
    pub config: LayerConfig,
}

/// Confirmed content of one layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerConfig {
    /// The layer is off and contributes nothing to the pipeline.
    Disabled,
    /// The layer scans out a surface image.
    Surface {
        /// Image, geometry and composition of the surface.
        state: SurfaceState,
        /// Use identifier that retires when the hardware stops reading the image.
        usage: ImageUseId,
    },
    /// The layer shows a hardware cursor image.
    Cursor {
        /// Cursor image, position and hotspot.
        state: CursorState,
        /// Use identifier that retires when the hardware stops reading the cursor image.
        usage: ImageUseId,
    },
}

/// Binding of one surface image to a pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SurfaceState {
    /// Pipeline that scans out the image.
    pub pipeline: PipelineId,
    /// Imported image bound to the surface.
    pub image: DisplayImageId,
    /// Source crop and destination rectangle of the surface.
    pub geometry: SurfaceGeometry,
    /// Stacking order, alpha and blend mode of the surface.
    pub composition: Composition,
}

/// Source geometry is in unsigned 16.16 image pixels. Backends without
/// fractional crop support must reject fractional values, not truncate them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Crop {
    /// Left edge of the crop in unsigned 16.16 image pixels.
    pub x: u32,
    /// Top edge of the crop in unsigned 16.16 image pixels.
    pub y: u32,
    /// Width of the crop in unsigned 16.16 image pixels.
    pub width: u32,
    /// Height of the crop in unsigned 16.16 image pixels.
    pub height: u32,
}

/// Placement of a surface image on its pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SurfaceGeometry {
    /// Region of the source image to read, in 16.16 image pixels.
    pub source: Crop,
    /// Rectangle the source region is drawn to, in signed pipeline pixels.
    pub destination: Rect,
}

/// How a surface combines with the layers below it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlendMode {
    /// The surface replaces the pixels beneath it and ignores `alpha`.
    Opaque,
    /// Source channels are premultiplied by alpha and scaled by `alpha`.
    Premultiplied,
    /// Alpha is treated as geometric coverage, not as per-pixel color opacity.
    Coverage,
}

/// How one surface is stacked and blended on its pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Composition {
    /// Stacking order within the pipeline; higher values are painted over lower ones.
    pub z_order: u32,
    /// Plane alpha in 16-bit fixed point, where `u16::MAX` is fully opaque.
    pub alpha: u16,
    /// Blend mode applied where the surface covers lower layers.
    pub blend: BlendMode,
}

/// Binding of a cursor image with its position and hotspot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorState {
    /// Pipeline the cursor overlays.
    pub pipeline: PipelineId,
    /// Imported image shown as the cursor.
    pub image: DisplayImageId,
    /// Top-left image position relative to the pipeline, not the hotspot.
    pub position: Point,
    /// Position within the cursor image.
    pub hotspot: Point,
}

/// A device resource offered for validation without publishing an image view.
///
/// It carries no identity, lifetime or registration: a controller may validate
/// a transaction exactly as if `resource` had been imported with `layout`, and
/// must not allocate, register, retain or command anything while doing so.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageCandidate {
    /// The Set change whose image is replaced during validation.
    pub layer: LayerId,
    /// Device-scoped resource identity the controller issued for this owner.
    pub resource: u64,
    /// Layout of the candidate resource, validated as if it had been imported.
    pub layout: ImageLayout,
}

/// Guarantee the caller requires when one transaction changes several objects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitPolicy {
    /// Either every change takes effect together or none is attempted.
    RequireAtomic,
    /// The driver applies changes in its own order and reports their outcome.
    Ordered,
}

/// Set of display changes to apply, each naming the object it addresses.
///
/// A transaction changes only the state it names. It states intent; hardware
/// completion is reported later through [`DisplayEvent`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayTransaction {
    /// Routing changes to outputs.
    pub outputs: Vec<OutputChange>,
    /// Mode changes to pipelines.
    pub pipelines: Vec<PipelineChange>,
    /// Content changes to layers.
    pub layers: Vec<LayerChange>,
    /// Guarantee required for the whole transaction.
    pub policy: CommitPolicy,
}

/// One routing change to an output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputChange {
    /// Routes `pipeline` to `output`.
    Bind {
        /// Output to bind.
        output: OutputId,
        /// Pipeline that drives the output.
        pipeline: PipelineId,
    },
    /// Detaches the output from its pipeline so nothing scans out.
    Unbind(
        /// Output to detach.
        OutputId,
    ),
}

impl OutputChange {
    /// Returns the output this change addresses.
    pub const fn output(&self) -> OutputId {
        match *self {
            Self::Bind { output, .. } | Self::Unbind(output) => output,
        }
    }
}

/// One mode change to a pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipelineChange {
    /// Programs `pipeline` with `mode`.
    SetMode {
        /// Pipeline whose mode changes.
        pipeline: PipelineId,
        /// Mode to program on the pipeline.
        mode: Mode,
    },
    /// Turns the pipeline off and stops its scanout.
    Disable(
        /// Pipeline to disable.
        PipelineId,
    ),
}

impl PipelineChange {
    /// Returns the pipeline this change addresses.
    pub const fn pipeline(&self) -> PipelineId {
        match *self {
            Self::SetMode { pipeline, .. } | Self::Disable(pipeline) => pipeline,
        }
    }
}

/// One change to a layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayerChange {
    /// Changes the surface content of a surface layer.
    Surface {
        /// Surface layer to change.
        layer: LayerId,
        /// Kind of surface change.
        change: SurfaceChange,
    },
    /// Changes the cursor image or position of a cursor layer.
    Cursor {
        /// Cursor layer to change.
        layer: LayerId,
        /// Kind of cursor change.
        change: CursorChange,
    },
    /// Clears the layer so it contributes nothing.
    Disable(
        /// Layer to disable.
        LayerId,
    ),
}

impl LayerChange {
    /// Returns the layer this change addresses.
    pub const fn layer(&self) -> LayerId {
        match *self {
            Self::Surface { layer, .. } | Self::Cursor { layer, .. } | Self::Disable(layer) => {
                layer
            }
        }
    }
}

/// Change to the content of a surface layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SurfaceChange {
    /// Binds a new image to the surface.
    Set {
        /// Complete binding of the new surface image.
        state: SurfaceState,
        /// Extent of the source image that changed since the previous content.
        damage: Damage,
    },
    /// Re-publishes the bound image after its pixels changed.
    Refresh(
        /// Regions of the source image whose content changed.
        Damage,
    ),
    /// Replaces only the source crop and destination rectangle.
    Geometry(
        /// New surface geometry.
        SurfaceGeometry,
    ),
    /// Replaces only the stacking order, alpha and blend mode.
    Composition(
        /// New surface composition.
        Composition,
    ),
}

/// Change to the content or position of a cursor layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorChange {
    /// Binds a cursor image with its position and hotspot.
    Set(
        /// Complete cursor state.
        CursorState,
    ),
    /// Moves the bound cursor image and keeps its hotspot.
    Move(
        /// New top-left image position relative to the pipeline.
        Point,
    ),
    /// Turns the cursor layer off.
    Hide,
}

/// Overlap the caller must resolve before a transaction can be validated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TransactionConflict {
    /// The transaction changes the same output more than once.
    #[error("multiple routing changes for output {0:?}")]
    Output(
        /// Output named by the conflicting changes.
        OutputId,
    ),
    /// The transaction changes the same pipeline more than once.
    #[error("multiple mode changes for pipeline {0:?}")]
    Pipeline(
        /// Pipeline named by the conflicting changes.
        PipelineId,
    ),
    /// The transaction changes the same layer in ways that cannot be reordered.
    #[error("overlapping changes for layer {0:?}")]
    Layer(
        /// Layer named by the conflicting changes.
        LayerId,
    ),
}

impl DisplayTransaction {
    /// Reject overlapping intent before a driver checks its topology and
    /// resources. Orthogonal changes to a surface are order-independent.
    /// This performs no allocation and consults no device state.
    pub fn validate_intent(&self) -> Result<(), TransactionConflict> {
        for (index, change) in self.outputs.iter().enumerate() {
            let id = change.output();
            if self.outputs[..index]
                .iter()
                .any(|prior| prior.output() == id)
            {
                return Err(TransactionConflict::Output(id));
            }
        }
        for (index, change) in self.pipelines.iter().enumerate() {
            let id = change.pipeline();
            if self.pipelines[..index]
                .iter()
                .any(|prior| prior.pipeline() == id)
            {
                return Err(TransactionConflict::Pipeline(id));
            }
        }
        for (index, change) in self.layers.iter().enumerate() {
            let id = change.layer();
            if self.layers[..index]
                .iter()
                .any(|prior| prior.layer() == id && !orthogonal_surface_changes(prior, change))
            {
                return Err(TransactionConflict::Layer(id));
            }
        }
        Ok(())
    }
}

fn orthogonal_surface_changes(left: &LayerChange, right: &LayerChange) -> bool {
    let (LayerChange::Surface { change: left, .. }, LayerChange::Surface { change: right, .. }) =
        (left, right)
    else {
        return false;
    };
    !matches!(left, SurfaceChange::Set { .. })
        && !matches!(right, SurfaceChange::Set { .. })
        && core::mem::discriminant(left) != core::mem::discriminant(right)
}

/// The type and timestamp of a presentation observation are independent of
/// the proof required to release a previous image use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentationInfo {
    /// The commit was observed crossing a scanout edge of the pipeline.
    ScanEdge {
        /// Scanout sequence number of the frame that first shows the commit.
        sequence: u64,
        /// Monotonic clock reading in nanoseconds at that scanout edge.
        monotonic_ns: u64,
    },
    /// The virtual backend consumed the image; no frame boundary exists to timestamp.
    VirtualBackend,
    /// The backend can only estimate when the commit became visible.
    Estimated {
        /// Estimated scanout sequence number of the frame.
        sequence: u64,
        /// Estimated monotonic clock reading in nanoseconds.
        monotonic_ns: u64,
    },
}

/// Identifies a display operation result or a separate presentation, retirement,
/// or device event. Loss of the device does not by itself prove it stopped DMA.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayEvent {
    /// Terminal result of an image import, carrying the new image identifier.
    ImageImported(
        /// Reserved operation result of the import.
        Completion<DisplayImageId, DisplayError>,
    ),
    /// Terminal result of an image release.
    ImageReleased(
        /// Reserved operation result of the release.
        Completion<(), DisplayError>,
    ),
    /// Terminal result of a submitted transaction.
    CommitCompleted(
        /// Reserved operation result of the commit.
        Completion<CommitId, DisplayError>,
    ),
    /// The commit became visible on the pipeline.
    Presented {
        /// Commit whose scanout was observed.
        commit: CommitId,
        /// Pipeline that showed the commit.
        pipeline: PipelineId,
        /// Kind and timestamp of the observation.
        info: PresentationInfo,
    },
    /// The hardware stopped reading the image bound under this use identifier.
    Retired(
        /// Use identifier no longer read by the device.
        ImageUseId,
    ),
    /// The topology reported by [`DisplayController::topology`] changed.
    TopologyChanged,
    /// The device stopped all scanout and DMA access.
    DeviceLost,
}

/// Failure modes of a display request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DisplayError {
    /// The device does not implement the requested operation or combination.
    #[error("unsupported operation or combination")]
    Unsupported,
    /// The transaction names an output, pipeline or layer absent from the topology.
    #[error("invalid topology object")]
    InvalidObject,
    /// An image identifier, layout or candidate resource cannot be used.
    #[error("invalid image or image layout")]
    InvalidImage,
    /// The request is not valid for the confirmed state or overlaps itself.
    #[error("invalid state or transaction")]
    InvalidState,
    /// Earlier accepted work still owns the resources this request needs.
    #[error("display operation cannot be accepted yet")]
    Busy,
    /// The driver cannot reserve bookkeeping for the request.
    #[error("insufficient memory")]
    OutOfMemory,
    /// The device stopped all scanout and DMA access.
    #[error("display device lost")]
    DeviceLost,
    /// A control transfer to the display device failed.
    #[error("display I/O failed")]
    Io,
}

/// A retained, CPU-readable image. External writers may change pixels between reads.
pub trait CpuImage: Send + Sync {
    /// Accessible extent, in bytes, stable for this object's lifetime.
    fn byte_len(&self) -> usize;
    /// Read a single aligned 32-bit pixel in the image's format, or zero
    /// outside the backing. Preserve the alpha byte of ARGB8888 images.
    fn read_pixel(&self, index: usize) -> u32;

    /// Optional device-readable view of these same bytes. A presenter must
    /// acquire a DMA read lease in the mapping's own device scope, validate
    /// the layout, and retain the lease until the device has stopped reading.
    fn dma_read_view(&self) -> Option<&DmaMapping> {
        None
    }

    /// Read consecutive pixels with the same out-of-bounds semantics.
    fn read_pixels(&self, start: usize, out: &mut [u32]) {
        for (i, pixel) in out.iter_mut().enumerate() {
            *pixel = self.read_pixel(start.saturating_add(i));
        }
    }
}

/// Display capability of a single device owner. This interface does not
/// provide rendering or allocate CPU memory on behalf of the runtime.
pub trait DisplayController: rdif_base::DriverGeneric {
    /// Create a synchronous view of ordinary CPU storage without a DMA mapping.
    fn import_cpu_image(
        &mut self,
        _image: alloc::sync::Arc<dyn CpuImage>,
        _layout: &ImageLayout,
    ) -> Result<DisplayImageId, DisplayError> {
        Err(DisplayError::Unsupported)
    }

    /// Topology this controller reports. A later change is announced with
    /// [`DisplayEvent::TopologyChanged`].
    fn topology(&self) -> &DisplayTopology;

    /// Confirmed hardware state, not a snapshot of uncompleted requests.
    fn state(&self) -> &DisplayState;

    /// Unaccepted requests retain every mapping. Accepted requests pin their
    /// mappings until import succeeds or a real terminal error is published.
    fn import_image(
        &mut self,
        image: ImageMapping,
    ) -> Result<Submission<DisplayImageId>, SubmitError<ImageMapping, DisplayError>>;

    /// An image that still has a layer or in-flight use is busy, unless the
    /// owner accepts and retains the release operation until it can retire.
    fn release_image(&mut self, image: DisplayImageId) -> Result<Submission<()>, DisplayError>;

    /// Validate existing views and unpublished resources together. Each
    /// candidate must correspond to one distinct layer Set in the request.
    /// No views, hardware resources or queue slots are reserved by a check.
    fn check(
        &self,
        transaction: &DisplayTransaction,
        candidates: &[ImageCandidate],
    ) -> Result<(), DisplayError>;

    /// Revalidate under exclusive access. Once any effect has been attempted,
    /// retain the operation and publish its true outcome instead of returning
    /// an unaccepted request that can be replayed.
    fn submit(
        &mut self,
        transaction: DisplayTransaction,
    ) -> Result<Submission<CommitId>, SubmitError<DisplayTransaction, DisplayError>>;

    /// Drain typed results and hardware observations in task context.
    fn service(&mut self, sink: &mut dyn DisplayEventSink) -> Result<(), DisplayError>;
}

/// Receiver of reserved completions and display events. A receiver must not
/// silently discard a terminal result or perform waits or device re-entry.
pub trait DisplayEventSink {
    /// Delivers one terminal result or observation. Implementations must not
    /// wait, block or re-enter the controller.
    fn publish(&mut self, event: DisplayEvent);
}
