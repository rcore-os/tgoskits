//! Concrete filesystem implementations assembled by the embedding runtime.

#![no_std]

#[cfg(feature = "fat")]
extern crate alloc;
#[cfg(test)]
extern crate ax_runtime;
#[cfg(test)]
extern crate std;

#[cfg(feature = "fat")]
mod fat;

#[cfg(feature = "fat")]
pub use fat::register_vfat;
