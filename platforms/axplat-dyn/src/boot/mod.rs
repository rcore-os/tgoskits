//! Final platform entry and handoff to the selected kernel.

mod resources;

use ax_plat::boot::PrimaryBoot;
#[cfg(feature = "smp")]
use ax_plat::boot::SecondaryBoot;
pub use resources::BootResources;
use somehal::{
    KernelOp,
    setup::{CpuBindError, CpuIndex, MapError, MmioAddr, MmioOp, MmioRaw},
};

#[doc(hidden)]
#[macro_export]
macro_rules! __primary_cpu {
    ($primary:ident) => {
        $crate::__require_secondary_cpu!();

        const _: () = {
            #[unsafe(no_mangle)]
            unsafe extern "C" fn __someboot_main() -> ! {
                // SAFETY: someboot enters once on the primary's final mapped
                // stack with IRQs masked and no secondary CPUs running.
                unsafe { $crate::__entry::start_primary($primary) }
            }
        };
    };
}

#[cfg(feature = "smp")]
#[doc(hidden)]
#[macro_export]
macro_rules! __require_secondary_cpu {
    () => {
        // Resolve this item in the entry module, not in an enclosing module.
        const _: () = self::__AXPLAT_DYN_SECONDARY_CPU_REQUIRED_IN_THIS_MODULE;
    };
}

#[cfg(not(feature = "smp"))]
#[doc(hidden)]
#[macro_export]
macro_rules! __require_secondary_cpu {
    () => {};
}

#[cfg(feature = "smp")]
#[doc(hidden)]
#[macro_export]
macro_rules! __secondary_cpu {
    ($secondary:ident, $function:item) => {
        $function

        // somehal has an ABI fallback; require a real callback during type checking instead.
        const __AXPLAT_DYN_SECONDARY_CPU_REQUIRED_IN_THIS_MODULE: () = ();

        const _: () = {
            #[unsafe(no_mangle)]
            unsafe extern "C" fn __somehal_secondary(meta: &$crate::__entry::PerCpuMeta) {
                // SAFETY: somehal supplies the released CPU's finalized boot
                // record after binding its CPU-local state and boot IRQs.
                unsafe { $crate::__entry::start_secondary(meta, $secondary) }
            }
        };
    };
}

#[cfg(not(feature = "smp"))]
#[doc(hidden)]
#[macro_export]
macro_rules! __secondary_cpu {
    ($secondary:ident, $($function:tt)*) => {};
}

/// Starts the kernel on the primary CPU once the platform has its final mappings.
///
/// # Safety
/// Enter once on the primary CPU, on its final mapped stack with local IRQs
/// masked and before any secondary CPU starts. `entry` must be the primary
/// kernel callback for this image.
pub unsafe fn start_primary(entry: fn(PrimaryBoot) -> !) -> ! {
    // SAFETY: the boot CPU exclusively owns the mapped per-CPU areas and
    // the retained boot console until this initialization completes.
    unsafe { somehal::initialize_primary_runtime() };
    somehal::init(&Kernel);
    let cpu_idx = somehal::smp::early_current_cpu_idx();
    bind_current_cpu(cpu_index(cpu_idx))
        .unwrap_or_else(|error| panic!("failed to bind the primary CPU-local area: {error}"));
    // SAFETY: the primary's CPU-local state is installed. IRQs are still
    // masked, and no secondary or boot resource consumer can run yet.
    unsafe { somehal::initialize_boot_resources() };
    // SAFETY: final someboot entry already installed this image's stack,
    // exception vectors and page tables; binding above replaced CPU-local state.
    // No platform memory cache or runtime allocator has been initialized yet.
    unsafe { somehal::mem::complete_boot_takeover() };
    let arg = resources::publish_bootarg();
    // SAFETY: this is the primary CPU, its platform state is installed, and
    // local IRQs remain masked for the first entry into the kernel.
    entry(unsafe { PrimaryBoot::new(cpu_idx, arg) })
}

/// Enters the kernel on a secondary CPU released by the platform.
///
/// # Safety
/// `meta` must be this CPU's finalized boot record. Call once after switching
/// to its runtime page table and binding its CPU-local state and boot IRQs,
/// with local IRQs masked. `entry` must be this image's secondary callback.
#[cfg(feature = "smp")]
pub unsafe fn start_secondary(meta: &somehal::smp::PerCpuMeta, entry: fn(SecondaryBoot) -> !) -> ! {
    // SAFETY: somehal released, mapped and bound this CPU with IRQs masked.
    entry(unsafe { SecondaryBoot::new(meta.cpu_idx) })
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

/// Kernel-side callbacks used by `somehal` to bind CPUs and manage mappings.
struct Kernel;

impl KernelOp for Kernel {
    fn bind_current_cpu(&self, cpu_index: CpuIndex) -> Result<(), CpuBindError> {
        bind_current_cpu(cpu_index)
    }

    fn current_cpu_idx(&self) -> Option<usize> {
        Some(ax_percpu::this_cpu_id())
    }

    fn irq_cpu_online(&self, cpu_index: usize) -> bool {
        ax_irq::is_cpu_online(cpu_index)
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
