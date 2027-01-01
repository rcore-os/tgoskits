//! VS payloads sharing the two-hart vCPU runtime kernel.

use std::sync::Arc;

use crate::{
    AxVmResult, VmCreatePlan, VmHandle, VmManager,
    boot::{BootImageProvider, init_guest_boot_resources, prepare_guest_boot},
    config::{AxVCpuConfig, AxVMConfig, AxVMConfigParams, PhysCpuList, VMImageConfig},
};

const ENTRY: usize = 0x4000_0000;
pub(super) const MAILBOX: usize = ENTRY + 0x10000;

core::arch::global_asm!(include_str!("rfence/legacy_fault.S"));
core::arch::global_asm!(include_str!("irq/plic_guest.S"));

pub(super) enum Program {
    LegacyFault,
    Plic,
}

impl BootImageProvider for Program {
    fn read_file(&self, _path: &str) -> AxVmResult<Vec<u8>> {
        unsafe extern "C" {
            static axvm_legacy_fault_start: u8;
            static axvm_legacy_fault_end: u8;
            static axvm_plic_guest_start: u8;
            static axvm_plic_guest_end: u8;
        }
        let (start, end) = match self {
            Self::LegacyFault => (
                &raw const axvm_legacy_fault_start,
                &raw const axvm_legacy_fault_end,
            ),
            Self::Plic => (
                &raw const axvm_plic_guest_start,
                &raw const axvm_plic_guest_end,
            ),
        };
        let length = end.addr().checked_sub(start.addr()).unwrap();
        assert!(length < MAILBOX - ENTRY);
        // SAFETY: each label pair delimits one immutable, initialized assembly
        // section. Only a copy is executed by the guest.
        Ok(unsafe { core::slice::from_raw_parts(start, length) }.to_vec())
    }
}

impl Program {
    pub(super) fn create(self, configure: impl FnOnce(&mut AxVMConfig)) -> (VmManager, VmHandle) {
        let (id, name) = match self {
            Self::LegacyFault => (98, "legacy-fence-fault"),
            Self::Plic => (99, "physical-plic"),
        };
        init_guest_boot_resources();
        let manager = VmManager::new().unwrap();
        let images = Arc::new(self);
        let guest = axvmconfig::GuestConfig::from_toml(&std::format!(
            r#"[base]
id = {id}
name = '{name}'
cpu_num = 1
phys_cpu_ids = [8]
phys_cpu_sets = [1]
[kernel]
kernel_path = 'guest.bin'
entry_point = 0x40000000
kernel_load_addr = 0x40000000
dtb_load_addr = 0x40e00000
memory_regions = [{{ gpa = 0x40000000, size = 0x1000000 }}]
"#,
        ))
        .unwrap();
        let mut catalog = crate::ConfiguredDeviceCatalog::new();
        crate::machine::register_devices(&mut catalog).unwrap();
        let mut config = AxVMConfig::new(AxVMConfigParams {
            id,
            name: guest.base.name.clone(),
            phys_cpu_ls: PhysCpuList::new(1, Some(vec![8]), Some(vec![1])),
            cpu_config: AxVCpuConfig {
                bsp_entry: ENTRY.into(),
                ap_entry: ENTRY.into(),
            },
            image_config: VMImageConfig {
                kernel_load_gpa: ENTRY.into(),
                loaded_from_filesystem: true,
                dtb_load_gpa: Some(0x40e0_0000.into()),
                ..Default::default()
            },
            memory_regions: guest.kernel.memory_regions.clone(),
            virtual_device_catalog: Arc::new(catalog),
            ..Default::default()
        });
        let boot = prepare_guest_boot(&mut config, guest, &*images).unwrap();
        config.set_memory_regions(boot.config().kernel.memory_regions.clone());
        configure(&mut config);
        let vm = manager
            .create(VmCreatePlan {
                config,
                boot,
                images,
                vcpu_schedule_policy: crate::SchedulePolicy::default(),
                cpu_freq_backend: None,
                native_power_reservation: None,
            })
            .unwrap()
            .wait()
            .unwrap();
        (manager, vm)
    }
}
