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
    .with_env(&[
        ("SOMEBOOT_RISCV32_KERNEL_LOAD_PADDR", "0x50000000"),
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
