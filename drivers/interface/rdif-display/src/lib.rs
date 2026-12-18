//! Display output and scanout control interfaces for GPU and display drivers.

#![no_std]

extern crate alloc;

mod types;

pub use types::{OutputId, OutputKind};

pub mod transaction;
