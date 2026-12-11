//! Deterministic failure injection run inside the ArceOS IOMMU QEMU case.
//!
//! Every backing in these cases comes from the real ArceOS page allocator and is
//! owned by the code under test exactly once: a fixture never re-declares an
//! allocation it does not own, and never builds a device address to test a
//! physical one. The physical start a case compares against is the value the page
//! allocator proved for the run it handed over, which is independent from the
//! address the adapter publishes.
//!
//! A backing without physical evidence is no longer constructible: every backing
//! carries the `PageSegment` of its owner. The reachable failure is the evidence
//! check itself, so that check is exercised with real pages whose reported
//! addresses are wrong instead of with a fabricated owner.

use alloc::sync::Arc;
use core::{
    alloc::Layout,
    num::NonZeroUsize,
    ptr::NonNull,
    sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};

use ax_alloc::UsageKind;
use ax_memory_addr::{PhysAddr, VirtAddr};
use dma_api::{DmaCoherency, DmaConstraints, DmaDirection, DmaError};
use rdif_iommu::{DmaDomainId, IommuDomain, IommuError, IovaWindow, MapPermissions};

use super::{Allocated, IommuDma, PAGE_SIZE, RecordKind, write_back_pages};

/// Runs the adapter failure paths of a translated PCI requester.
pub fn verify_failure_paths() -> Result<(), &'static str> {
    verify_zeroed_backing()?;
    verify_proven_physical_evidence()?;
    verify_unproven_backing_is_rejected()?;
    verify_partial_mapping_rollback()?;
    verify_failed_invalidation_quarantines()?;
    verify_coherency_requirement()?;
    Ok(())
}

/// DMA bytes the shared page allocator currently accounts for.
///
/// The page allocator is the only owner that can return the pages of a backing,
/// so its accounting is what proves that a rejected, rolled back or unmapped
/// translation released its storage. Every case compares against a snapshot taken
/// immediately before its own allocation, so unrelated DMA traffic only shifts
/// both ends of the comparison.
fn dma_usage() -> usize {
    ax_alloc::global_allocator().usages().get(UsageKind::Dma)
}

/// Proves the adapter clears the complete mapped run before publishing it, and
/// programs the proven physical start of that run rather than a device address.
fn verify_zeroed_backing() -> Result<(), &'static str> {
    let base = dma_usage();
    let domain = Arc::new(FailingDomain::new(
        9101,
        IovaWindow {
            start: 0x1000,
            end: 0x5000,
        },
        false,
    ));
    let dma = IommuDma::new(domain.clone(), DmaCoherency::Coherent);
    let layout = Layout::from_size_align(17, 1).map_err(|_| "invalid dirty-page layout")?;
    // The fixture allocates through the request the adapter itself uses and then
    // dirties the whole page, like a previous owner would have left it. Ownership
    // is only moved, never duplicated.
    let allocated =
        write_back_pages(PAGE_SIZE, PAGE_SIZE).map_err(|_| "dirty fixture allocation failed")?;
    let proven = allocated.segment.physical_start.as_usize() as u64;
    let dirty = NonNull::new(allocated.segment.virtual_start.as_usize() as *mut u8)
        .ok_or("dirty fixture has no CPU mapping")?;
    // SAFETY: the fixture is still the only writer of the complete run.
    unsafe { dirty.as_ptr().write_bytes(0xa5, PAGE_SIZE) };
    let mapped = dma
        .map_backing(
            allocated,
            layout,
            DmaConstraints::new(u64::MAX),
            RecordKind::Contiguous,
            MapPermissions::READ | MapPermissions::WRITE,
        )
        .map_err(|_| "dirty-page contiguous allocation failed")?;
    // SAFETY: the handle owns one complete mapped page until it is released.
    if unsafe { core::slice::from_raw_parts(mapped.as_ptr().as_ptr(), PAGE_SIZE) }
        .iter()
        .any(|byte| *byte != 0)
    {
        return Err("translated contiguous DMA exposed dirty tail bytes");
    }
    if mapped
        .physical_addr()
        .ok_or("published IOMMU handle lost its physical backing")?
        .as_u64()
        != proven
    {
        return Err("published handle does not carry the proven physical start");
    }
    if domain.first_physical.load(Ordering::SeqCst) != proven {
        return Err("IOMMU programmed an address other than the proven physical start");
    }
    if mapped.dma_addr().as_u64() == proven {
        return Err("fixture did not separate the device address from the physical one");
    }
    // SAFETY: the fake domain has no in-flight device access.
    unsafe { dma.try_dealloc_contiguous(mapped) }
        .map_err(|_| "dirty-page contiguous release failed")?;
    if dma_usage() != base {
        return Err("contiguous release did not return its backing pages");
    }

    let mut source = [0x5a; 17];
    // SAFETY: the source remains live and exclusively borrowed until unmap; the
    // fake domain does not issue device accesses.
    let streaming = unsafe {
        dma.map_streaming(
            DmaConstraints::new(u64::MAX),
            NonNull::from(&mut source[0]),
            NonZeroUsize::new(source.len()).ok_or("empty dirty-page source")?,
            DmaDirection::ToDevice,
        )
    }
    .map_err(|_| "dirty-page streaming mapping failed")?;
    let bounce = streaming
        .bounce_ptr()
        .ok_or("streaming DMA has no bounce page")?;
    if bounce == streaming.as_ptr() {
        return Err("streaming DMA mapped the caller's buffer as its own pages");
    }
    // SAFETY: the mapping owns one complete bounce page until it is unmapped.
    if unsafe { core::slice::from_raw_parts(bounce.as_ptr(), PAGE_SIZE) }
        .iter()
        .any(|byte| *byte != 0)
    {
        return Err("translated streaming DMA exposed dirty bounce bytes");
    }
    // SAFETY: the fake domain has no in-flight device access.
    unsafe { dma.try_unmap_streaming(streaming) }
        .map_err(|_| "dirty-page streaming release failed")?;
    if dma_usage() != base {
        return Err("streaming release did not return its bounce pages");
    }
    Ok(())
}

/// Proves a published translation is programmed from the physical run the page
/// allocator handed out, which no device address can be reconstructed from.
fn verify_proven_physical_evidence() -> Result<(), &'static str> {
    let base = dma_usage();
    let domain = Arc::new(FailingDomain::new(
        9102,
        IovaWindow {
            start: 0x1000,
            end: 0x3000,
        },
        false,
    ));
    let dma = IommuDma::new(domain.clone(), DmaCoherency::Coherent);
    let layout =
        Layout::from_size_align(PAGE_SIZE, PAGE_SIZE).map_err(|_| "invalid single-page layout")?;
    // SAFETY: the test owns the returned handle until it releases it.
    let mapped = unsafe { dma.try_alloc_contiguous(DmaConstraints::new(u64::MAX), layout) }
        .map_err(|_| "single-page contiguous allocation failed")?;
    let proven = mapped
        .physical_addr()
        .ok_or("published IOMMU handle lost its physical backing")?
        .as_u64();
    if !proven.is_multiple_of(PAGE_SIZE as u64) {
        return Err("published physical start is not page aligned");
    }
    if domain.first_physical.load(Ordering::SeqCst) != proven {
        return Err("IOMMU did not program the physical start the handle reports");
    }
    let iova = mapped.dma_addr().as_u64();
    if !(0x1000..0x3000).contains(&iova) || !iova.is_multiple_of(PAGE_SIZE as u64) {
        return Err("translated handle did not publish a page-aligned IOVA in its window");
    }
    if iova == proven {
        return Err("a translated handle published its physical address as its IOVA");
    }
    if domain.mapped_pages.load(Ordering::SeqCst) != 1 {
        return Err("a single-page backing did not map exactly one physical page");
    }
    // SAFETY: the fake domain has no in-flight device access.
    unsafe { dma.try_dealloc_contiguous(mapped) }.map_err(|_| "single-page release failed")?;
    if dma_usage() != base {
        return Err("single-page release did not return its backing pages");
    }
    Ok(())
}

/// Proves a run whose reported addresses cannot describe the mapped extent is
/// refused before any translation is programmed, and still released.
fn verify_unproven_backing_is_rejected() -> Result<(), &'static str> {
    let base = dma_usage();
    let domain = Arc::new(FailingDomain::new(
        9103,
        IovaWindow {
            start: 0x1000,
            end: 0x5000,
        },
        false,
    ));
    let dma = IommuDma::new(domain.clone(), DmaCoherency::Coherent);
    let layout =
        Layout::from_size_align(2 * PAGE_SIZE, PAGE_SIZE).map_err(|_| "invalid run layout")?;

    // Each case keeps the real owner of the pages and only misstates the evidence
    // the owner reported, so the rejection is the check and nothing else.
    for mutate in [
        unaligned_physical,
        short_run,
        overflowing_physical,
        unaligned_cpu,
    ] {
        let mut allocated =
            write_back_pages(2 * PAGE_SIZE, PAGE_SIZE).map_err(|_| "evidence fixture failed")?;
        mutate(&mut allocated);
        let mapped = dma.map_backing(
            allocated,
            layout,
            DmaConstraints::new(u64::MAX),
            RecordKind::Contiguous,
            MapPermissions::READ | MapPermissions::WRITE,
        );
        if !matches!(mapped, Err(DmaError::MappingFailed)) {
            return Err("a backing without usable physical evidence was published");
        }
        if dma_usage() != base {
            return Err("a backing without usable physical evidence was not released");
        }
    }
    if domain.map_calls.load(Ordering::SeqCst) != 0
        || domain.mapped_pages.load(Ordering::SeqCst) != 0
    {
        return Err("a backing without usable physical evidence programmed a translation");
    }
    Ok(())
}

/// Moves the reported physical start inside a page it cannot describe.
fn unaligned_physical(allocated: &mut Allocated) {
    let physical = allocated.segment.physical_start.as_usize();
    allocated.segment.physical_start = PhysAddr::from_usize(physical + 1);
}

/// Reports a shorter run than the layout this translation maps.
fn short_run(allocated: &mut Allocated) {
    allocated.segment.page_count = NonZeroUsize::MIN;
}

/// Reports a physical start whose run ends outside the address space.
fn overflowing_physical(allocated: &mut Allocated) {
    allocated.segment.physical_start = PhysAddr::from_usize(usize::MAX & !(PAGE_SIZE - 1));
}

/// Reports a CPU mapping that is not aligned for the published buffer.
fn unaligned_cpu(allocated: &mut Allocated) {
    let cpu = allocated.segment.virtual_start.as_usize();
    allocated.segment.virtual_start = VirtAddr::from_usize(cpu + 1);
}

/// Proves a partially programmed translation is unwound and synchronized before
/// its pages are returned.
fn verify_partial_mapping_rollback() -> Result<(), &'static str> {
    let base = dma_usage();
    let domain = Arc::new(FailingDomain::new(
        9104,
        IovaWindow {
            start: 0x1000,
            end: 0x3000,
        },
        true,
    ));
    let dma = IommuDma::new(domain.clone(), DmaCoherency::Coherent);
    let two_pages =
        Layout::from_size_align(2 * PAGE_SIZE, PAGE_SIZE).map_err(|_| "invalid two-page layout")?;
    if !matches!(
        unsafe { dma.try_alloc_contiguous(DmaConstraints::new(u64::MAX), two_pages) },
        Err(DmaError::MappingFailed)
    ) {
        return Err("partial mapping failure did not return MappingFailed");
    }
    if domain.mapped_pages.load(Ordering::SeqCst) != 0
        || domain.unmap_calls.load(Ordering::SeqCst) != 1
    {
        return Err("partial mapping failure did not synchronize its rollback");
    }
    if dma_usage() != base {
        return Err("partial mapping failure did not return its backing pages");
    }

    let one_page =
        Layout::from_size_align(PAGE_SIZE, PAGE_SIZE).map_err(|_| "invalid one-page layout")?;
    // SAFETY: the test owns the returned handle until it releases it.
    let reused = unsafe { dma.try_alloc_contiguous(DmaConstraints::new(u64::MAX), one_page) }
        .map_err(|_| "rolled-back IOVA could not be reused")?;
    if reused.dma_addr().as_u64() != 0x1000 {
        return Err("partial rollback did not release the IOVA");
    }
    let held = dma_usage();
    if held <= base {
        return Err("a published translation did not account for its backing pages");
    }
    // SAFETY: the fake domain has no in-flight device access.
    unsafe { dma.try_dealloc_contiguous(reused) }
        .map_err(|_| "reused fault test IOVA release failed")?;
    if dma_usage() != base {
        return Err("reused fault test allocation did not return its pages");
    }
    Ok(())
}

/// Proves a failed IOTLB invalidation keeps both the IOVA and the pages of a
/// translation that the device may still reach.
fn verify_failed_invalidation_quarantines() -> Result<(), &'static str> {
    let base = dma_usage();
    let domain = Arc::new(FailingDomain::new(
        9105,
        IovaWindow {
            start: 0x1000,
            end: 0x2000,
        },
        false,
    ));
    let dma = IommuDma::new(domain.clone(), DmaCoherency::Coherent);
    let one_page =
        Layout::from_size_align(PAGE_SIZE, PAGE_SIZE).map_err(|_| "invalid one-page layout")?;
    // SAFETY: the test owns the returned handle until it releases it.
    let held = unsafe { dma.try_alloc_contiguous(DmaConstraints::new(u64::MAX), one_page) }
        .map_err(|_| "failed to create a mapping for the invalidation fault test")?;
    let charged = dma_usage();
    domain.fail_unmap.store(true, Ordering::SeqCst);
    if !matches!(
        unsafe { dma.try_dealloc_contiguous(held) },
        Err(DmaError::UnmapFailed)
    ) {
        return Err("failed IOTLB invalidation was not reported");
    }
    if dma_usage() != charged || domain.mapped_pages.load(Ordering::SeqCst) != 1 {
        return Err("failed IOTLB invalidation released reachable physical pages");
    }
    if !matches!(
        unsafe { dma.try_alloc_contiguous(DmaConstraints::new(u64::MAX), one_page) },
        Err(DmaError::NoIova)
    ) {
        return Err("failed IOTLB invalidation released a quarantined IOVA");
    }
    if dma_usage() != charged {
        return Err("the rejected IOVA allocation did not return the pages it obtained");
    }
    if charged <= base {
        return Err("the quarantined translation does not account for its pages");
    }
    Ok(())
}

/// Proves cacheable memory only reaches a non-coherent requester when the
/// platform really maintains caches, and that a refusal programs nothing.
fn verify_coherency_requirement() -> Result<(), &'static str> {
    let base = dma_usage();
    let domain = Arc::new(FailingDomain::new(
        9106,
        IovaWindow {
            start: 0x1000,
            end: 0x5000,
        },
        false,
    ));
    let dma = IommuDma::new(domain.clone(), DmaCoherency::NonCoherent);
    let one_page =
        Layout::from_size_align(PAGE_SIZE, PAGE_SIZE).map_err(|_| "invalid one-page layout")?;
    // SAFETY: the test owns the returned handle until it releases it.
    let allocated = unsafe { dma.try_alloc_contiguous(DmaConstraints::new(u64::MAX), one_page) };
    if !axklib::klib::dma_has_cache_maintenance() {
        if !matches!(allocated, Err(DmaError::MappingFailed)) {
            return Err("cacheable DMA memory was published without cache maintenance");
        }
        if domain.map_calls.load(Ordering::SeqCst) != 0 || dma_usage() != base {
            return Err("a refused cacheable allocation still consumed resources");
        }
        return Ok(());
    }
    let mapped = allocated.map_err(|_| "cacheable allocation failed on a maintained platform")?;
    // SAFETY: the fake domain has no in-flight device access.
    unsafe { dma.try_dealloc_contiguous(mapped) }
        .map_err(|_| "cacheable allocation release failed")?;
    if dma_usage() != base {
        return Err("cacheable allocation release did not return its pages");
    }
    Ok(())
}

/// Domain stub that records what a real controller would receive.
struct FailingDomain {
    id: u64,
    window: IovaWindow,
    map_calls: AtomicUsize,
    mapped_pages: AtomicUsize,
    first_physical: AtomicU64,
    unmap_calls: AtomicUsize,
    fail_second_map: bool,
    fail_unmap: AtomicBool,
}

impl FailingDomain {
    fn new(id: u64, window: IovaWindow, fail_second_map: bool) -> Self {
        Self {
            id,
            window,
            map_calls: AtomicUsize::new(0),
            mapped_pages: AtomicUsize::new(0),
            first_physical: AtomicU64::new(u64::MAX),
            unmap_calls: AtomicUsize::new(0),
            fail_second_map,
            fail_unmap: AtomicBool::new(false),
        }
    }
}

impl IommuDomain for FailingDomain {
    fn id(&self) -> DmaDomainId {
        DmaDomainId(self.id)
    }

    fn window(&self) -> IovaWindow {
        self.window
    }

    fn map_pages(
        &self,
        _iova: u64,
        physical: u64,
        len: usize,
        _permissions: MapPermissions,
    ) -> Result<(), IommuError> {
        let call = self.map_calls.fetch_add(1, Ordering::SeqCst) + 1;
        if self.fail_second_map && call == 2 {
            return Err(IommuError::OutOfMemory);
        }
        let _ = self.first_physical.compare_exchange(
            u64::MAX,
            physical,
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
        self.mapped_pages
            .fetch_add(len / PAGE_SIZE, Ordering::SeqCst);
        Ok(())
    }

    fn unmap_and_sync(&self, _iova: u64, len: usize) -> Result<(), IommuError> {
        self.unmap_calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_unmap.load(Ordering::SeqCst) {
            return Err(IommuError::CommandTimeout);
        }
        self.mapped_pages
            .fetch_sub(len / PAGE_SIZE, Ordering::SeqCst);
        Ok(())
    }
}
