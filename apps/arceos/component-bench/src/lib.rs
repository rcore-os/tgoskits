//! Cross-crate benchmark operation and crate interface.

#![no_std]

const OP_MULTIPLIER: u64 = 0x9e37_79b9_7f4a_7c15;
const OP_ROTATE: u32 = 17;
const OP_SHIFT: u32 = 29;

/// Runs the shared deterministic data-dependent `u64` arithmetic inline.
#[inline(always)]
pub fn inline_operation(value: u64) -> u64 {
    let mixed = value.wrapping_mul(OP_MULTIPLIER);
    mixed.rotate_left(OP_ROTATE) ^ (mixed >> OP_SHIFT)
}

/// Runs the shared non-inlineable operation measured by the direct and interface paths.
#[inline(never)]
pub fn run_operation(value: u64) -> u64 {
    inline_operation(value)
}

/// Interface used to call [`run_operation`] through `ax-crate-interface`.
#[ax_crate_interface::def_interface]
pub trait ComponentOperation {
    /// Runs the shared operation across the crate interface.
    fn run(value: u64) -> u64;
}

/// Provider that binds the crate interface to [`run_operation`].
pub struct OperationProvider;

#[ax_crate_interface::impl_interface]
impl ComponentOperation for OperationProvider {
    fn run(value: u64) -> u64 {
        run_operation(value)
    }
}
