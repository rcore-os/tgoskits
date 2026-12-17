use ax_config::{CommonDefaults, CommonPreset, LogLevel, boards};

use super::StarryPreset;

pub(super) static ESP32S31: StarryPreset = StarryPreset {
    name: "esp32s31",
    common: CommonPreset::new(
        &boards::ESP32S31,
        CommonDefaults {
            log: LogLevel::Info,
            max_cpu_num: Some(1),
            ..CommonDefaults::DEFAULT
        },
    )
    // The board's 6 MiB linux partition holds the kernel next to the manifest;
    // the default `opt-level=3` build does not fit, so the board recipe trades
    // code size for speed.
    .with_rustflags(&["-Copt-level=z"])
    .with_feature_sets(&[&["starry-kernel/esp32s31-wifi"]])
    .with_env(&[
        ("SOMEBOOT_RISCV32_KERNEL_LOAD_PADDR", "0x50000000"),
        ("SOMEBOOT_RISCV32_KERNEL_LOAD_VADDR", "0xC0000000"),
        ("SOMEBOOT_RISCV32_PAGE_OFFSET", "0x60000000"),
        // The board keeps its full high-half direct map in 16 MiB of SRAM; cap
        // the scheduler's per-thread storage so userspace still gets a heap.
        ("AX_TASK_THREAD_CAPACITY", "256"),
        (
            "SOMEBOOT_BUILTIN_DTB",
            "components/ax-config/src/boards/esp32s31.dtb",
        ),
        (
            "SOMEBOOT_BUILTIN_INITRAMFS",
            "scripts/esp32s31/initramfs.cpio",
        ),
        ("AXBUILD_POST_BUILD", "scripts/esp32s31/pack.py"),
        ("ESP32S31_OUT_SUBDIR", "esp32s31-starry"),
    ]),
    fit_its: None,
};
