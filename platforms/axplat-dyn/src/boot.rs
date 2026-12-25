use ax_memory_addr::VirtAddr;
use somehal::{
    KernelOp,
    setup::{CpuBindError, CpuIndex, MapError, MmioAddr, MmioOp, MmioRaw},
};

#[somehal::entry(Kernel)]
fn main() -> ! {
    let mut args = 0;
    if let Some(fdt) = somehal::fdt_addr_phys() {
        args = fdt;
    }

    let cpu_idx = somehal::smp::early_current_cpu_idx();
    bind_current_cpu(cpu_index(cpu_idx))
        .unwrap_or_else(|error| panic!("failed to bind the primary CPU-local area: {error}"));
    #[cfg(target_arch = "riscv32")]
    someboot::println!("ARCEOS_RV32_MMODE_EARLY cpu={cpu_idx} fdt={args:#x}");
    // SAFETY: the primary's CPU-local state is installed. IRQs are still
    // masked, and no secondary or boot resource consumer can run yet.
    unsafe { somehal::initialize_boot_resources() };
    // SAFETY: final someboot entry already installed this image's stack,
    // exception vectors and page tables; binding above replaced CPU-local state.
    // No platform memory cache or runtime allocator has been initialized yet.
    unsafe { somehal::mem::complete_boot_takeover() };
    ax_plat::call_main(cpu_idx, args)
}

#[somehal::secondary_entry]
fn secondary_main() {
    #[cfg(feature = "smp")]
    {
        ax_plat::call_secondary_main(meta.cpu_idx);
    }
}

fn cpu_index(cpu_idx: usize) -> CpuIndex {
    somehal::setup::cpu_index(cpu_idx)
        .expect("platform must allocate CPU-local storage for every boot CPU")
}

fn bind_current_cpu(cpu_index: CpuIndex) -> Result<(), CpuBindError> {
    let area = ax_percpu::area(cpu_index).map_err(map_percpu_bind_error)?;
    let cpu_area = area.cpu_area().map_err(map_percpu_bind_error)?;
    // SAFETY: platform entry runs before the CPU is online, with local IRQs
    // masked and no scheduler capable of migrating this execution.
    unsafe { cpu_local::install_cpu_area(cpu_area) }.map_err(CpuBindError::from)
}

fn map_percpu_bind_error(error: ax_percpu::PerCpuError) -> CpuBindError {
    match error {
        ax_percpu::PerCpuError::LayoutNotInstalled => CpuBindError::LayoutNotInstalled,
        ax_percpu::PerCpuError::CpuOutOfRange {
            cpu_index,
            area_count,
        } => CpuBindError::CpuOutOfRange {
            cpu_index,
            area_count,
        },
        ax_percpu::PerCpuError::AddressOverflow => CpuBindError::AddressOverflow,
        ax_percpu::PerCpuError::CpuLocal(error) => CpuBindError::CpuLocal(error),
        _ => CpuBindError::LayoutMismatch,
    }
}

/// Returns the virtual base address and size in bytes of the boot stack for
/// the given logical CPU.
///
/// Panics if no per-CPU metadata has been installed for `cpu_idx`.
pub fn boot_stack_bounds(cpu_idx: usize) -> (VirtAddr, usize) {
    let meta = somehal::smp::cpu_meta(cpu_idx)
        .unwrap_or_else(|| panic!("missing somehal PerCpuMeta for cpu_idx {cpu_idx}"));
    let stack_size = somehal::mem::stack_size();
    (VirtAddr::from(meta.stack_top_virt - stack_size), stack_size)
}

/// Returns the boot command line provided by the platform firmware, if any.
pub fn bootargs() -> Option<&'static str> {
    somehal::bootargs()
}

pub use somehal::{Initramfs, InitramfsRange, InitramfsReclaim};

/// Returns the physical range of the initial RAM filesystem, if one was supplied.
pub fn initramfs_range() -> Option<InitramfsRange> {
    somehal::initramfs_range()
}

/// Claims the host archive exactly once, after allocator reservations are installed.
pub fn take_initramfs_range() -> Option<Initramfs> {
    somehal::take_initramfs_range()
}

/// Returns 32 bytes of boot entropy supplied by the platform, if available.
pub fn boot_entropy() -> Option<[u8; 32]> {
    somehal::boot_entropy()
}

/// Kernel-side callbacks used by `somehal` to bind CPUs and manage mappings.
pub struct Kernel;

impl KernelOp for Kernel {
    fn bind_current_cpu(&self, cpu_index: CpuIndex) -> Result<(), CpuBindError> {
        bind_current_cpu(cpu_index)
    }

    fn current_cpu_idx(&self) -> Option<usize> {
        Some(ax_plat::percpu::this_cpu_id())
    }

    fn irq_cpu_online(&self, cpu_index: usize) -> bool {
        ax_plat::irq::is_cpu_online(cpu_index)
    }
}

impl MmioOp for Kernel {
    fn ioremap(&self, addr: MmioAddr, size: usize) -> Result<MmioRaw, MapError> {
        axklib::mmio::op().ioremap(addr, size)
    }

    fn iounmap(&self, mmio: &MmioRaw) {
        axklib::mmio::op().iounmap(mmio);
    }
}
