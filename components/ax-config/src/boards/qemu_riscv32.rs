use super::{Board, TARGET_RISCV32};

pub static QEMU_RISCV32: Board = Board {
    id: "qemu-riscv32",
    target: TARGET_RISCV32,
};
