//! Deterministic page-cache boundary tests that never allocate TiB-sized buffers.

use std::{collections::BTreeMap, sync::Mutex};

use super::*;

struct SparseBackingState {
    logical_len: u64,
    pages: BTreeMap<u64, [u8; PAGE_SIZE]>,
}

struct SparseBacking {
    state: Mutex<SparseBackingState>,
}

impl SparseBacking {
    fn new(logical_len: u64) -> Self {
        Self {
            state: Mutex::new(SparseBackingState {
                logical_len,
                pages: BTreeMap::new(),
            }),
        }
    }
}

impl NodeOps for SparseBacking {
    fn inode(&self) -> u64 {
        1
    }

    fn metadata(&self) -> VfsResult<Metadata> {
        let state = self.state.lock().unwrap();
        Ok(Metadata {
            device: 1,
            inode: self.inode(),
            nlink: 1,
            mode: NodePermission::default(),
            node_type: NodeType::RegularFile,
            uid: 0,
            gid: 0,
            size: state.logical_len,
            block_size: PAGE_SIZE as u64,
            blocks: state.pages.len() as u64 * (PAGE_SIZE as u64 / 512),
            rdev: DeviceId::default(),
            atime: Duration::ZERO,
            mtime: Duration::ZERO,
            ctime: Duration::ZERO,
        })
    }

    fn update_metadata(&self, _update: MetadataUpdate) -> VfsResult<()> {
        Ok(())
    }

    fn filesystem(&self) -> &dyn FilesystemOps {
        cache_test_filesystem()
    }

    fn sync(&self, _data_only: bool) -> VfsResult<()> {
        Ok(())
    }

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }

    fn flags(&self) -> NodeFlags {
        NodeFlags::empty()
    }
}

impl RegularFileOps for SparseBacking {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        let state = self.state.lock().unwrap();
        if offset >= state.logical_len {
            return Ok(0);
        }
        let read_len = (state.logical_len - offset).min(buf.len() as u64) as usize;
        buf[..read_len].fill(0);
        let mut filled = 0;
        while filled < read_len {
            let position = offset + filled as u64;
            let page_index = position / PAGE_SIZE as u64;
            let page_offset = (position % PAGE_SIZE as u64) as usize;
            let chunk = (PAGE_SIZE - page_offset).min(read_len - filled);
            if let Some(page) = state.pages.get(&page_index) {
                buf[filled..filled + chunk]
                    .copy_from_slice(&page[page_offset..page_offset + chunk]);
            }
            filled += chunk;
        }
        Ok(read_len)
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or(VfsError::InvalidInput)?;
        let mut state = self.state.lock().unwrap();
        let mut written = 0;
        while written < buf.len() {
            let position = offset + written as u64;
            let page_index = position / PAGE_SIZE as u64;
            let page_offset = (position % PAGE_SIZE as u64) as usize;
            let chunk = (PAGE_SIZE - page_offset).min(buf.len() - written);
            let page = state.pages.entry(page_index).or_insert([0; PAGE_SIZE]);
            page[page_offset..page_offset + chunk].copy_from_slice(&buf[written..written + chunk]);
            written += chunk;
        }
        state.logical_len = state.logical_len.max(end);
        Ok(buf.len())
    }

    fn append(&self, buf: &[u8]) -> VfsResult<(usize, u64)> {
        let offset = self.state.lock().unwrap().logical_len;
        let written = self.write_at(buf, offset)?;
        Ok((written, offset + written as u64))
    }

    fn set_len(&self, len: u64) -> VfsResult<()> {
        let mut state = self.state.lock().unwrap();
        let keep_pages = len.div_ceil(PAGE_SIZE as u64);
        state.pages.retain(|&index, _| index < keep_pages);
        let tail = (len % PAGE_SIZE as u64) as usize;
        if tail != 0 {
            let last_page = len / PAGE_SIZE as u64;
            if let Some(page) = state.pages.get_mut(&last_page) {
                page[tail..].fill(0);
            }
        }
        state.logical_len = len;
        Ok(())
    }

    fn operate_range(
        &self,
        _offset: u64,
        _len: u64,
        _operation: FileRangeOperation,
    ) -> VfsResult<()> {
        Ok(())
    }
}

fn sparse_location(initial_len: u64) -> Location {
    let backing = Arc::new(SparseBacking::new(initial_len));
    let filesystem = Filesystem::new(
        crate::filesystem_domain(),
        Arc::new(CacheTestFilesystem {
            domain: crate::filesystem_domain().clone(),
            name: "cache-len-limit-test",
            capabilities: FilesystemCapabilities::empty(),
        }),
    );
    let entry = DirEntry::new_file(FileNode::new(backing), Reference::root());
    let mountpoint = Mountpoint::new_root(&filesystem);
    Location::new(mountpoint, entry)
}

fn open_sparse(initial_len: u64) -> CachedFile {
    CachedFile::get_or_create(sparse_location(initial_len)).unwrap()
}

#[test]
fn highest_page_write_and_read_round_trips() {
    with_test_page_provider(true, |_| {
        let cached = open_sparse(0);
        let offset = MAX_CACHED_FILE_LEN - PAGE_SIZE as u64;
        let payload = b"top-page";
        assert_eq!(
            cached.write_at(payload.as_slice(), offset),
            Ok(payload.len())
        );
        assert_eq!(cached.len(), offset + payload.len() as u64);
        // The write must land on the highest addressable page, not wrap to 0.
        assert!(!cached.is_page_cached(0));
        assert!(cached.is_page_cached(PageIndex::MAX));
        assert_eq!(
            cached
                .dirty_pages_in_range(u32::MAX, MAX_CACHED_FILE_PAGES)
                .unwrap(),
            [u32::MAX]
        );
        cached.writeback_pages(&[u32::MAX]).unwrap();
        assert_eq!(
            cached.invalidate_clean_pages(u32::MAX, MAX_CACHED_FILE_PAGES),
            Ok(1)
        );
        assert_eq!(
            cached.dirty_pages_in_range(0, MAX_CACHED_FILE_PAGES + 1),
            Err(VfsError::InvalidInput)
        );
        let mut read = [0xff; 8];
        assert_eq!(
            cached.read_at(&mut read[..], offset).unwrap(),
            payload.len()
        );
        assert_eq!(&read, payload);
    });
}

#[test]
fn write_across_limit_short_writes_exactly() {
    with_test_page_provider(true, |_| {
        let cached = open_sparse(0);
        let offset = MAX_CACHED_FILE_LEN - 2;
        assert_eq!(cached.write_at(b"abcde".as_slice(), offset), Ok(2));
        assert_eq!(cached.len(), MAX_CACHED_FILE_LEN);
        let mut read = [0xff; 2];
        assert_eq!(cached.read_at(&mut read[..], offset).unwrap(), 2);
        assert_eq!(&read, b"ab");
    });
}

#[test]
fn write_beyond_limit_rejects_without_changing_state() {
    with_test_page_provider(true, |_| {
        let cached = open_sparse(0);
        assert_eq!(cached.write_at(&b"seed"[..], 0), Ok(4));
        let len = cached.len();
        let epoch = cached.mapping_epoch();
        let pages = cached.cached_pages_in(0, MAX_CACHED_FILE_PAGES).unwrap();
        let mut original = [0xff; 4];
        assert_eq!(cached.read_at(&mut original[..], 0).unwrap(), 4);
        assert_eq!(&original, b"seed");

        for offset in [
            MAX_CACHED_FILE_LEN,
            MAX_CACHED_FILE_LEN + PAGE_SIZE as u64,
            u64::MAX,
        ] {
            assert_eq!(
                cached.write_at(&b"x"[..], offset),
                Err(VfsError::FileTooLarge),
                "non-empty write at {offset} must be rejected"
            );
        }

        assert_eq!(cached.len(), len);
        assert_eq!(cached.mapping_epoch(), epoch);
        assert_eq!(
            cached.cached_pages_in(0, MAX_CACHED_FILE_PAGES).unwrap(),
            pages
        );
        let mut after = [0xff; 4];
        assert_eq!(cached.read_at(&mut after[..], 0).unwrap(), 4);
        assert_eq!(&after, b"seed");
    });
}

#[test]
fn append_at_limit_rejects_without_changing_state() {
    with_test_page_provider(true, |_| {
        let cached = open_sparse(0);
        cached.set_len(MAX_CACHED_FILE_LEN).unwrap();
        let epoch = cached.mapping_epoch();
        assert_eq!(cached.append(&b"x"[..]), Err(VfsError::FileTooLarge));
        assert_eq!(cached.len(), MAX_CACHED_FILE_LEN);
        assert_eq!(cached.mapping_epoch(), epoch);
    });
}

#[test]
fn set_len_respects_the_limit() {
    with_test_page_provider(true, |_| {
        let cached = open_sparse(0);
        cached.set_len(MAX_CACHED_FILE_LEN).unwrap();
        assert_eq!(cached.len(), MAX_CACHED_FILE_LEN);
        let epoch = cached.mapping_epoch();
        assert_eq!(
            cached.set_len(MAX_CACHED_FILE_LEN + 1),
            Err(VfsError::FileTooLarge)
        );
        assert_eq!(cached.len(), MAX_CACHED_FILE_LEN);
        assert_eq!(cached.mapping_epoch(), epoch);
    });
}

#[test]
fn read_beyond_limit_returns_zero() {
    with_test_page_provider(true, |_| {
        let cached = open_sparse(PAGE_SIZE as u64);
        let mut buf = [0; 8];
        for offset in [
            MAX_CACHED_FILE_LEN,
            MAX_CACHED_FILE_LEN + PAGE_SIZE as u64,
            u64::MAX,
        ] {
            assert_eq!(cached.read_at(&mut buf[..], offset).unwrap(), 0);
        }
    });
}

#[test]
fn keep_size_range_operations_beyond_eof_are_noops() {
    with_test_page_provider(true, |_| {
        let cached = open_sparse(PAGE_SIZE as u64);
        let len = cached.len();
        for operation in [
            FileRangeOperation::PunchHole,
            FileRangeOperation::ZeroRange(PreallocationMode::KeepSize),
        ] {
            cached
                .operate_range((PAGE_SIZE * 2) as u64, PAGE_SIZE as u64, operation)
                .unwrap();
        }
        assert_eq!(cached.len(), len);
    });
}

#[test]
fn extending_range_operations_reject_past_the_limit() {
    with_test_page_provider(true, |_| {
        let cached = open_sparse(0);
        let offset = MAX_CACHED_FILE_LEN - 10;
        assert_eq!(
            cached.operate_range(
                offset,
                100,
                FileRangeOperation::ZeroRange(PreallocationMode::ExtendSize),
            ),
            Err(VfsError::FileTooLarge)
        );
        assert_eq!(
            cached.preallocate(offset, 100, PreallocationMode::ExtendSize),
            Err(VfsError::FileTooLarge)
        );
        assert_eq!(cached.len(), 0);
    });
}

#[test]
fn get_or_create_rejects_initial_len_past_the_limit() {
    with_test_page_provider(true, |_| {
        assert_eq!(
            CachedFile::get_or_create(sparse_location(MAX_CACHED_FILE_LEN + 1)).err(),
            Some(VfsError::FileTooLarge)
        );
    });
}

#[test]
fn mapping_page_boundaries_do_not_overflow() {
    with_test_page_provider(true, |_| {
        let cached = open_sparse(PAGE_SIZE as u64);
        // `end` for the highest page is exactly MAX_CACHED_FILE_LEN, which is
        // beyond the observed length, so no pin is produced and nothing wraps.
        assert!(matches!(cached.pin_read_page(PageIndex::MAX), Ok(None)));
        let backing = cached.pin_page_or_insert(0).unwrap().backing();
        assert_eq!(
            cached.with_current_read_backing::<(), VfsError>(
                PageIndex::MAX,
                cached.mapping_epoch(),
                &backing,
                || Ok(()),
            ),
            Ok(None)
        );
    });
}

#[test]
fn insert_range_past_limit_rejects_without_changing_state() {
    with_test_page_provider(true, |_| {
        let cached = open_sparse(0);
        cached.set_len(MAX_CACHED_FILE_LEN).unwrap();
        let len = cached.len();
        let epoch = cached.mapping_epoch();
        assert_eq!(
            cached.operate_range(0, PAGE_SIZE as u64, FileRangeOperation::InsertRange),
            Err(VfsError::FileTooLarge)
        );
        assert_eq!(cached.len(), len);
        assert_eq!(cached.mapping_epoch(), epoch);
    });
}

#[test]
fn append_short_writes_exactly_at_limit_then_rejects_growth() {
    with_test_page_provider(true, |_| {
        let cached = open_sparse(MAX_CACHED_FILE_LEN - 2);
        assert_eq!(cached.append(&b"abcde"[..]), Ok((2, MAX_CACHED_FILE_LEN)));
        assert_eq!(cached.len(), MAX_CACHED_FILE_LEN);
        let epoch = cached.mapping_epoch();
        assert_eq!(cached.append(&b"z"[..]), Err(VfsError::FileTooLarge));
        assert_eq!(cached.len(), MAX_CACHED_FILE_LEN);
        assert_eq!(cached.mapping_epoch(), epoch);
    });
}
