use ax_plat::cpu::CpuTopologyIf;

/// Firmware-discovered CPU topology.
pub struct CpuTopology;

impl CpuTopologyIf for CpuTopology {
    fn resolve_cpu_index(hardware_id: usize) -> Option<usize> {
        somehal::smp::cpu_id_to_idx(hardware_id)
    }

    fn cpu_capacity(cpu_index: usize) -> Option<u16> {
        somehal::smp::cpu_capacity(cpu_index)
    }
}
