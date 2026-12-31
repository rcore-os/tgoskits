//! Firmware device-tree publication owned until application return or EBS.

use core::{ffi::c_void, ops::Range, ptr::NonNull};

use efi_boot::{
    MemoryMapBuffer, RawBootMemoryMap,
    tables::{FDT_TABLE_GUID, find_fdt_address},
};
use fdt_validation::{HEADER_BYTES, MAX_DTB_BYTES, header_total_size};
use sha2::{Digest, Sha256};
use uefi::{
    Status, StatusExt,
    boot::{self, AllocateType, MemoryType, ScopedProtocol},
    proto::unsafe_protocol,
};

use crate::{
    fdt_image::{BootFdt, ImageError, MAX_PAGE_CLAIMS, efi_memory_covers},
    fdt_scratch::ScratchSlot,
};

const PAGE_BYTES: usize = 4096;
const FIXUP_ATTEMPTS: usize = 4;

// Keep the working tree in the loaded image's zero-filled tail. Until fixup
// completes, any new EFI page allocation could alias a static reservation.
#[repr(C, align(8))]
struct Scratch {
    tree: [u8; MAX_DTB_BYTES],
    // Match the receiver's ExitBootServices descriptor capacity.
    map: MemoryMapBuffer<{ 128 * 1024 }>,
}

static SCRATCH: ScratchSlot<Scratch> = ScratchSlot::new(Scratch {
    tree: [0; MAX_DTB_BYTES],
    map: MemoryMapBuffer::new(),
});

/// Retains an owned DTB while firmware and the receiving kernel use it.
pub(super) struct Fdt {
    pub(super) frequency: u64,
    pub(super) bootable: bool,
    address: *const c_void,
    published: Option<PublishedTree>,
}

/// The table and all its page claims must remain live together.
struct PublishedTree {
    pages: Pages,
    _reservations: alloc::vec::Vec<PageAllocation>,
    previous_address: Option<*const c_void>,
}

impl Fdt {
    pub(super) fn prepare() -> uefi::Result<Self> {
        // The firmware tree supplies the clock before HTTP is available.
        let mut lease = SCRATCH.try_acquire().ok_or(Status::ALREADY_STARTED)?;
        let map = lease.get_mut().map.snapshot()?;
        let address = installed_address().ok_or(Status::NOT_FOUND)?;
        firmware_tree(address, &map)
    }

    /// Receive into image-owned scratch. Never allocate the upload as EFI
    /// pages before checking the reservations described by the upload itself.
    pub(super) fn receive(
        &self,
        length: usize,
        digest: [u8; 32],
        installed: bool,
        read: impl FnOnce(&mut [u8]) -> uefi::Result<()>,
    ) -> uefi::Result<Option<Self>> {
        let mut lease = SCRATCH.try_acquire().ok_or(Status::ALREADY_STARTED)?;
        let Scratch { tree, map } = lease.get_mut();

        let bytes = tree.get_mut(..length).ok_or(Status::BAD_BUFFER_SIZE)?;
        read(bytes)?;
        if <[u8; 32]>::from(Sha256::digest(&*bytes)) != digest {
            return Err(Status::CRC_ERROR.into());
        }
        if installed {
            return Ok(None);
        }
        parse_tree(bytes)?;
        let tree = apply_fixups(tree, length, &Fixup::open()?)?;
        let frequency = tree.timebase;
        // The network clock is already running against the firmware timebase.
        if self.frequency != frequency {
            return Err(Status::INVALID_PARAMETER.into());
        }
        // HTTP archives must come from this job or the ESP, never from
        // physical addresses left in an externally supplied tree.
        if tree.has_initrd_address() {
            crate::logln!("loader_fdt_external_initrd");
            return Err(Status::INVALID_PARAMETER.into());
        }
        if installed_address() != Some(self.address) {
            return Err(Status::ACCESS_DENIED.into());
        }
        let map = map.snapshot()?;
        let claims = tree
            .plan_external(map.entries(), |out| classify(&map, out))
            .map_err(reservation_error)?;
        let reservations = reserve_pages(&claims)?;
        let pages = Pages::copy_from(tree.as_bytes())?;
        let published = Self::publish(frequency, pages, reservations)?;
        #[cfg(feature = "qemu-dt-fixup")]
        {
            drop(lease);
            trace_claims(&claims, MemoryType::LOADER_DATA, "held");
        }
        crate::logln!("loader_fdt_installed: source=http claims={}", claims.len());
        Ok(Some(published))
    }

    fn publish(frequency: u64, pages: Pages, reservations: Reservations) -> uefi::Result<Self> {
        let mut held = alloc::vec::Vec::new();
        held.try_reserve_exact(reservations.len())
            .map_err(|_| Status::OUT_OF_RESOURCES)?;
        held.extend(reservations);
        let tree = PublishedTree {
            pages,
            _reservations: held,
            previous_address: installed_address(),
        };
        install_table(tree.pages.0.pointer.as_ptr().cast())?;
        Ok(Self {
            frequency,
            bootable: true,
            address: tree.pages.0.pointer.as_ptr().cast(),
            published: Some(tree),
        })
    }

    /// Recheck the selected tree after ELF loading and handoff publication.
    /// Claimed pages now belong to the loader, so only replay kernel layout.
    pub(super) fn check_handoff(
        &self,
        image: someboot::boot_resources::PhysicalRange,
    ) -> uefi::Result<()> {
        let mut lease = SCRATCH.try_acquire().ok_or(Status::ALREADY_STARTED)?;
        let map = lease.get_mut().map.snapshot()?;
        if installed_address() != Some(self.address) {
            return Err(Status::ACCESS_DENIED.into());
        }
        let tree = installed_tree(self.address, &map)?;
        let mut inventory = someboot::no_map::MemoryMap::new();
        classify(&map, &mut inventory).map_err(reservation_error)?;
        let end = image.end().ok_or(Status::INVALID_PARAMETER)?;
        tree.check_layout(&mut inventory, Some(image.start as usize..end as usize))
            .map_err(reservation_error)?;
        Ok(())
    }

    pub(super) fn restore(&mut self) -> uefi::Result<()> {
        let Some(tree) = &self.published else {
            return Ok(());
        };
        if !boot_services_active() || installed_address() != Some(self.address) {
            return Err(Status::ACCESS_DENIED.into());
        }
        install_table(tree.previous_address.unwrap_or_default().cast_mut())?;
        #[cfg(feature = "qemu-dt-fixup")]
        if installed_address() == tree.previous_address {
            crate::logln!("loader_fdt_restored");
        }
        #[cfg(feature = "qemu-dt-fixup")]
        let released: heapless::Vec<_, MAX_PAGE_CLAIMS> = tree
            ._reservations
            .iter()
            .map(|allocation| {
                let start = allocation.pointer.as_ptr() as u64;
                start..start + (allocation.count * PAGE_BYTES) as u64
            })
            .collect();
        self.published = None;
        #[cfg(feature = "qemu-dt-fixup")]
        trace_claims(&released, MemoryType::CONVENTIONAL, "free");
        Ok(())
    }
}

impl Drop for Fdt {
    fn drop(&mut self) {
        if let Err(error) = self.restore() {
            // Firmware or the child may still hold the table and its claims.
            core::mem::forget(self.published.take());
            if boot_services_active() {
                crate::logln!("loader_fdt_restore_failed: {error:?}");
            }
        }
    }
}

// Observe firmware state after ownership changes, independently of the plan.
#[cfg(feature = "qemu-dt-fixup")]
fn trace_claims(ranges: &[Range<u64>], expected: MemoryType, state: &str) {
    if ranges.is_empty() {
        return;
    }
    let Some(mut scratch) = SCRATCH.try_acquire() else {
        return;
    };
    let Ok(map) = scratch.get_mut().map.snapshot() else {
        return;
    };
    for range in ranges {
        if efi_memory_covers(map.entries(), range.start, range.end - range.start, |ty| {
            ty == expected
        }) {
            crate::logln!(
                "loader_fdt_page: {state} {:#x}..{:#x}",
                range.start,
                range.end
            );
        }
    }
}

type Reservations = heapless::Vec<PageAllocation, MAX_PAGE_CLAIMS>;

fn reserve_pages(claims: &[Range<u64>]) -> uefi::Result<Reservations> {
    let mut reservations = Reservations::new();
    for claim in claims {
        let count = usize::try_from((claim.end - claim.start) / PAGE_BYTES as u64)
            .map_err(|_| Status::OUT_OF_RESOURCES)?;
        // Hold the pages without touching their contents. Before reclaiming
        // LoaderData, someboot reserves the DTB ranges and applies no-map.
        let pointer = boot::allocate_pages(
            AllocateType::Address(claim.start),
            MemoryType::LOADER_DATA,
            count,
        )
        .inspect_err(|error| {
            crate::logln!(
                "loader_fdt_reservation_failed: start={:#x} end={:#x} {error:?}",
                claim.start,
                claim.end
            );
        })?;
        reservations
            .push(PageAllocation { pointer, count })
            .map_err(|_| Status::OUT_OF_RESOURCES)?;
    }
    Ok(reservations)
}

struct PageAllocation {
    pointer: NonNull<u8>,
    count: usize,
}

/// An initialized, page-aligned copy for the EFI configuration table.
struct Pages(PageAllocation);

impl Pages {
    fn copy_from(tree: &[u8]) -> uefi::Result<Self> {
        let bytes = tree.len();
        let capacity = bytes
            .checked_next_multiple_of(PAGE_BYTES)
            .filter(|capacity| *capacity != 0 && *capacity <= MAX_DTB_BYTES)
            .ok_or(Status::BAD_BUFFER_SIZE)?;
        let count = capacity / PAGE_BYTES;
        let pointer =
            boot::allocate_pages(AllocateType::AnyPages, MemoryType::ACPI_RECLAIM, count)?;
        // SAFETY: the new allocation owns capacity writable bytes, disjoint
        // from the live source tree. Initialize the tree and the final padding.
        unsafe {
            pointer
                .as_ptr()
                .copy_from_nonoverlapping(tree.as_ptr(), bytes);
            pointer.as_ptr().add(bytes).write_bytes(0, capacity - bytes);
        }
        Ok(Self(PageAllocation { pointer, count }))
    }
}

impl Drop for PageAllocation {
    fn drop(&mut self) {
        if boot_services_active() {
            // SAFETY: the sole owner has removed every published table entry
            // before this destructor; no borrow or fixup retains these pages.
            if let Err(error) = unsafe { boot::free_pages(self.pointer, self.count) } {
                crate::logln!("loader_fdt_free_failed: {error:?}");
            }
        }
    }
}

#[derive(Debug)]
#[repr(C)]
#[unsafe_protocol("60ed6ba9-dfef-4799-ac7b-75e0f833456c")]
struct DtFixup {
    revision: u64,
    fixup: unsafe extern "efiapi" fn(*const Self, *mut c_void, *mut usize) -> Status,
}

#[derive(Debug)]
#[repr(C)]
#[unsafe_protocol("e617d64c-fe08-46da-f4dc-bbd5870c7300")]
struct LegacyDtFixup {
    revision: u64,
    fixup: unsafe extern "efiapi" fn(*const Self, *mut c_void, *mut usize, u32) -> Status,
}

enum Fixup {
    #[cfg(feature = "qemu-dt-fixup")]
    QemuVirt,
    Current(ScopedProtocol<DtFixup>),
    Legacy(ScopedProtocol<LegacyDtFixup>),
}

impl Fixup {
    fn open() -> uefi::Result<Self> {
        match boot::get_handle_for_protocol::<DtFixup>() {
            Ok(handle) => {
                let protocol = boot::open_protocol_exclusive::<DtFixup>(handle)?;
                if protocol.revision < 0x10000 {
                    return Err(Status::UNSUPPORTED.into());
                }
                Ok(Self::Current(protocol))
            }
            Err(error) if error.status() == Status::NOT_FOUND => {
                let handle = boot::get_handle_for_protocol::<LegacyDtFixup>();
                // Stock EDK II lacks both protocols. The test supplies the tree
                // generated by the same virt machine, already suitable for boot.
                #[cfg(feature = "qemu-dt-fixup")]
                if matches!(&handle, Err(err) if err.status() == Status::NOT_FOUND) {
                    crate::logln!("loader_fdt_fixup: qemu virt identity fixture");
                    return Ok(Self::QemuVirt);
                }
                let handle = handle?;
                let protocol = boot::open_protocol_exclusive::<LegacyDtFixup>(handle)?;
                if protocol.revision < 0x10000 {
                    return Err(Status::UNSUPPORTED.into());
                }
                Ok(Self::Legacy(protocol))
            }
            Err(error) => Err(error),
        }
    }

    fn apply(&self, buffer: &mut [u8]) -> (Status, usize) {
        let mut size = buffer.len();
        let pointer = buffer.as_mut_ptr().cast();
        // SAFETY: each GUID fixes this exact FFI signature. The protocol guard
        // stays live and the aligned scratch buffer exclusively holds the
        // validated DTB for this synchronous call, including any spare space.
        let status = unsafe {
            match self {
                #[cfg(feature = "qemu-dt-fixup")]
                Self::QemuVirt => Status::SUCCESS,
                Self::Current(protocol) => (protocol.fixup)(&**protocol, pointer, &mut size),
                // APPLY_FIXUPS only; memory reservation and publication belong
                // to this owner and must not be delegated to legacy extensions.
                Self::Legacy(protocol) => (protocol.fixup)(&**protocol, pointer, &mut size, 1),
            }
        };
        (status, size)
    }
}

fn apply_fixups<'a>(
    scratch: &'a mut [u8; MAX_DTB_BYTES],
    length: usize,
    fixup: &Fixup,
) -> uefi::Result<BootFdt<'a>> {
    let mut used = length;
    let mut capacity = length.next_multiple_of(PAGE_BYTES);
    for _ in 0..FIXUP_ATTEMPTS {
        scratch[used..capacity].fill(0);
        let (status, size) = fixup.apply(&mut scratch[..capacity]);
        if status == Status::SUCCESS {
            if size > capacity {
                return Err(Status::BAD_BUFFER_SIZE.into());
            }
            return parse_tree(&scratch[..size]);
        }
        if status != Status::BUFFER_TOO_SMALL {
            return Err(status.into());
        }
        if size <= capacity || size > MAX_DTB_BYTES {
            return Err(Status::BAD_BUFFER_SIZE.into());
        }
        // BUFFER_TOO_SMALL leaves the input intact. Revalidate it before
        // exposing a larger part of the same image-owned buffer.
        used = parse_tree(&scratch[..capacity])?.as_bytes().len();
        capacity = size.next_multiple_of(PAGE_BYTES);
    }
    Err(Status::BAD_BUFFER_SIZE.into())
}

fn classify(
    map: &RawBootMemoryMap<'_>,
    inventory: &mut someboot::no_map::MemoryMap,
) -> Result<(), ImageError> {
    classify_snapshot(map, inventory).map_err(|e| match e.status() {
        Status::OUT_OF_RESOURCES => ImageError::OutOfResources,
        status => ImageError::Inventory(status),
    })
}

fn classify_snapshot(
    map: &RawBootMemoryMap<'_>,
    inventory: &mut someboot::no_map::MemoryMap,
) -> uefi::Result<()> {
    let system = uefi::table::system_table_raw().ok_or(Status::NOT_READY)?;
    // SAFETY: Boot Services are active, the installed FDT has been bounded
    // against its backing, and no firmware call mutates the configuration
    // tables while reading the snapshot in identity mappings.
    unsafe {
        let tables = efi_boot::FirmwareTables::from_raw(system);
        let attributes = tables.memory_attributes(map, |address| address)?;
        someboot::no_map::efi::project_inventory(
            inventory,
            &tables,
            map.entries(),
            attributes.as_ref(),
        )?;
    }
    Ok(())
}

fn installed_tree<'a>(
    address: *const c_void,
    map: &'a RawBootMemoryMap<'_>,
) -> uefi::Result<BootFdt<'a>> {
    let start = address as u64;
    let readable = |kind| {
        matches!(
            kind,
            MemoryType::ACPI_RECLAIM | MemoryType::BOOT_SERVICES_DATA
        )
    };
    if start == 0 || !start.is_multiple_of(8) || !covered(map, start, HEADER_BYTES as u64, readable)
    {
        return Err(Status::COMPROMISED_DATA.into());
    }
    // SAFETY: Boot Services are active and the EFI map covers the complete
    // aligned header of the firmware-owned configuration table.
    let header = unsafe { core::slice::from_raw_parts(address.cast::<u8>(), HEADER_BYTES) };
    let length = header_total_size(header).map_err(|_| Status::COMPROMISED_DATA)?;
    if !covered(map, start, length as u64, readable) {
        return Err(Status::COMPROMISED_DATA.into());
    }
    // SAFETY: the checked, bounded blob remains owned by firmware throughout
    // validation and copying. No borrow escapes into the receiving kernel.
    let bytes = unsafe { core::slice::from_raw_parts(address.cast::<u8>(), length) };
    parse_tree(bytes)
}

fn firmware_tree(address: *const c_void, map: &RawBootMemoryMap<'_>) -> uefi::Result<Fdt> {
    let tree = installed_tree(address, map)?;
    let bytes = tree.as_bytes();
    let start = address as u64;
    let length = bytes.len();

    // A valid clock is sufficient to serve HTTP. Keep the replacement-DTB
    // path available even if the firmware tree cannot fit the kernel map.
    let bootable = match tree.plan_firmware(map.entries(), |out| classify(map, out)) {
        Ok(()) => true,
        Err(ImageError::OutOfResources) => {
            crate::logln!("loader_fdt_firmware_capacity_exceeded");
            false
        }
        Err(error) => return Err(reservation_error(error).into()),
    };
    let mut base = Fdt {
        frequency: tree.timebase,
        bootable,
        address,
        published: None,
    };
    if bootable
        && !covered(map, start, length as u64, |kind| {
            kind == MemoryType::ACPI_RECLAIM
        })
    {
        // Keep Boot Services Data alive across reclamation.
        base = Fdt::publish(tree.timebase, Pages::copy_from(bytes)?, Reservations::new())?;
    }
    Ok(base)
}

fn reservation_error(error: ImageError) -> Status {
    if let ImageError::UnprotectedReservation(reservation) = error {
        crate::logln!(
            "loader_fdt_unprotected_reservation: start={:#x} bytes={:#x} no_map={}",
            reservation.address,
            reservation.size,
            reservation.no_map
        );
    }
    if let ImageError::Inventory(status) = error {
        return status;
    }
    if error == ImageError::OutOfResources {
        crate::logln!("loader_fdt_capacity_exceeded");
        Status::OUT_OF_RESOURCES
    } else {
        Status::UNSUPPORTED
    }
}

fn parse_tree(bytes: &[u8]) -> uefi::Result<BootFdt<'_>> {
    BootFdt::parse(bytes).map_err(|error| {
        crate::logln!("loader_fdt_invalid: {error}");
        Status::COMPROMISED_DATA.into()
    })
}

fn covered(
    map: &RawBootMemoryMap<'_>,
    start: u64,
    length: u64,
    accepts: impl Fn(MemoryType) -> bool,
) -> bool {
    efi_memory_covers(map.entries(), start, length, accepts)
}

fn installed_address() -> Option<*const c_void> {
    uefi::system::with_config_table(find_fdt_address)
}

fn boot_services_active() -> bool {
    uefi::table::system_table_raw().is_some_and(|table| {
        // SAFETY: the initialized firmware table outlives this EFI application;
        // the handoff guard rejects a returning child after Boot Services exit.
        !unsafe { table.as_ref() }.boot_services.is_null()
    })
}

fn install_table(pointer: *mut c_void) -> uefi::Result<()> {
    let system = uefi::table::system_table_raw().ok_or(Status::NOT_READY)?;
    // SAFETY: the caller owns initialized ACPI_RECLAIM DTB pages retained by
    // Fdt, is restoring the original firmware-owned table, or is removing its
    // own entry with NULL while Boot Services are live.
    // The raw service is needed because uefi-rs restricts its safe wrapper's
    // contract to runtime pool allocations, whereas UEFI requires ACPI pages.
    let status = unsafe {
        let services = system
            .as_ref()
            .boot_services
            .as_ref()
            .ok_or(Status::NOT_READY)?;
        (services.install_configuration_table)(&FDT_TABLE_GUID, pointer)
    };
    status.to_result()
}
