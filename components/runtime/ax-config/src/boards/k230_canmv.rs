use super::{Board, TARGET_RISCV64};

/// Board identity for the `k230-canmv` RISC-V platform.
pub static K230_CANMV: Board = Board {
    id: "k230-canmv",
    target: TARGET_RISCV64,
};
