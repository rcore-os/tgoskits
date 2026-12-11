use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::any::Any;

use ax_alloc::PageSegment;
use ax_fs_ng::vfs::{CachedFile, FileFlags};
use ax_memory_addr::{MemoryAddr, PAGE_SIZE_4K, PhysAddr, PhysAddrRange, VirtAddr};
use ax_mm::SharedBuffer;
use ax_runtime::hal::paging::MappingFlags;
use dma_api::CpuMemoryType;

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

    /// Maps a window of a write-back shared buffer whose pages `ax_mm` owns.
    ///
    /// The owner, not the caller, says where the bytes live, how far a window
    /// may reach and which cache attributes every alias of them carries, so this
    /// plan takes neither a physical address nor a cache flag. It reads the
    /// page-aligned mapping length and the one contiguous run from the buffer,
    /// and refuses a window that is not a whole page range of that run instead
    /// of mapping padding beyond the backing. The placement's offset selects the
    /// byte offset inside that run, so a non-zero `mmap` offset maps the
    /// corresponding part of the buffer rather than its beginning.
    ///
    /// Only write-back storage is accepted, and it is mapped cacheable, which is
    /// the single combination a native scanout has proven. Mapping a
    /// non-cacheable run with any other attribute would describe bytes the owner
    /// does not hold, so such a buffer is refused instead of being retyped or
    /// given a cacheable alias this path never validated.
    ///
    /// The buffer also becomes the mapping's lifetime anchor: it stays alive
    /// through every VMA fragment, each installed page-table entry and the
    /// retirement of those entries, so closing the device or dropping the open
    /// file description cannot release pages that a process still reaches.
    pub(crate) fn write_back_buffer(buffer: Arc<SharedBuffer>) -> Self {
        Self::new(move |placement| {
            // Several allocator blocks cannot be described by one linear window.
            // Refuse them rather than map the runs as if they were adjacent.
            let segment = buffer
                .contiguous_segment()
                .ok_or(StarryError::InvalidInput)?;
            let (start_paddr, length) = write_back_window(
                segment,
                buffer.mapped_len(),
                buffer.cpu_memory_type(),
                placement.offset,
                placement.length,
                placement.page_size,
            )?;
            let backend =
                MappingOperation::new_linear_anchored(placement.start, start_paddr, true, buffer);
            Ok(SharedMappingParts {
                length,
                flags: MappingFlags::empty(),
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

/// Validates a window of a write-back page owner.
///
/// Returns the physical start and the byte length of the checked window. The
/// owner supplies the one contiguous run and the whole-page mapping length;
/// nothing here widens either of them, so a window can neither leave the run,
/// reach padding beyond the backing, nor start at a frame the page table cannot
/// install.
fn write_back_window(
    segment: PageSegment,
    extent: usize,
    memory_type: CpuMemoryType,
    offset: usize,
    length: usize,
    page_size: usize,
) -> StarryResult<(PhysAddr, usize)> {
    // This backend materializes base pages only, so a larger placement
    // granularity cannot be honored even when the owner's extent is aligned for
    // it. Rejecting it also keeps the remainders below from dividing by zero.
    if page_size != PAGE_SIZE_4K {
        return Err(StarryError::InvalidInput);
    }
    // Only write-back storage is proven for a cacheable user alias here. A
    // non-cacheable run is neither remapped nor aliased by this path.
    if memory_type != CpuMemoryType::WriteBack {
        return Err(StarryError::OperationNotSupported);
    }
    // The owner keeps a logical length and a whole-page mapping length, and only
    // the latter may reach a page table. The contiguous run has to describe
    // exactly that range, or the two views of the storage disagree and neither
    // can be mapped as a checked window.
    if segment.page_count.get().checked_mul(PAGE_SIZE_4K) != Some(extent) {
        return Err(StarryError::BadState);
    }
    // `sys_mmap` aligned both values already, but a window is only meaningful as
    // whole pages. The extent is a whole number of those pages once the run and
    // the mapped length agree above, so only the window itself is left to check.
    if !offset.is_multiple_of(page_size)
        || !length.is_multiple_of(page_size) {
        return Err(StarryError::InvalidInput);
    }
    let end = offset.checked_add(length).ok_or(StarryError::InvalidInput)?;
    if end > extent {
        return Err(StarryError::InvalidInput);
    }
    let start_paddr = segment
        .physical_start
        .checked_add(offset)
        .ok_or(StarryError::InvalidInput)?;
    // The run start and the offset are each page aligned, but only their sum
    // being aligned makes the window start a page boundary.
    if !start_paddr.is_aligned(page_size) {
        return Err(StarryError::InvalidInput);
    }
    Ok((start_paddr, length))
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

#[cfg(all(test, not(axtest)))]
mod write_back_window_tests {
    use ax_memory_addr::PAGE_SIZE_2M;

    use super::*;

    /// Physical base of the synthetic owner run.
    const PHYS: usize = 0x4000_0000;

    fn run(page_count: usize) -> PageSegment {
        PageSegment {
            physical_start: PhysAddr::from_usize(PHYS),
            virtual_start: VirtAddr::from_usize(0xFFFF_0000_4000_0000),
            page_count: core::num::NonZeroUsize::new(page_count).expect("a test run holds pages"),
        }
    }

    /// A non-zero `mmap` offset is a byte offset inside the owner: the window
    /// keeps its length and moves the physical start by exactly that offset.
    #[test]
    fn sub_window_starts_at_the_requested_offset() {
        let extent = 4 * PAGE_SIZE_4K;
        let (start, length) = write_back_window(
            run(4),
            extent,
            CpuMemoryType::WriteBack,
            PAGE_SIZE_4K,
            2 * PAGE_SIZE_4K,
            PAGE_SIZE_4K,
        )
        .expect("an in-range page window must be accepted");
        assert_eq!(start.as_usize(), PHYS + PAGE_SIZE_4K);
        assert_eq!(length, 2 * PAGE_SIZE_4K);

        // The window that ends on the owner's last byte is still inside it.
        let (start, length) = write_back_window(
            run(4),
            extent,
            CpuMemoryType::WriteBack,
            3 * PAGE_SIZE_4K,
            PAGE_SIZE_4K,
            PAGE_SIZE_4K,
        )
        .expect("the last page of the owner must stay mappable");
        assert_eq!(start.as_usize(), PHYS + 3 * PAGE_SIZE_4K);
        assert_eq!(length, PAGE_SIZE_4K);
    }

    /// A window that leaves the owner, is not made of whole pages, starts on a
    /// frame the page table cannot install, or asks for a granularity this
    /// backend cannot materialize is refused instead of clipped or rounded.
    #[test]
    fn out_of_range_or_unaligned_windows_are_refused() {
        let extent = 4 * PAGE_SIZE_4K;
        let reject = |offset, length, page_size| {
            write_back_window(
                run(4),
                extent,
                CpuMemoryType::WriteBack,
                offset,
                length,
                page_size,
            )
        };
        let invalid = |result: StarryResult<(PhysAddr, usize)>| {
            matches!(result, Err(StarryError::InvalidInput))
        };

        // Past the owner's last page.
        assert!(invalid(reject(2 * PAGE_SIZE_4K, 3 * PAGE_SIZE_4K, PAGE_SIZE_4K)));
        // Not whole pages, on either end of the window.
        assert!(invalid(reject(PAGE_SIZE_4K + 1, PAGE_SIZE_4K, PAGE_SIZE_4K)));
        assert!(invalid(reject(0, PAGE_SIZE_4K + 1, PAGE_SIZE_4K)));
        // An end that overflows instead of wrapping back into range.
        assert!(invalid(reject(usize::MAX, PAGE_SIZE_4K, PAGE_SIZE_4K)));
        // A zero or larger-than-base granularity, and an extent that is not a
        // whole number of base pages.
        assert!(invalid(reject(0, PAGE_SIZE_4K, 0)));
        assert!(invalid(reject(0, PAGE_SIZE_2M, PAGE_SIZE_2M)));
        // A run that does not start on a base page.
        let unaligned = PageSegment {
            physical_start: PhysAddr::from_usize(PHYS + 1),
            ..run(4)
        };
        assert!(invalid(write_back_window(
            unaligned,
            extent,
            CpuMemoryType::WriteBack,
            0,
            PAGE_SIZE_4K,
            PAGE_SIZE_4K
        )));
        // A run descriptor that disagrees with the owner's mapped length.
        assert!(matches!(
            write_back_window(
                run(3),
                extent,
                CpuMemoryType::WriteBack,
                0,
                PAGE_SIZE_4K,
                PAGE_SIZE_4K
            ),
            Err(StarryError::BadState)
        ));
    }

    /// Only write-back storage becomes a cacheable alias here. A non-cacheable
    /// owner is refused rather than retyped or given a cacheable user mapping.
    #[test]
    fn non_cacheable_owner_is_refused() {
        assert!(matches!(
            write_back_window(
                run(4),
                4 * PAGE_SIZE_4K,
                CpuMemoryType::NonCacheable,
                0,
                PAGE_SIZE_4K,
                PAGE_SIZE_4K
            ),
            Err(StarryError::OperationNotSupported)
        ));
    }
}
