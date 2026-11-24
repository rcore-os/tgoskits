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
    #[cfg(feature = "axivc-ivshmem")]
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
            let backend = if writable {
                MappingOperation::new_linear_anchored_device_read_write(
                    placement.start, range.start, true, owner,
                )
            } else {
                MappingOperation::new_linear_anchored_device_read_only(
                    placement.start, range.start, true, owner,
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
    pub(crate) fn complete_pages(range: PhysAddrRange, owner: Option<BackingOwner>) -> Self {
        Self::linear_with_cap(
            range,
            owner,
            OffsetMode::Resolved,
            false,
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
