use super::{Board, TARGET_X86_64};

/// Board identity for the `h610-x86_64` platform.
pub static H610_X86_64: Board = Board {
    id: "h610-x86_64",
    target: TARGET_X86_64,
};
