//! LoongArch consumption of the architecture-neutral handoff record.

#[cfg(feature = "efi-handoff")]
use crate::handoff::protocol::memory_kind;
#[cfg(feature = "efi-handoff")]
use crate::mem::MemoryType;
use crate::{boot_cell::BootCell, handoff::protocol::HandoffRecord};
#[cfg(feature = "efi-handoff")]
static INHERITED_TABLE: BootCell<usize> = BootCell::new(0);
static SNAPSHOT: BootCell<Option<HandoffRecord>> = BootCell::new(None);

/// # Safety
/// Early boot only, before consumers or SMP. The record has been validated as
/// post-EBS. If publishing is enabled, its table slot must stay live for reuse.
pub(crate) unsafe fn remember_inherited_payload(payload: &HandoffRecord) {
    crate::display::inherit(payload.display);
    for resource in payload.resource_slice().expect("validated resource count") {
        assert!(
            resource.range.end().is_some_and(|end| end <= 1 << 48),
            "invalid LoongArch physical resource"
        );
    }
    // SAFETY: boot CPU only, and this destination is never written again.
    unsafe {
        crate::handoff::received::remember(payload.metadata());
        #[cfg(feature = "efi-handoff")]
        INHERITED_TABLE.update(|address| *address = core::ptr::from_ref(payload) as usize);
        SNAPSHOT.update(|snapshot| *snapshot = Some(*payload));
        let snapshot = SNAPSHOT.as_ref().expect("published handoff record");
        super::register(snapshot.resource_slice().expect("validated resource count"));
    }
}

#[cfg(feature = "efi-handoff")]
pub(crate) fn inherited_table() -> Option<usize> {
    let address = *INHERITED_TABLE;
    (address != 0).then_some(address)
}

pub(crate) fn inherited_payload() -> Option<&'static HandoffRecord> {
    SNAPSHOT.as_ref()
}

fn receiver_map(payload: &HandoffRecord) -> crate::handoff::memory::BootMap {
    #[cfg(feature = "boot-resources")]
    let retained = crate::boot_resources::retained_resources(payload.resource_slice().unwrap())
        .expect("incompatible receiver resources");
    #[cfg(not(feature = "boot-resources"))]
    let retained = [];
    payload
        .receiver_map(&retained)
        .expect("receiver memory map exceeds validated capacity")
}

pub(crate) fn restore_inherited_memory_map() {
    let Some(payload) = inherited_payload() else {
        return;
    };
    let map = receiver_map(payload);
    crate::handoff::received::restore_inherited_memory_map(&map);
}

#[cfg(feature = "efi-handoff")]
fn encode_kind(kind: MemoryType) -> Result<u32, crate::handoff::HandoffError> {
    Ok(match kind {
        MemoryType::Free => memory_kind::FREE,
        MemoryType::Ram => memory_kind::RAM,
        MemoryType::KImage => memory_kind::KIMAGE,
        // The inherited wire format can retain runtime RAM as reserved
        // when its mapping uses the same policy as ordinary reservations.
        MemoryType::Reserved | MemoryType::FirmwareRuntime => memory_kind::RESERVED,
        MemoryType::Mmio => memory_kind::MMIO,
        MemoryType::PerCpuData => memory_kind::PER_CPU,
        MemoryType::BootData | MemoryType::ReclaimableInitramfs => memory_kind::BOOT_DATA,
        MemoryType::BootReclaimable => memory_kind::RECLAIMABLE,
    })
}

/// Export the frozen startup map plus ownership transfers completed afterward.
#[cfg(feature = "efi-handoff")]
pub(crate) fn export_map(
    reclaimed_archive: Option<crate::boot_resources::PhysicalRange>,
) -> Result<crate::handoff::memory::BootMap, crate::handoff::HandoffError> {
    let mut map = current_map()?;
    if let Some(range) = reclaimed_archive {
        map.reclaim_initramfs(crate::boot_payload::reclaimable_archive_pages(), range)?;
    }
    Ok(map)
}

#[cfg(feature = "efi-handoff")]
fn current_map<const N: usize>()
-> Result<crate::handoff::memory::BootMap<N>, crate::handoff::HandoffError> {
    use crate::handoff::{memory::BootMap, protocol::MemoryRegion};
    let mut map = BootMap::<N>::new();
    let regions = crate::mem::memory_map();
    if regions.len() > map.regions.len() {
        return Err(crate::handoff::HandoffError::InvalidProtocol);
    }
    for (i, r) in regions.iter().enumerate() {
        use crate::mem::{MemoryCache, MemoryMapping};

        let kind = match (r.memory_type, r.mapping) {
            // LoongArch EFI runtime accesses these regions through DMWs.
            // The windows select the cache policy and have no per-page
            // write or execute permissions. Preserve the actual window and
            // reservation using the v5 record's existing kinds.
            (
                MemoryType::FirmwareRuntime,
                MemoryMapping::Mapped {
                    cache: MemoryCache::Normal,
                    ..
                },
            ) => memory_kind::RESERVED,
            (
                MemoryType::FirmwareRuntime,
                MemoryMapping::Mapped {
                    cache: MemoryCache::Device,
                    ..
                },
            ) => memory_kind::MMIO,
            (_, MemoryMapping::NoMap) => {
                // The receiver re-applies exclusions from the retained FDT.
                memory_kind::RESERVED
            }
            (kind, mapping) if mapping == kind.default_mapping() => encode_kind(kind)?,
            _ => return Err(crate::handoff::HandoffError::InvalidProtocol),
        };
        map.regions[i] = MemoryRegion {
            range: crate::boot_resources::PhysicalRange::new(
                r.physical_start as u64,
                r.size_in_bytes as u64,
            ),
            kind,
            reserved: 0,
        };
    }
    map.len = regions.len();
    Ok(map)
}
