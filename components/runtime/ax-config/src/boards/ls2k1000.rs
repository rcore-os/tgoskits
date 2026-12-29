use super::{Board, TARGET_LOONGARCH64};

/// Board identity for the `ls2k1000` LoongArch64 platform.
pub static LS2K1000: Board = Board {
    id: "ls2k1000",
    target: TARGET_LOONGARCH64,
};
