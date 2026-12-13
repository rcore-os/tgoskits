use ax_config::{CommonDefaults, CommonPreset, LogLevel, boards};

use super::StarryPreset;

pub(super) static ESP32S31: StarryPreset = StarryPreset {
    name: "esp32s31",
    common: CommonPreset::new(
        &boards::ESP32S31,
        CommonDefaults {
            log: LogLevel::Info,
            ..CommonDefaults::DEFAULT
        },
    ),
    fit_its: None,
};
