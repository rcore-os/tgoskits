//! Concrete filesystem implementations assembled by the embedding runtime.

#![no_std]

#[cfg(any(
    feature = "fat",
    feature = "ext4",
    feature = "kext4",
    feature = "overlay",
    feature = "memory",
    feature = "squashfs"
))]
extern crate alloc;
#[cfg(test)]
extern crate ax_runtime;
#[cfg(test)]
extern crate std;

// Cargo unifies additive features. Only kext4 owns the ext4 registration
// when another consumer also enables the legacy backend.
#[cfg(all(feature = "ext4", feature = "kext4"))]
use rsext4 as _;

#[cfg(feature = "fat")]
mod fat;

#[cfg(feature = "fat")]
pub use fat::register_vfat;

/// Extended filesystem adapter for block-backed volumes.
#[cfg(any(feature = "ext4", feature = "kext4"))]
pub mod ext4;

#[cfg(feature = "overlay")]
pub mod overlay;

#[cfg(feature = "memory")]
pub mod memory;

#[cfg(feature = "squashfs")]
mod squashfs;

#[cfg(feature = "squashfs")]
pub use squashfs::register_squashfs;
