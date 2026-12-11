//! Per-image immutable metadata, independent of the producer's EFI table.
use super::{ApplicationMetadata, MAX_METADATA};
use crate::boot_cell::BootCell;

#[cfg(target_arch = "loongarch64")]
pub(crate) mod loongarch64;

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
