//! Platform interfaces for hosted tests.

mod arch;
mod paging;

use ax_memory_addr::{pa, va};
use ax_plat::{
    Platform as HostedPlatformContract,
    console::{ConsoleDeviceIdError, ConsoleDeviceIdResult, ConsoleHandoffResult, ConsoleIf},
    init::InitIf,
    irq::{HwIrq, IpiTarget, IrqError, IrqId, IrqIf, IrqSource, TrapVector},
    mem::{CpuSharedMemoryModel, DCacheOp, IomapAttrs, IomapDecision, IomapError, MemIf},
    power::PowerIf,
    time::TimeIf,
};

struct DummyInit;
struct DummyConsole;
struct DummyMem;
struct DummyTime;
struct DummyPower;
struct DummyIrq;
struct Host;

#[ax_plat::export]
impl HostedPlatformContract for Host {
    type Boot = DummyInit;
    type Memory = DummyMem;
    type Console = DummyConsole;
    type Timer = DummyTime;
    type Interrupts = DummyIrq;
    type Power = DummyPower;
    type CpuTopology = DummyInit;
    type Initialization = DummyInit;
    type Info = DummyInit;
}

impl InitIf for DummyInit {
    fn init_early(_cpu_id: usize, _arg: usize) {}

    #[cfg(feature = "smp")]
    fn init_early_secondary(_cpu_id: usize) {}

    fn init_later(_cpu_id: usize, _arg: usize) {}

    #[cfg(feature = "smp")]
    fn init_later_secondary(_cpu_id: usize) {}
}

impl ConsoleIf for DummyConsole {
    fn write_bytes(_bytes: &[u8]) {
        unimplemented!()
    }

    fn read_bytes(_bytes: &mut [u8]) -> usize {
        unimplemented!()
    }

    fn device_id() -> ConsoleDeviceIdResult {
        Err(ConsoleDeviceIdError::NotSpecified)
    }

    fn early_serial_address() -> Option<ax_plat::console::SerialAddress> {
        None
    }

    fn begin_runtime_handoff() -> ConsoleHandoffResult {
        Ok(())
    }

    fn commit_runtime_handoff() -> ConsoleHandoffResult {
        Ok(())
    }

    fn rollback_runtime_handoff() -> ConsoleHandoffResult {
        Ok(())
    }

    fn fail_runtime_handoff_closed() {}

    fn irq_num() -> Option<IrqId> {
        None
    }

    fn set_input_irq_enabled(_enabled: bool) {}

    fn handle_irq() -> ax_plat::console::ConsoleIrqEvent {
        ax_plat::console::ConsoleIrqEvent::empty()
    }
}

impl MemIf for DummyMem {
    fn cpu_shared_memory_model() -> CpuSharedMemoryModel {
        CpuSharedMemoryModel::Coherent
    }

    fn stage_one_tlb_domain() -> ax_plat::mem::StageOneTlbDomain {
        ax_plat::mem::StageOneTlbDomain::Unavailable
    }

    fn phys_memory_regions() -> &'static [ax_plat::mem::PhysMemRegion] {
        &[]
    }

    fn prepare_iomap(
        addr: ax_memory_addr::PhysAddr,
        _size: usize,
        _attrs: IomapAttrs,
    ) -> Result<IomapDecision, IomapError> {
        Ok(IomapDecision::UseGeneric(addr))
    }

    fn phys_to_virt(_paddr: ax_memory_addr::PhysAddr) -> ax_memory_addr::VirtAddr {
        va!(0)
    }

    fn virt_to_phys(_vaddr: ax_memory_addr::VirtAddr) -> ax_memory_addr::PhysAddr {
        pa!(0)
    }

    fn virtual_address_space()
    -> Result<ax_plat::mem::VirtualAddressSpaceLayout, ax_plat::mem::VirtualAddressSpaceError> {
        ax_plat::mem::VirtualAddressSpaceLayout::try_new(
            ax_memory_addr::VirtAddrRange::new(va!(0), va!(1usize << 47)),
            ax_memory_addr::VirtAddrRange::new(va!(0), va!(0)),
        )
    }

    fn user_aspace_needs_kernel_mappings() -> bool {
        true
    }

    fn dcache_range(_op: DCacheOp, _addr: ax_memory_addr::VirtAddr, _size: usize) {}
}

impl TimeIf for DummyTime {
    fn current_ticks() -> u64 {
        0
    }

    fn frequency_hz() -> u64 {
        1_000_000_000
    }

    fn scheduler_clock_stability() -> crate::time::SchedulerClockStability {
        crate::time::SchedulerClockStability::Stable
    }

    fn irq_num() -> IrqId {
        IrqId::new(ax_plat::irq::LEGACY_IRQ_DOMAIN, HwIrq(0))
    }

    fn set_oneshot_at_ticks(_deadline_ns: u64) {}
    fn oneshot_timer_requires_irq_quiesce() -> bool {
        false
    }
    fn resume_oneshot_at_ticks(_deadline_ns: u64) {}
    fn cancel_oneshot_timer() {}
}

impl PowerIf for DummyPower {
    #[cfg(feature = "smp")]
    fn cpu_boot(_cpu_id: usize) {}

    #[cfg(feature = "smp")]
    unsafe fn cpu_off_current() -> ax_plat::power::CpuOffError {
        ax_plat::power::CpuOffError::NotSupported
    }

    #[cfg(feature = "smp")]
    fn cpu_power_state(
        _cpu_id: usize,
    ) -> Result<ax_plat::power::CpuPowerState, ax_plat::power::CpuOffError> {
        Err(ax_plat::power::CpuOffError::NotSupported)
    }

    fn system_off() -> ! {
        unimplemented!()
    }

    fn system_reset() -> ! {
        unimplemented!()
    }

    fn cpu_num() -> usize {
        1
    }
}

impl IrqIf for DummyIrq {
    fn prepare(_vector: TrapVector) {}

    fn init_boot_irqs(_cpu_id: usize) -> Result<(), IrqError> {
        Ok(())
    }

    #[cfg(feature = "smp")]
    fn init_secondary_boot_irqs(_cpu_id: usize) -> Result<(), IrqError> {
        Ok(())
    }

    fn set_enable(_irq: IrqId, _enabled: bool) -> Result<(), IrqError> {
        Ok(())
    }

    fn set_trigger(
        _irq: IrqId,
        _trigger: ax_plat::irq::IrqTrigger,
    ) -> Result<(), ax_plat::irq::IrqError> {
        Err(ax_plat::irq::IrqError::Unsupported)
    }

    fn reachable_cpus(_irq: IrqId) -> Result<ax_plat::irq::CpuMask, IrqError> {
        Err(IrqError::Unsupported)
    }

    fn global_state(_irq: IrqId) -> Result<ax_plat::irq::IrqLineState, IrqError> {
        Err(IrqError::Unsupported)
    }

    #[cfg(target_arch = "x86_64")]
    fn synchronize_entry(_irq: IrqId, _cpu: ax_plat::irq::CpuId) -> Result<(), IrqError> {
        Err(IrqError::Unsupported)
    }

    fn set_affinity(
        _irq: IrqId,
        _affinity: ax_plat::irq::IrqAffinity,
    ) -> Result<(), ax_plat::irq::IrqError> {
        Err(ax_plat::irq::IrqError::Unsupported)
    }

    fn handle(_irq: TrapVector, _origin: ax_plat::irq::IrqOrigin) -> Option<IrqId> {
        None
    }

    fn send_ipi(_irq: IrqId, _target: IpiTarget) -> Result<(), IrqError> {
        Ok(())
    }

    fn ipi_irq() -> IrqId {
        IrqId::new(ax_plat::irq::CPU_LOCAL_IRQ_DOMAIN, HwIrq(0))
    }

    fn resolve_source(source: IrqSource) -> Result<IrqId, IrqError> {
        match source {
            IrqSource::ControllerLine { domain, hwirq } => Ok(IrqId::new(domain, hwirq)),
            IrqSource::AcpiGsi(_) | IrqSource::AcpiGsiRoute(_) => Err(IrqError::Unsupported),
        }
    }

    fn resolve_percpu(_hwirq: HwIrq) -> Result<IrqId, IrqError> {
        Err(IrqError::Unsupported)
    }
}

impl ax_plat::boot::BootIf for DummyInit {}

impl ax_plat::cpu::CpuTopologyIf for DummyInit {
    fn resolve_cpu_index(id: usize) -> Option<usize> {
        (id == 0).then_some(0)
    }
    fn cpu_capacity(id: usize) -> Option<u16> {
        (id == 0).then_some(1024)
    }
}

impl ax_plat::platform::PlatformInfoIf for DummyInit {
    fn platform_name() -> &'static str {
        "host"
    }
}

#[cfg(test)]
mod tests {
    use ax_plat::{ExportedPlatform, boot, platform, platform::PlatformInfoIf, time};

    use super::{DummyConsole, Host};

    impl PlatformInfoIf for DummyConsole {
        fn platform_name() -> &'static str {
            "unselected"
        }
    }

    fn machine_is_exported<M: ExportedPlatform>() {}

    #[test]
    fn hosted_assembly_exports_only_the_selected_providers() {
        machine_is_exported::<Host>();
        assert_eq!(DummyConsole::platform_name(), "unselected");
        assert_eq!(platform::platform_name(), "host");
        assert_eq!(time::frequency_hz(), 1_000_000_000);
        assert_eq!(boot::bootargs(), None);
    }
}
