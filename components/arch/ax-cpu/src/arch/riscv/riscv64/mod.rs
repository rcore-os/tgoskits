//! RV64-only RISC-V extensions.

#[cfg(feature = "virtualization")]
#[path = "entry/guest.rs"]
mod guest;
#[cfg(feature = "virtualization")]
pub use guest::enter_guest;

#[cfg(feature = "virtualization")]
pub(crate) mod virtualization;
