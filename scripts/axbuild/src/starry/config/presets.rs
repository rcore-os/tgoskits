//! Built-in StarryOS recipes and their explicit packaging resources.

use ax_config::{CommonDefaults, CommonPreset, LogLevel, boards};

use super::StarryConfig;

const INFO_DEFAULTS: CommonDefaults = CommonDefaults {
    log: LogLevel::Info,
    ..CommonDefaults::DEFAULT
};

const fn info_smp(cpus: usize) -> CommonDefaults {
    CommonDefaults {
        log: LogLevel::Info,
        max_cpu_num: Some(cpus),
        ..CommonDefaults::DEFAULT
    }
}

const STARRY_QEMU_COMMON_DRIVERS: &[&str] = &[
    "ax-driver/nvme",
    "ax-driver/virtio-net",
    "ax-driver/virtio-gpu",
    "ax-driver/virtio-input",
    "ax-driver/virtio-socket",
];

/// Borrowed OS policy expanded only for the current request.
#[derive(Debug)]
pub(crate) struct StarryPreset {
    pub name: &'static str,
    pub common: CommonPreset,
    pub fit_its: Option<&'static str>,
}

impl StarryPreset {
    const fn new(name: &'static str, common: CommonPreset) -> Self {
        Self {
            name,
            common,
            fit_its: None,
        }
    }

    const fn with_fit_its(mut self, fit_its: &'static str) -> Self {
        self.fit_its = Some(fit_its);
        self
    }

    pub fn materialize(&self) -> StarryConfig {
        StarryConfig {
            common: self.common.materialize(),
            fit_its: self.fit_its.map(Into::into),
            ..Default::default()
        }
    }
}

pub(crate) static PRESETS: &[StarryPreset] = &[
    StarryPreset::new(
        "aka-00-sg2002",
        CommonPreset::new(&boards::AKA_00_SG2002, INFO_DEFAULTS).with_feature_sets(&[&[
            "starry-kernel/sg2002",
            "starry-kernel/sg2002-cvi-usb-camera",
            "axplat-dyn/thead-mae",
            "ax-driver/serial",
            "ax-driver/sg2002-dwc2",
            "ax-driver/cv181x-sdhci",
            "ax-driver/aic8800-wifi",
        ]]),
    )
    .with_fit_its("os/StarryOS/configs/board/aka-00-sg2002.its"),
    StarryPreset::new(
        "jl-lsgd2k10",
        CommonPreset::new(&boards::JL_LSGD2K10, INFO_DEFAULTS).with_feature_sets(&[&[
            "ax-driver/serial",
            "ax-driver/rtc",
            "ax-driver/ls2k1000-ahci",
            "ax-driver/ls2k1000-gmac",
        ]]),
    ),
    StarryPreset::new(
        "k230-canmv",
        CommonPreset::new(&boards::K230_CANMV, INFO_DEFAULTS).with_feature_sets(&[&["k230"]]),
    ),
    StarryPreset::new(
        "licheerv-nano-sg2002-wifi",
        CommonPreset::new(&boards::LICHEERV_NANO_SG2002, INFO_DEFAULTS).with_feature_sets(&[&[
            "starry-kernel/sg2002",
            "ax-driver/aic8800-wifi",
            "axplat-dyn/thead-mae",
            "ax-driver/serial",
            "ax-driver/cv181x-sdhci",
        ]]),
    )
    .with_fit_its("os/StarryOS/configs/board/licheerv-nano-sg2002-wifi.its"),
    StarryPreset::new(
        "licheerv-nano-sg2002",
        CommonPreset::new(&boards::LICHEERV_NANO_SG2002, INFO_DEFAULTS).with_feature_sets(&[&[
            "starry-kernel/sg2002",
            "axplat-dyn/thead-mae",
            "ax-driver/serial",
            "ax-driver/cv181x-sdhci",
        ]]),
    )
    .with_fit_its("os/StarryOS/configs/board/licheerv-nano-sg2002.its"),
    StarryPreset::new(
        "ls2k1000",
        CommonPreset::new(&boards::LS2K1000, INFO_DEFAULTS).with_feature_sets(&[&[
            "ax-driver/serial",
            "ax-driver/rtc",
            "ax-driver/ls2k1000-ahci",
            "ax-driver/ls2k1000-gmac",
        ]]),
    ),
    StarryPreset::new(
        "orangepi-5-plus",
        CommonPreset::new(&boards::ORANGEPI_5_PLUS, info_smp(8)).with_feature_sets(&[
            &[
                "ax-driver/list-pci-devices",
                "ax-driver/rk3588-pcie",
                "ax-driver/realtek-rtl8125",
                "ax-driver/rockchip-soc",
                "ax-driver/rockchip-dwc-xhci",
                "ax-driver/rockchip-ehci",
            ],
            boards::features::SDHCI_DWMMC,
            &["ax-driver/virtio-blk"],
            boards::features::RK3588_CPUFREQ,
            &["rknpu"],
        ]),
    ),
    StarryPreset::new(
        "phytiumpi",
        CommonPreset::new(&boards::PHYTIUMPI, info_smp(4)).with_feature_sets(&[&[
            "ax-driver/serial",
            "ax-driver/ahci-fdt",
            "ax-driver/phytium-mci",
        ]]),
    ),
    StarryPreset::new(
        "qemu-aarch64",
        CommonPreset::new(&boards::QEMU_AARCH64, CommonDefaults::DEFAULT).with_feature_sets(&[
            &["ax-runtime/display", "ax-runtime/rtc"],
            STARRY_QEMU_COMMON_DRIVERS,
        ]),
    ),
    StarryPreset::new(
        "qemu-loongarch64-uefi",
        CommonPreset::new(&boards::QEMU_LOONGARCH64, CommonDefaults::DEFAULT)
            .with_feature_sets(&[&["axplat-dyn/efi"], STARRY_QEMU_COMMON_DRIVERS]),
    ),
    StarryPreset::new(
        "qemu-loongarch64",
        CommonPreset::new(&boards::QEMU_LOONGARCH64, CommonDefaults::DEFAULT)
            .with_feature_sets(&[&["axplat-dyn/efi"], STARRY_QEMU_COMMON_DRIVERS]),
    ),
    StarryPreset::new(
        "qemu-riscv64",
        CommonPreset::new(&boards::QEMU_RISCV64, CommonDefaults::DEFAULT).with_feature_sets(&[
            &["ax-runtime/display", "ax-runtime/rtc", "ax-driver/serial"],
            STARRY_QEMU_COMMON_DRIVERS,
        ]),
    ),
    StarryPreset::new(
        "qemu-x86_64",
        CommonPreset::new(&boards::QEMU_X86_64, CommonDefaults::DEFAULT).with_feature_sets(&[
            &["axplat-dyn/efi", "ax-runtime/display"],
            STARRY_QEMU_COMMON_DRIVERS,
        ]),
    ),
    StarryPreset::new(
        "roc-rk3568-pc",
        CommonPreset::new(&boards::ROC_RK3568_PC, info_smp(4)).with_feature_sets(&[&[
            "ax-driver/serial",
            "ax-driver/rockchip-soc",
            "ax-driver/rockchip-sdhci",
        ]]),
    ),
    StarryPreset::new(
        "rock-4d",
        CommonPreset::new(&boards::ROCK_4D, info_smp(8)).with_feature_sets(&[
            &[
                "ax-driver/list-pci-devices",
                "ax-driver/realtek-rtl8125",
                "ax-driver/rockchip-soc",
                "ax-driver/rockchip-dwc-xhci",
            ],
            boards::features::SDHCI_DWMMC,
            &["rknpu"],
        ]),
    ),
    StarryPreset::new(
        "visionfive2",
        CommonPreset::new(&boards::VISIONFIVE2, INFO_DEFAULTS).with_feature_sets(&[&[
            "ax-runtime/rtc",
            "ax-driver/rtc",
            "ax-driver/serial",
            "ax-driver/starfive-jh7110-dwmmc",
        ]]),
    ),
];

pub(crate) fn find_preset(name: &str) -> Option<&'static StarryPreset> {
    PRESETS.iter().find(|preset| preset.name == name)
}

pub(crate) fn default_qemu_preset(target: &str) -> Option<&'static StarryPreset> {
    let name = match target {
        boards::TARGET_AARCH64 => "qemu-aarch64",
        boards::TARGET_RISCV64 => "qemu-riscv64",
        boards::TARGET_LOONGARCH64 => "qemu-loongarch64",
        boards::TARGET_X86_64 => "qemu-x86_64",
        _ => return None,
    };
    find_preset(name)
}
