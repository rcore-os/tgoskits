//! Portable 2D operations over device-mapped images.
#![no_std]

extern crate alloc;

use alloc::sync::Arc;

pub use rdif_base::{
    DriverGeneric,
    operation::{Completion, OperationId, Submission, SubmitError},
};
pub use rdif_image::{ImageMapping, LayoutError, Point, Rect, Size};

/// One image and the window used by an operation.
#[derive(Debug, Clone)]
pub struct Surface<I = Arc<ImageMapping>> {
    /// Image the operation reads from or writes to.
    pub image: I,
    /// Window the operation touches inside `image`, in image pixels.
    pub rect: Rect,
}

/// Source and destination of a two-image operation.
#[derive(Debug, Clone)]
pub struct Transfer<I = Arc<ImageMapping>> {
    /// Image and window the operation reads from.
    pub src: Surface<I>,
    /// Image and window the operation writes to.
    pub dst: Surface<I>,
}

/// YUV matrix and quantization range for RGB/YUV conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CscStandard {
    /// BT.601 matrix with the limited (studio) quantization range.
    Bt601Limited,
    /// BT.601 matrix with the full quantization range.
    Bt601Full,
    /// BT.709 matrix with the limited (studio) quantization range.
    Bt709Limited,
}

/// A single 2D operation, with owned image references.
/// Drivers accept only the default, device-mapped form; adapters may use a
/// different image representation while resolving their own resource handles.
#[derive(Debug, Clone)]
pub enum BlitOperation<I = Arc<ImageMapping>> {
    /// Same format and extent, with no resampling.
    Copy(
        /// Source and destination of the copy.
        Transfer<I>,
    ),
    /// Solid color, packed in the destination format's memory byte order.
    Fill {
        /// Destination window that receives the color.
        dst: Surface<I>,
        /// Color in the destination format, packed in that format's memory byte order.
        color: u32,
    },
    /// Crop, resample and/or place within the destination, without a YUV/RGB matrix.
    Transform(
        /// Source and destination of the transform.
        Transfer<I>,
    ),
    /// Change pixel format, optionally using a YUV/RGB matrix and resampling.
    Convert {
        /// Source and destination of the conversion.
        images: Transfer<I>,
        /// YUV/RGB matrix and range, or `None` when no matrix conversion applies.
        csc: Option<CscStandard>,
    },
}

/// Supported operation classes. `check` determines the supported subset
/// for a concrete format, rectangle and mapping combination.
impl<I> BlitOperation<I> {
    /// Translate storage while preserving all geometry and operation parameters.
    pub fn try_map_images<J, E>(
        self,
        mut map: impl FnMut(I) -> Result<J, E>,
    ) -> Result<BlitOperation<J>, E> {
        let mut surface = |s: Surface<I>| {
            Ok::<_, E>(Surface {
                image: map(s.image)?,
                rect: s.rect,
            })
        };
        let mut transfer = |t: Transfer<I>| {
            Ok::<_, E>(Transfer {
                src: surface(t.src)?,
                dst: surface(t.dst)?,
            })
        };
        Ok(match self {
            Self::Copy(t) => BlitOperation::Copy(transfer(t)?),
            Self::Transform(t) => BlitOperation::Transform(transfer(t)?),
            Self::Convert { images, csc } => BlitOperation::Convert {
                images: transfer(images)?,
                csc,
            },
            Self::Fill { dst, color } => BlitOperation::Fill {
                dst: surface(dst)?,
                color,
            },
        })
    }
}

/// Operation classes a device implements.
///
/// A `true` entry means the device implements the class; the concrete formats,
/// geometry and mappings still decide whether a given request is accepted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BlitCapabilities {
    /// Same-format copy without resampling.
    pub copy: bool,
    /// Solid color fill.
    pub fill: bool,
    /// Crop, resampling and placement without a color matrix.
    pub transform: bool,
    /// Pixel format conversion, with an optional YUV/RGB matrix.
    pub convert: bool,
}

/// Failure of a blit check, a submission or a pending operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BlitError {
    /// An image does not describe a valid linear layout.
    #[error("invalid image layout: {0}")]
    Layout(
        /// The layout or bounds check that failed.
        #[from]
        LayoutError,
    ),
    /// A rectangle is empty, reaches outside its image, or is not aligned for its format.
    #[error("invalid blit geometry")]
    Geometry,
    /// The device cannot perform this operation, format or parameter combination.
    #[error("unsupported operation or image format")]
    Unsupported,
    /// A mapping does not fit this device's DMA domain or direction, or its access
    /// lease is unusable.
    #[error("mapping is incompatible with this device or access")]
    Mapping,
    /// Two plane byte ranges the operation reads or writes overlap each other.
    #[error("image planes overlap")]
    Overlap,
    /// The driver could not allocate the resources the operation needs.
    #[error("unable to allocate operation resources")]
    NoMemory,
    /// No free operation identity or resource slot is left.
    #[error("operation identities are exhausted")]
    IdExhausted,
    /// The device is closed or quarantined and accepts no new work.
    #[error("device is offline")]
    Offline,
    /// The device reported a hardware fault.
    #[error("hardware fault (status {0:#x})")]
    Hardware(
        /// Status word captured from the device when the fault was detected.
        u32,
    ),
    /// The device did not complete the operation within the driver's limit.
    #[error("device completion timed out")]
    Timeout,
}

/// Terminal result of one blit operation: `()` on success, otherwise the failure.
pub type BlitCompletion = Completion<(), BlitError>;
/// Answer to a submission; a rejected request comes back to the caller in the error.
pub type BlitSubmission = Result<Submission<()>, SubmitError<BlitOperation, BlitError>>;

/// Task-context interface for an exclusive device owner.
pub trait BlitDevice: DriverGeneric {
    /// Returns which operation classes this device implements.
    fn capabilities(&self) -> BlitCapabilities;

    /// Check the request without touching hardware, transferring ownership,
    /// acquiring access leases or synchronizing caches. Does not reserve space.
    /// Checks that require lease-only address information must still run
    /// before hardware publication in `submit`.
    fn check(&self, request: &BlitOperation) -> Result<(), BlitError>;

    /// Revalidate and accept work. On rejection, ownership stays with the
    /// caller; `Busy` does not publish any work or change hardware state.
    fn submit(&mut self, request: BlitOperation) -> BlitSubmission;

    /// Advance actual device work and deliver each pending operation's result
    /// once. A failed result does not imply the device has stopped accessing memory.
    fn service(&mut self, complete: &mut dyn FnMut(BlitCompletion));
}
