//! Built-in Axvisor recipes; VM lists are packaging inputs, not Cargo identity.

use ax_config::{CommonDefaults, CommonPreset, LogLevel, boards};

use super::AxvisorConfig;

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

/// Borrowed OS policy expanded only for the current request.
#[derive(Debug)]
pub(crate) struct AxvisorPreset {
    pub name: &'static str,
    pub common: CommonPreset,
    pub vm_configs: &'static [&'static str],
}

impl AxvisorPreset {
    const fn new(name: &'static str, common: CommonPreset) -> Self {
        Self {
            name,
            common,
            vm_configs: &[],
        }
    }

    const fn with_vm_configs(mut self, vm_configs: &'static [&'static str]) -> Self {
        self.vm_configs = vm_configs;
        self
    }

    pub fn materialize(&self) -> AxvisorConfig {
        AxvisorConfig {
            common: self.common.materialize(),
            vm_configs: self.vm_configs.iter().map(Into::into).collect(),
            ..Default::default()
        }
    }
}

pub(crate) static PRESETS: &[AxvisorPreset] = &[
    AxvisorPreset::new(
        "asus-nuc15crh-x86_64",
        CommonPreset::new(&boards::ASUS_NUC15CRH_X86_64, INFO_DEFAULTS).with_env(&[
            ("AX_IP", "10.0.2.15"),
            ("AX_GW", "10.0.2.2"),
            ("RDRIVE_ACPI_LOAD_AML", "0"),
        ]),
    ),
    AxvisorPreset::new(
        "orangepi-5-plus",
        CommonPreset::new(&boards::ORANGEPI_5_PLUS, INFO_DEFAULTS).with_feature_sets(&[
            boards::features::RK3588_CPUFREQ,
            boards::features::SDHCI_DWMMC,
        ]),
    ),
    AxvisorPreset::new(
        "phytiumpi",
        CommonPreset::new(&boards::PHYTIUMPI, INFO_DEFAULTS)
            .with_feature_sets(&[&["ax-driver/ahci-fdt", "ax-driver/phytium-mci"]]),
    ),
    AxvisorPreset::new(
        "qemu-aarch64-vcpus",
        CommonPreset::new(&boards::QEMU_AARCH64, INFO_DEFAULTS),
    )
    .with_vm_configs(&[
        "os/axvisor/configs/vms/qemu/aarch64/vcpus/arceos-multi-vcpu-vm1.toml",
        "os/axvisor/configs/vms/qemu/aarch64/vcpus/arceos-multi-vcpu-vm2.toml",
        "os/axvisor/configs/vms/qemu/aarch64/vcpus/arceos-multi-vcpu-vm3.toml",
        "os/axvisor/configs/vms/qemu/aarch64/vcpus/arceos-multi-vcpu-vm4.toml",
    ]),
    AxvisorPreset::new(
        "qemu-aarch64-virtio-blk-test",
        CommonPreset::new(&boards::QEMU_AARCH64, INFO_DEFAULTS)
            .with_feature_sets(&[&["ax-driver/nvme"]]),
    )
    .with_vm_configs(&["os/axvisor/configs/vms/qemu/aarch64/arceos-virtio-blk-test.toml"]),
    AxvisorPreset::new(
        "qemu-aarch64-virtio-net-peer",
        CommonPreset::new(&boards::QEMU_AARCH64, INFO_DEFAULTS),
    )
    .with_vm_configs(&[
        "os/axvisor/configs/vms/qemu/aarch64/virtio-net/arceos-virtio-net-peer-vm1.toml",
        "os/axvisor/configs/vms/qemu/aarch64/virtio-net/arceos-virtio-net-peer-vm2.toml",
        "os/axvisor/configs/vms/qemu/aarch64/virtio-net/arceos-virtio-net-peer-vm3.toml",
        "os/axvisor/configs/vms/qemu/aarch64/virtio-net/arceos-virtio-net-peer-vm4.toml",
    ]),
    AxvisorPreset::new(
        "qemu-aarch64",
        CommonPreset::new(&boards::QEMU_AARCH64, INFO_DEFAULTS)
            .with_feature_sets(&[&["ax-driver/nvme"]]),
    ),
    AxvisorPreset::new(
        "qemu-loongarch64",
        CommonPreset::new(&boards::QEMU_LOONGARCH64, info_smp(1))
            .with_feature_sets(&[&["ax-driver/nvme"]])
            .with_env(&[(
                "KERNEL_BUILTIN_CMDLINE",
                "root=/dev/nvme0n1 earlycon=uart8250,mmio,0x1fe001e0,115200",
            )]),
    ),
    AxvisorPreset::new(
        "qemu-riscv64",
        CommonPreset::new(&boards::QEMU_RISCV64, info_smp(4))
            .with_feature_sets(&[&["ax-driver/nvme", "sstc"]]),
    ),
    AxvisorPreset::new(
        "qemu-x86_64-linux",
        CommonPreset::new(&boards::QEMU_X86_64, INFO_DEFAULTS),
    ),
    AxvisorPreset::new(
        "qemu-x86_64",
        CommonPreset::new(&boards::QEMU_X86_64, info_smp(2))
            .with_feature_sets(&[&["web-ui", "ax-driver/nvme", "ax-driver/intel-net"]])
            .with_env(&[("AXVM_HTTP_BIND", "0.0.0.0:8080")]),
    ),
    AxvisorPreset::new(
        "rdk-s100",
        CommonPreset::new(&boards::RDK_S100, INFO_DEFAULTS),
    ),
    AxvisorPreset::new(
        "roc-rk3568-pc",
        CommonPreset::new(&boards::ROC_RK3568_PC, INFO_DEFAULTS)
            .with_feature_sets(&[&["ax-driver/rockchip-sdhci"]]),
    ),
    AxvisorPreset::new(
        "rock-4d",
        CommonPreset::new(&boards::ROCK_4D, info_smp(8))
            .with_feature_sets(&[&["ax-driver/rockchip-dwmmc"]]),
    )
    .with_vm_configs(&["os/axvisor/configs/vms/rock-4d/linux-smp1.toml"]),
    AxvisorPreset::new(
        "tac-e400",
        CommonPreset::new(&boards::TAC_E400, INFO_DEFAULTS),
    ),
];

pub(crate) fn find_preset(name: &str) -> Option<&'static AxvisorPreset> {
    PRESETS.iter().find(|preset| preset.name == name)
}

pub(crate) fn default_qemu_preset(target: &str) -> Option<&'static AxvisorPreset> {
    let name = match target {
        boards::TARGET_AARCH64 => "qemu-aarch64",
        boards::TARGET_RISCV64 => "qemu-riscv64",
        boards::TARGET_LOONGARCH64 => "qemu-loongarch64",
        boards::TARGET_X86_64 => "qemu-x86_64",
        _ => return None,
    };
    find_preset(name)
}
