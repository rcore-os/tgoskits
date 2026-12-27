use super::{Board, TARGET_RISCV32};

/// Board identity for the Espressif ESP32-S31 target.
pub static ESP32S31: Board = Board {
    id: "esp32s31",
    target: TARGET_RISCV32,
};
