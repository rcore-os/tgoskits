//! ACPICA 20260930, compiled freestanding from unchanged upstream C.
#![no_std]
extern crate alloc;
#[cfg(any(test, feature = "host-test"))]
extern crate std;
pub mod backend;
mod engine;
#[cfg(feature = "host-test")]
pub mod host;
mod osl;
pub use engine::{Engine, Mode, Node, Value};
pub use osl::aml_error_count;
/// An unmodified 32-bit ACPICA status code.
pub type Status = u32;
/// ACPICA success status (`AE_OK`).
pub const OK: Status = 0;
/// Generic ACPICA failure status (`AE_ERROR`).
pub const ERROR: Status = 1;
/// ACPICA allocation failure (`AE_NO_MEMORY`).
pub const NO_MEMORY: Status = 4;
/// ACPICA duplicate-object or registration failure (`AE_ALREADY_EXISTS`).
pub const ALREADY_EXISTS: Status = 7;
/// ACPICA unsupported-function status (`AE_SUPPORT`).
pub const SUPPORT: Status = 15;
/// ACPICA size or count limit exceeded (`AE_LIMIT`).
pub const LIMIT: Status = 16;
/// ACPICA operation timeout (`AE_TIME`).
pub const TIME: Status = 17;
/// ACPICA invalid argument status (`AE_BAD_PARAMETER`).
pub const BAD_PARAMETER: Status = 0x1001;
/// ACPICA unexpected object type (`AE_TYPE`).
pub const TYPE: Status = 0x0008;
#[cfg(test)]
unsafe extern "C" {
    fn acpica_interpreter_abi_width() -> u32;
}
#[cfg(test)]
mod tests {
    #[test]
    fn c_size_matches_rust() {
        // SAFETY: constant, side-effect-free C ABI query.
        assert_eq!(
            unsafe { super::acpica_interpreter_abi_width() },
            usize::BITS
        );
    }
}

pub mod resources;

pub mod ec;

pub mod thermal;

pub mod routing;

pub mod gpe;
