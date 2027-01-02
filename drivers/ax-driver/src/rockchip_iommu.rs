//! ArceOS adapter for Rockchip IOMMU v2 devices sharing register windows with
//! their parent controller (for example, RK3588 NPU).

use alloc::{format, sync::Arc, vec::Vec};
use core::{
    alloc::Layout,
    num::NonZeroUsize,
    ptr::NonNull,
    sync::atomic::{Ordering, fence},
};

use ax_alloc::{PageRequest, PageSegment, UsageKind, global_allocator};
use ax_memory_addr::{PAGE_SIZE_4K, PhysAddr, VirtAddr};
use ax_sync::RawSpinLock;
use dma_api::{DeviceDma, DmaBinding, DmaCoherency, DmaConstraints, DmaDeviceInfo};
use fdt_edit::NodeType;
use rdif_iommu::{DmaDomainId, IommuDomain, IommuError, IovaWindow, MapPermissions};
use rdrive::probe::OnProbeError;
pub use rockchip_iommu::BankStatus;
use rockchip_iommu::{
    MapPagesOutcome, PageTableCandidate, PhysicalMemory, PhysicalRegion, RockchipIommu,
    allocate_page_table, verify_banks_bypassed,
};

use crate::iommu_dma::IommuDma;

const COMPATIBLE_V2: &str = "rockchip,iommu-v2";
const MIN_BANK_BYTES: u64 = 0x28;
const MAX_BANKS: usize = 4;

struct RockchipTableMemory;

static TABLE_MEMORY: RockchipTableMemory = RockchipTableMemory;

// SAFETY: the page allocator returns unique, physically contiguous, directly
// addressable pages. Callers verify `axklib::klib::dma_has_cache_maintenance()`
// before constructing `RockchipIommu`, so `sync_for_device` performs a real
// data-cache clean to the point of coherency followed by a full fence.
unsafe impl PhysicalMemory for RockchipTableMemory {
    fn allocate(&'static self, layout: Layout) -> Result<PhysicalRegion, IommuError> {
        let align = layout.align().max(PAGE_SIZE_4K);
        let count = NonZeroUsize::new(layout.size().div_ceil(PAGE_SIZE_4K))
            .ok_or(IommuError::InvalidLength)?;
        let request = PageRequest::contiguous(count, UsageKind::PageTable)
            .with_physical_alignment(align)
            .with_virtual_alignment(align);
        let pages = global_allocator()
            .allocate_pages(request)
            .map_err(|_| IommuError::OutOfMemory)?;
        let segment = pages
            .into_raw_contiguous()
            .map_err(|_| IommuError::OutOfMemory)?;
        let Some(ptr) = NonNull::new(segment.virtual_start.as_usize() as *mut u8) else {
            // SAFETY: `segment` is the live allocation just obtained from the allocator.
            unsafe { global_allocator().release_raw_contiguous(segment, UsageKind::PageTable) };
            return Err(IommuError::InvalidAddress);
        };
        if !segment.physical_start.as_usize().is_multiple_of(align)
            || !segment.virtual_start.as_usize().is_multiple_of(align)
        {
            // SAFETY: `segment` is the live allocation just obtained from the allocator.
            unsafe { global_allocator().release_raw_contiguous(segment, UsageKind::PageTable) };
            return Err(IommuError::InvalidAddress);
        }
        // SAFETY: `ptr` and `segment.physical_start` identify one unique live
        // allocation owned by `TABLE_MEMORY`; `PhysicalRegion::new` zeroes and
        // cleans it before hardware publication.
        Ok(unsafe {
            PhysicalRegion::new(ptr, segment.physical_start.as_usize() as u64, layout, self)
        })
    }

    fn sync_for_device(&self, ptr: NonNull<u8>, len: usize) {
        if len == 0 {
            return;
        }
        fence(Ordering::SeqCst);
        axklib::klib::dma_cache_clean(VirtAddr::from_usize(ptr.as_ptr() as usize), len);
        fence(Ordering::SeqCst);
    }

    unsafe fn deallocate(&self, ptr: NonNull<u8>, physical: u64, layout: Layout) {
        let Some(count) = NonZeroUsize::new(layout.size().div_ceil(PAGE_SIZE_4K)) else {
            return;
        };
        let segment = PageSegment {
            physical_start: PhysAddr::from_usize(physical as usize),
            virtual_start: VirtAddr::from_usize(ptr.as_ptr() as usize),
            page_count: count,
        };
        // SAFETY: caller passes the exact values returned by `allocate` after
        // every IOMMU bank has stopped walking this region.
        unsafe { global_allocator().release_raw_contiguous(segment, UsageKind::PageTable) };
    }
}

/// Shared domain handle wrapping the serialized Rockchip IOMMU v2 controller.
///
/// Lock ordering: upper layers may call `IommuDomain` methods from `IommuDma`
/// (after releasing `IommuDma`'s records lock) or call diagnostic methods in
/// task context. This type never calls back into the NPU session or file locks.
pub(crate) struct RockchipIommuDomain {
    id: DmaDomainId,
    hardware: RawSpinLock<RockchipIommu>,
}

impl RockchipIommuDomain {
    /// Enables paging on all MMU banks and returns readback snapshots without
    /// allocating while holding the non-sleepable hardware lock.
    pub(crate) fn enable(&self) -> Result<[Option<BankStatus>; MAX_BANKS], IommuError> {
        let mut statuses = [None; MAX_BANKS];
        let written = self.hardware.lock().enable_into(&mut statuses)?;
        debug_assert!(written <= statuses.len());
        Ok(statuses)
    }

    /// Returns a non-destructive snapshot of up to four MMU banks without allocating.
    pub(crate) fn bank_statuses(&self) -> [Option<BankStatus>; MAX_BANKS] {
        let mut statuses = [None; MAX_BANKS];
        let written = self.hardware.lock().fill_bank_statuses(&mut statuses);
        debug_assert!(written <= statuses.len());
        statuses
    }

    pub(crate) fn check_active(&self) -> Result<(), IommuError> {
        self.hardware.lock().check_active()
    }

    /// Returns whether an unconfirmed transition quarantined this domain.
    pub(crate) fn is_quarantined(&self) -> bool {
        self.hardware.lock().is_quarantined()
    }
}

impl IommuDomain for RockchipIommuDomain {
    fn id(&self) -> DmaDomainId {
        self.id
    }

    fn window(&self) -> IovaWindow {
        RockchipIommu::window()
    }

    fn physical_limit(&self) -> Option<u64> {
        Some(RockchipIommu::physical_limit())
    }

    fn preserves_ram_attributes(&self) -> bool {
        // RK3588's NPU uses a non-snooping port. Its v2 PTE changes only
        // address and access bits, not the bus memory attributes.
        true
    }

    fn supports_permissions(&self, permissions: MapPermissions) -> bool {
        RockchipIommu::supports_permissions(permissions)
    }

    fn map_pages(
        &self,
        iova: u64,
        physical: u64,
        len: usize,
        permissions: MapPermissions,
    ) -> Result<(), IommuError> {
        // `RockchipIommuDomain` uses a non-sleepable lock because the late-completion
        // timer callback can call `check_active`/`unmap_and_sync`. Allocate missing L2
        // page tables outside the lock and re-validate on every retry.
        let mut candidates: Vec<(usize, PageTableCandidate)> = Vec::new();
        loop {
            let (outcome, memory) = {
                let mut hardware = self.hardware.lock();
                let outcome = hardware.try_map_pages_with_candidates(
                    iova,
                    physical,
                    len,
                    permissions,
                    &mut candidates,
                );
                (outcome, hardware.memory())
            };
            match outcome {
                Ok(MapPagesOutcome::Mapped) => {
                    drop(candidates);
                    return Ok(());
                }
                Ok(MapPagesOutcome::NeedsPageTable { dte_idx }) => {
                    let pt = allocate_page_table(memory)?;
                    candidates
                        .try_reserve(1)
                        .map_err(|_| IommuError::OutOfMemory)?;
                    candidates.push((dte_idx, pt));
                }
                Err(error) => {
                    drop(candidates);
                    return Err(error);
                }
            }
        }
    }

    fn unmap_and_sync(&self, iova: u64, len: usize) -> Result<(), IommuError> {
        self.hardware.lock().unmap_and_sync(iova, len)
    }
}

/// Verifies that all expected MMU banks inside `parent_windows` currently have
/// paging disabled and returns their readback snapshots.
pub(crate) fn verify_parent_banks_bypassed(
    parent_windows: &[(u64, u64)],
    parent_bases: &[NonNull<u8>],
    expected_banks: &[(u64, u64)],
) -> Result<Vec<BankStatus>, OnProbeError> {
    let bank_ptrs = locate_banks_in_windows(parent_windows, parent_bases, expected_banks)?;
    // SAFETY: `bank_ptrs` are distinct, aligned MMU bank pointers derived from
    // the powered, mapped parent register windows.
    unsafe { verify_banks_bypassed(&bank_ptrs) }.map_err(|error| {
        OnProbeError::other(format!(
            "failed to verify Rockchip IOMMU bypass state: {error}"
        ))
    })
}

/// Validates `provider` against the parent controller's already-mapped windows,
/// allocates the shared root page table, and publishes one `DeviceDma`
/// capability without enabling paging yet.
///
/// Callers must invoke [`RockchipIommuDomain::enable`] only after all other
/// fallible probe preparation succeeds.
pub(crate) fn bind_shared_iommu(
    provider: NodeType<'_>,
    parent_windows: &[(u64, u64)],
    parent_bases: &[NonNull<u8>],
    expected_banks: &[(u64, u64)],
    domain_id: u64,
) -> Result<(DeviceDma, Arc<RockchipIommuDomain>), OnProbeError> {
    if !axklib::klib::dma_has_cache_maintenance() {
        return Err(OnProbeError::Unsupported(
            "Rockchip IOMMU v2 requires real data-cache maintenance for non-coherent page-table \
             walks",
        ));
    }
    if expected_banks.len() > MAX_BANKS {
        return Err(OnProbeError::other(format!(
            "IOMMU provider `{}` declares {} register bank(s), exceeding limit {MAX_BANKS}",
            provider.path(),
            expected_banks.len()
        )));
    }
    validate_provider_windows(provider, expected_banks)?;
    let bank_ptrs = locate_banks_in_windows(parent_windows, parent_bases, expected_banks)?;
    // SAFETY: `bank_ptrs` are distinct, powered, aligned MMU register banks
    // residing inside the parent controller's exclusively mapped windows, which
    // stay mapped for the lifetime of the bound device. Shared NPU IRQs are not
    // claimed; the driver leaves `INT_MASK = 0` and checks faults in task context.
    let hardware = unsafe {
        RockchipIommu::new(
            &bank_ptrs,
            DmaDomainId(domain_id),
            &TABLE_MEMORY,
            axklib::time::monotonic_nanos,
        )
    }
    .map_err(|error| OnProbeError::other(format!("Rockchip IOMMU allocation failed: {error}")))?;

    let domain = Arc::new(RockchipIommuDomain {
        id: hardware.domain_id(),
        hardware: RawSpinLock::new_initialized(hardware),
    });
    let backend = Arc::new(IommuDma::new(domain.clone(), DmaCoherency::NonCoherent));
    let info = DmaDeviceInfo::new(
        backend.domain_id(),
        DmaCoherency::NonCoherent,
        DmaConstraints::new(u32::MAX as u64),
    );
    let dma = backend.device(info).map_err(|error| {
        OnProbeError::other(format!("Rockchip IOMMU DMA setup failed: {error}"))
    })?;
    Ok((dma, domain))
}

pub(crate) fn validate_provider_windows(
    provider: NodeType<'_>,
    expected_banks: &[(u64, u64)],
) -> Result<(), OnProbeError> {
    if !provider
        .as_node()
        .compatibles()
        .any(|compatible| compatible == COMPATIBLE_V2)
    {
        return Err(OnProbeError::other(format!(
            "IOMMU provider `{}` does not declare `{COMPATIBLE_V2}`",
            provider.path()
        )));
    }
    let regs = provider.regs();
    if regs.len() != expected_banks.len() {
        return Err(OnProbeError::other(format!(
            "IOMMU provider `{}` declares {} register bank(s), expected {}",
            provider.path(),
            regs.len(),
            expected_banks.len()
        )));
    }
    for (idx, (reg, &(expected_addr, expected_size))) in
        regs.iter().zip(expected_banks.iter()).enumerate()
    {
        if reg.address != expected_addr || reg.size != Some(expected_size) {
            return Err(OnProbeError::other(format!(
                "IOMMU provider `{}` bank {idx} is {:#x}+{:?}, expected \
                 {expected_addr:#x}+{expected_size:#x}",
                provider.path(),
                reg.address,
                reg.size
            )));
        }
    }
    Ok(())
}

fn locate_banks_in_windows(
    parent_windows: &[(u64, u64)],
    parent_bases: &[NonNull<u8>],
    expected_banks: &[(u64, u64)],
) -> Result<Vec<NonNull<u8>>, OnProbeError> {
    if parent_windows.len() != parent_bases.len() {
        return Err(OnProbeError::other(
            "parent window metadata does not match mapped bases",
        ));
    }
    let mut bank_ptrs = Vec::with_capacity(expected_banks.len());
    for &(bank_addr, bank_size) in expected_banks {
        if bank_size < MIN_BANK_BYTES {
            return Err(OnProbeError::other(format!(
                "IOMMU bank {bank_addr:#x} size {bank_size:#x} is smaller than {MIN_BANK_BYTES:#x}"
            )));
        }
        let bank_end = bank_addr
            .checked_add(bank_size)
            .ok_or_else(|| OnProbeError::other("IOMMU bank range overflow"))?;
        let Some((win_idx, &(win_base, _))) =
            parent_windows
                .iter()
                .enumerate()
                .find(|&(_, &(base, size))| {
                    base.checked_add(size)
                        .is_some_and(|win_end| bank_addr >= base && bank_end <= win_end)
                })
        else {
            return Err(OnProbeError::other(format!(
                "IOMMU bank {bank_addr:#x}+{bank_size:#x} lies outside parent register windows"
            )));
        };
        let offset = (bank_addr - win_base) as usize;
        // SAFETY: `bank_addr..bank_end` was verified to lie within
        // `parent_windows[win_idx]`, which matches the live mapping at
        // `parent_bases[win_idx]`.
        let ptr = unsafe { parent_bases[win_idx].as_ptr().add(offset) };
        let ptr =
            NonNull::new(ptr).ok_or_else(|| OnProbeError::other("null IOMMU bank pointer"))?;
        bank_ptrs.push(ptr);
    }
    Ok(bank_ptrs)
}
