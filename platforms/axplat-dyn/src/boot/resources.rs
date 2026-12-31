//! Boot resource access through the platform interface.

use alloc::boxed::Box;
use core::{fmt, num::NonZeroUsize, ptr::NonNull};

use ax_lazyinit::{LazyLock, OnceLock};
use ax_plat::{
    boot::{
        BootIf, EarlyDisplayDraw, Fdt, FirmwareScanout, Initramfs, InitramfsOwner, InitramfsRange,
        InitramfsReclaim, InitramfsReclaimError, InitramfsTransfer, PhysicalRange,
    },
    mem::PhysAddrRange,
};

static BOOTARG: OnceLock<usize> = OnceLock::new();

pub(super) fn publish_bootarg() -> usize {
    *BOOTARG.call_once(|| somehal::fdt_addr_phys().unwrap_or(0))
}

/// Firmware boot metadata and transferable resources.
pub struct BootResources;

impl BootIf for BootResources {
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

    fn fdt_bytes() -> Option<&'static [u8]> {
        static CACHED_FDT_BYTES: LazyLock<Option<&'static [u8]>> =
            LazyLock::new(somehal::fdt_bytes);
        BOOTARG.get()?;
        *CACHED_FDT_BYTES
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

    #[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
    fn uspace_handoff_device() -> Option<u64> {
        if someboot::firmware_system_table().is_some() || someboot::rsdp_addr_phys().is_some() {
            return None;
        }
        let device = crate::drivers::handoff::root_device(rdrive::fdt_ref()?)?;
        Some(device.into())
    }

    unsafe fn complete_kexec_boot_takeover(transfer: fn(PhysicalRange) -> bool) {
        // SAFETY: BootIf requires the new CPU state and exclusive boot phase.
        // Someboot verifies each retired range before offering it once.
        unsafe {
            someboot::kexec::complete_boot_takeover(|range| {
                transfer(PhysicalRange::new(range.start, range.len))
            })
        }
    }

    unsafe fn draw_early_display(draw: &mut EarlyDisplayDraw<'_>) -> bool {
        // SAFETY: BootIf requires exclusive access on the original boot mapping.
        unsafe { somehal::draw_early_display(draw) }
    }

    unsafe fn take_early_display() -> Option<FirmwareScanout> {
        // SAFETY: BootIf requires primary ownership after all early writes,
        // before any probe or other CPU has access.
        let resource = unsafe { somehal::take_early_display() }?;
        Some(FirmwareScanout {
            physical: resource.physical,
            layout: resource.layout,
            device: resource.device,
        })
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
