//! Platform boot data and ownership passed to the kernel.

use alloc::boxed::Box;
use core::{fmt, marker::PhantomData, num::NonZeroUsize};

#[cfg(feature = "fdt")]
pub use fdt_parser::{FdtError, base::Fdt};
pub use rdif_image_core::Scanout;
use trait_ffi::def_extern_trait;

use crate::mem::PhysAddrRange;

/// Arguments passed to the kernel by the platform on the primary CPU.
///
/// The token represents the current CPU's live stack and local state.
///
/// ```compile_fail
/// fn send<T: Send>() {}
/// send::<ax_plat::boot::PrimaryBoot>();
/// ```
#[derive(Debug)]
pub struct PrimaryBoot {
    cpu_id: usize,
    arg: usize,
    _cpu_local: PhantomData<*mut ()>,
}

impl PrimaryBoot {
    /// Creates the primary CPU's boot argument.
    ///
    /// # Safety
    /// Only the platform may construct this value, once on the primary CPU
    /// after installing its boot stack, any required address translation,
    /// exception vectors and CPU-local state. Keep this state installed and
    /// local IRQs masked through kernel entry. `cpu_id` identifies that CPU
    /// and `arg` is the boot argument selected by the platform.
    pub const unsafe fn new(cpu_id: usize, arg: usize) -> Self {
        Self {
            cpu_id,
            arg,
            _cpu_local: PhantomData,
        }
    }

    /// Returns the logical CPU identifier.
    pub const fn cpu_id(&self) -> usize {
        self.cpu_id
    }

    /// Returns the platform boot argument, or zero if none was supplied.
    pub const fn arg(&self) -> usize {
        self.arg
    }
}

/// Arguments passed to the kernel by the platform on a secondary CPU.
///
/// Each released CPU enters the runtime using its own token.
///
/// ```compile_fail
/// fn send<T: Send>() {}
/// send::<ax_plat::boot::SecondaryBoot>();
/// ```
#[derive(Debug)]
pub struct SecondaryBoot {
    cpu_id: usize,
    _cpu_local: PhantomData<*mut ()>,
}

impl SecondaryBoot {
    /// Creates a secondary CPU's boot argument.
    ///
    /// # Safety
    /// Only the platform may construct this value, once on the released CPU
    /// identified by `cpu_id`. Keep its boot stack, any required page table,
    /// exception vectors, CPU-local state and boot IRQs installed, with
    /// local IRQs masked through kernel entry.
    pub const unsafe fn new(cpu_id: usize) -> Self {
        Self {
            cpu_id,
            _cpu_local: PhantomData,
        }
    }

    /// Returns the logical CPU identifier.
    pub const fn cpu_id(&self) -> usize {
        self.cpu_id
    }
}

/// Boot metadata and resources exposed by the selected platform.
#[def_extern_trait(mod_path = "boot", gen_caller)]
pub trait BootIf {
    /// Returns the kernel command line, if supplied by the platform.
    fn bootargs() -> Option<&'static str> {
        None
    }

    /// Returns the boot argument after the platform publishes it.
    fn try_get_bootarg() -> Option<usize> {
        None
    }

    /// Returns a borrowed, allocation-free view of the platform's validated
    /// flattened device tree, if present.
    #[cfg(feature = "fdt")]
    fn get_fdt() -> Option<&'static Fdt<'static>> {
        None
    }

    /// Returns the raw bytes of the platform's validated flattened device tree,
    /// if present.
    fn fdt_bytes() -> Option<&'static [u8]> {
        None
    }

    /// Returns entropy captured by the platform during boot, if available.
    fn boot_entropy() -> Option<[u8; 32]> {
        None
    }

    /// Reports whether the platform retired the wide boot root for later CPU startup.
    ///
    /// `true` proves the wide root was retired for startup. TLB maintenance
    /// for already-running CPUs is governed by the runtime paging contract.
    fn initial_wb_root_retired() -> bool {
        false
    }

    /// Returns a diagnostic that needs the independently initialized console.
    fn deferred_boot_console_failure() -> Option<&'static (dyn fmt::Display + Sync)> {
        None
    }

    /// Inspects the published host archive range without claiming ownership.
    fn initramfs_range() -> Option<InitramfsRange> {
        None
    }

    /// Claims the external archive once the kernel allocator is initialized.
    fn take_initramfs_range() -> Option<Initramfs> {
        None
    }

    /// Reports pages already transferred from the archive to the general allocator.
    fn reclaimed_initramfs() -> Option<PhysicalRange> {
        None
    }

    /// Returns the unique device registration ID admitted for a userspace
    /// kernel handoff. The platform must establish the boot source, fixed
    /// topology and absence of unaccounted devices, including unbound ones.
    /// The runtime separately verifies root ownership and shutdown capability.
    fn uspace_handoff_device() -> Option<u64> {
        None
    }

    /// Offers retired execution pages once. Platforms without inherited pages
    /// have nothing to transfer. Only a successful transfer permits later reuse.
    ///
    /// # Safety
    /// Call on the primary CPU after installing the new stack, page tables,
    /// vectors and CPU-local state, before starting other CPUs or consumers.
    /// The platform must offer only exclusive, permanently mapped RAM excluded
    /// from the allocator. The callback must not reenter and may return true
    /// only after taking ownership of the entire range.
    unsafe fn complete_kexec_boot_takeover(_transfer: fn(PhysicalRange) -> bool) {}

    /// Draws through the current boot mapping without exporting its address.
    /// Returns `false` if no usable display was supplied.
    ///
    /// # Safety
    /// Call once on the primary CPU while the initial display mapping is
    /// still active, before releasing other CPUs or allowing driver probes.
    /// The platform must only offer bounded writes to its reserved scanout.
    unsafe fn draw_early_display(_draw: &mut EarlyDisplayDraw<'_>) -> bool {
        false
    }

    /// Revokes access through the boot mapping and transfers the reserved
    /// physical display resource at most once. Absence does not release pages.
    ///
    /// # Safety
    /// Only the primary CPU may call this, after all early writes and before
    /// any driver probe or other CPU can access the display. Validate the
    /// replacement mapping and arbitrate controller ownership before writing.
    unsafe fn take_early_display() -> Option<FirmwareScanout> {
        None
    }
}

/// A renderer receiving fixed geometry and a scoped, bounded pixel writer.
pub type EarlyDisplayDraw<'a> = dyn FnMut(Scanout, &mut dyn FnMut(usize, &[u8])) + 'a;

/// A claimed physical scanout. The platform keeps the extent reserved even
/// if the runtime cannot adopt the output.
pub struct FirmwareScanout {
    /// Physical start of the visible image.
    pub physical: usize,
    /// Fixed geometry validated by the platform.
    pub layout: Scanout,
    /// Device memory requires I/O attributes instead of a cacheable alias.
    pub device: bool,
}

/// The validated, reserved physical extent of the host archive.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InitramfsRange {
    /// Inclusive physical start of the archive bytes.
    pub start: usize,
    /// Exclusive physical end of the archive bytes.
    pub end: usize,
    /// Whether complete archive pages may be released after consumption.
    pub reclaimable: bool,
}

/// Unique ownership of the boot-provided host archive.
#[derive(Debug)]
pub struct Initramfs(Box<dyn InitramfsOwner>);

impl Initramfs {
    /// Wraps the archive owner supplied by the platform.
    pub fn new(owner: Box<dyn InitramfsOwner>) -> Self {
        Self(owner)
    }

    /// Borrows the immutable archive bytes while the owner is alive.
    pub fn bytes(&self) -> &[u8] {
        self.0.bytes()
    }

    /// Consumes the owner and returns any complete pages eligible for transfer.
    pub fn finish(self) -> Option<InitramfsReclaim> {
        self.0.finish()
    }
}

/// Platform ownership backing a single claimed host archive.
pub trait InitramfsOwner: fmt::Debug + Send + Sync {
    /// Borrows the complete immutable archive until the borrow ends.
    fn bytes(&self) -> &[u8];

    /// Consumes this owner and returns the sole credential for any transfer.
    fn finish(self: Box<Self>) -> Option<InitramfsReclaim>;
}

/// Failure while recording an accepted archive transfer.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum InitramfsReclaimError {
    /// The inherited resource-pool allocation could not be retired.
    #[error("inherited archive allocation could not be retired from the boot resource pool")]
    ResourcePoolRetirement,
}

/// Unique pending transfer of complete archive pages to the general allocator.
#[must_use = "call complete() after allocator acceptance or retain() to record terminal retention"]
#[derive(Debug)]
pub struct InitramfsReclaim(Box<dyn InitramfsTransfer>);

impl InitramfsReclaim {
    /// Wraps the pending transfer owned by the platform.
    pub fn new(transfer: Box<dyn InitramfsTransfer>) -> Self {
        Self(transfer)
    }

    /// Returns the page-aligned physical range offered to the allocator.
    pub fn range(&self) -> PhysAddrRange {
        self.0.range()
    }

    /// Commits the accepted transfer. A failure leaves ownership ambiguous and
    /// must abort boot.
    ///
    /// # Safety
    /// The allocator must have accepted the entire range and returned `managed`
    /// bytes of capacity for it, excluding in-range metadata and padding.
    pub unsafe fn complete(self, managed: NonZeroUsize) -> Result<(), InitramfsReclaimError> {
        // SAFETY: the caller confirms allocator acceptance of this entire range.
        unsafe { self.0.complete(managed) }
    }

    /// Records terminal retention after the allocator declined the range.
    pub fn retain(self) {
        self.0.retain();
    }
}

/// Platform ownership of a pending, one-shot archive page transfer.
///
/// # Safety
///
/// The offered range must be stable, exclusively owned, page-aligned RAM
/// with a contiguous writable direct mapping for the allocator's lifetime.
/// It must not overlap managed memory, retained boot resources or any live
/// references. The allocator can overwrite it as soon as it reads the range.
/// Neither completion nor destruction may access the offered bytes or
/// authorize another transfer of the same pages.
pub unsafe trait InitramfsTransfer: fmt::Debug + Send + Sync {
    /// Returns the page-aligned physical range offered to the allocator.
    fn range(&self) -> PhysAddrRange;

    /// Records allocator ownership and retires the original allocation.
    ///
    /// # Safety
    /// The allocator must have accepted this entire range and returned `managed`
    /// bytes of capacity for it, excluding in-range metadata and padding.
    unsafe fn complete(self: Box<Self>, managed: NonZeroUsize)
    -> Result<(), InitramfsReclaimError>;

    /// Retains the archive pages under the original owner with no retry.
    fn retain(self: Box<Self>);
}

/// Half-open physical range for boot ownership and execution handoff records.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PhysicalRange {
    /// Inclusive physical start address, in bytes.
    pub start: u64,
    /// Extent, in bytes.
    pub len: u64,
}

impl PhysicalRange {
    /// Creates a physical range without validating its extent.
    pub const fn new(start: u64, len: u64) -> Self {
        Self { start, len }
    }

    /// Returns the exclusive end, or `None` if the range overflows.
    pub fn end(self) -> Option<u64> {
        self.start.checked_add(self.len)
    }
}

/// Failure while capturing the backing of the outgoing execution context.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum HandoffError {
    /// A backing range is invalid or the snapshot capacity has been exceeded.
    #[error("invalid execution backing range or snapshot capacity exceeded")]
    InvalidProtocol,
    /// The outgoing execution context is unavailable.
    #[error("outgoing execution context is unavailable")]
    Unavailable,
}

const MAX_EXECUTION_RANGES: usize = 128;

/// Physical backing that remains reachable by the caller until takeover.
///
/// The snapshot is constructed and coalesced without allocating.
pub struct ExecutionSnapshot {
    ranges: [PhysicalRange; MAX_EXECUTION_RANGES],
    len: usize,
}

impl Default for ExecutionSnapshot {
    fn default() -> Self {
        Self::new()
    }
}

impl ExecutionSnapshot {
    /// Creates an empty snapshot of retained execution backing.
    pub const fn new() -> Self {
        Self {
            ranges: [PhysicalRange::new(0, 0); MAX_EXECUTION_RANGES],
            len: 0,
        }
    }

    /// Adds a range expanded to complete 4 KiB pages.
    ///
    /// Adjacent or overlapping ranges are coalesced. Returns an error when
    /// a range overflows, is invalid, or exceeds the snapshot capacity.
    pub fn protect(&mut self, range: PhysicalRange) -> Result<(), HandoffError> {
        let start = range.start & !4095;
        let end = range
            .end()
            .and_then(|end| end.checked_add(4095))
            .ok_or(HandoffError::InvalidProtocol)?
            & !4095;
        if start == 0 || end <= start {
            return Err(HandoffError::InvalidProtocol);
        }
        let mut merged = PhysicalRange::new(start, end - start);
        let mut index = 0;
        while index < self.len {
            let existing = self.ranges[index];
            if existing.start <= merged.end().unwrap() && merged.start <= existing.end().unwrap() {
                let start = existing.start.min(merged.start);
                let end = existing.end().unwrap().max(merged.end().unwrap());
                merged = PhysicalRange::new(start, end - start);
                self.len -= 1;
                self.ranges[index] = self.ranges[self.len];
            } else {
                index += 1;
            }
        }
        if self.len == self.ranges.len() {
            return Err(HandoffError::InvalidProtocol);
        }
        self.ranges[self.len] = merged;
        self.len += 1;
        Ok(())
    }

    /// Returns the coalesced backing ranges.
    pub fn ranges(&self) -> &[PhysicalRange] {
        &self.ranges[..self.len]
    }
}
