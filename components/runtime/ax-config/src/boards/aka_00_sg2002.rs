use super::{Board, TARGET_RISCV64};

/// Board identity for the `aka-00-sg2002` RISC-V platform.
pub static AKA_00_SG2002: Board = Board {
    id: "aka-00-sg2002",
    target: TARGET_RISCV64,
};
