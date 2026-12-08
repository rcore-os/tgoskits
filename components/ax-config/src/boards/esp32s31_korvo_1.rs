use super::{AxisTiming, Board, RgbPanel, StaticBoard, TARGET_RISCV32};

pub static ESP32S31_KORVO_1: Board = Board {
    id: "esp32s31-korvo-1",
    target: TARGET_RISCV32,
};

pub(super) static RESOURCES: StaticBoard = StaticBoard {
    model: "ESP32-S31-Korvo-1",
    linker_script: include_str!("esp32s31_korvo_1.ld"),
    panel: Some(RgbPanel {
        // DB0..15 followed by PCLK, DE, HSYNC and VSYNC on SUB3.
        pins: [
            8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 33, 34, 35, 36, 40, 43, 44, 45,
        ],
        pixel_clock_hz: 26_000_000,
        falling_pixel_clock: true,
        de_high: true,
        horizontal: AxisTiming {
            active: 800,
            sync: 1,
            back_porch: 40,
            front_porch: 20,
            sync_high: false,
        },
        vertical: AxisTiming {
            active: 480,
            sync: 1,
            back_porch: 10,
            front_porch: 5,
            sync_high: false,
        },
    }),
};
