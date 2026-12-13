use super::{Board, TARGET_RISCV32};

/// ESP32-S31: dual-core RV32IMAC, 16 MB flash + 16 MB PSRAM.
pub static ESP32S31: Board = Board {
    id: "esp32s31",
    target: TARGET_RISCV32,
};
