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
    pub image: I,
    pub rect: Rect,
}

/// Source and destination of a two-image operation.
#[derive(Debug, Clone)]
pub struct Transfer<I = Arc<ImageMapping>> {
    pub src: Surface<I>,
    pub dst: Surface<I>,
}

/// YUV matrix and quantization range for RGB/YUV conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CscStandard {
    Bt601Limited,
    Bt601Full,
    Bt709Limited,
}

/// A single 2D operation, with owned image references.
/// Drivers accept only the default, device-mapped form; adapters may use a
/// different image representation while resolving their own resource handles.
#[derive(Debug, Clone)]
pub enum BlitOperation<I = Arc<ImageMapping>> {
    /// Same format and extent, with no resampling.
    Copy(Transfer<I>),
    /// Solid color, packed in the destination format's memory byte order.
    Fill { dst: Surface<I>, color: u32 },
    /// Crop, resample and/or place within the destination, without a YUV/RGB matrix.
    Transform(Transfer<I>),
    /// Change pixel format, optionally using a YUV/RGB matrix and resampling.
    Convert {
        images: Transfer<I>,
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BlitCapabilities {
    pub copy: bool,
    pub fill: bool,
    pub transform: bool,
    pub convert: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BlitError {
    #[error("invalid image layout: {0}")]
    Layout(#[from] LayoutError),
    #[error("invalid blit geometry")]
    Geometry,
    #[error("unsupported operation or image format")]
    Unsupported,
    #[error("mapping is incompatible with this device or access")]
    Mapping,
    #[error("image planes overlap")]
    Overlap,
    #[error("unable to allocate operation resources")]
    NoMemory,
    #[error("operation identities are exhausted")]
    IdExhausted,
    #[error("device is offline")]
    Offline,
    #[error("hardware fault (status {0:#x})")]
    Hardware(u32),
    #[error("device completion timed out")]
    Timeout,
}

pub type BlitCompletion = Completion<(), BlitError>;
pub type BlitSubmission = Result<Submission<()>, SubmitError<BlitOperation, BlitError>>;

/// Task-context interface for an exclusive device owner.
pub trait BlitDevice: DriverGeneric {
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
