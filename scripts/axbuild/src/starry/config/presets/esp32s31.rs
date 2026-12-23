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
                // Worker stacks share the limited S31 heap with TCP and page cache.
                // User trap stacks have a separate 64 KiB budget in starry-kernel.
                task_stack_size: Some(0x8000),
                ..CommonDefaults::DEFAULT.runtime
            },
            ..CommonDefaults::DEFAULT
        },
    ),
    fit_its: None,
};
