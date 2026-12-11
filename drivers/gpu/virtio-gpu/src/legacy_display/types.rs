use alloc::{string::String, sync::Arc, vec::Vec};
use core::fmt;

use rdif_display::{OutputId, OutputKind};

use crate::render::{Backing, BufferHandle, Completion, PixelFormat};

/// Legacy scanout mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mode {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Zero means the device does not report a refresh rate.
    pub refresh_millihz: u32,
}

/// Legacy snapshot of a scanout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputInfo {
    /// Output identifier.
    pub id: OutputId,
    /// Display name reported to the OS.
    pub name: String,
    /// Type of output.
    pub kind: OutputKind,
    /// Whether the scanout is connected.
    pub connected: bool,
    /// Physical width and height when known.
    pub physical_size_mm: Option<(u32, u32)>,
    /// Supported scanout modes.
    pub modes: Vec<Mode>,
    /// Preferred mode when the device reports one.
    pub preferred_mode: Option<Mode>,
    /// Supported legacy pixel formats.
    pub formats: Vec<PixelFormat>,
}

/// Damage rectangle in framebuffer coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    /// Horizontal origin in pixels.
    pub x: u32,
    /// Vertical origin in pixels.
    pub y: u32,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

/// Scanout may refer to a GPU-owned resource or a display-only allocation.
#[derive(Clone)]
pub enum ScanoutBuffer {
    /// Resource owned by this VirtIO GPU.
    Gpu(BufferHandle),
    /// Memory not yet represented by a device resource.
    Backing(Arc<dyn Backing>),
}

impl fmt::Debug for ScanoutBuffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Gpu(handle) => f.debug_tuple("Gpu").field(handle).finish(),
            Self::Backing(backing) => f
                .debug_struct("Backing")
                .field("len", &backing.len())
                .field("domain_id", &backing.domain_id())
                .finish(),
        }
    }
}

/// Image and layout for a legacy scanout.
#[derive(Debug, Clone)]
pub struct Framebuffer {
    /// Storage for the pixels.
    pub buffer: ScanoutBuffer,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Row pitch in bytes.
    pub stride: u32,
    /// Start of pixels relative to the buffer, in bytes.
    pub offset: usize,
    /// Packed pixel format.
    pub format: PixelFormat,
}

impl Framebuffer {
    /// Minimum allocation size for the visible plane, or `None` on overflow
    /// or impossible geometry. The display driver still checks its own limits.
    pub fn required_len(&self) -> Option<usize> {
        let range = rdif_image::packed_linear_range(
            rdif_image::Size {
                width: self.width,
                height: self.height,
            },
            self.format.fourcc(),
            rdif_image::PlaneLayout {
                memory_index: 0,
                offset: u64::try_from(self.offset).ok()?,
                stride: self.stride,
            },
            rdif_image::RowPadding::VisibleExtent,
        )
        .ok()?;
        usize::try_from(range.end).ok()
    }
}

/// Complete state of one output. `framebuffer: None` disables scanout.
#[derive(Debug, Clone)]
pub struct DisplayState {
    /// Target output.
    pub output: OutputId,
    /// Selected mode, if enabled.
    pub mode: Option<Mode>,
    /// Framebuffer, if enabled.
    pub framebuffer: Option<Framebuffer>,
    /// Damaged framebuffer regions.
    pub damage: Vec<Rect>,
}

/// Notifications from the compatibility scanout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayEvent {
    /// An output changed connection or mode.
    OutputChanged(OutputId),
    /// A legacy commit completed.
    CommitCompleted {
        /// Output that was committed.
        output: OutputId,
        /// Legacy completion value.
        completion: Completion,
    },
}
