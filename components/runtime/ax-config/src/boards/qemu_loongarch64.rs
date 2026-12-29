use super::{Board, TARGET_LOONGARCH64};

/// Board identity for the `qemu-loongarch64` QEMU target.
pub static QEMU_LOONGARCH64: Board = Board {
    id: "qemu-loongarch64",
    target: TARGET_LOONGARCH64,
};
