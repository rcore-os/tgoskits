use ax_config::{CommonDefaults, CommonPreset, LogLevel, boards};

use super::StarryPreset;

pub(super) static QEMU_RISCV32: StarryPreset = StarryPreset {
    name: "qemu-riscv32",
    common: CommonPreset::new(
        &boards::QEMU_RISCV32,
        CommonDefaults {
            log: LogLevel::Info,
            max_cpu_num: Some(1),
            ..CommonDefaults::DEFAULT
        },
    )
    .with_feature_sets(&[&["ax-driver/serial"]])
    .with_env(&[
        ("SOMEBOOT_RISCV32_KERNEL_LOAD_PADDR", "0x80400000"),
        ("SOMEBOOT_RISCV32_KERNEL_LOAD_VADDR", "0xF0000000"),
        // Direct-map VAs are `PAGE_OFFSET + paddr`; with RAM at
        // 0x80000000..0x90000000 this must stay below VM_LOAD_ADDRESS.
        ("SOMEBOOT_RISCV32_PAGE_OFFSET", "0x60000000"),
    ]),
    fit_its: None,
};
