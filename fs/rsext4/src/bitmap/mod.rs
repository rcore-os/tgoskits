//! Bitmap primitives for block and inode allocation tracking.

pub mod bitmap_utils;
mod block;
mod error;
mod inode;
pub(crate) mod ops;
#[cfg(feature = "verus")]
pub(crate) mod verification;

pub use block::BlockBitmap;
pub use error::BitmapError;
pub use inode::InodeBitmap;
