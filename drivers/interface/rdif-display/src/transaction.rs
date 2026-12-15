//! Device-independent display topology and transaction intent.
//!
//! Topology describes possible routes; confirmed state describes the routes and
//! layer bindings that have actually taken effect. A transaction changes only
//! explicitly named state and does not itself claim any hardware completion.

use alloc::vec::Vec;
use core::ops::RangeInclusive;

pub use rdif_base::operation::{Completion, OperationId, Submission, SubmitError};
pub use rdif_image::{Damage, ImageFormat, ImageLayout, ImageMapping, Point, Rect, Size};

use crate::OutputId;

macro_rules! scoped_ids {
    ($($name:ident),+ $(,)?) => {
        $(
            /// Identifier local to the display device instance that issued it.
            #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
            pub struct $name(u64);

            impl $name {
                pub const fn new(value: u64) -> Self {
                    Self(value)
                }

                pub const fn get(self) -> u64 {
                    self.0
                }
            }
        )+
    };
}

scoped_ids!(PipelineId, LayerId, DisplayImageId, ImageUseId, CommitId);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionState {
    Connected,
    Disconnected,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DisplayTopology {
    pub outputs: Vec<OutputInfo>,
    pub pipelines: Vec<PipelineInfo>,
    pub layers: Vec<LayerInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputInfo {
    pub id: OutputId,
    pub connection: ConnectionState,
    pub kind: crate::OutputKind,
    pub modes: Vec<ModeInfo>,
    pub possible_pipelines: Vec<PipelineId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeInfo {
    pub mode: Mode,
    pub preferred: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipelineInfo {
    pub id: PipelineId,
    pub modes: Vec<Mode>,
    pub presentation: PresentationCapability,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentationCapability {
    None,
    VirtualBackend,
    ScanEdge,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Virtual(VirtualMode),
    Timed(DisplayTiming),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtualMode {
    pub size: Size,
    pub refresh_millihertz: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayTiming {
    pub pixel_clock_hz: u64,
    pub horizontal: AxisTiming,
    pub vertical: AxisTiming,
    pub interlaced: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AxisTiming {
    pub active: u32,
    pub front_porch: u32,
    pub sync_width: u32,
    pub back_porch: u32,
    pub positive_sync: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayerInfo {
    pub id: LayerId,
    pub possible_pipelines: Vec<PipelineId>,
    pub capabilities: LayerCapabilities,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayerCapabilities {
    Primary(SurfaceCapabilities),
    Overlay(SurfaceCapabilities),
    Cursor(CursorCapabilities),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SurfaceCapabilities {
    pub formats: Vec<ImageFormat>,
    pub source_width: RangeInclusive<u32>,
    pub source_height: RangeInclusive<u32>,
    pub destination_width: RangeInclusive<u32>,
    pub destination_height: RangeInclusive<u32>,
    pub scaling: bool,
    pub blending: Vec<BlendMode>,
}

/// Cursor positions are relative to the pipeline. This value describes
/// whether the backend places the image itself or follows a host pointer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorPlacement {
    OutputRelative,
    HostPointer,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorCapabilities {
    pub formats: Vec<ImageFormat>,
    pub width: RangeInclusive<u32>,
    pub height: RangeInclusive<u32>,
    pub hotspot: bool,
    pub placement: CursorPlacement,
    pub independent_updates: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DisplayState {
    pub outputs: Vec<OutputState>,
    pub pipelines: Vec<PipelineState>,
    pub layers: Vec<LayerState>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputState {
    pub output: OutputId,
    pub pipeline: Option<PipelineId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PipelineState {
    pub pipeline: PipelineId,
    pub config: PipelineConfig,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipelineConfig {
    Disabled,
    Active { mode: Mode },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayerState {
    pub layer: LayerId,
    pub config: LayerConfig,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerConfig {
    Disabled,
    Surface {
        state: SurfaceState,
        usage: ImageUseId,
    },
    Cursor {
        state: CursorState,
        usage: ImageUseId,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SurfaceState {
    pub pipeline: PipelineId,
    pub image: DisplayImageId,
    pub geometry: SurfaceGeometry,
    pub composition: Composition,
}

/// Source geometry is in unsigned 16.16 image pixels. Backends without
/// fractional crop support must reject fractional values, not truncate them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Crop {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SurfaceGeometry {
    pub source: Crop,
    pub destination: Rect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlendMode {
    Opaque,
    Premultiplied,
    Coverage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Composition {
    pub z_order: u32,
    pub alpha: u16,
    pub blend: BlendMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorState {
    pub pipeline: PipelineId,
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
    /// Device-scoped resource identity the controller issued for this owner.
    pub resource: u64,
    pub layout: ImageLayout,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitPolicy {
    RequireAtomic,
    Ordered,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayTransaction {
    pub outputs: Vec<OutputChange>,
    pub pipelines: Vec<PipelineChange>,
    pub layers: Vec<LayerChange>,
    pub policy: CommitPolicy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputChange {
    Bind {
        output: OutputId,
        pipeline: PipelineId,
    },
    Unbind(OutputId),
}

impl OutputChange {
    pub const fn output(&self) -> OutputId {
        match *self {
            Self::Bind { output, .. } | Self::Unbind(output) => output,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipelineChange {
    SetMode { pipeline: PipelineId, mode: Mode },
    Disable(PipelineId),
}

impl PipelineChange {
    pub const fn pipeline(&self) -> PipelineId {
        match *self {
            Self::SetMode { pipeline, .. } | Self::Disable(pipeline) => pipeline,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayerChange {
    Surface {
        layer: LayerId,
        change: SurfaceChange,
    },
    Cursor {
        layer: LayerId,
        change: CursorChange,
    },
    Disable(LayerId),
}

impl LayerChange {
    pub const fn layer(&self) -> LayerId {
        match *self {
            Self::Surface { layer, .. } | Self::Cursor { layer, .. } | Self::Disable(layer) => {
                layer
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SurfaceChange {
    Set { state: SurfaceState, damage: Damage },
    Refresh(Damage),
    Geometry(SurfaceGeometry),
    Composition(Composition),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorChange {
    Set(CursorState),
    Move(Point),
    Hide,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TransactionConflict {
    #[error("multiple routing changes for output {0:?}")]
    Output(OutputId),
    #[error("multiple mode changes for pipeline {0:?}")]
    Pipeline(PipelineId),
    #[error("overlapping changes for layer {0:?}")]
    Layer(LayerId),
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
    ScanEdge { sequence: u64, monotonic_ns: u64 },
    VirtualBackend,
    Estimated { sequence: u64, monotonic_ns: u64 },
}

/// Identifies a display operation result or a separate presentation, retirement,
/// or device event. Loss of the device does not by itself prove it stopped DMA.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayEvent {
    ImageImported(Completion<DisplayImageId, DisplayError>),
    ImageReleased(Completion<(), DisplayError>),
    CommitCompleted(Completion<CommitId, DisplayError>),
    Presented {
        commit: CommitId,
        pipeline: PipelineId,
        info: PresentationInfo,
    },
    Retired(ImageUseId),
    TopologyChanged,
    DeviceLost,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DisplayError {
    #[error("unsupported operation or combination")]
    Unsupported,
    #[error("invalid topology object")]
    InvalidObject,
    #[error("invalid image or image layout")]
    InvalidImage,
    #[error("invalid state or transaction")]
    InvalidState,
    #[error("display operation cannot be accepted yet")]
    Busy,
    #[error("insufficient memory")]
    OutOfMemory,
    #[error("display device lost")]
    DeviceLost,
    #[error("display I/O failed")]
    Io,
}

/// Display capability of a single device owner. This interface does not
/// provide rendering or allocate CPU memory on behalf of the runtime.
pub trait DisplayController: rdif_base::DriverGeneric {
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

    /// Pure validation: it does not submit, allocate hardware resources or
    /// publish events. Validation alone does not reserve acceptance capacity.
    fn check(&self, transaction: &DisplayTransaction) -> Result<(), DisplayError>;

    /// Pure validation of `transaction` where the layer's image is the
    /// unpublished `candidate`.
    ///
    /// Like [`Self::check`] it must not submit, allocate, register, retain or
    /// publish anything; the candidate exists only for the duration of the
    /// call. Controllers that cannot validate an unpublished resource keep the
    /// default rejection.
    fn check_candidate(
        &self,
        transaction: &DisplayTransaction,
        candidate: &ImageCandidate,
    ) -> Result<(), DisplayError> {
        let _ = (transaction, candidate);
        Err(DisplayError::Unsupported)
    }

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
    fn publish(&mut self, event: DisplayEvent);
}
