use super::{Board, TARGET_LOONGARCH64};

/// Board identity for the `jl-lsgd2k10` LoongArch64 platform.
pub static JL_LSGD2K10: Board = Board {
    id: "jl-lsgd2k10",
    target: TARGET_LOONGARCH64,
};
