//! Boot-time metadata exposed through boot-protocol-agnostic accessors.

/// Returns kernel boot arguments when the active boot path provides them.
///
/// The facade keeps runtime users independent from whether the arguments came
/// from FDT, UEFI load options, ACPI-related firmware data, or another future
/// boot protocol. The current implementation falls back to FDT
/// `/chosen/bootargs`.
pub fn bootargs() -> Option<&'static str> {
    #[cfg(not(any(test, feature = "host-test")))]
    if let Some(bootargs) = axplat_dyn::bootargs() {
        return Some(bootargs);
    }

    crate::dtb::get_chosen_bootargs()
}

/// Reports whether the boot CPU retired the initial wide boot page table as the
/// root for later CPU startup.
///
/// AArch64 replaces every reachable secondary boot root with a minimal
/// transition root. A single-hart T-Head MAE build has no secondary startup
/// and checks that the primary switched roots. Host builds return false.
///
/// The value proves that no later CPU startup loads the wide boot root. It says
/// nothing about TLB invalidation on CPUs that already run.
#[cfg(not(any(test, feature = "host-test")))]
pub fn initial_wb_root_retired() -> bool {
    axplat_dyn::initial_wb_root_retired()
}

/// Returns false in test and host-test builds, which have no boot CPU startup.
#[cfg(any(test, feature = "host-test"))]
pub fn initial_wb_root_retired() -> bool {
    false
}

/// The validated, reserved physical range of the host archive, if provided.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InitramfsRange {
    /// Physical start address of the reserved boot archive, inclusive.
    pub start: usize,
    /// Physical end address of the reserved boot archive, exclusive.
    pub end: usize,
    /// Whether complete archive pages may be released to the general allocator
    /// after the archive has been consumed.
    pub reclaimable: bool,
}

/// Returns the reserved physical range of the boot host archive, if provided.
///
/// This accessor only inspects the published boot metadata and does not claim
/// archive ownership.
#[cfg(not(any(test, feature = "host-test")))]
pub fn initramfs_range() -> Option<InitramfsRange> {
    axplat_dyn::initramfs_range().map(|range| InitramfsRange {
        start: range.start,
        end: range.end,
        reclaimable: range.reclaimable,
    })
}

/// Returns `None` in host-test builds, which have no boot host archive.
#[cfg(any(test, feature = "host-test"))]
pub fn initramfs_range() -> Option<InitramfsRange> {
    None
}

/// Claims the reserved external archive for unpacking and eventual reclamation.
pub fn take_initramfs_range() -> Option<Initramfs> {
    #[cfg(not(any(test, feature = "host-test")))]
    {
        axplat_dyn::take_initramfs_range().map(|inner| Initramfs { inner })
    }
    #[cfg(any(test, feature = "host-test"))]
    {
        None
    }
}
/// Unique archive ownership, with the platform lifetime kept inside the HAL.
#[derive(Debug)]
pub struct Initramfs {
    #[cfg(not(any(test, feature = "host-test")))]
    inner: axplat_dyn::Initramfs,
    #[cfg(any(test, feature = "host-test"))]
    unavailable: core::convert::Infallible,
}
impl Initramfs {
    /// Borrows the complete immutable archive contents.
    ///
    /// The returned slice remains valid only while this unique archive owner
    /// is alive.
    pub fn bytes(&self) -> &[u8] {
        cfg_select! {
            any(test, feature = "host-test") => match self.unavailable {},
            _ => self.inner.bytes(),
        }
    }
    /// Consumes the archive owner and reports complete pages eligible for
    /// transfer to the general allocator.
    ///
    /// Returns `None` when the archive is not reclaimable or does not contain
    /// any complete interior pages. Transfer and confirmation remain the
    /// caller's responsibility.
    pub fn finish(self) -> Option<InitramfsReclaim> {
        cfg_select! {
            any(test, feature = "host-test") => match self.unavailable {},
            _ => self.inner.finish().map(|inner| InitramfsReclaim { inner }),
        }
    }
}
/// One-shot transfer of complete archive pages to the general allocator.
#[derive(Debug)]
pub struct InitramfsReclaim {
    #[cfg(not(any(test, feature = "host-test")))]
    inner: axplat_dyn::InitramfsReclaim,
    #[cfg(any(test, feature = "host-test"))]
    unavailable: core::convert::Infallible,
}
impl InitramfsReclaim {
    /// Returns the page-aligned physical range ready to transfer into the
    /// general allocator.
    pub fn range(&self) -> ax_memory_addr::PhysAddrRange {
        cfg_select! {
            any(test, feature = "host-test") => match self.unavailable {},
            _ => {
                let range = self.inner.range();
                ax_memory_addr::PhysAddrRange::from_start_size(
                    (range.start as usize).into(),
                    range.len as usize,
                )
            }
        }
    }
    /// # Safety
    /// The complete range must have been successfully transferred to the allocator.
    pub unsafe fn complete(self) {
        cfg_select! {
            any(test, feature = "host-test") => match self.unavailable {},
            _ => {
                // SAFETY: forwarded from the caller's successful transfer proof.
                unsafe { self.inner.complete() };
            }
        }
    }
}

/// Returns the trusted firmware seed captured during early boot.
pub fn boot_entropy() -> Option<[u8; 32]> {
    #[cfg(not(any(test, feature = "host-test")))]
    {
        axplat_dyn::boot_entropy()
    }

    #[cfg(any(test, feature = "host-test"))]
    {
        None
    }
}

#[cfg(not(any(test, feature = "host-test")))]
pub use axplat_dyn::boot_resources;
#[cfg(not(any(test, feature = "host-test")))]
#[doc(hidden)]
pub use axplat_dyn::deferred_boot_console_failure;
/// Reports host archive pages transferred to the general allocator.
#[cfg(not(any(test, feature = "host-test")))]
pub use axplat_dyn::reclaimed_initramfs;
#[cfg(not(any(test, feature = "host-test")))]
pub use axplat_dyn::{ExecutionSnapshot, HandoffError, PhysicalRange};
