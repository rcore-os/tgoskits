use super::{Board, TARGET_RISCV32};

/// Board identity for the `qemu-riscv32` QEMU target.
pub static QEMU_RISCV32: Board = Board {
    id: "qemu-riscv32",
    target: TARGET_RISCV32,
};
