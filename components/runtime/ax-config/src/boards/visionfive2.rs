use super::{Board, TARGET_RISCV64};

/// Board identity for the `visionfive2` RISC-V platform.
pub static VISIONFIVE2: Board = Board {
    id: "visionfive2",
    target: TARGET_RISCV64,
};
