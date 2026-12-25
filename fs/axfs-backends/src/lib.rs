//! Concrete filesystem implementations assembled by the embedding runtime.

#![no_std]

#[cfg(any(
    feature = "fat",
    feature = "ext4",
    feature = "overlay",
    feature = "memory",
    feature = "squashfs"
))]
extern crate alloc;
#[cfg(test)]
extern crate ax_runtime;
#[cfg(test)]
extern crate std;

#[cfg(feature = "fat")]
mod fat;

#[cfg(feature = "fat")]
pub use fat::register_vfat;

/// Extended filesystem adapter for block-backed volumes.
#[cfg(feature = "ext4")]
pub mod ext4;

#[cfg(feature = "overlay")]
pub mod overlay;

#[cfg(feature = "memory")]
pub mod memory;

#[cfg(feature = "squashfs")]
mod squashfs;

#[cfg(feature = "squashfs")]
pub use squashfs::register_squashfs;
