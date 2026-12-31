//! Deterministic failure injection run inside the ArceOS IOMMU QEMU case.
//!
//! Every backing in these cases comes from the real ArceOS page allocator and is
//! owned by the code under test exactly once: a fixture never re-declares an
//! allocation it does not own, and never builds a device address to test a
//! physical one. The physical start a case compares against is the value the page
//! allocator proved for the run it handed over, which is independent from the
//! address the adapter publishes.
//!
//! Lifecycle questions are answered per backing instead of by a global counter:
//! [`page_free_at`] asks the page allocator whether one exact physical page can be
//! handed out again, so a concurrent allocation somewhere else cannot move the
//! answer. The probe consumes nothing when it succeeds and restores the page it
//! took, which keeps the observation repeatable.
//!
//! A backing without physical evidence is no longer constructible: every backing
//! carries the `PageSegment` of its owner. The reachable failure is the evidence
//! check itself, so that check is exercised with real pages whose reported
//! addresses are wrong instead of with a fabricated owner.

use alloc::sync::{Arc, Weak};
use core::{
    alloc::Layout,
    num::NonZeroUsize,
    ptr::NonNull,
    sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering},
};

use ax_alloc::{AllocError, OwnedPages, PageRequest, Placement, UsageKind, global_allocator};
use ax_memory_addr::{PhysAddr, PhysAddrRange, VirtAddr};
use dma_api::{
    CpuMemoryType, DeviceDma, DmaAccessError, DmaCoherency, DmaConstraints, DmaDeviceInfo,
    DmaDirection, DmaError, DmaMemoryAccess, DmaOp, DmaPhysAddr, DmaPhysRun, SharedPages,
};
use rdif_iommu::{DmaDomainId, IommuDomain, IommuError, IovaWindow, MapPermissions};

use super::{
    Allocated, COHERENT_PERMISSIONS, Extent, IommuDma, PAGE_SIZE, RecordKind, write_back_pages,
};

/// Runs the adapter failure paths of a translated PCI requester.
pub fn verify_failure_paths() -> Result<(), &'static str> {
    verify_zeroed_backing()?;
    verify_proven_physical_evidence()?;
    verify_unproven_backing_is_rejected()?;
    verify_partial_mapping_rollback()?;
    verify_failed_invalidation_quarantines()?;
    verify_retained_pages_survive_backend_destruction()?;
    verify_coherency_requirement()?;
    verify_mapping_memory_types()?;
    verify_shared_mapping_lifecycle()?;
    Ok(())
}

/// Reports whether the page allocator can hand out exactly `physical` again.
///
/// The probe is one page inside a one-page placement window, so the backend can
/// only answer with that page: it succeeds while the page is free and fails while
/// any owner holds it. The answer is therefore a property of this single backing
/// and not of the allocator's global state, and a successful probe is released
/// again so the question leaves the allocator as it found it.
fn page_free_at(physical: u64) -> Result<bool, &'static str> {
    let end = physical
        .checked_add(PAGE_SIZE as u64)
        .ok_or("physical page address overflows")?;
    let window = PhysAddrRange::new(
        PhysAddr::from_usize(physical as usize),
        PhysAddr::from_usize(end as usize),
    );
    match place_one_page(Placement::Within(window)) {
        Ok(pages) => {
            // Returning the probe restores the free page the question consumed.
            drop(pages);
            Ok(true)
        }
        Err(_) => {
            // A backend that cannot serve even an unconstrained page proves nothing
            // about this address, so the failure is reported instead of being read
            // as "still owned".
            drop(
                place_one_page(Placement::Anywhere)
                    .map_err(|_| "the page allocator serves no pages")?,
            );
            Ok(false)
        }
    }
}

/// Places one fresh page under `placement`.
fn place_one_page(placement: Placement) -> Result<OwnedPages, AllocError> {
    global_allocator().allocate_pages(match placement {
        Placement::Anywhere => PageRequest::contiguous(NonZeroUsize::MIN, UsageKind::Global),
        Placement::Within(range) => {
            PageRequest::contiguous(NonZeroUsize::MIN, UsageKind::Global).within(range)
        }
    })
}

/// Proves shared mappings use minimum permissions and quarantine failed cleanup.
fn verify_shared_mapping_lifecycle() -> Result<(), &'static str> {
    let domain = Arc::new(
        FailingDomain::new(
            9112,
            IovaWindow {
                start: 0x1000,
                end: 0x3000,
            },
            true,
        )
        .with_physical_limit(0xFF_FFFF_FFFF),
    );
    let backend = Arc::new(IommuDma::new(domain.clone(), DmaCoherency::Coherent));
    if backend.shared_phys_limit() != Some(0xFF_FFFF_FFFF) {
        return Err("shared physical limit did not retain its inclusive configured value");
    }

    let fixture = make_shared_pages(2, 2 * PAGE_SIZE)?;
    if !matches!(
        bind_shared_via(
            &backend,
            fixture.pages,
            DmaDirection::ToDevice,
            DmaConstraints::new(u64::MAX),
        )?,
        Err(DmaAccessError::Dma(DmaError::NoMemory))
    ) {
        return Err("shared page-table OOM was not reported as NoMemory");
    }
    if domain.mapped_pages.load(Ordering::SeqCst) != 0
        || domain.unmap_calls.load(Ordering::SeqCst) != 1
        || !page_free_at(fixture.physical)?
        || fixture.owner.upgrade().is_some()
        || fixture.access.try_cpu_access().is_err()
    {
        return Err("shared page mapping failure did not roll back and release its prefix");
    }

    let domain = Arc::new(
        FailingDomain::new(
            9114,
            IovaWindow {
                start: 0x1000,
                end: 0x3000,
            },
            true,
        )
        .with_physical_limit(u64::MAX),
    );
    domain.fail_unmap.store(true, Ordering::SeqCst);
    let backend = Arc::new(IommuDma::new(domain.clone(), DmaCoherency::Coherent));
    let fixture = make_shared_pages(2, 2 * PAGE_SIZE)?;
    if !matches!(
        bind_shared_via(
            &backend,
            fixture.pages,
            DmaDirection::ToDevice,
            DmaConstraints::new(u64::MAX),
        )?,
        Err(DmaAccessError::Dma(DmaError::UnmapFailed))
    ) {
        return Err("shared partial-map rollback failure was not reported");
    }
    if domain.mapped_pages.load(Ordering::SeqCst) != 1
        || page_free_at(fixture.physical)?
        || fixture.owner.upgrade().is_none()
    {
        return Err("failed shared rollback did not quarantine its reachable pages");
    }
    if !matches!(
        fixture.access.try_cpu_access(),
        Err(DmaAccessError::Quarantined)
    ) {
        return Err("failed shared rollback did not quarantine its shared access gate");
    }
    let one_page =
        Layout::from_size_align(PAGE_SIZE, PAGE_SIZE).map_err(|_| "invalid one-page layout")?;
    if !matches!(
        unsafe { backend.try_alloc_contiguous(DmaConstraints::new(u64::MAX), one_page) },
        Err(DmaError::NoIova)
    ) {
        return Err("failed shared rollback released its quarantined IOVA");
    }

    let domain = Arc::new(FailingDomain::new(
        9113,
        IovaWindow {
            start: 0x1000,
            end: 0x2000,
        },
        false,
    ));
    let backend = Arc::new(IommuDma::new(domain.clone(), DmaCoherency::Coherent));
    if backend.shared_phys_limit().is_some() {
        return Err("generic translated IOMMU applied a platform-specific shared limit");
    }
    let fixture = make_shared_pages(1, PAGE_SIZE)?;
    if bind_shared_via(
        &backend,
        fixture.pages,
        DmaDirection::ToDevice,
        DmaConstraints::new(u64::MAX),
    )?
    .is_ok()
        || !page_free_at(fixture.physical)?
        || fixture.owner.upgrade().is_some()
        || fixture.access.try_cpu_access().is_err()
    {
        return Err("a generic IOMMU published shared pages without a physical limit");
    }
    let domain =
        Arc::new(FailingDomain::new(9115, domain.window(), false).with_physical_limit(u64::MAX));
    let backend = Arc::new(IommuDma::new(domain.clone(), DmaCoherency::Coherent));
    let ok_fixture = make_shared_pages(1, PAGE_SIZE)?;
    let ok_binding = bind_shared_via(
        &backend,
        ok_fixture.pages,
        DmaDirection::ToDevice,
        DmaConstraints::new(u64::MAX),
    )?
    .map_err(|_| "successful shared mapping failed before quarantine check")?;
    drop(ok_binding);
    if !page_free_at(ok_fixture.physical)?
        || ok_fixture.owner.upgrade().is_some()
        || ok_fixture.access.try_cpu_access().is_err()
    {
        return Err("successful shared release quarantined or retained its backing");
    }
    // The owner has two pages, but only the first half page was requested.
    // Its DMA mask and segment boundary constrain bytes, not IOVA padding.
    let SharedPageFixture {
        physical,
        pages,
        owner,
        access,
    } = make_shared_pages(2, PAGE_SIZE / 2)?;
    let binding = bind_shared_via(
        &backend,
        pages,
        DmaDirection::ToDevice,
        DmaConstraints::new(0x17ff).with_boundary(PAGE_SIZE / 2),
    )?
    .map_err(|_| "a subpage segment could not use one IOVA page")?;
    if binding.segments().len() != 1
        || binding.segments()[0].len.get() != PAGE_SIZE / 2
        || domain.mapped_pages.load(Ordering::SeqCst) != 1
        || domain.first_permissions.load(Ordering::SeqCst) != MapPermissions::READ.bits()
    {
        return Err("shared read-only mapping did not publish one minimum-permission segment");
    }
    // SAFETY: the duplicate description names the same real page owner and
    // carries the same canonical CPU memory attributes.
    let duplicate_owner = owner
        .upgrade()
        .ok_or("shared page owner dropped while binding is live")?;
    let duplicate = unsafe {
        SharedPages::new(
            alloc::vec![DmaPhysRun {
                start: DmaPhysAddr::new(physical),
                len: NonZeroUsize::new(PAGE_SIZE).expect("page size is nonzero"),
            }]
            .into_boxed_slice(),
            NonZeroUsize::new(PAGE_SIZE).expect("page size is nonzero"),
            CpuMemoryType::WriteBack,
            duplicate_owner,
            Arc::clone(&access),
        )
    }
    .map_err(|_| "duplicate shared-page fixture validation failed")?;
    if !matches!(
        bind_shared_via(
            &backend,
            duplicate,
            DmaDirection::ToDevice,
            DmaConstraints::new(u64::MAX),
        )?,
        Err(DmaAccessError::Busy)
    ) {
        return Err("the same live shared backing received a duplicate translation");
    }
    let rebind_owner = owner
        .upgrade()
        .ok_or("shared page owner dropped before quarantine rebind check")?;
    domain.fail_unmap.store(true, Ordering::SeqCst);
    drop(binding);
    drop(rebind_owner);
    if domain.mapped_pages.load(Ordering::SeqCst) != 1
        || page_free_at(physical)?
        || owner.upgrade().is_none()
    {
        return Err("failed shared invalidation released reachable pages");
    }
    if !matches!(access.try_cpu_access(), Err(DmaAccessError::Quarantined)) {
        return Err("failed shared invalidation did not quarantine its shared access gate");
    }
    let map_calls_before = domain.map_calls.load(Ordering::SeqCst);
    let rebind_info = DmaDeviceInfo::new(
        dma_api::DmaDomainId::Translated(
            core::num::NonZeroU64::new(domain.id().0).expect("valid domain ID"),
        ),
        DmaCoherency::Coherent,
        DmaConstraints::new(u64::MAX),
    );
    let rebind_device = DeviceDma::new_shared(rebind_info, backend.clone())
        .map_err(|_| "could not build DeviceDma for quarantined rebind check")?;
    let rebind_owner = owner
        .upgrade()
        .ok_or("quarantined shared owner dropped before rebind check")?;
    // SAFETY: the quarantined owner still pins the backing run; this call must
    // fail before installing any translation.
    let rebind_pages = unsafe {
        SharedPages::new(
            alloc::vec![DmaPhysRun {
                start: DmaPhysAddr::new(physical),
                len: NonZeroUsize::new(PAGE_SIZE).expect("page size is nonzero"),
            }]
            .into_boxed_slice(),
            NonZeroUsize::new(PAGE_SIZE).expect("page size is nonzero"),
            CpuMemoryType::WriteBack,
            rebind_owner,
            Arc::clone(&access),
        )
    }
    .map_err(|_| "quarantined rebind fixture validation failed")?;
    if !matches!(
        rebind_device.bind_shared(rebind_pages, DmaDirection::ToDevice),
        Err(DmaAccessError::Quarantined)
    ) {
        return Err("a quarantined shared backing accepted a new DeviceDma binding");
    }
    if domain.map_calls.load(Ordering::SeqCst) != map_calls_before {
        return Err("a rejected quarantined rebind programmed a translation");
    }
    let one_page =
        Layout::from_size_align(PAGE_SIZE, PAGE_SIZE).map_err(|_| "invalid one-page layout")?;
    if !matches!(
        unsafe { backend.try_alloc_contiguous(DmaConstraints::new(u64::MAX), one_page) },
        Err(DmaError::NoIova)
    ) {
        return Err("failed shared invalidation released its quarantined IOVA");
    }
    Ok(())
}

/// Real page fixture backing a shared mapping test case.
///
/// Holds only a weak reference to the page owner so `SharedPages` stays the
/// sole strong owner until a test explicitly probes or duplicates it.
struct SharedPageFixture {
    physical: u64,
    pages: SharedPages,
    owner: Weak<dyn Send + Sync>,
    access: Arc<DmaMemoryAccess>,
}

/// Creates physically proven shared runs backed by real allocator-owned pages.
fn bind_shared_via(
    backend: &Arc<IommuDma>,
    pages: SharedPages,
    direction: DmaDirection,
    constraints: DmaConstraints,
) -> Result<Result<dma_api::SharedBinding, DmaAccessError>, &'static str> {
    let info = DmaDeviceInfo::new(backend.domain_id(), DmaCoherency::Coherent, constraints);
    let device = DeviceDma::new_shared(info, backend.clone())
        .map_err(|_| "could not construct DeviceDma for shared binding check")?;
    Ok(device.bind_shared(pages, direction))
}

fn make_shared_pages(
    page_count: usize,
    logical_len: usize,
) -> Result<SharedPageFixture, &'static str> {
    let count = NonZeroUsize::new(page_count).ok_or("empty shared page fixture")?;
    let pages = global_allocator()
        .allocate_pages(PageRequest::contiguous(count, UsageKind::Global))
        .map_err(|_| "shared page fixture allocation failed")?;
    let segment = pages
        .contiguous_segment()
        .ok_or("shared page fixture was not contiguous")?;
    let physical = segment.physical_start.as_usize() as u64;
    let run_len = page_count
        .checked_mul(PAGE_SIZE)
        .and_then(NonZeroUsize::new)
        .ok_or("shared page fixture length overflowed")?;
    // SAFETY: this fixture still exclusively owns the fresh run, and no device
    // address or other alias has been published.
    unsafe {
        (segment.virtual_start.as_usize() as *mut u8).write_bytes(0, run_len.get());
    }
    let owner: Arc<dyn Send + Sync> = Arc::new(pages);
    let owner_weak = Arc::downgrade(&owner);
    let access = Arc::new(DmaMemoryAccess::default());
    // SAFETY: the allocator owner pins and initializes this exact contiguous run,
    // and all its CPU aliases use the allocator's normal write-back attributes.
    let shared = unsafe {
        SharedPages::new(
            alloc::vec![DmaPhysRun {
                start: DmaPhysAddr::new(physical),
                len: run_len,
            }]
            .into_boxed_slice(),
            NonZeroUsize::new(logical_len).ok_or("empty shared logical length")?,
            CpuMemoryType::WriteBack,
            owner,
            Arc::clone(&access),
        )
    }
    .map_err(|_| "shared page fixture validation failed")?;
    Ok(SharedPageFixture {
        physical,
        pages: shared,
        owner: owner_weak,
        access,
    })
}

/// Proves the adapter clears the complete mapped run before publishing it, and
/// programs the proven physical start of that run rather than a device address.
fn verify_zeroed_backing() -> Result<(), &'static str> {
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
    let extent = Extent::new(layout).map_err(|_| "invalid dirty-page extent")?;
    // The fixture allocates through the request the adapter itself uses and then
    // dirties the whole page, like a previous owner would have left it. Ownership
    // is only moved, never duplicated.
    let allocated = write_back_pages(extent).map_err(|_| "dirty fixture allocation failed")?;
    let proven = allocated.segment.physical_start.as_usize() as u64;
    let dirty = NonNull::new(allocated.segment.virtual_start.as_usize() as *mut u8)
        .ok_or("dirty fixture has no CPU mapping")?;
    // SAFETY: the fixture is still the only writer of the complete run.
    unsafe { dirty.as_ptr().write_bytes(0xa5, PAGE_SIZE) };
    let mapped = dma
        .map_backing(
            allocated,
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
    if !page_free_at(proven)? {
        return Err("a retired contiguous translation did not return its backing pages");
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
    let first_iova = streaming.dma_addr().as_u64();
    // SAFETY: the fake domain has no in-flight device access.
    unsafe { dma.try_unmap_streaming(streaming) }
        .map_err(|_| "dirty-page streaming release failed")?;

    let mut second_source = [0x5a; 17];
    // A retired streaming mapping releases its IOVA reservation, so the lowest free
    // address of the window becomes available again.
    // SAFETY: the source remains live until the second unmap; the fake domain does
    // not issue device accesses.
    let remapped = unsafe {
        dma.map_streaming(
            DmaConstraints::new(u64::MAX),
            NonNull::from(&mut second_source[0]),
            NonZeroUsize::new(second_source.len()).ok_or("empty dirty-page source")?,
            DmaDirection::ToDevice,
        )
    }
    .map_err(|_| "streaming unmap did not release its IOVA reservation")?;
    if remapped.dma_addr().as_u64() != first_iova {
        return Err("streaming unmap did not retire its IOVA reservation");
    }
    // SAFETY: the fake domain has no in-flight device access.
    unsafe { dma.try_unmap_streaming(remapped) }.map_err(|_| "streaming release failed")?;
    Ok(())
}

/// Proves a published translation is programmed from the physical run the page
/// allocator handed out, which no device address can be reconstructed from.
fn verify_proven_physical_evidence() -> Result<(), &'static str> {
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
    if page_free_at(proven)? {
        return Err("a published translation does not own its backing page");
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
    if !page_free_at(proven)? {
        return Err("a retired single-page translation did not return its backing page");
    }
    Ok(())
}

/// Proves a run whose reported addresses cannot describe the mapped extent is
/// refused before any translation is programmed, and still released.
fn verify_unproven_backing_is_rejected() -> Result<(), &'static str> {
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
    let extent = Extent::new(layout).map_err(|_| "invalid run extent")?;

    // Each case keeps the real owner of the pages and only misstates the evidence
    // the owner reported, so the rejection is the check and nothing else.
    for mutate in [
        unaligned_physical,
        short_run,
        overflowing_physical,
        unaligned_cpu,
    ] {
        let mut allocated =
            write_back_pages(extent).map_err(|_| "evidence fixture allocation failed")?;
        let proven = allocated.segment.physical_start.as_usize() as u64;
        mutate(&mut allocated);
        let mapped = dma.map_backing(
            allocated,
            DmaConstraints::new(u64::MAX),
            RecordKind::Contiguous,
            MapPermissions::READ | MapPermissions::WRITE,
        );
        if !matches!(mapped, Err(DmaError::MappingFailed)) {
            return Err("a backing without usable physical evidence was published");
        }
        if !page_free_at(proven)? {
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

/// Reports a shorter run than the extent this translation maps.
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
    let domain = Arc::new(FailingDomain::new(
        9104,
        IovaWindow {
            start: 0x1000,
            end: 0x3000,
        },
        true,
    ));
    let dma = IommuDma::new(domain.clone(), DmaCoherency::Coherent);
    let layout =
        Layout::from_size_align(2 * PAGE_SIZE, PAGE_SIZE).map_err(|_| "invalid two-page layout")?;
    let extent = Extent::new(layout).map_err(|_| "invalid two-page extent")?;
    // The fixture owns the run, so its physical start is a value the adapter cannot
    // have derived from the device address it published.
    let allocated = write_back_pages(extent).map_err(|_| "rollback fixture allocation failed")?;
    let proven = allocated.segment.physical_start.as_usize() as u64;
    if !matches!(
        dma.map_backing(
            allocated,
            DmaConstraints::new(u64::MAX),
            RecordKind::Contiguous,
            MapPermissions::READ | MapPermissions::WRITE,
        ),
        Err(DmaError::NoMemory)
    ) {
        return Err("partial mapping OOM failure did not return NoMemory");
    }
    if domain.mapped_pages.load(Ordering::SeqCst) != 0
        || domain.unmap_calls.load(Ordering::SeqCst) != 1
    {
        return Err("partial mapping failure did not synchronize its rollback");
    }
    if !page_free_at(proven)? {
        return Err("partial mapping failure did not return its backing pages");
    }

    // A later request receives the IOVA the rolled-back attempt reserved, which only
    // a removed reservation allows.
    let one_page =
        Layout::from_size_align(PAGE_SIZE, PAGE_SIZE).map_err(|_| "invalid one-page layout")?;
    // SAFETY: the test owns the returned handle until it releases it.
    let reused = unsafe { dma.try_alloc_contiguous(DmaConstraints::new(u64::MAX), one_page) }
        .map_err(|_| "rolled-back IOVA could not be reused")?;
    if reused.dma_addr().as_u64() != 0x1000 {
        return Err("partial rollback did not release the IOVA");
    }
    // SAFETY: the fake domain has no in-flight device access.
    unsafe { dma.try_dealloc_contiguous(reused) }
        .map_err(|_| "reused fault test IOVA release failed")?;
    Ok(())
}

/// Proves a failed IOTLB invalidation keeps both the IOVA and the pages of a
/// translation the device may still reach.
fn verify_failed_invalidation_quarantines() -> Result<(), &'static str> {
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
    let proven = held
        .physical_addr()
        .ok_or("quarantined handle lost its physical backing")?
        .as_u64();
    domain.fail_unmap.store(true, Ordering::SeqCst);
    if !matches!(
        unsafe { dma.try_dealloc_contiguous(held) },
        Err(DmaError::UnmapFailed)
    ) {
        return Err("failed IOTLB invalidation was not reported");
    }
    if domain.mapped_pages.load(Ordering::SeqCst) != 1 {
        return Err("failed IOTLB invalidation released a reachable translation");
    }
    if page_free_at(proven)? {
        return Err("failed IOTLB invalidation released reachable physical pages");
    }
    if !matches!(
        unsafe { dma.try_alloc_contiguous(DmaConstraints::new(u64::MAX), one_page) },
        Err(DmaError::NoIova)
    ) {
        return Err("failed IOTLB invalidation released a quarantined IOVA");
    }
    Ok(())
}

/// Proves a backend destroyed without retiring a translation keeps its pages
/// quarantined instead of returning them from a destructor.
///
/// Both cases leave one page permanently unavailable for the rest of the run,
/// which is exactly the quarantine this backend promises.
fn verify_retained_pages_survive_backend_destruction() -> Result<(), &'static str> {
    let one_page =
        Layout::from_size_align(PAGE_SIZE, PAGE_SIZE).map_err(|_| "invalid one-page layout")?;

    // A published translation whose handle was dropped without a deallocation.
    let domain = Arc::new(FailingDomain::new(
        9106,
        IovaWindow {
            start: 0x1000,
            end: 0x2000,
        },
        false,
    ));
    let dma = IommuDma::new(domain, DmaCoherency::Coherent);
    // SAFETY: this backend is the only owner of the returned handle and it is
    // destroyed below without releasing it.
    let proven = {
        let published =
            unsafe { dma.try_alloc_contiguous(DmaConstraints::new(u64::MAX), one_page) }
                .map_err(|_| "could not publish a retained translation")?;
        published
            .physical_addr()
            .ok_or("retained handle lost its physical backing")?
            .as_u64()
    };
    drop(dma);
    if page_free_at(proven)? {
        return Err("destroying the backend returned pages of a live translation");
    }

    // A translation whose IOTLB invalidation failed, so it is quarantined.
    let domain = Arc::new(FailingDomain::new(
        9107,
        IovaWindow {
            start: 0x1000,
            end: 0x2000,
        },
        false,
    ));
    let dma = IommuDma::new(domain.clone(), DmaCoherency::Coherent);
    // SAFETY: the test owns the returned handle until it releases it.
    let quarantined = unsafe { dma.try_alloc_contiguous(DmaConstraints::new(u64::MAX), one_page) }
        .map_err(|_| "could not create a quarantined translation")?;
    let proven = quarantined
        .physical_addr()
        .ok_or("quarantined handle lost its physical backing")?
        .as_u64();
    domain.fail_unmap.store(true, Ordering::SeqCst);
    if !matches!(
        unsafe { dma.try_dealloc_contiguous(quarantined) },
        Err(DmaError::UnmapFailed)
    ) {
        return Err("failed IOTLB invalidation was not reported");
    }
    drop(dma);
    if page_free_at(proven)? {
        return Err("destroying the backend returned quarantined pages");
    }
    Ok(())
}

/// Proves each backing reaches the device with the memory type its CPU mapping
/// has: a coherent backing never lands on a domain without a proven Normal
/// non-cacheable slot, ordinary DMA stays write-back, and an MSI doorbell keeps
/// the device encoding.
fn verify_mapping_memory_types() -> Result<(), &'static str> {
    let one_page =
        Layout::from_size_align(PAGE_SIZE, PAGE_SIZE).map_err(|_| "invalid one-page layout")?;

    // A domain without a proven non-cacheable slot refuses the request at the
    // allocation boundary, so no page is taken and no translation is programmed.
    let domain = unsupporting_domain(
        9109,
        IovaWindow {
            start: 0x1000,
            end: 0x5000,
        },
    );
    let dma = IommuDma::new(domain.clone(), DmaCoherency::Coherent);
    if !matches!(
        unsafe { dma.try_alloc_coherent(DmaConstraints::new(u64::MAX), one_page) },
        Err(DmaError::MappingFailed)
    ) {
        return Err("a coherent backing was published without a non-cacheable slot");
    }
    if domain.map_calls.load(Ordering::SeqCst) != 0 {
        return Err("a refused coherent allocation programmed a translation");
    }

    // Stage 1 cannot express write-only RAM. A rejected streaming request
    // must not reach the page-table installer, even to discover this error.
    let mut byte = 0u8;
    // SAFETY: the byte stays exclusively borrowed until the mapping is
    // rejected or explicitly retired. The fixture issues no device accesses.
    let result = unsafe {
        dma.map_streaming(
            DmaConstraints::new(u64::MAX),
            NonNull::from(&mut byte),
            NonZeroUsize::MIN,
            DmaDirection::FromDevice,
        )
    };
    match result {
        Err(DmaError::MappingFailed) => {}
        Err(_) => return Err("unexpected error for write-only streaming DMA"),
        Ok(handle) => {
            // SAFETY: the fixture never submitted this mapping to a device.
            unsafe { dma.try_unmap_streaming(handle) }
                .map_err(|_| "unexpected streaming mapping could not be retired")?;
            return Err("write-only streaming DMA was accepted by a Stage 1 domain");
        }
    }
    if domain.map_calls.load(Ordering::SeqCst) != 0 {
        return Err("unsupported streaming permissions reached the page-table installer");
    }

    // The controller this tree binds accepts exactly that request, so the refusal
    // above is a capability decision rather than a blanket refusal.
    if !arm_smmu_v3::Smmu::supports_permissions(COHERENT_PERMISSIONS) {
        return Err("the SMMUv3 controller refused a Normal non-cacheable mapping");
    }
    if !COHERENT_PERMISSIONS.requests_normal_nc() || COHERENT_PERMISSIONS.is_mmio() {
        return Err("a coherent mapping does not request Normal non-cacheable memory");
    }

    // Ordinary DMA keeps the write-back encoding the fixture can read back.
    let domain = Arc::new(FailingDomain::new(
        9110,
        IovaWindow {
            start: 0x1000,
            end: 0x3000,
        },
        false,
    ));
    let dma = IommuDma::new(domain.clone(), DmaCoherency::Coherent);
    // SAFETY: the test owns the returned handle until it releases it.
    let mapped = unsafe { dma.try_alloc_contiguous(DmaConstraints::new(u64::MAX), one_page) }
        .map_err(|_| "write-back allocation failed")?;
    if domain.first_permissions.load(Ordering::SeqCst)
        != MapPermissions::READ.with(MapPermissions::WRITE).bits()
    {
        return Err("a write-back mapping requested different memory attributes");
    }
    // SAFETY: the fake domain has no in-flight device access.
    unsafe { dma.try_dealloc_contiguous(mapped) }.map_err(|_| "write-back release failed")?;

    // An MSI doorbell is a device target, never Normal memory.
    let doorbell = 0x4000_0000u64;
    let domain = Arc::new(FailingDomain::new(
        9111,
        IovaWindow {
            start: 0x1000,
            end: 0x3000,
        },
        false,
    ));
    let backend = Arc::new(IommuDma::new(domain.clone(), DmaCoherency::Coherent));
    let lease = backend
        .map_mmio_page(doorbell)
        .map_err(|_| "MSI doorbell mapping failed")?;
    if domain.first_permissions.load(Ordering::SeqCst)
        != MapPermissions::WRITE.with(MapPermissions::MMIO).bits()
    {
        return Err("an MSI doorbell mapping requested different memory attributes");
    }
    let iova = lease.dma_address(doorbell);
    if !(0x1000..0x3000).contains(&iova) || iova == doorbell {
        return Err("an MSI doorbell lease did not publish a translated IOVA");
    }
    drop(lease);
    Ok(())
}

/// A domain that refuses Normal non-cacheable mappings, like a backend without a
/// proven attribute slot.
fn unsupporting_domain(id: u64, window: IovaWindow) -> Arc<FailingDomain> {
    let mut domain = FailingDomain::new(id, window, false);
    domain.supports_normal_nc = false;
    Arc::new(domain)
}

/// Proves cacheable memory only reaches a non-coherent requester when the
/// platform really maintains caches, and that a refusal programs nothing.
fn verify_coherency_requirement() -> Result<(), &'static str> {
    let domain = Arc::new(FailingDomain::new(
        9108,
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
        if domain.map_calls.load(Ordering::SeqCst) != 0 {
            return Err("a refused cacheable allocation still programmed a translation");
        }
        return Ok(());
    }
    let mapped = allocated.map_err(|_| "cacheable allocation failed on a maintained platform")?;
    let proven = mapped
        .physical_addr()
        .ok_or("cacheable handle lost its physical backing")?
        .as_u64();
    // SAFETY: the fake domain has no in-flight device access.
    unsafe { dma.try_dealloc_contiguous(mapped) }
        .map_err(|_| "cacheable allocation release failed")?;
    if !page_free_at(proven)? {
        return Err("cacheable allocation release did not return its page");
    }
    Ok(())
}

/// Domain stub that records what a real controller would receive.
struct FailingDomain {
    id: u64,
    physical_limit: Option<u64>,
    window: IovaWindow,
    map_calls: AtomicUsize,
    mapped_pages: AtomicUsize,
    first_physical: AtomicU64,
    /// Permission bits the first mapping request carried, or `u8::MAX` before any.
    first_permissions: AtomicU8,
    unmap_calls: AtomicUsize,
    fail_second_map: bool,
    fail_unmap: AtomicBool,
    /// Whether this stub claims a proven Normal non-cacheable attribute slot.
    supports_normal_nc: bool,
}

impl FailingDomain {
    fn new(id: u64, window: IovaWindow, fail_second_map: bool) -> Self {
        Self {
            id,
            physical_limit: None,
            window,
            map_calls: AtomicUsize::new(0),
            mapped_pages: AtomicUsize::new(0),
            first_physical: AtomicU64::new(u64::MAX),
            first_permissions: AtomicU8::new(u8::MAX),
            unmap_calls: AtomicUsize::new(0),
            fail_second_map,
            fail_unmap: AtomicBool::new(false),
            supports_normal_nc: true,
        }
    }

    fn with_physical_limit(mut self, limit: u64) -> Self {
        self.physical_limit = Some(limit);
        self
    }
}

impl IommuDomain for FailingDomain {
    fn physical_limit(&self) -> Option<u64> {
        self.physical_limit
    }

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
        permissions: MapPermissions,
    ) -> Result<(), IommuError> {
        let call = self.map_calls.fetch_add(1, Ordering::SeqCst) + 1;
        if !self.supports_permissions(permissions) {
            return Err(IommuError::UnsupportedHardware);
        }
        let _ = self.first_permissions.compare_exchange(
            u8::MAX,
            permissions.bits(),
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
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

    fn supports_permissions(&self, permissions: MapPermissions) -> bool {
        arm_smmu_v3::Smmu::supports_permissions(permissions)
            && (!permissions.requests_normal_nc() || self.supports_normal_nc)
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
