use super::{Board, TARGET_AARCH64};

/// Board identity for the `roc-rk3568-pc` AArch64 platform.
pub static ROC_RK3568_PC: Board = Board {
    id: "roc-rk3568-pc",
    target: TARGET_AARCH64,
};
