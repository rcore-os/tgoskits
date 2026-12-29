use ax_config::{CommonDefaults, CommonPreset, LogLevel, boards};

use super::AxvisorPreset;

pub(super) static ROCK_4D: AxvisorPreset = AxvisorPreset {
    name: "rock-4d",
    common: CommonPreset::new(
        &boards::ROCK_4D,
        CommonDefaults {
            log: LogLevel::Info,
            max_cpu_num: Some(8),
            ..CommonDefaults::DEFAULT
        },
    )
    .with_feature_sets(&[&["ax-driver/rockchip-dwmmc"]]),
    vm_configs: &["platforms/axplat-dyn/boards/rock-4d/axvisor/guests/linux-smp1.toml"],
};
