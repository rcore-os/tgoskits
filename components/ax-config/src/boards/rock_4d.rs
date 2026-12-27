use super::{Board, TARGET_AARCH64};

/// Board identity for the `rock-4d` AArch64 platform.
pub static ROCK_4D: Board = Board {
    id: "rock-4d",
    target: TARGET_AARCH64,
};
