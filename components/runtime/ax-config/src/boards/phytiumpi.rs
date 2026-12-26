use super::{Board, TARGET_AARCH64};

/// Board identity for the `phytiumpi` AArch64 platform.
pub static PHYTIUMPI: Board = Board {
    id: "phytiumpi",
    target: TARGET_AARCH64,
};
