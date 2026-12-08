//! Shared board identities and genuinely cross-OS feature fragments.

use crate::{Board, ConfigError};

pub const TARGET_AARCH64: &str = "aarch64-unknown-none-softfloat";
pub const TARGET_RISCV32: &str = "riscv32imac-unknown-none-elf";
pub const TARGET_RISCV64: &str = "riscv64gc-unknown-none-elf";
pub const TARGET_LOONGARCH64: &str = "loongarch64-unknown-none-softfloat";
pub const TARGET_X86_64: &str = "x86_64-unknown-none";

pub mod features;

mod aka_00_sg2002;
mod asus_nuc15crh_x86_64;
mod esp32s31_korvo_1;
mod jl_lsgd2k10;
mod k230_canmv;
mod licheerv_nano_sg2002;
mod ls2k1000;
mod orangepi_5_plus;
mod phytiumpi;
mod qemu_aarch64;
mod qemu_loongarch64;
mod qemu_riscv64;
mod qemu_x86_64;
mod rdk_s100;
mod roc_rk3568_pc;
mod rock_4d;
mod tac_e400;
mod visionfive2;

pub use aka_00_sg2002::AKA_00_SG2002;
pub use asus_nuc15crh_x86_64::ASUS_NUC15CRH_X86_64;
pub use esp32s31_korvo_1::ESP32S31_KORVO_1;
pub use jl_lsgd2k10::JL_LSGD2K10;
pub use k230_canmv::K230_CANMV;
pub use licheerv_nano_sg2002::LICHEERV_NANO_SG2002;
pub use ls2k1000::LS2K1000;
pub use orangepi_5_plus::ORANGEPI_5_PLUS;
pub use phytiumpi::PHYTIUMPI;
pub use qemu_aarch64::QEMU_AARCH64;
pub use qemu_loongarch64::QEMU_LOONGARCH64;
pub use qemu_riscv64::QEMU_RISCV64;
pub use qemu_x86_64::QEMU_X86_64;
pub use rdk_s100::RDK_S100;
pub use roc_rk3568_pc::ROC_RK3568_PC;
pub use rock_4d::ROCK_4D;
pub use tac_e400::TAC_E400;
pub use visionfive2::VISIONFIVE2;

/// Link layout and peripherals supplied by a statically described board.
pub struct StaticBoard {
    pub model: &'static str,
    pub linker_script: &'static str,
    pub panel: Option<RgbPanel>,
}

/// Wiring and signal timing of a native 16-bit RGB panel.
pub struct RgbPanel {
    pub pins: [u8; 20],
    pub pixel_clock_hz: u32,
    pub falling_pixel_clock: bool,
    pub de_high: bool,
    pub horizontal: AxisTiming,
    pub vertical: AxisTiming,
}

/// Native RGB scan timing along one axis, in pixels or scan lines.
pub struct AxisTiming {
    pub active: u32,
    pub sync: u32,
    pub back_porch: u32,
    pub front_porch: u32,
    pub sync_high: bool,
}

/// Loads the build profile's static board resources and tracks changes for Cargo.
pub fn load_static_board() -> Result<Option<&'static StaticBoard>, ConfigError> {
    println!("cargo:rerun-if-env-changed=AX_BOARD");
    match crate::runtime::capture("AX_BOARD")? {
        None => Ok(None),
        Some(id) if id == ESP32S31_KORVO_1.id => Ok(Some(&esp32s31_korvo_1::RESOURCES)),
        Some(id) => Err(ConfigError::invalid(
            "AX_BOARD",
            id,
            "a supported static board",
        )),
    }
}
