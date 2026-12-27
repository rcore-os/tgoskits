//! Built-in ArceOS recipes; input decoding remains owned by the request resolver.

mod esp32s31;
mod orangepi_5_plus;
mod qemu_aarch64;
mod qemu_loongarch64;
mod qemu_riscv32;
mod qemu_riscv64;
mod qemu_x86_64;

use ax_config::CommonPreset;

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

pub(crate) static PRESETS: &[&ArceosPreset] = &[
    &esp32s31::ESP32S31,
    &esp32s31::ESP32S31_USPACE,
    &orangepi_5_plus::ORANGEPI_5_PLUS,
    &qemu_aarch64::QEMU_AARCH64,
    &qemu_loongarch64::QEMU_LOONGARCH64,
    &qemu_riscv32::QEMU_RISCV32,
    &qemu_riscv64::QEMU_RISCV64,
    &qemu_x86_64::QEMU_X86_64,
];

pub(crate) fn find_preset(name: &str) -> Option<&'static ArceosPreset> {
    PRESETS.iter().copied().find(|preset| preset.name == name)
}

pub(crate) fn default_qemu_preset(target: &str) -> Option<&'static ArceosPreset> {
    use ax_config::boards::*;
    match target {
        TARGET_AARCH64 => Some(&qemu_aarch64::QEMU_AARCH64),
        TARGET_RISCV32 => Some(&qemu_riscv32::QEMU_RISCV32),
        TARGET_RISCV64 => Some(&qemu_riscv64::QEMU_RISCV64),
        TARGET_LOONGARCH64 => Some(&qemu_loongarch64::QEMU_LOONGARCH64),
        TARGET_X86_64 => Some(&qemu_x86_64::QEMU_X86_64),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, path::PathBuf};

    use super::*;

    fn workspace_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .unwrap()
    }

    #[test]
    fn presets_materialize_valid_unique_configs_with_existing_workspace_assets() {
        let root = workspace_root();
        let mut names = BTreeSet::new();
        for preset in PRESETS {
            assert!(
                names.insert(preset.name),
                "duplicate ArceOS preset {}",
                preset.name
            );
            let config = preset.materialize();
            config
                .validate()
                .unwrap_or_else(|error| panic!("preset {} is invalid: {error}", preset.name));
            let target = config
                .common
                .target
                .as_deref()
                .unwrap_or_else(|| panic!("preset {} has no target", preset.name));
            let arch = crate::context::arch_for_target_checked(target).unwrap();
            if arch == "riscv32" {
                assert_eq!(
                    config.common.max_cpu_num,
                    Some(1),
                    "preset {} must select one hart on RISC-V32",
                    preset.name
                );
            }
            for key in ["SOMEBOOT_BUILTIN_DTB", "AXBUILD_POST_BUILD"] {
                if let Some(value) = config.common.env.get(key) {
                    let asset = root.join(value);
                    assert!(
                        asset.is_file(),
                        "preset {} `{key}` references missing asset {}",
                        preset.name,
                        asset.display()
                    );
                }
            }
        }
        for target in crate::context::supported_targets() {
            if let Some(preset) = default_qemu_preset(&target) {
                assert!(
                    PRESETS
                        .iter()
                        .any(|candidate| candidate.name == preset.name),
                    "default QEMU preset {} for {target} is not registered",
                    preset.name
                );
            }
        }
    }

    #[test]
    fn esp32s31_preset_wires_board_packaging_and_builtin_dtb() {
        let preset = find_preset("esp32s31").expect("esp32s31 preset");
        let config = preset.materialize();
        assert_eq!(config.package.as_deref(), Some("arceos-helloworld"));
        assert_eq!(
            config.common.target.as_deref(),
            Some(ax_config::boards::TARGET_RISCV32)
        );
        assert_eq!(config.common.max_cpu_num, Some(1));
        assert!(config.freestanding);
        assert!(!config.to_bin);
        assert_eq!(
            config
                .common
                .env
                .get("AXBUILD_POST_BUILD")
                .map(String::as_str),
            Some("scripts/esp32s31/pack.py")
        );
        assert_eq!(
            config
                .common
                .env
                .get("SOMEBOOT_BUILTIN_DTB")
                .map(String::as_str),
            Some("components/ax-config/src/boards/esp32s31.dtb")
        );
        assert!(workspace_root().join("scripts/esp32s31/pack.py").is_file());
    }
}
