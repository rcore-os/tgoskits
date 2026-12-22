use alloc::{string::String, sync::Arc, vec::Vec};
use core::fmt;

use rdif_gpu::{Backing, BufferHandle, Completion, PixelFormat};

/// Opaque identifier for one display output within a controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct OutputId(u32);

impl OutputId {
    /// Creates an output identifier from its controller-specific numeric value.
    pub const fn new(id: u32) -> Self {
        Self(id)
    }

    /// Returns the raw numeric identifier.
    pub const fn id(self) -> u32 {
        self.0
    }
}

/// Display mode geometry and refresh rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mode {
    /// Horizontal active resolution in pixels.
    pub width: u32,
    /// Vertical active resolution in pixels.
    pub height: u32,
    /// Zero means the device does not report a refresh rate.
    pub refresh_millihz: u32,
}

/// Fixed information and connection state for one display output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputInfo {
    /// Identifier of this output.
    pub id: OutputId,
    /// Human-readable connector or output name.
    pub name: String,
    /// Physical or virtual connector category.
    pub kind: OutputKind,
    /// Whether a display sink is currently connected.
    pub connected: bool,
    /// Physical active area as `(width, height)` in millimeters, when reported.
    pub physical_size_mm: Option<(u32, u32)>,
    /// Display modes supported by this output.
    pub modes: Vec<Mode>,
    /// Driver-preferred mode, if one is advertised.
    pub preferred_mode: Option<Mode>,
    /// Pixel formats accepted for scanout on this output.
    pub formats: Vec<PixelFormat>,
}

/// Connector category of a display output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputKind {
    /// Connector type is unknown or was not reported.
    Unknown,
    /// Virtual or headless output.
    Virtual,
    /// Internal panel or built-in connector.
    Internal,
    /// HDMI connector.
    Hdmi,
    /// DisplayPort connector.
    DisplayPort,
    /// VGA or other analog connector.
    Vga,
}

/// Axis-aligned rectangle in pixel coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    /// Left edge x coordinate in pixels.
    pub x: u32,
    /// Top edge y coordinate in pixels.
    pub y: u32,
    /// Rectangle width in pixels.
    pub width: u32,
    /// Rectangle height in pixels.
    pub height: u32,
}

/// Scanout may refer to a GPU-owned resource or a display-only allocation.
#[derive(Clone)]
pub enum ScanoutBuffer {
    /// GPU-owned buffer identified by a device-local handle.
    Gpu(BufferHandle),
    /// Display-owned backing allocation shared through a trait object.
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

/// Description of the framebuffer region scanned out from a backing resource.
#[derive(Debug, Clone)]
pub struct Framebuffer {
    /// Backing resource that supplies the pixels.
    pub buffer: ScanoutBuffer,
    /// Visible framebuffer width in pixels.
    pub width: u32,
    /// Visible framebuffer height in pixels.
    pub height: u32,
    /// Distance in bytes between the starts of consecutive rows.
    pub stride: u32,
    /// Byte offset from the start of `buffer` to the visible first row.
    pub offset: usize,
    /// Pixel format of the scanned-out data.
    pub format: PixelFormat,
}

impl Framebuffer {
    /// Minimum allocation size for the visible plane, or `None` on overflow
    /// or impossible geometry. The display driver still checks its own limits.
    pub fn required_len(&self) -> Option<usize> {
        if self.width == 0 || self.height == 0 {
            return None;
        }
        let row = (self.width as usize).checked_mul(self.format.bytes_per_pixel())?;
        if (self.stride as usize) < row {
            return None;
        }
        self.offset
            .checked_add((self.height as usize - 1).checked_mul(self.stride as usize)?)?
            .checked_add(row)
    }
}

/// Complete state of one output. `framebuffer: None` disables scanout.
#[derive(Debug, Clone)]
pub struct DisplayState {
    /// Output whose state is described.
    pub output: OutputId,
    /// Selected display mode, when a mode is active.
    pub mode: Option<Mode>,
    /// Framebuffer to scan out, or `None` to disable scanout.
    pub framebuffer: Option<Framebuffer>,
    /// Regions changed since the previous scanout.
    pub damage: Vec<Rect>,
}

/// Asynchronous event emitted by a display controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayEvent {
    /// Connection or capability information for the output changed.
    OutputChanged(OutputId),
    /// A previously committed scanout change has completed.
    CommitCompleted {
        /// Output whose commit completed.
        output: OutputId,
        /// Completion token returned by the matching commit.
        completion: Completion,
    },
}
