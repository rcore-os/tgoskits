use super::*;
#[cfg(not(target_os = "uefi"))]
use crate::boot_cell::BootCell;
pub(crate) fn validate_requests(requests: &[ResourceRequest]) -> Result<(), ResourceError> {
    if requests.len() > MAX_RESOURCES {
        return Err(ResourceError::Capacity);
    }
    for (i, request) in requests.iter().enumerate() {
        request.validate()?;
        for other in &requests[..i] {
            if request.id == other.id {
                return Err(ResourceError::DuplicateId);
            }
            if let (Placement::At(a), Placement::At(b)) = (request.placement(), other.placement())
                && PhysicalRange::new(a, request.capacity)
                    .overlaps(PhysicalRange::new(b, other.capacity))
            {
                return Err(ResourceError::Overlap);
            }
        }
    }
    Ok(())
}

/// Supplies exclusive firmware pages for boot resource reservations.
///
/// # Safety
/// Successful allocations must be exclusive, page-aligned physical memory of
/// the requested capacity and alignment. `release` relinquishes that ownership.
pub(super) unsafe trait PageAllocator {
    fn reserve(&mut self, request: ResourceRequest) -> Result<PhysicalRange, ResourceError>;
    unsafe fn release(&mut self, range: PhysicalRange);
}

/// Provision atomically: partial failures release earlier reservations in reverse.
pub(super) fn provision<A: PageAllocator>(
    requests: &[ResourceRequest],
    allocator: &mut A,
) -> Result<[ResourceSnapshot; MAX_RESOURCES], ResourceError> {
    validate_requests(requests)?;
    let mut records = [ResourceSnapshot::default(); MAX_RESOURCES];
    for (index, request) in requests.iter().enumerate() {
        let result = allocator.reserve(*request).and_then(|range| {
            if !range.valid()
                || range.len != request.capacity
                || !range.start.is_multiple_of(request.alignment)
                || matches!(request.placement(), Placement::At(addr) if addr != range.start)
                || records[..index]
                    .iter()
                    .any(|record| record.range.overlaps(range))
            {
                // SAFETY: the allocator just transferred ownership of this range.
                unsafe {
                    allocator.release(range);
                }
                return Err(ResourceError::InvalidSnapshot);
            }
            Ok(range)
        });
        match result {
            Ok(range) => {
                records[index] = ResourceSnapshot {
                    id: request.id.0,
                    range,
                    initialized: 0,
                }
            }
            Err(error) => {
                for record in records[..index].iter().rev() {
                    // SAFETY: these successful reservations are not yet published.
                    unsafe {
                        allocator.release(record.range);
                    }
                }
                return Err(error);
            }
        }
    }
    Ok(records)
}

#[cfg(not(target_os = "uefi"))]
static BOOT_ARENA: BootCell<Option<BootResourceArena>> =
    BootCell::new(Some(BootResourceArena::new()));

/// Transfers the complete arena and its reservations to the platform once.
///
/// # Safety
/// The boot CPU must call with IRQs masked, after firmware initialization and
/// before other execution contexts can access the resource pool.
#[cfg(not(target_os = "uefi"))]
pub(super) unsafe fn take_boot_arena() -> BootResourceArena {
    // SAFETY: the boot CPU has exclusive access until the platform takes over.
    unsafe { BOOT_ARENA.update(Option::take) }.expect("boot arena already transferred")
}
/// # Safety
/// Only the boot CPU may access the resource table at this point.
#[cfg(all(efi, not(target_os = "uefi")))]
pub(crate) unsafe fn boot_snapshots() -> [ResourceSnapshot; MAX_RESOURCES] {
    *BOOT_ARENA.as_ref().expect("boot-owned arena").resources()
}

/// # Safety
/// Boot CPU only, before allocations or SMP; ranges are exclusively reserved.
#[cfg(all(efi, not(target_os = "uefi")))]
unsafe fn restore(
    records: &[ResourceSnapshot],
    live: &[AllocationSnapshot],
) -> Result<(), ResourceError> {
    // SAFETY: the boot caller owns the arena exclusively until allocations are enabled.
    unsafe {
        BOOT_ARENA.update(|arena| {
            arena
                .as_mut()
                .expect("boot-owned arena")
                .restore(records, live)
        })
    }
}

#[cfg(any(efi, target_os = "uefi"))]
#[path = "firmware.rs"]
pub(crate) mod firmware;

/// Owns the firmware pages reserved for one native UEFI resource request.
#[cfg(target_os = "uefi")]
#[derive(Debug)]
pub struct Allocation {
    range: PhysicalRange,
    initialized: u64,
}

#[cfg(target_os = "uefi")]
impl Allocation {
    pub fn range(&self) -> PhysicalRange {
        self.range
    }

    pub fn initial_contents(&self) -> &[u8] {
        // SAFETY: the initialized prefix belongs to this allocation and its
        // immutable borrow cannot outlive the guard.
        unsafe {
            core::slice::from_raw_parts(self.range.start as *const u8, self.initialized as usize)
        }
    }
}

#[cfg(target_os = "uefi")]
impl Drop for Allocation {
    fn drop(&mut self) {
        // SAFETY: this guard owns the complete reservation. The adapter checks
        // that Boot Services can still free it.
        unsafe { firmware::FirmwarePages::new().release(self.range) };
    }
}

/// Reserves and initializes pages while native UEFI Boot Services are active.
#[cfg(target_os = "uefi")]
pub fn reserve(request: ResourceRequest) -> Result<Allocation, ResourceError> {
    reserve_pages(request, firmware::FirmwarePages::new())
}

/// Reserves LoaderCode pages for an image entered before ExitBootServices.
/// Ordinary resource allocations use LoaderData, which firmware may mark NX.
#[cfg(target_os = "uefi")]
pub fn reserve_image(request: ResourceRequest) -> Result<Allocation, ResourceError> {
    reserve_pages(request, firmware::FirmwarePages::for_image())
}

#[cfg(target_os = "uefi")]
fn reserve_pages(
    request: ResourceRequest,
    mut allocator: firmware::FirmwarePages<'_>,
) -> Result<Allocation, ResourceError> {
    let requests = [request];
    let mut records = provision(&requests, &mut allocator)?;
    initialize_reservations(&requests, &mut records, &mut allocator)?;
    let record = records[0];
    Ok(Allocation {
        range: record.range,
        initialized: record.initialized,
    })
}

#[cfg(all(not(target_os = "uefi"), efi, feature = "boot-resources"))]
pub(crate) fn prepare_static_plan(
    boot: &efi_boot::FirmwareBootContext,
) -> Result<(), ResourceError> {
    let requests = static_requests()?;
    let mut allocator = firmware::FirmwarePages::new(boot);
    let mut records = provision(requests, &mut allocator)?;
    initialize_reservations(requests, &mut records, &mut allocator)?;
    let records = &records[..requests.len()];
    // SAFETY: this is the only early-boot initialization, before EBS and SMP.
    let result = unsafe { restore(records, &[]) };
    if result.is_err() {
        for record in records.iter().rev() {
            // SAFETY: restore publishes nothing on error. These pages are still ours.
            unsafe { allocator.release(record.range) };
        }
    }
    result
}

#[cfg(all(not(target_os = "uefi"), efi))]
/// # Safety
/// Called by the boot CPU before EBS or any arena allocation.
pub(crate) unsafe fn discard_static_plan(boot: &efi_boot::FirmwareBootContext) {
    let mut allocator = firmware::FirmwarePages::new(boot);
    // SAFETY: the caller owns the unpublished arena and firmware pages.
    unsafe {
        let resources = boot_snapshots();
        restore(&[], &[]).expect("failed to discard EFI resource plan");
        for resource in resources.into_iter().filter(|resource| resource.id != 0) {
            allocator.release(resource.range);
        }
    }
}

#[cfg(all(not(target_os = "uefi"), efi))]
fn static_requests() -> Result<&'static [ResourceRequest], ResourceError> {
    unsafe extern "C" {
        static __someboot_resources_start: u8;
        static __someboot_resources_end: u8;
    }
    let start = core::ptr::addr_of!(__someboot_resources_start);
    let end = core::ptr::addr_of!(__someboot_resources_end);
    let len = (end as usize)
        .checked_sub(start as usize)
        .ok_or(ResourceError::InvalidRequest)?;
    if len == 0 {
        return Ok(&[]);
    }
    if len < 16 || !(start as usize).is_multiple_of(8) {
        return Err(ResourceError::InvalidRequest);
    }
    // SAFETY: the linker retains this pointer-free read-only application section.
    let (magic, count) = unsafe {
        (
            start.cast::<u64>().read(),
            start.cast::<u64>().add(1).read(),
        )
    };
    let count = usize::try_from(count).map_err(|_| ResourceError::Capacity)?;
    if count > MAX_RESOURCES {
        return Err(ResourceError::Capacity);
    }
    if magic != PLAN_MAGIC || len != 16 + count * core::mem::size_of::<ResourceRequest>() {
        return Err(ResourceError::InvalidRequest);
    }
    // SAFETY: the complete static request array is bounded by the linker section.
    Ok(unsafe { core::slice::from_raw_parts(start.add(16).cast::<ResourceRequest>(), count) })
}

/// Restores inherited ownership and rejects a plan the producer did not reserve.
/// # Safety
/// Boot CPU only, before any allocation or SMP; ranges remain reserved.
#[cfg(all(efi, target_arch = "loongarch64", not(target_os = "uefi")))]
pub(crate) unsafe fn prepare_inherited_plan(
    records: &[ResourceSnapshot],
    live: &[AllocationSnapshot],
) -> Result<(), ResourceError> {
    let retained = retained_resources(records)?;
    let count = retained.iter().take_while(|r| r.id != 0).count();
    // SAFETY: boot CPU initializes only the receiver's requested capacity.
    unsafe { restore(&retained[..count], live) }
}

#[cfg(all(efi, target_arch = "loongarch64", not(target_os = "uefi")))]
pub(crate) fn retained_resources(
    records: &[ResourceSnapshot],
) -> Result<[ResourceSnapshot; MAX_RESOURCES], ResourceError> {
    let requests = static_requests()?;
    validate_inherited_requests(requests, records)?;
    let mut retained = [ResourceSnapshot::default(); MAX_RESOURCES];
    for (i, request) in requests.iter().enumerate() {
        let record = records
            .iter()
            .find(|r| r.id == request.id.0)
            .ok_or(ResourceError::Unavailable)?;
        retained[i] = ResourceSnapshot {
            range: PhysicalRange::new(record.range.start, request.capacity),
            initialized: if request.initial_contents() == InitialContents::Empty {
                0
            } else {
                record.initialized
            },
            ..*record
        };
        retained[i].validate()?;
    }
    Ok(retained)
}

#[cfg(any(test, all(efi, target_arch = "loongarch64", not(target_os = "uefi"))))]
fn validate_inherited_requests(
    requests: &[ResourceRequest],
    records: &[ResourceSnapshot],
) -> Result<(), ResourceError> {
    validate_requests(requests)?;
    for request in requests {
        let record = records
            .iter()
            .find(|r| r.id == request.id.0)
            .ok_or(ResourceError::Unavailable)?;
        record.validate()?;
        if record.range.len < request.capacity
            || !record.range.start.is_multiple_of(request.alignment)
            || matches!(request.placement(), Placement::At(addr) if addr != record.range.start)
            || request.initial_contents() == InitialContents::FirmwareBootImage
                && record.initialized == 0
        {
            return Err(ResourceError::InvalidSnapshot);
        }
    }
    Ok(())
}

/// Completes initial contents before publishing any reservation. Failure frees
/// the entire unpublished plan, including previously initialized resources.
#[cfg(any(efi, target_os = "uefi"))]
fn initialize_reservations(
    requests: &[ResourceRequest],
    records: &mut [ResourceSnapshot; MAX_RESOURCES],
    allocator: &mut firmware::FirmwarePages<'_>,
) -> Result<(), ResourceError> {
    for (request, record) in requests.iter().zip(records.iter_mut()) {
        if request.initial_contents() == InitialContents::FirmwareBootImage {
            // SAFETY: provisioning returned exclusive reservations, not published
            // until every initializer has succeeded.
            match unsafe { allocator.initialize_image(record.range) } {
                Ok(len) => {
                    record.initialized = len;
                }
                Err(error) => {
                    for record in records[..requests.len()].iter().rev() {
                        // SAFETY: no reservation has been published or exposed yet.
                        unsafe { allocator.release(record.range) };
                    }
                    return Err(error);
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {

    use super::*;
    struct Pages {
        next: u64,
        remaining: usize,
        released: alloc::vec::Vec<PhysicalRange>,
    }
    // SAFETY: test addresses model exclusive page-aligned reservations; no memory is accessed.
    unsafe impl PageAllocator for Pages {
        fn reserve(&mut self, r: ResourceRequest) -> Result<PhysicalRange, ResourceError> {
            if self.remaining == 0 {
                return Err(ResourceError::Firmware(7));
            }
            self.remaining -= 1;
            let range = PhysicalRange::new(self.next, r.capacity);
            self.next += r.capacity;
            Ok(range)
        }
        unsafe fn release(&mut self, range: PhysicalRange) {
            self.released.push(range);
        }
    }
    fn request(id: u64) -> ResourceRequest {
        ResourceRequest::new(ResourceId(id), 4096, 4096, Placement::Anywhere)
    }
    #[test]
    fn provisioning_is_atomic_and_validates_before_allocation() {
        let mut pages = Pages {
            next: 0x1000,
            remaining: 1,
            released: alloc::vec::Vec::new(),
        };
        assert_eq!(
            provision(&[request(1), request(2)], &mut pages),
            Err(ResourceError::Firmware(7))
        );
        assert_eq!(pages.released, [PhysicalRange::new(0x1000, 4096)]);
        assert_eq!(
            provision(&[request(1), request(1)], &mut pages),
            Err(ResourceError::DuplicateId)
        );
        assert_eq!(pages.remaining, 0);
        assert!(provision(&[], &mut pages).is_ok());
    }
    #[test]
    fn rejects_bad_layout_and_inherited_capacity() {
        assert_eq!(
            ResourceRequest::new(ResourceId(1), 4096, 3, Placement::Anywhere).validate(),
            Err(ResourceError::InvalidRequest)
        );
        let requests = [
            ResourceRequest::new(ResourceId(1), 8192, 4096, Placement::At(4096)),
            ResourceRequest::new(ResourceId(2), 4096, 4096, Placement::At(8192)),
        ];
        assert_eq!(validate_requests(&requests), Err(ResourceError::Overlap));
        let record = ResourceSnapshot {
            id: 1,
            range: PhysicalRange::new(0x1000, 4096),
            initialized: 0,
        };
        assert!(validate_inherited_requests(&[request(1)], &[record]).is_ok());
        assert_eq!(
            validate_inherited_requests(&[request(2)], &[record]),
            Err(ResourceError::Unavailable)
        );
        assert_eq!(
            ResourceSnapshot {
                initialized: record.range.len + 1,
                ..record
            }
            .validate(),
            Err(ResourceError::InvalidSnapshot)
        );
        assert_eq!(
            ResourceSnapshot {
                id: 1,
                range: PhysicalRange::new(4096, 4096),
                initialized: 4097
            }
            .validate(),
            Err(ResourceError::InvalidSnapshot)
        );
    }
}
