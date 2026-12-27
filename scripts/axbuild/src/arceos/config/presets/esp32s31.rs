use ax_config::{CommonDefaults, CommonPreset, LogLevel, boards};

use super::ArceosPreset;

pub(super) static ESP32S31: ArceosPreset = ArceosPreset {
    name: "esp32s31",
    common: CommonPreset::new(
        &boards::ESP32S31,
        CommonDefaults {
            log: LogLevel::Info,
            max_cpu_num: Some(1),
            ..CommonDefaults::DEFAULT
        },
    )
    .with_feature_sets(&[&["ax-std/net", "ax-std/esp32s31-dwmac"]])
    .with_env(&[
        ("SOMEBOOT_RISCV32_KERNEL_LOAD_PADDR", "0x50000000"),
        (
            "SOMEBOOT_BUILTIN_DTB",
            "components/ax-config/src/boards/esp32s31.dtb",
        ),
        ("AXBUILD_POST_BUILD", "scripts/esp32s31/pack.py"),
        ("ESP32S31_OUT_SUBDIR", "esp32s31-arceos"),
    ]),
    package: "arceos-helloworld",
    to_bin: false,
    freestanding: true,
    app_c: None,
};

pub(super) static ESP32S31_USPACE: ArceosPreset = ArceosPreset {
    name: "esp32s31-uspace",
    common: CommonPreset::new(
        &boards::ESP32S31,
        CommonDefaults {
            log: LogLevel::Info,
            max_cpu_num: Some(1),
            ..CommonDefaults::DEFAULT
        },
    )
    .with_feature_sets(&[&["ax-std/uspace", "ax-std/net", "ax-std/esp32s31-dwmac"]])
    .with_env(&[
        ("SOMEBOOT_RISCV32_KERNEL_LOAD_PADDR", "0x50000000"),
        ("SOMEBOOT_RISCV32_KERNEL_LOAD_VADDR", "0xC0000000"),
        ("SOMEBOOT_RISCV32_PAGE_OFFSET", "0x60000000"),
        (
            "SOMEBOOT_BUILTIN_DTB",
            "components/ax-config/src/boards/esp32s31.dtb",
        ),
    ]),
    package: "arceos-helloworld",
    to_bin: false,
    freestanding: true,
    app_c: None,
};
