use alloc::boxed::Box;
use core::{fmt, num::NonZeroUsize, ptr::NonNull};

use ax_lazyinit::{LazyLock, OnceLock};
#[cfg(feature = "smp")]
use ax_plat::boot::SecondaryBoot;
use ax_plat::{
    boot::{
        BootIf, Fdt, Initramfs, InitramfsOwner, InitramfsRange, InitramfsReclaim,
        InitramfsReclaimError, InitramfsTransfer, PhysicalRange, PrimaryBoot,
    },
    impl_plat_interface,
    mem::PhysAddrRange,
};
use somehal::{
    KernelOp,
    setup::{CpuBindError, CpuIndex, MapError, MmioAddr, MmioOp, MmioRaw},
};

/// Binds the kernel callbacks to the dynamic platform for the final binary.
///
/// Invoke once. The primary callback has signature
/// `fn(ax_plat::boot::PrimaryBoot) -> !`. When this platform enables SMP the
/// secondary callback must have signature `fn(ax_plat::boot::SecondaryBoot) -> !`.
/// Without SMP the second argument can be omitted.
#[macro_export]
macro_rules! entry {
    ($primary:path $(, $secondary:path)? $(,)?) => {
        const _: () = {
            #[unsafe(no_mangle)]
            unsafe extern "C" fn __someboot_main() -> ! {
                // SAFETY: someboot enters once on the primary's final mapped
                // stack with IRQs masked and no secondary CPUs running.
                unsafe { $crate::__entry::start_primary($primary) }
            }
        };
        $crate::__dynamic_platform_secondary_entry!($($secondary)?);
    };
}

#[cfg(feature = "smp")]
#[doc(hidden)]
#[macro_export]
macro_rules! __dynamic_platform_secondary_entry {
    ($secondary:path) => {
        const _: () = {
            #[unsafe(no_mangle)]
            unsafe extern "C" fn __somehal_secondary(meta: &$crate::__entry::PerCpuMeta) {
                // SAFETY: somehal supplies the released CPU's finalized boot
                // record after binding its CPU-local state and boot IRQs.
                unsafe { $crate::__entry::start_secondary(meta, $secondary) }
            }
        };
    };
    () => {
        compile_error!("axplat_dyn::entry! requires a secondary entry when SMP is enabled");
    };
}

#[cfg(not(feature = "smp"))]
#[doc(hidden)]
#[macro_export]
macro_rules! __dynamic_platform_secondary_entry {
    ($($secondary:path)?) => {};
}

static BOOTARG: OnceLock<usize> = OnceLock::new();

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
    let arg = *BOOTARG.call_once(|| somehal::fdt_addr_phys().unwrap_or(0));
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

struct BootPlatform;

#[impl_plat_interface]
impl BootIf for BootPlatform {
    fn bootargs() -> Option<&'static str> {
        somehal::bootargs().or_else(|| Self::get_fdt()?.chosen()?.bootargs())
    }

    fn try_get_bootarg() -> Option<usize> {
        BOOTARG.get().copied()
    }

    fn get_fdt() -> Option<&'static Fdt<'static>> {
        static CACHED_FDT: LazyLock<Option<Fdt<'static>>> = LazyLock::new(|| {
            let ptr = NonNull::new(somehal::fdt_addr()?)?;
            Fdt::from_ptr(ptr).ok()
        });
        BOOTARG.get()?;
        CACHED_FDT.as_ref()
    }

    fn boot_entropy() -> Option<[u8; 32]> {
        somehal::boot_entropy()
    }

    fn initial_wb_root_retired() -> bool {
        somehal::initial_wb_root_retired()
    }

    fn deferred_boot_console_failure() -> Option<&'static (dyn fmt::Display + Sync)> {
        somehal::console::deferred_boot_console_failure()
    }

    fn initramfs_range() -> Option<InitramfsRange> {
        somehal::initramfs_range().map(|range| InitramfsRange {
            start: range.start,
            end: range.end,
            reclaimable: range.reclaimable,
        })
    }

    fn take_initramfs_range() -> Option<Initramfs> {
        somehal::take_initramfs_range().map(|owner| Initramfs::new(Box::new(Archive(owner))))
    }

    fn reclaimed_initramfs() -> Option<PhysicalRange> {
        somehal::reclaimed_initramfs().map(|range| PhysicalRange::new(range.start, range.len))
    }
}

#[derive(Debug)]
struct Archive(somehal::Initramfs);

impl InitramfsOwner for Archive {
    fn bytes(&self) -> &[u8] {
        self.0.bytes()
    }

    fn finish(self: Box<Self>) -> Option<InitramfsReclaim> {
        self.0
            .finish()
            .map(|transfer| InitramfsReclaim::new(Box::new(ArchiveTransfer(transfer))))
    }
}

#[derive(Debug)]
struct ArchiveTransfer(somehal::InitramfsReclaim);

// SAFETY: someboot consumes the unique archive owner before releasing
// complete, permanently mapped RAM pages excluded from the initial heap.
// somehal removes the prefix retained by the resource pool. Its one-shot
// receipt updates ownership metadata without touching the released bytes.
unsafe impl InitramfsTransfer for ArchiveTransfer {
    fn range(&self) -> PhysAddrRange {
        let range = self.0.range();
        let start = usize::try_from(range.start).expect("archive address must fit the direct map");
        let len = usize::try_from(range.len).expect("archive length must fit the direct map");
        PhysAddrRange::from_start_size(start.into(), len)
    }

    unsafe fn complete(
        self: Box<Self>,
        managed: NonZeroUsize,
    ) -> Result<(), InitramfsReclaimError> {
        // SAFETY: the caller proved allocator acceptance of the entire offered range.
        unsafe { self.0.complete(managed) }
            .map_err(|_| InitramfsReclaimError::ResourcePoolRetirement)
    }

    fn retain(self: Box<Self>) {
        self.0.retain();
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
