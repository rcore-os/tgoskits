use super::{Board, TARGET_AARCH64};

/// Board identity for the `rdk-s100` AArch64 platform.
pub static RDK_S100: Board = Board {
    id: "rdk-s100",
    target: TARGET_AARCH64,
};
