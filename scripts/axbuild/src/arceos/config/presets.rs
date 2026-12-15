//! Built-in ArceOS recipes; input decoding remains owned by the request resolver.

use ax_config::{Board, CommonDefaults, CommonPreset, LogLevel, boards};

use super::ArceosConfig;

/// Borrowed OS policy expanded only for the current request.
#[derive(Debug)]
pub(crate) struct ArceosPreset {
    pub name: &'static str,
    pub common: CommonPreset,
    pub package: &'static str,
    pub to_bin: bool,
    pub freestanding: bool,
    pub app_c: Option<&'static str>,
}

impl ArceosPreset {
    const fn default_app(name: &'static str, common: CommonPreset) -> Self {
        Self {
            name,
            common,
            package: "arceos-helloworld",
            to_bin: false,
            freestanding: false,
            app_c: None,
        }
    }

    const fn qemu(name: &'static str, board: &'static Board) -> Self {
        Self::default_app(
            name,
            CommonPreset::new(
                board,
                CommonDefaults {
                    log: LogLevel::Warn,
                    max_cpu_num: Some(1),
                    ..CommonDefaults::DEFAULT
                },
            ),
        )
    }

    pub fn materialize(&self) -> ArceosConfig {
        ArceosConfig {
            common: self.common.materialize(),
            package: Some(self.package.to_owned()),
            to_bin: self.to_bin,
            freestanding: self.freestanding,
            app_c: self.app_c.map(Into::into),
            ..Default::default()
        }
    }
}

pub(crate) static PRESETS: &[ArceosPreset] = &[
    ArceosPreset::default_app(
        "orangepi-5-plus",
        CommonPreset::new(
            &boards::ORANGEPI_5_PLUS,
            CommonDefaults {
                log: LogLevel::Info,
                max_cpu_num: Some(8),
                ..CommonDefaults::DEFAULT
            },
        )
        .with_feature_sets(&[boards::features::RK3588_CPUFREQ]),
    ),
    ArceosPreset::qemu("qemu-aarch64", &boards::QEMU_AARCH64),
    ArceosPreset::qemu("qemu-loongarch64", &boards::QEMU_LOONGARCH64),
    ArceosPreset::qemu("qemu-riscv64", &boards::QEMU_RISCV64),
    ArceosPreset::qemu("qemu-x86_64", &boards::QEMU_X86_64),
];

pub(crate) fn find_preset(name: &str) -> Option<&'static ArceosPreset> {
    PRESETS.iter().find(|preset| preset.name == name)
}

pub(crate) fn default_qemu_preset(target: &str) -> Option<&'static ArceosPreset> {
    let name = match target {
        boards::TARGET_AARCH64 => "qemu-aarch64",
        boards::TARGET_RISCV64 => "qemu-riscv64",
        boards::TARGET_LOONGARCH64 => "qemu-loongarch64",
        boards::TARGET_X86_64 => "qemu-x86_64",
        _ => return None,
    };
    find_preset(name)
}
