use ax_config::{CommonDefaults, CommonPreset, LogLevel, boards};

use super::StarryPreset;

pub(super) static ESP32S31: StarryPreset = StarryPreset {
    name: "esp32s31",
    common: CommonPreset::new(
        &boards::ESP32S31,
        CommonDefaults {
            log: LogLevel::Info,
            // ESP32-S31 只有两个 hart：加载器启动 hart 1，OpenSBI 接管 hart 0。
            max_cpu_num: Some(2),
            runtime: ax_config::RuntimeOptions {
                // PSRAM 只有 14.5 MiB，内核镜像占 8.7 MiB，默认 256 KiB 内核栈
                // 会让调度器初始化在 3～5 MiB 堆上直接 OOM。
                task_stack_size: Some(0x1_0000),
                ..CommonDefaults::DEFAULT.runtime
            },
            ..CommonDefaults::DEFAULT
        },
    ),
    fit_its: None,
};
