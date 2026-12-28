//! Inherited metadata and platform handoff receivers.
#[cfg(efi)]
use super::{ApplicationMetadata, MAX_METADATA};
#[cfg(efi)]
use crate::boot_cell::BootCell;

#[cfg(target_arch = "loongarch64")]
pub(crate) mod loongarch64;

#[cfg(target_arch = "x86_64")]
pub(crate) mod x86_64;

#[cfg(any(test, target_arch = "x86_64", target_arch = "loongarch64"))]
mod takeover;

cfg_select! {
    any(target_arch = "x86_64", target_arch = "loongarch64") => {
        use takeover::{TakeoverReport, release, restore_regions, take_pending};

        use crate::{
            boot_resources::ResourceSnapshot,
            mem::{self, MemoryType, add_memory_descriptor},
        };

        // An empty slice still identifies a validated warm boot.
        static PENDING: BootCell<Option<&'static [ResourceSnapshot]>> = BootCell::new(None);
        static RECLAIMED: BootCell<Option<TakeoverReport>> = BootCell::new(None);

        /// # Safety
        /// Register once on the boot CPU before takeover or concurrent access.
        unsafe fn register(resources: &'static [ResourceSnapshot]) {
            // SAFETY: the boot CPU owns the pending slot exclusively.
            unsafe {
                PENDING.update(|pending| {
                    assert!(pending.is_none(), "duplicate boot takeover registration");
                    *pending = Some(resources);
                });
            }
        }

        #[cfg(all(test, target_arch = "x86_64"))]
        pub(super) fn has_pending_takeover() -> bool {
            PENDING.is_some()
        }

        pub(crate) fn restore_inherited_memory_map(map: &crate::handoff::memory::BootMap) {
            let image = crate::mem::kimage_range();
            restore_regions(map, image, |descriptor| {
                add_memory_descriptor(descriptor).expect("failed to restore inherited map");
            });
        }

        /// # Safety
        /// The boot CPU must have exclusive access before publishing RAM. No earlier
        /// memory map borrow may survive this call.
        pub(crate) unsafe fn complete_takeover() {
            // SAFETY: the boot CPU owns both slots and the unpublished map.
            let Some(resources) =
                (unsafe { PENDING.update(|pending| take_pending(pending, RECLAIMED.is_some())) })
            else {
                return;
            };
            // SAFETY: takeover is exclusive and precedes publication to the allocator.
            let report =
                unsafe { mem::update_boot_memory_map(|map| release_boot_memory(map, resources)) };
            // SAFETY: the boot CPU publishes the completed report once before SMP.
            unsafe { RECLAIMED.update(|slot| *slot = Some(report)) };
            print_report(RECLAIMED.as_ref().expect("published takeover report"));
        }

        fn release_boot_memory(
            map: &mut mem::MemoryMap,
            resources: &[ResourceSnapshot],
        ) -> TakeoverReport {
            #[cfg(target_arch = "x86_64")]
            x86_64::protect_low_ram(map);
            release(map, resources)
        }

        fn print_report(report: &TakeoverReport) {
            let mut ram = 0;
            let mut pools = 0;
            for record in &report.ranges[..report.count] {
                ram += record.range.len - record.resource_bytes;
                pools += record.resource_bytes;
                crate::console::_print(format_args!(
                    "boot_memory_reclaimed {:#x}..{:#x} ram={} resources={}\n",
                    record.range.start,
                    record.range.end().unwrap(),
                    record.range.len - record.resource_bytes,
                    record.resource_bytes
                ));
            }
            crate::console::_print(format_args!(
                "boot_memory_takeover ram={ram} resources={pools}\n"
            ));
            for region in crate::mem::memory_map()
                .iter()
                .filter(|r| r.memory_type != MemoryType::Free)
            {
                crate::console::_print(format_args!(
                    "boot_memory_retained {} {:#x}..{:#x}\n",
                    region.memory_type,
                    region.physical_start,
                    region.physical_start + region.size_in_bytes
                ));
            }
        }

        pub(crate) fn reclaimed_memory() -> &'static [crate::handoff::ReclaimedMemory] {
            RECLAIMED
                .as_ref()
                .map_or(&[], |report| &report.ranges[..report.count])
        }
        pub(crate) fn takeover_completed() -> bool {
            RECLAIMED.is_some()
        }
    }
    _ => {
        #[cfg(efi)]
        pub(crate) unsafe fn complete_takeover() {}
        #[cfg(efi)]
        pub(crate) fn reclaimed_memory() -> &'static [super::ReclaimedMemory] {
            &[]
        }
        #[cfg(efi)]
        pub(crate) fn takeover_completed() -> bool {
            false
        }
    }
}

#[cfg(efi)]
struct Metadata {
    ready: bool,
    id: [u8; 16],
    version: u32,
    len: usize,
    bytes: [u8; MAX_METADATA],
}

#[cfg(efi)]
static STORAGE: BootCell<Metadata> = BootCell::new(Metadata {
    ready: false,
    id: [0; 16],
    version: 0,
    len: 0,
    bytes: [0; MAX_METADATA],
});

/// # Safety
/// Boot CPU only, once per image, before any metadata consumer or SMP.
#[cfg(efi)]
pub(crate) unsafe fn remember(metadata: Option<ApplicationMetadata<'_>>) {
    let Some(metadata) = metadata else {
        return;
    };
    metadata
        .validate()
        .expect("invalid inherited application metadata");
    // SAFETY: the boot caller excludes readers and all other writers.
    unsafe {
        STORAGE.update(|storage| {
            storage.id = metadata.id;
            storage.version = metadata.version;
            storage.len = metadata.bytes.len();
            storage.bytes[..storage.len].copy_from_slice(metadata.bytes);
            storage.ready = true;
        });
    }
}

#[cfg(efi)]
pub(crate) fn metadata() -> Option<ApplicationMetadata<'static>> {
    if !STORAGE.ready {
        return None;
    }
    Some(ApplicationMetadata {
        id: STORAGE.id,
        version: STORAGE.version,
        bytes: &STORAGE.bytes[..STORAGE.len],
    })
}
