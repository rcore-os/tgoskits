use ax_config::{CommonDefaults, CommonPreset, LogLevel, boards};

use super::AxvisorPreset;

pub(super) static H610_X86_64: AxvisorPreset = AxvisorPreset {
    name: "h610-x86_64",
    common: CommonPreset::new(
        &boards::H610_X86_64,
        CommonDefaults {
            log: LogLevel::Info,
            max_cpu_num: Some(2),
            ..CommonDefaults::DEFAULT
        },
    )
    .with_env(&[
        ("AX_IP", "10.0.2.15"),
        ("AX_GW", "10.0.2.2"),
        ("RDRIVE_ACPI_LOAD_AML", "0"),
        (
            "KERNEL_BUILTIN_CMDLINE",
            "earlycon=uart8250,io,0x3f8,115200 efi=noruntime axvisor.vm_start=1",
        ),
    ]),
    vm_configs: &["os/axvisor/configs/vms/h610/linux-smp1.toml"],
};
