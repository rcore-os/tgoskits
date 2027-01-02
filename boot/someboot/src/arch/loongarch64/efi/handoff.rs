//! LoongArch firmware record setup and terminal architecture operations.
use core::{ffi::c_void, mem::size_of, ptr::NonNull};

use efi_boot::FirmwareBootContext;
use uefi::{Handle, Status, boot::MemoryType, proto::loaded_image::LoadedImage};
use uefi_raw::table::system::SystemTable;

use super::{normalize_runtime_system_table, physical_alias};
use crate::{
    ArchTrait,
    arch::Arch,
    boot_cell::BootCell,
    boot_resources::{self, PhysicalRange},
    handoff::{
        HandoffError, HandoffGuard,
        protocol::{HANDOFF_GUID, HandoffRecord, memory_kind::RECLAIMABLE},
        received::loongarch64 as inherited,
    },
};

struct HandoffContext {
    table: usize,
    system_table: usize,
    image_handle: usize,
    image: PhysicalRange,
}

static CONTEXT: BootCell<Option<HandoffContext>> = BootCell::new(None);

pub(super) fn prepare_inherited(system: NonNull<SystemTable>, image: Handle) {
    let payload = inherited::inherited_payload().expect("missing inherited handoff");
    let table = Arch::virt_to_phys(inherited::inherited_table().unwrap() as *const u8);
    retain_context(system.as_ptr() as usize, image, table, payload.image);
}

pub(super) struct PreparedRecord {
    context: HandoffContext,
    allocation: NonNull<u8>,
    previous: *const c_void,
}

impl PreparedRecord {
    pub(super) fn commit(self) {
        // SAFETY: this boot CPU retains the committed pool through handoff.
        unsafe { CONTEXT.update(|slot| *slot = Some(self.context)) };
    }

    pub(super) fn revoke(self, boot: &FirmwareBootContext) -> Result<(), Status> {
        // SAFETY: the previous table is still owned by its firmware publisher.
        unsafe { boot.install_configuration_table(&HANDOFF_GUID, self.previous) }
            .map_err(|error| error.status())?;
        // SAFETY: firmware no longer exposes the rejected allocation.
        unsafe { boot.free_pool(self.allocation) }.map_err(|error| error.status())
    }
}

pub(super) fn prepare_firmware(boot: &FirmwareBootContext) -> Result<PreparedRecord, Status> {
    let loaded = boot
        .open_protocol_exclusive::<LoadedImage>(boot.image_handle())
        .map_err(|error| error.status())?;
    let (base, len) = loaded.info();
    let start = physical_alias(base as usize).ok_or(Status::COMPROMISED_DATA)?;
    let len = usize::try_from(len).map_err(|_| Status::COMPROMISED_DATA)?;
    start.checked_add(len).ok_or(Status::COMPROMISED_DATA)?;
    let image = PhysicalRange::new(start as u64, len as u64);
    drop(loaded);
    // SAFETY: the boot CPU still owns the prepared arena.
    let records = unsafe { boot_resources::boot_snapshots() };
    if records
        .iter()
        .any(|resource| resource.range.overlaps(image))
    {
        return Err(Status::COMPROMISED_DATA);
    }
    let firmware = boot.tables();
    let system_table = firmware.system_table_range()?.start;
    let previous = firmware.with_config_table(|entries| {
        entries
            .iter()
            .find(|entry| entry.guid == HANDOFF_GUID)
            .map_or(core::ptr::null(), |entry| entry.address)
    });
    let allocation = boot
        .allocate_pool(
            MemoryType::RUNTIME_SERVICES_DATA,
            size_of::<HandoffRecord>(),
        )
        .map_err(|error| error.status())?;
    let slot = allocation.cast::<HandoffRecord>().as_ptr();
    let table = physical_alias(allocation.as_ptr() as usize);
    let Some(table) = table.filter(|_| slot.is_aligned()) else {
        // SAFETY: this allocation is still exclusive and unpublished.
        unsafe { boot.free_pool(allocation) }.map_err(|error| error.status())?;
        return Err(Status::UNSUPPORTED);
    };
    // SAFETY: this aligned allocation is exclusively owned, and firmware
    // retains it until this preparation is explicitly revoked or committed.
    unsafe {
        slot.write(HandoffRecord::empty());
        if let Err(error) = boot.install_configuration_table(&HANDOFF_GUID, slot.cast()) {
            boot.free_pool(allocation)
                .map_err(|release| release.status())?;
            return Err(error.status());
        }
    }
    Ok(PreparedRecord {
        context: HandoffContext {
            table,
            system_table,
            image_handle: boot.image_handle().as_ptr() as usize,
            image,
        },
        allocation,
        previous,
    })
}

fn retain_context(system_table: usize, handle: Handle, table: usize, image: PhysicalRange) {
    // SAFETY: the boot CPU installs this context before any consumers can run.
    unsafe {
        CONTEXT.update(|slot| {
            *slot = Some(HandoffContext {
                table,
                system_table,
                image_handle: handle.as_ptr() as usize,
                image,
            });
        });
    }
}

fn map(physical: usize) -> *mut u8 {
    if Arch::is_mmu_enabled() {
        Arch::_va(physical)
    } else {
        physical as *mut u8
    }
}
/// Physical span of the currently executing EFI image.
pub fn current_image() -> Option<PhysicalRange> {
    CONTEXT
        .as_ref()
        .map(|context| context.image)
        .filter(|image| image.len != 0)
}
/// Synchronizes instruction fetch after writing executable code.
pub fn flush_instruction_cache() {
    ax_cpu::cache::flush_icache_all();
}

// The slot was installed during EFI boot and is retained across handoffs.
fn record_slot() -> Option<NonNull<HandoffRecord>> {
    let table = CONTEXT.as_ref()?.table;
    if table == 0 {
        return None;
    }
    NonNull::new(map(table).cast())
}

/// Translates a LoongArch physical address or direct-mapped alias.
pub fn physical_address(address: usize) -> Option<usize> {
    physical_alias(address)
}

/// The published record retained until the next EFI image takes over or returns.
pub struct SealedHandoff<G> {
    slot: NonNull<HandoffRecord>,
    image: PhysicalRange,
    _guard: HandoffGuard<G>,
}

impl<G> SealedHandoff<G> {
    /// Completes and publishes the outgoing record without allocating.
    ///
    /// # Safety
    /// Other CPUs, tasks, interrupts and devices capable of accessing the
    /// record or changing the memory map must be stopped. The execution
    /// ranges must cover all backing that stays live until takeover, and the
    /// iterator must run without allocating or calling runtime services. The
    /// supplied guard must also retain any archive referenced by the record.
    /// If supplied, `reclaimed_archive` must be the complete pages from this
    /// image's boot archive already returned to its general allocator.
    pub unsafe fn publish(
        record: &mut HandoffRecord,
        execution: impl IntoIterator<Item = PhysicalRange>,
        reclaimed_archive: Option<PhysicalRange>,
        guard: HandoffGuard<G>,
    ) -> Result<Self, HandoffError> {
        let slot = record_slot().ok_or(HandoffError::Unavailable)?;
        project_memory_map(record, execution, reclaimed_archive)?;
        record.validate()?;
        // SAFETY: the live firmware slot is exclusively owned by the guard and
        // the caller has stopped all concurrent access.
        unsafe { slot.write(*record) };
        Ok(Self {
            slot,
            image: record.image,
            _guard: guard,
        })
    }

    /// Invokes the next image with the saved EFI calling context.
    ///
    /// # Safety
    /// The entry must be live EFI ABI code in the published image, with the
    /// execution context still quiesced. Any returning target must preserve
    /// the caller's stack, mappings, CPU-local state and interrupt mask.
    pub unsafe fn enter(&self, entry: u64) -> Result<(), HandoffError> {
        // SAFETY: the guard retains the publication and the caller guarantees
        // the executable entry and the validity of both execution contexts.
        unsafe { enter_efi(self.image, entry) }
    }
}

impl<G> Drop for SealedHandoff<G> {
    fn drop(&mut self) {
        // SAFETY: the caller retained its execution context and the publication
        // remains exclusive until the guard drops after this destructor.
        unsafe { self.slot.write(HandoffRecord::empty()) };
    }
}

/// Projects the frozen LoongArch map into an outgoing record without allocating.
///
/// The execution snapshot identifies backing that remains live until target
/// takeover. The archive range accounts for pages already returned to the
/// current stage's general allocator.
fn project_memory_map(
    record: &mut HandoffRecord,
    execution: impl IntoIterator<Item = PhysicalRange>,
    reclaimed_archive: Option<PhysicalRange>,
) -> Result<(), HandoffError> {
    let mut map = inherited::export_map(reclaimed_archive)?;
    for range in execution {
        map.assign(range, RECLAIMABLE)?;
    }
    record.display = crate::display::export();
    record.memory_map = map.regions;
    record.memory_map_len = map.len as u32;
    Ok(())
}

/// Calls a validated EFI entry using the saved firmware context.
///
/// # Safety
/// The entry must identify executable code with the EFI ABI in `image`.
/// Its allocation and the published record must stay live during the call.
/// The caller must stop other CPUs, allocations and device services before
/// entry. If the target returns, it must preserve the caller's stack, mappings,
/// CPU-local state and IRQ mask. A target that replaces this context cannot
/// return through this call frame.
unsafe fn enter_efi(image: PhysicalRange, entry: u64) -> Result<(), HandoffError> {
    let address = usize::try_from(entry).map_err(|_| HandoffError::InvalidTarget)?;
    let physical = physical_alias(address).ok_or(HandoffError::InvalidTarget)? as u64;
    if !image.contains(PhysicalRange::new(physical, 1)) {
        return Err(HandoffError::InvalidTarget);
    }
    let context = CONTEXT.as_ref().ok_or(HandoffError::Unavailable)?;
    // SAFETY: the retained handle is the opaque ABI value received by EFI.
    let handle = unsafe { Handle::from_ptr(context.image_handle as *mut c_void) }
        .ok_or(HandoffError::Unavailable)?;
    let Some(system) = NonNull::new(context.system_table as *mut SystemTable) else {
        return Err(HandoffError::Unavailable);
    };
    flush_instruction_cache();
    // SAFETY: the caller guarantees executable EFI code and its lifetime.
    let entry: extern "efiapi" fn(Handle, *const c_void) -> Status =
        unsafe { core::mem::transmute(address) };
    // SAFETY: the outgoing handoff quiesced all runtime users and retains the
    // system table from the completed firmware conversion.
    let system = unsafe { normalize_runtime_system_table(system) };
    let status = entry(handle, system.as_ptr().cast());
    if status == Status::SUCCESS {
        Ok(())
    } else {
        Err(HandoffError::Firmware(status.0))
    }
}
