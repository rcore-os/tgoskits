//! Display output and scanout control interfaces for GPU and display drivers.

#![no_std]

extern crate alloc;

mod error;
mod interface;
mod types;

pub use error::*;
pub use interface::*;
pub use rdif_base::{DriverGeneric, KError, io};
pub use rdif_gpu::{Completion, CompletionStatus, PixelFormat};
pub use types::*;
