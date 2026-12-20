use super::{Board, TARGET_RISCV64};

/// Board identity for the `licheerv-nano-sg2002` RISC-V platform.
pub static LICHEERV_NANO_SG2002: Board = Board {
    id: "licheerv-nano-sg2002",
    target: TARGET_RISCV64,
};
