use super::{Board, TARGET_AARCH64};

/// Board identity for the `orangepi-5-plus` AArch64 platform.
pub static ORANGEPI_5_PLUS: Board = Board {
    id: "orangepi-5-plus",
    target: TARGET_AARCH64,
};
