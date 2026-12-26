//! Per-image immutable metadata, independent of the producer's EFI table.
use super::{ApplicationMetadata, MAX_METADATA};
use crate::boot_cell::BootCell;

#[cfg(target_arch = "loongarch64")]
pub(crate) mod loongarch64;

#[cfg(any(target_arch = "x86_64", target_arch = "loongarch64"))]
pub(crate) mod takeover;

#[cfg(any(target_arch = "x86_64", target_arch = "loongarch64"))]
use crate::{
    handoff::protocol::memory_kind,
    mem::{MemoryDescriptor, MemoryType, add_memory_descriptor},
};

#[cfg(any(target_arch = "x86_64", target_arch = "loongarch64"))]
pub(crate) fn restore_inherited_memory_map(map: &crate::handoff::memory::BootMap) {
    let image = crate::mem::kimage_range();
    let start = image.start;
    let end = image.end;
    for region in &map.regions[..map.len] {
        let a = region.range.start as usize;
        let b = region.range.end().expect("validated boot memory range") as usize;
        // The common early initializer inserts the target's actual KImage span.
        let ranges = if a < end && b > start {
            [(a, b.min(start)), (a.max(end), b)]
        } else {
            [(a, b), (0, 0)]
        };
        for (lo, hi) in ranges {
            if lo < hi {
                add_memory_descriptor(MemoryDescriptor::new_with_range(
                    lo..hi,
                    decode_kind(region.kind),
                ))
                .expect("failed to restore inherited map");
            }
        }
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "loongarch64"))]
fn decode_kind(kind: u32) -> MemoryType {
    match kind {
        memory_kind::FREE => MemoryType::Free,
        memory_kind::RAM => MemoryType::Ram,
        memory_kind::KIMAGE => MemoryType::KImage,
        memory_kind::RESERVED => MemoryType::Reserved,
        memory_kind::MMIO => MemoryType::Mmio,
        memory_kind::PER_CPU => MemoryType::PerCpuData,
        memory_kind::BOOT_DATA => MemoryType::BootData,
        memory_kind::RECLAIMABLE => MemoryType::BootReclaimable,
        _ => unreachable!("validated boot memory kind"),
    }
}

struct Metadata {
    ready: bool,
    id: [u8; 16],
    version: u32,
    len: usize,
    bytes: [u8; MAX_METADATA],
}
static STORAGE: BootCell<Metadata> = BootCell::new(Metadata {
    ready: false,
    id: [0; 16],
    version: 0,
    len: 0,
    bytes: [0; MAX_METADATA],
});

/// # Safety
/// Boot CPU only, once per image, before any metadata consumer or SMP.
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
