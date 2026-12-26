//! Trap-side access and ownership of one ivshmem link's shared BAR2.
//!
//! The backing is the only conversion point between the host memory a
//! [`SharedMemoryProvider`] hands over and the volatile accesses the trap side
//! performs: guest BAR2 accesses, the state-table publish, the epoch store and
//! the lifecycle scrub all go through it. It keeps the validated
//! [`SharedMemoryGrant`], so every address it reads or writes stays valid while
//! the link, its stage-2 plans and their retained `Arc` exist.
//!
//! The host lock below serializes single hypervisor accesses only. It is not a
//! DMA authorization gate and does not exclude guest stage-2 accesses: those are
//! external MMU accesses to the mapped sections and follow the section protocol
//! (write payload, publish state, ring the doorbell) instead.
//!
//! A completed link returns storage when its final borrower leaves. Every
//! installed translation retains a plan through vCPU and TLB retirement.
//! Unpublished storage is returned explicitly by the construction path.

#[cfg(test)]
use alloc::sync::Arc;
use core::{
    mem::{align_of, size_of},
    ops::Range,
    sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
};

use ax_sync::RawSpinLock;

use super::{
    error::IvshmemError,
    shared_memory::{
        SharedMemoryGrant, SharedMemoryProvider, SharedMemoryRequest, SharedMemoryType,
    },
};

/// Shared BAR2 backing behind every peer BAR2 of one link.
///
/// The lock only serializes single host accesses; guest-visible ordering is a
/// protocol contract (write data, publish state, then ring the doorbell), not
/// an implementation detail of this lock.
pub struct SharedBarBacking {
    grant: Option<SharedMemoryGrant>,
    ended: AtomicBool,
    /// Serializes hypervisor-side multi-byte accesses. Guest accesses are
    /// outside this lock and follow the section/protocol ownership rules.
    lock: RawSpinLock<()>,
}

// No manual `Send`/`Sync` implementation is needed: the grant owns the storage
// through the `Send + Sync` owner contract and this type keeps no raw pointer,
// so no Rust reference into the shared bytes is ever formed here. Exact ranges
// are accessed through raw volatile pointers and naturally aligned atomics, and
// teardown revokes the direct mappings before the storage is retired.

impl Drop for SharedBarBacking {
    fn drop(&mut self) {
        if !self.ended.load(Ordering::Acquire) {
            return;
        }
        if let Some(grant) = self.grant.take() {
            // SAFETY: link admission is closed. Every VM retains a strong
            // plan reference from before installation until all vCPUs leave
            // and the root is invalidated. Host accesses also borrow an Arc.
            // This transport never publishes DMA attachments.
            if let Err(error) = unsafe { grant.retire() } {
                warn!("could not retire closed shared BAR: {error}");
            }
        }
    }
}

impl SharedBarBacking {
    /// Takes over `request` bytes from `provider` as one link's shared BAR2.
    ///
    /// The provider initializes the bytes before handing the owner over, so no
    /// guest and no peer can observe a previous tenant's data.
    ///
    /// # Errors
    ///
    /// Returns the provider's acquisition error, or
    /// [`IvshmemError::InvalidBacking`] when the returned storage does not meet
    /// the request.
    pub fn try_new(
        request: SharedMemoryRequest,
        provider: &dyn SharedMemoryProvider,
    ) -> Result<Self, IvshmemError> {
        let owner = provider.acquire(request)?;
        Ok(Self {
            grant: Some(SharedMemoryGrant::new(owner, request)?),
            ended: AtomicBool::new(false),
            lock: RawSpinLock::new_initialized(()),
        })
    }

    const fn grant(&self) -> &SharedMemoryGrant {
        self.grant
            .as_ref()
            .expect("only retirement takes the grant")
    }

    /// Called outside the link lock after the final reservation and endpoint
    /// have both left. Outstanding plans still hold the backing itself.
    pub(super) fn end_link(&self) {
        self.zero();
        self.ended.store(true, Ordering::Release);
    }

    /// Returns the host-physical base of the backing.
    pub const fn hpa_base(&self) -> u64 {
        self.grant().hpa_base()
    }

    /// Returns the cache attributes the backing really carries.
    ///
    /// Stage-2 plans and the PCI transport capability publish this value, so a
    /// peer never maps bytes with attributes the storage does not have.
    pub const fn memory_type(&self) -> SharedMemoryType {
        self.grant().memory_type()
    }

    /// Returns the kernel-visible base of the retained storage.
    ///
    /// Only bounded raw accesses may use it: the bytes are shared with guests
    /// and devices, so no Rust reference or slice may describe them.
    pub(crate) fn cpu_virtual_base(&self) -> *mut u8 {
        self.grant().cpu_virtual_base()
    }

    /// Consumes the backing and gives its storage back to the provider.
    ///
    /// This is the only path that returns the frames. A link keeps them while
    /// any guest mapping, vCPU access or device transaction could still reach
    /// them, so the caller has to hold the control-side retirement evidence for
    /// every one of those.
    ///
    /// # Safety
    ///
    /// The caller must guarantee that nothing reaches the bytes any more: no
    /// guest stage-2 mapping of any section is installed, no vCPU executes an
    /// access through one, every affected TLB entry is invalidated, and every
    /// device attachment is dropped with no address of the run programmed
    /// anywhere.
    pub unsafe fn retire(mut self) -> Result<(), IvshmemError> {
        // SAFETY: the caller passed the retirement proof through this call.
        unsafe { self.grant.take().expect("live grant").retire() }
    }

    /// Clears every byte of the backing through the permanent virtual view.
    ///
    /// Called when a link lifecycle ends so a later reactivation cannot
    /// observe state from the previous lifecycle. The caller must have
    /// detached this backing from every peer, so no new guest access can
    /// start, and must not hold the link lifecycle lock. Clearing is not
    /// retirement: the storage stays with its owner until the control side
    /// retires it. Pages are serialized against every previously issued `Arc`
    /// one at a time, keeping each IRQ-off critical section bounded to 4 KiB.
    pub fn zero(&self) {
        // The construction path admits only non-zero page-multiple extents, so
        // the full-extent range is always valid; a rejection would be a
        // construction bug rather than a caller error.
        let zeroed = self.zero_range(0, self.size()).is_ok();
        debug_assert!(zeroed, "a constructed backing extent must be zeroable");
    }

    /// Clears `len` bytes starting at `offset` through the permanent virtual
    /// view.
    ///
    /// Single-slot release uses this to drop one peer's output payload after
    /// its reservation ends, so a later owner of the same slot cannot observe
    /// the previous tenant's bytes. Pages are serialized against every
    /// previously issued `Arc` one at a time, keeping each IRQ-off critical
    /// section bounded to 4 KiB.
    ///
    /// # Errors
    ///
    /// Returns [`IvshmemError::UnalignedSharedMemoryAccess`] when `offset` or
    /// `len` is not a 4 KiB multiple, and
    /// [`IvshmemError::SharedMemoryOutOfRange`] when the range leaves the
    /// backing.
    pub fn zero_range(&self, offset: u64, len: u64) -> Result<(), IvshmemError> {
        const PAGE_SIZE: u64 = 0x1000;
        let width = usize::try_from(len).unwrap_or(usize::MAX);
        if !offset.is_multiple_of(PAGE_SIZE) || !len.is_multiple_of(PAGE_SIZE) {
            return Err(IvshmemError::UnalignedSharedMemoryAccess { offset, width });
        }
        if !offset
            .checked_add(len)
            .is_some_and(|end| end <= self.size())
        {
            return Err(IvshmemError::SharedMemoryOutOfRange {
                offset,
                width,
                size: self.size(),
            });
        }
        // `try_new` rejected any extent that does not fit `usize`, so the
        // proved in-bounds range converts without loss.
        let start = usize::try_from(offset).map_err(|_| IvshmemError::SharedMemoryOutOfRange {
            offset,
            width,
            size: self.size(),
        })?;
        let page_count = usize::try_from(len / PAGE_SIZE).unwrap_or(0);
        let base = self.cpu_virtual_base();
        for page in 0..page_count {
            let _lock = self.lock.lock_irqsave();
            // SAFETY: `end` was proved to stay inside the live allocation and
            // every iteration advances by one whole page, so the 4 KiB store
            // stays within it. The per-page lock orders the burst against
            // every other host-side access to the same bytes.
            unsafe {
                core::ptr::write_bytes(
                    base.add(start + page * PAGE_SIZE as usize),
                    0,
                    PAGE_SIZE as usize,
                )
            };
        }
        Ok(())
    }

    /// Returns the backing size in bytes.
    pub const fn size(&self) -> u64 {
        self.grant().size()
    }

    /// Reads `width` bytes at `offset` as one little-endian value.
    ///
    /// # Errors
    ///
    /// Returns [`IvshmemError::InvalidSharedMemoryWidth`] for widths outside
    /// `1 | 2 | 4 | 8` and [`IvshmemError::SharedMemoryOutOfRange`] when the
    /// access leaves the region.
    pub fn read(&self, offset: u64, width: usize) -> Result<u64, IvshmemError> {
        let range = self.access_range(offset, width)?;
        let value = self.copy_bytes::<false>(range, None)?;
        Ok(u64::from_le_bytes(value))
    }

    /// Writes the low `width` bytes of `value` at `offset` little-endian.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`read`](Self::read).
    pub fn write(&self, offset: u64, width: usize, value: u64) -> Result<(), IvshmemError> {
        let range = self.access_range(offset, width)?;
        self.copy_bytes::<true>(range, Some(value))?;
        Ok(())
    }

    /// Publishes one aligned, little-endian host-owned dword with release
    /// ordering.
    ///
    /// State-table entries use this path so a guest observing the published
    /// value also observes the payload writes that preceded it.
    pub(crate) fn write_u32_release(&self, offset: u64, value: u32) -> Result<(), IvshmemError> {
        let range = self.byte_range(offset, size_of::<u32>() as u64)?;
        if !offset.is_multiple_of(align_of::<u32>() as u64) {
            return Err(IvshmemError::UnalignedSharedMemoryAccess {
                offset,
                width: size_of::<u32>(),
            });
        }
        let _lock = self.lock.lock_irqsave();
        // SAFETY: `byte_range` proved the dword extent and `offset` was
        // checked for atomic alignment. The allocation base is page aligned.
        // Host-owned state words are only written atomically; the volatile
        // guest readers are external to the Rust alias model.
        let state =
            unsafe { AtomicU32::from_ptr(self.cpu_virtual_base().add(range.start).cast::<u32>()) };
        state.store(value.to_le(), Ordering::Release);
        Ok(())
    }

    /// Publishes one aligned, little-endian host-owned epoch with release
    /// ordering.
    ///
    /// Guests observe the same word through an acquire load. The value is
    /// encoded explicitly to remain little-endian on every supported host.
    pub(crate) fn write_u64_release(&self, offset: u64, value: u64) -> Result<(), IvshmemError> {
        let range = self.byte_range(offset, size_of::<u64>() as u64)?;
        if !offset.is_multiple_of(align_of::<u64>() as u64) {
            return Err(IvshmemError::UnalignedSharedMemoryAccess {
                offset,
                width: size_of::<u64>(),
            });
        }
        let _lock = self.lock.lock_irqsave();
        // SAFETY: `byte_range` proved the byte extent, `offset` was checked
        // for u64 alignment, and allocation bases are page aligned. The
        // backing lock excludes every host-side non-atomic access to this
        // word while the release store executes.
        let epoch =
            unsafe { AtomicU64::from_ptr(self.cpu_virtual_base().add(range.start).cast::<u64>()) };
        epoch.store(value.to_le(), Ordering::Release);
        Ok(())
    }

    /// Acquires one aligned host-owned epoch word.
    #[cfg(test)]
    pub(crate) fn read_u64_acquire(&self, offset: u64) -> Result<u64, IvshmemError> {
        let range = self.byte_range(offset, size_of::<u64>() as u64)?;
        if !offset.is_multiple_of(align_of::<u64>() as u64) {
            return Err(IvshmemError::UnalignedSharedMemoryAccess {
                offset,
                width: size_of::<u64>(),
            });
        }
        let _lock = self.lock.lock_irqsave();
        // SAFETY: the same alignment, extent, base, and lock proof as the
        // release store applies; this path only observes the atomic word.
        let epoch =
            unsafe { AtomicU64::from_ptr(self.cpu_virtual_base().add(range.start).cast::<u64>()) };
        Ok(u64::from_le(epoch.load(Ordering::Acquire)))
    }

    /// Copies one validated range into or out of the allocation.
    ///
    /// `WRITE` selects the direction; reads fill an eight-byte little-endian
    /// buffer with the requested bytes (the remaining bytes stay zero).
    fn copy_bytes<const WRITE: bool>(
        &self,
        range: Range<usize>,
        value: Option<u64>,
    ) -> Result<[u8; 8], IvshmemError> {
        let mut buffer = [0u8; 8];
        let _lock = self.lock.lock_irqsave();
        let base = self.cpu_virtual_base();
        if WRITE {
            let byte_count = range.len();
            buffer[..byte_count].copy_from_slice(&value.unwrap_or(0).to_le_bytes()[..byte_count]);
            // SAFETY: `access_range` proved the exact range fits the live
            // allocation. Raw volatile stores avoid a Rust alias over the
            // guest-visible BAR.
            for (index, byte) in buffer[..byte_count].iter().enumerate() {
                unsafe { base.add(range.start + index).write_volatile(*byte) };
            }
        } else {
            // SAFETY: the same extent proof applies; each byte is read with a
            // volatile raw load rather than through a shared Rust slice.
            for (index, byte) in buffer[..range.len()].iter_mut().enumerate() {
                *byte = unsafe { base.add(range.start + index).read_volatile() };
            }
        }
        Ok(buffer)
    }

    fn access_range(&self, offset: u64, width: usize) -> Result<Range<usize>, IvshmemError> {
        if !matches!(width, 1 | 2 | 4 | 8) {
            return Err(IvshmemError::InvalidSharedMemoryWidth { width });
        }
        self.byte_range(offset, width as u64)
    }

    fn byte_range(&self, offset: u64, len: u64) -> Result<Range<usize>, IvshmemError> {
        let out_of_range = || IvshmemError::SharedMemoryOutOfRange {
            offset,
            width: len as usize,
            size: self.size(),
        };
        let end = offset.checked_add(len).ok_or_else(out_of_range)?;
        if end > self.size() {
            return Err(out_of_range());
        }
        let start = usize::try_from(offset).map_err(|_| out_of_range())?;
        Ok(start..start + len as usize)
    }
}

/// Ledger shared by one test provider and every owner it handed out.
#[cfg(test)]
#[derive(Default)]
struct TestLedger {
    /// Page-aligned bases this provider acquired and no owner retired.
    live: RawSpinLock<alloc::vec::Vec<usize>>,
    /// Requested sizes, in acquisition order.
    requested_sizes: RawSpinLock<alloc::vec::Vec<u64>>,
    fail_next: AtomicBool,
}

/// One deliberate disagreement between a model owner and the link request.
#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub(crate) enum ModelMismatch {
    /// Report cache attributes other than the requested ones.
    MemoryType(SharedMemoryType),
    /// Report fewer bytes than the request asked for.
    SmallerSize(u64),
    /// Report a base that is not aligned to the requested alignment.
    MisalignedBase(u64),
}

/// Model provider for in-crate tests: it owns real heap memory per request.
///
/// The memory type it reports is model evidence only. A production provider
/// proves its attributes against the platform; this model states them so the
/// grant and the stage-2 plans can be exercised for both kinds of storage
/// without a platform. [`TestMemoryProvider::misreport`] makes the model state
/// one deliberate disagreement, which the grant must refuse.
#[cfg(test)]
pub(crate) struct TestMemoryProvider {
    ledger: Arc<TestLedger>,
    mismatch: RawSpinLock<Option<ModelMismatch>>,
}

#[cfg(test)]
impl Default for TestMemoryProvider {
    fn default() -> Self {
        Self {
            ledger: Arc::new(TestLedger::default()),
            mismatch: RawSpinLock::new_initialized(None),
        }
    }
}

#[cfg(test)]
impl TestMemoryProvider {
    /// Returns the sizes of every acquisition, in acquisition order.
    pub(crate) fn allocated_sizes(&self) -> alloc::vec::Vec<u64> {
        self.ledger.requested_sizes.lock_irqsave().clone()
    }

    /// Returns how many acquisitions have not been retired yet.
    pub(crate) fn live_allocations(&self) -> usize {
        self.ledger.live.lock_irqsave().len()
    }

    /// Makes the next acquisition fail.
    pub(crate) fn fail_next_allocation(&self) {
        self.ledger.fail_next.store(true, Ordering::Release);
    }

    /// Makes every later owner state `mismatch` instead of what it holds.
    pub(crate) fn misreport(&self, mismatch: ModelMismatch) {
        *self.mismatch.lock_irqsave() = Some(mismatch);
    }
}

/// One real heap allocation owned by the test provider.
///
/// Both addresses are stored as values, not as pointers, so the owner is
/// `Send + Sync` without a manual implementation: the bytes it names are shared
/// and no Rust reference is ever formed over them.
#[cfg(test)]
struct TestSharedMemory {
    /// Start of the real heap block, which is the only address freed on
    /// retirement.
    base: usize,
    /// Exact size of that block, which is the layout it was allocated with.
    allocation_size: u64,
    /// Base this owner reports to the link.
    reported_base: usize,
    /// Byte count this owner reports to the link.
    reported_size: u64,
    memory_type: SharedMemoryType,
    ledger: Arc<TestLedger>,
}

// SAFETY: `base` is the start of the page-aligned heap block `alloc_zeroed`
// returned for this owner and `allocation_size` is its exact size, so the
// reported descriptors name that one block (or a deliberately wrong value the
// grant refuses before any access). The block is zeroed before the owner leaves
// the provider, the owner holds no Rust reference into it, and the reported
// memory type is the model evidence the test stated.
#[cfg(test)]
unsafe impl super::shared_memory::SharedMemory for TestSharedMemory {
    fn hpa_base(&self) -> u64 {
        self.reported_base as u64
    }

    fn cpu_virtual_base(&self) -> *mut u8 {
        self.reported_base as *mut u8
    }

    fn size(&self) -> u64 {
        self.reported_size
    }

    fn memory_type(&self) -> SharedMemoryType {
        self.memory_type
    }

    unsafe fn retire(self: alloc::boxed::Box<Self>) -> Result<(), IvshmemError> {
        let Ok(size) = usize::try_from(self.allocation_size) else {
            return Err(IvshmemError::InvalidBacking {
                detail: alloc::format!(
                    "test allocation size {:#x} does not fit usize",
                    self.allocation_size
                ),
            });
        };
        let Ok(layout) = core::alloc::Layout::from_size_align(size, 0x1000) else {
            return Err(IvshmemError::InvalidBacking {
                detail: alloc::format!("test allocation layout of {size:#x} bytes"),
            });
        };
        // The ledger decides whether this owner still holds the block, so a
        // repeated retirement cannot free the same bytes twice.
        if !self.ledger.live.lock_irqsave().contains(&self.base) {
            return Ok(());
        }
        // SAFETY: `base` came from `alloc_zeroed` with this exact layout, the
        // ledger proves this owner still holds it, and the caller proved that
        // nothing reaches the bytes any more.
        unsafe { std::alloc::dealloc(self.base as *mut u8, layout) };
        self.ledger
            .live
            .lock_irqsave()
            .retain(|base| *base != self.base);
        Ok(())
    }
}

// SAFETY: every owner is the unique handle to one page-aligned heap block of
// exactly the requested size, both descriptors name that block, the block is
// zeroed before the owner leaves this provider, and no alias of it exists. The
// model states the requested memory type as its evidence and never retypes a
// block.
#[cfg(test)]
unsafe impl SharedMemoryProvider for TestMemoryProvider {
    fn acquire(
        &self,
        request: SharedMemoryRequest,
    ) -> Result<alloc::boxed::Box<dyn super::shared_memory::SharedMemory>, IvshmemError> {
        if self.ledger.fail_next.swap(false, Ordering::AcqRel) {
            return Err(IvshmemError::AllocationFailed {
                operation: "test provider forced failure",
            });
        }
        let size = usize::try_from(request.size()).map_err(|_| IvshmemError::InvalidBacking {
            detail: alloc::format!("requested size {:#x} does not fit usize", request.size()),
        })?;
        let Ok(alignment) = usize::try_from(request.alignment()) else {
            return Err(IvshmemError::InvalidBacking {
                detail: alloc::format!(
                    "requested alignment {:#x} does not fit usize",
                    request.alignment()
                ),
            });
        };
        let layout = core::alloc::Layout::from_size_align(size, alignment).map_err(|_| {
            IvshmemError::InvalidBacking {
                detail: alloc::format!(
                    "test allocation of {size:#x} bytes aligned to {alignment:#x}"
                ),
            }
        })?;
        // SAFETY: `alloc_zeroed` is called with the checked layout and its
        // result is tested for null before it becomes an owner.
        let pointer = unsafe { std::alloc::alloc_zeroed(layout) };
        if pointer.is_null() {
            return Err(IvshmemError::AllocationFailed {
                operation: "test provider alloc",
            });
        }
        self.ledger.live.lock_irqsave().push(pointer as usize);
        self.ledger
            .requested_sizes
            .lock_irqsave()
            .push(request.size());
        let mismatch = *self.mismatch.lock_irqsave();
        let mut reported_base = pointer as usize;
        let mut reported_size = request.size();
        let mut memory_type = request.memory_type();
        match mismatch {
            None => {}
            Some(ModelMismatch::MemoryType(reported)) => memory_type = reported,
            Some(ModelMismatch::SmallerSize(reported)) => {
                reported_size = reported.min(request.size());
            }
            Some(ModelMismatch::MisalignedBase(offset)) => {
                reported_base = reported_base.wrapping_add(offset as usize);
            }
        }
        Ok(alloc::boxed::Box::new(TestSharedMemory {
            base: pointer as usize,
            allocation_size: request.size(),
            reported_base,
            reported_size,
            memory_type,
            ledger: Arc::clone(&self.ledger),
        }))
    }
}

/// Creates one page-aligned heap test provider.
#[cfg(test)]
pub(crate) fn test_provider() -> Arc<dyn SharedMemoryProvider> {
    Arc::new(TestMemoryProvider::default())
}

#[cfg(test)]
mod tests {
    use alloc::{format, sync::Arc};

    use super::*;
    use crate::ivshmem::{
        backing::{ModelMismatch, TestMemoryProvider, test_provider},
        shared_memory::SharedMemoryType,
    };

    fn request(size: u64) -> SharedMemoryRequest {
        SharedMemoryRequest::new(size, 0x1000, SharedMemoryType::NonCacheable)
    }

    fn backing() -> SharedBarBacking {
        // The link profile requires page-aligned extents because every section
        // maps into stage-2 at page granularity.
        SharedBarBacking::try_new(request(0x1000), test_provider().as_ref()).unwrap()
    }

    #[test]
    fn starts_zeroed_and_reports_its_size() {
        let backing = backing();
        assert_eq!(backing.size(), 0x1000);
        assert_eq!(backing.read(0, 8).unwrap(), 0);
    }

    #[test]
    fn exposes_the_confirmed_allocation_and_attributes() {
        let backing = backing();
        assert!(backing.hpa_base() != 0);
        assert_eq!(backing.size(), 0x1000);
        assert_eq!(backing.memory_type(), SharedMemoryType::NonCacheable);
        // The confirmed type follows the storage the provider really handed
        // over, not the request alone.
        let write_back = SharedBarBacking::try_new(
            SharedMemoryRequest::new(0x1000, 0x1000, SharedMemoryType::WriteBack),
            test_provider().as_ref(),
        )
        .unwrap();
        assert_eq!(write_back.memory_type(), SharedMemoryType::WriteBack);
    }

    #[test]
    fn rejects_requests_the_grant_cannot_describe() {
        let provider = Arc::new(TestMemoryProvider::default());
        for bad in [
            request(0),
            request(0x180),
            SharedMemoryRequest::new(0x1000, 0x800, SharedMemoryType::NonCacheable),
            SharedMemoryRequest::new(0x1000, 0x1800, SharedMemoryType::NonCacheable),
        ] {
            assert!(matches!(
                SharedBarBacking::try_new(bad, provider.as_ref()),
                Err(IvshmemError::InvalidBacking { .. })
            ));
        }
        // A construction that cannot publish bytes never keeps them either: the
        // rejected storage came back to the provider.
        assert_eq!(provider.live_allocations(), 0);
    }

    #[test]
    fn refuses_storage_whose_real_attributes_disagree() {
        for mismatch in [
            ModelMismatch::MemoryType(SharedMemoryType::WriteBack),
            ModelMismatch::SmallerSize(0x800),
            ModelMismatch::MisalignedBase(0x100),
        ] {
            let provider = Arc::new(TestMemoryProvider::default());
            provider.misreport(mismatch);
            let rejected = SharedBarBacking::try_new(request(0x1000), provider.as_ref());
            assert!(
                matches!(rejected, Err(IvshmemError::InvalidBacking { .. })),
                "{mismatch:?} must be refused"
            );
            // The refused storage is retired instead of being kept behind.
            assert_eq!(provider.live_allocations(), 0, "{mismatch:?}");
        }
    }

    #[test]
    fn a_failed_acquisition_reports_the_provider_error() {
        let provider = Arc::new(TestMemoryProvider::default());
        provider.fail_next_allocation();
        assert!(matches!(
            SharedBarBacking::try_new(request(0x1000), provider.as_ref()),
            Err(IvshmemError::AllocationFailed { .. })
        ));
        assert_eq!(provider.live_allocations(), 0);
    }

    #[test]
    fn reads_and_writes_all_access_widths_little_endian() {
        let backing = backing();
        backing.write(0x10, 1, 0xa5).unwrap();
        backing.write(0x12, 2, 0xbeef).unwrap();
        backing.write(0x20, 4, 0xdead_beef).unwrap();
        backing.write(0x40, 8, 0x0102_0304_0506_0708).unwrap();
        assert_eq!(backing.read(0x10, 1).unwrap(), 0xa5);
        assert_eq!(backing.read(0x12, 2).unwrap(), 0xbeef);
        assert_eq!(backing.read(0x20, 4).unwrap(), 0xdead_beef);
        assert_eq!(backing.read(0x40, 8).unwrap(), 0x0102_0304_0506_0708);
        // Wider reads observe the little-endian bytes of narrower writes.
        assert_eq!(backing.read(0x10, 4).unwrap(), 0xbeef_00a5);
    }

    #[test]
    fn rejects_widths_outside_the_allowed_set() {
        let backing = backing();
        for width in [0, 3, 5, 16] {
            assert_eq!(
                backing.read(0, width),
                Err(IvshmemError::InvalidSharedMemoryWidth { width })
            );
            assert_eq!(
                backing.write(0, width, 0),
                Err(IvshmemError::InvalidSharedMemoryWidth { width })
            );
        }
    }

    #[test]
    fn rejects_accesses_beyond_the_shared_region() {
        let backing = backing();
        let expected = |offset, width| IvshmemError::SharedMemoryOutOfRange {
            offset,
            width,
            size: 0x1000,
        };
        // The last byte is still accessible; one byte further is not.
        backing.read(0xfff, 1).unwrap();
        assert_eq!(backing.read(0xfff, 2), Err(expected(0xfff, 2)));
        assert_eq!(backing.read(0x1000, 1), Err(expected(0x1000, 1)));
        assert_eq!(backing.write(0xff9, 8, 0), Err(expected(0xff9, 8)));
        // Offset arithmetic itself must not overflow.
        assert_eq!(
            backing.read(u64::MAX - 1, 8),
            Err(expected(u64::MAX - 1, 8))
        );
        assert_eq!(
            format!("{}", expected(0x1000, 1)),
            "ivshmem shared-memory access at offset 0x1000 with 1 bytes exceeds the 0x1000-byte \
             region"
        );
    }

    #[test]
    fn privileged_writes_reach_the_shared_bytes() {
        let backing = backing();
        backing.write_u32_release(0, 0x1234_5678).unwrap();
        assert_eq!(backing.read(0, 4).unwrap(), 0x1234_5678);
        // Out-of-range privileged writes fail without corrupting memory.
        assert!(backing.write_u32_release(0x1000, 0xaaaa_aaaa).is_err());
        assert_eq!(backing.read(0, 4).unwrap(), 0x1234_5678);
    }

    #[test]
    fn release_epoch_store_requires_alignment_and_publishes_le() {
        let backing = backing();
        backing
            .write_u64_release(0x100, 0x1122_3344_5566_7788)
            .unwrap();
        assert_eq!(
            backing.read_u64_acquire(0x100).unwrap(),
            0x1122_3344_5566_7788
        );
        assert_eq!(
            backing.write_u64_release(0x104, 1),
            Err(IvshmemError::UnalignedSharedMemoryAccess {
                offset: 0x104,
                width: 8,
            })
        );
    }

    #[test]
    fn dropping_a_backing_keeps_its_storage_until_retirement() {
        let provider = Arc::new(TestMemoryProvider::default());
        let dropped = SharedBarBacking::try_new(request(0x1000), provider.as_ref()).unwrap();
        dropped.write(0, 4, 0x1234).unwrap();
        drop(dropped);
        // A destructor cannot prove that no guest mapping and no device
        // transaction still reaches the bytes, so the storage stays with its
        // owner instead of returning to the provider.
        assert_eq!(provider.live_allocations(), 1);

        let retired = SharedBarBacking::try_new(request(0x4000), provider.as_ref()).unwrap();
        assert_eq!(provider.live_allocations(), 2);
        // SAFETY: no guest and no device ever received the addresses of this
        // backing, which this test created and retired alone.
        unsafe { retired.retire() }.unwrap();
        assert_eq!(provider.live_allocations(), 1);
    }

    #[test]
    fn zero_range_clears_exactly_the_requested_pages() {
        let backing = SharedBarBacking::try_new(request(0x4000), test_provider().as_ref()).unwrap();
        for page in 0..4u64 {
            backing
                .write(page * 0x1000, 8, 0x1122_3344_5566_7788 + page)
                .unwrap();
        }

        backing.zero_range(0x1000, 0x2000).unwrap();
        assert_eq!(backing.read(0, 8).unwrap(), 0x1122_3344_5566_7788);
        assert_eq!(backing.read(0x1000, 8).unwrap(), 0);
        assert_eq!(backing.read(0x1ff8, 8).unwrap(), 0);
        assert_eq!(backing.read(0x3000, 8).unwrap(), 0x1122_3344_5566_7788 + 3);

        // An empty range is a no-op, and a rejected request leaves the bytes
        // untouched.
        backing.zero_range(0, 0).unwrap();
        assert_eq!(backing.read(0, 8).unwrap(), 0x1122_3344_5566_7788);
        assert_eq!(
            backing.zero_range(0x800, 0x1000),
            Err(IvshmemError::UnalignedSharedMemoryAccess {
                offset: 0x800,
                width: 0x1000,
            })
        );
        assert_eq!(
            backing.zero_range(0x3000, 0x2000),
            Err(IvshmemError::SharedMemoryOutOfRange {
                offset: 0x3000,
                width: 0x2000,
                size: 0x4000,
            })
        );
        assert_eq!(backing.read(0x3000, 8).unwrap(), 0x1122_3344_5566_7788 + 3);
    }

    #[test]
    fn zero_clears_the_whole_backing() {
        let backing = backing();
        backing.write(0, 8, 0xdead_beef_dead_beef).unwrap();
        backing.zero();
        assert_eq!(backing.read(0, 8).unwrap(), 0);
    }
}
