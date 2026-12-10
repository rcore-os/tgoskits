use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::any::Any;

use ax_fs_ng::vfs::{CachedFile, FileFlags};
use ax_memory_addr::{MemoryAddr, PAGE_SIZE_4K, PhysAddr, PhysAddrRange, VirtAddr};
use ax_runtime::hal::paging::MappingFlags;

use super::{MappingOperation, SharedMemoryObject};
use crate::{StarryError, StarryResult};

type BackingOwner = Arc<dyn Any + Send + Sync>;

/// A shared mapping supplied by an opened file description.
pub struct SharedMapping {
    build: Box<dyn FnOnce(Placement) -> StarryResult<SharedMappingParts>>,
    file_access: Option<FileFlags>,
}

#[derive(Clone, Copy)]
struct Placement {
    start: VirtAddr,
    offset: usize,
    length: usize,
    page_size: usize,
    file_access: Option<FileFlags>,
}

pub(crate) struct SharedMappingParts {
    pub(crate) length: usize,
    pub(crate) flags: MappingFlags,
    pub(crate) backend: MappingOperation,
}

#[derive(Clone, Copy)]
pub(crate) enum OffsetMode {
    Bytes,
    Resolved,
}

impl SharedMapping {
    fn new(build: impl FnOnce(Placement) -> StarryResult<SharedMappingParts> + 'static) -> Self {
        Self {
            build: Box::new(build),
            file_access: None,
        }
    }

    pub(crate) fn with_file_access(mut self, flags: FileFlags) -> Self {
        self.file_access = Some(flags);
        self
    }

    pub(crate) fn file_access(&self) -> Option<FileFlags> {
        self.file_access
    }

    pub(crate) fn finish(
        self,
        start: VirtAddr,
        offset: usize,
        length: usize,
        page_size: usize,
    ) -> StarryResult<SharedMappingParts> {
        (self.build)(Placement {
            start,
            offset,
            length,
            page_size,
            file_access: self.file_access,
        })
    }

    /// Maps a linear register window or DMA allocation. Resolved addresses have
    /// had any offset selection applied by the producer.
    pub(crate) fn linear(
        range: PhysAddrRange,
        owner: Option<BackingOwner>,
        offset_mode: OffsetMode,
        uncached: bool,
    ) -> Self {
        Self::linear_with_cap(range, owner, offset_mode, uncached, device_map_len)
    }

    fn linear_with_cap(
        mut range: PhysAddrRange,
        owner: Option<BackingOwner>,
        offset_mode: OffsetMode,
        uncached: bool,
        cap: fn(usize, usize, usize) -> StarryResult<usize>,
    ) -> Self {
        Self::new(move |placement| {
            if matches!(offset_mode, OffsetMode::Bytes) {
                range.start = range
                    .start
                    .checked_add(placement.offset)
                    .ok_or(StarryError::InvalidInput)?;
            }
            if range.is_empty() {
                return Err(StarryError::InvalidInput);
            }
            let length = cap(placement.length, range.size(), placement.page_size)?;
            let backend = match owner {
                Some(owner) => {
                    MappingOperation::new_linear_anchored(placement.start, range.start, true, owner)
                }
                None => MappingOperation::new_linear(placement.start, range.start, true),
            };
            Ok(SharedMappingParts {
                length,
                flags: if uncached {
                    MappingFlags::UNCACHED
                } else {
                    MappingFlags::empty()
                },
                backend,
            })
        })
    }

    /// Maps an already resolved device range with a persistent permission ceiling.
    ///
    /// The ceiling is the intersection of what the device approves and what the
    /// opened file description allows. A `MAP_SHARED` device mapping may only
    /// gain write permission later when the fd itself was opened for writing;
    /// Linux `do_mmap()` grants `VM_MAYWRITE` on a shared file mapping only
    /// when `file->f_mode` carries `FMODE_WRITE`, so a read-only fd must not be
    /// able to reach a writable alias through `mprotect`. The ceiling is fixed
    /// here, while the fd is still known, because the VMA outlives the fd.
    ///
    /// An absent file access record is treated as not granting write, which
    /// keeps the mapping read-only instead of widening it.
    #[cfg(feature = "ivshmem")]
    pub(crate) fn restricted_device(
        range: PhysAddrRange,
        owner: BackingOwner,
        writable: bool,
        uncached: bool,
    ) -> Self {
        Self::new(move |placement| {
            if range.is_empty() {
                return Err(StarryError::InvalidInput);
            }
            let length = device_map_len(placement.length, range.size(), placement.page_size)?;
            let fd_allows_write = placement
                .file_access
                .is_some_and(|flags| flags.contains(FileFlags::WRITE));
            let backend = if writable && fd_allows_write {
                MappingOperation::new_linear_anchored_device_read_write(
                    placement.start,
                    range.start,
                    true,
                    owner,
                )
            } else {
                MappingOperation::new_linear_anchored_device_read_only(
                    placement.start,
                    range.start,
                    true,
                    owner,
                )
            };
            Ok(SharedMappingParts {
                length,
                flags: if uncached {
                    MappingFlags::UNCACHED
                } else {
                    MappingFlags::empty()
                },
                backend,
            })
        })
    }

    /// Exposes only complete initialized pages of a GEM allocation.
    #[cfg(feature = "rknpu")]
    pub(crate) fn complete_pages(
        range: PhysAddrRange,
        owner: Option<BackingOwner>,
        uncached: bool,
    ) -> Self {
        Self::linear_with_cap(
            range,
            owner,
            OffsetMode::Resolved,
            uncached,
            page_capped_device_map_len,
        )
    }

    /// Maps pages in the order requested by the opened file.
    pub(crate) fn pages(pages: Vec<PhysAddr>, owner: Option<BackingOwner>) -> Self {
        Self::new(move |placement| {
            let length = placement.length.min(pages.len() * PAGE_SIZE_4K);
            let backend = MappingOperation::new_shared(
                placement.start,
                Arc::new(SharedMemoryObject::borrowed(pages, PAGE_SIZE_4K, owner)?),
            );
            Ok(SharedMappingParts {
                length,
                flags: MappingFlags::empty(),
                backend,
            })
        })
    }

    /// Maps a block device's opened page-cache owner.
    pub(crate) fn cached(cache: CachedFile) -> Self {
        Self::new(move |placement| {
            let flags = placement.file_access.ok_or(StarryError::BadState)?;
            let backend =
                MappingOperation::new_file(placement.start, cache, flags, placement.offset, true)?;
            Ok(SharedMappingParts {
                length: placement.length,
                flags: MappingFlags::empty(),
                backend,
            })
        })
    }
}

/// Caps a device mapping at the last page intersecting the advertised range.
pub(crate) fn device_map_len(
    requested: usize,
    available: usize,
    page_size: usize,
) -> StarryResult<usize> {
    if !page_size.is_power_of_two() {
        return Err(StarryError::InvalidInput);
    }
    let rounded = available
        .checked_add(page_size - 1)
        .ok_or(StarryError::InvalidInput)?
        & !(page_size - 1);
    Ok(requested.min(rounded))
}

#[cfg(feature = "rknpu")]
pub(crate) fn page_capped_device_map_len(
    requested: usize,
    available: usize,
    page_size: usize,
) -> StarryResult<usize> {
    if !page_size.is_power_of_two() {
        return Err(StarryError::InvalidInput);
    }
    Ok(requested.min(available & !(page_size - 1)))
}

#[cfg(all(test, axtest, feature = "ivshmem"))]
mod tests {
    use super::*;

    /// Stands in for the ivshmem session that keeps the payload alive.
    struct PayloadOwner;

    /// Resolves one device window the way `sys_mmap` does, so the assertions
    /// observe the very backend `mprotect` later validates against.
    fn device_backend(device_writable: bool, file_access: Option<FileFlags>) -> MappingOperation {
        let range = PhysAddrRange::from_start_size(PhysAddr::from_usize(0x4000_0000), PAGE_SIZE_4K);
        let mapping =
            SharedMapping::restricted_device(range, Arc::new(PayloadOwner), device_writable, true);
        let mapping = match file_access {
            Some(flags) => mapping.with_file_access(flags),
            None => mapping,
        };
        mapping
            .finish(
                VirtAddr::from_usize(0x7000_0000),
                0,
                PAGE_SIZE_4K,
                PAGE_SIZE_4K,
            )
            .expect("the device range must resolve")
            .backend
    }

    /// A shared device mapping may never exceed what both the device and the
    /// opened file description approve, so `mprotect` cannot turn a read-only
    /// fd into a writable alias of the device payload.
    #[axtest::axtest]
    fn restricted_device_ceiling_intersects_device_and_fd_permissions() {
        // `sys_mmap` derives the envelope from the initial `PROT_*` value plus
        // the attributes the device requested.
        let initial = MappingFlags::READ | MappingFlags::USER | MappingFlags::UNCACHED;
        let writable_request =
            MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER | MappingFlags::UNCACHED;
        let executable_request = MappingFlags::READ
            | MappingFlags::EXECUTE
            | MappingFlags::USER
            | MappingFlags::UNCACHED;

        // The device approves a writable local payload, but a read-only fd
        // does not: the ceiling stays data-only and keeps the cache attribute.
        let read_only_fd = device_backend(true, Some(FileFlags::READ));
        let ceiling = read_only_fd.maximum_mapping_flags(initial);
        assert!(ceiling.contains(MappingFlags::READ | MappingFlags::USER | MappingFlags::UNCACHED));
        assert!(!ceiling.contains(MappingFlags::WRITE));
        assert!(!ceiling.contains(MappingFlags::EXECUTE));
        assert!(matches!(
            read_only_fd.check_mprotect_flags(writable_request),
            Err(StarryError::PermissionDenied)
        ));
        assert!(matches!(
            read_only_fd.check_mprotect_flags(executable_request),
            Err(StarryError::PermissionDenied)
        ));

        // The same window opened for writing keeps the upgrade that a
        // read-only initial mapping of a writable fd is allowed to take.
        let read_write_fd = device_backend(true, Some(FileFlags::READ | FileFlags::WRITE));
        let ceiling = read_write_fd.maximum_mapping_flags(initial);
        assert!(ceiling.contains(MappingFlags::WRITE | MappingFlags::UNCACHED));
        assert!(!ceiling.contains(MappingFlags::EXECUTE));
        assert!(read_write_fd.check_mprotect_flags(writable_request).is_ok());
        assert!(matches!(
            read_write_fd.check_mprotect_flags(executable_request),
            Err(StarryError::PermissionDenied)
        ));

        // The peer window stays read-only and non-executable however the fd
        // was opened.
        let peer = device_backend(false, Some(FileFlags::READ | FileFlags::WRITE));
        let ceiling = peer.maximum_mapping_flags(initial);
        assert!(!ceiling.contains(MappingFlags::WRITE));
        assert!(!ceiling.contains(MappingFlags::EXECUTE));
        assert!(matches!(
            peer.check_mprotect_flags(writable_request),
            Err(StarryError::PermissionDenied)
        ));

        // An absent fd access record must not widen the ceiling either.
        let unknown_fd = device_backend(true, None);
        assert!(
            !unknown_fd
                .maximum_mapping_flags(initial)
                .contains(MappingFlags::WRITE)
        );
        assert!(matches!(
            unknown_fd.check_mprotect_flags(writable_request),
            Err(StarryError::PermissionDenied)
        ));
    }
}
