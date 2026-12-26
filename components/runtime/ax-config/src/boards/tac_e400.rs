use super::{Board, TARGET_AARCH64};

/// Board identity for the `tac-e400` AArch64 platform.
pub static TAC_E400: Board = Board {
    id: "tac-e400",
    target: TARGET_AARCH64,
};
