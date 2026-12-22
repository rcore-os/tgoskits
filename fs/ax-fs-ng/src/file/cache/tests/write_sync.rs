//! Cached-file write synchronization transactions and shared cursor ordering.

use alloc::{boxed::Box, vec, vec::Vec};
use core::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use std::sync::{Mutex as StdMutex, mpsc};

use ax_io::{Seek, SeekFrom};
use axfs_ng_vfs::WritebackPolicy;

use super::*;
use crate::file::{File, FileBackend, FileFlags, WriteAppendMode, WriteOptions, WriteSyncMode};

type SyncHook = Box<dyn FnOnce() -> VfsResult<()> + Send>;

struct SyncBackingState {
    data: Vec<u8>,
    capacity: u64,
    set_len_calls: usize,
    sync_calls: Vec<bool>,
    policy: WritebackPolicy,
    fail_next_set_len: AtomicBool,
    fail_next_sync: AtomicBool,
    sync_hook: Option<SyncHook>,
}

struct SyncBacking {
    state: StdMutex<SyncBackingState>,
}

impl SyncBacking {
    fn new(initial: Vec<u8>, policy: WritebackPolicy) -> Self {
        Self {
            state: StdMutex::new(SyncBackingState {
                data: initial,
                capacity: u64::MAX,
                set_len_calls: 0,
                sync_calls: Vec::new(),
                policy,
                fail_next_set_len: AtomicBool::new(false),
                fail_next_sync: AtomicBool::new(false),
                sync_hook: None,
            }),
        }
    }

    fn sync_calls(&self) -> Vec<bool> {
        self.state.lock().unwrap().sync_calls.clone()
    }

    fn fail_next_set_len(&self) {
        self.state
            .lock()
            .unwrap()
            .fail_next_set_len
            .store(true, Ordering::Release);
    }

    fn fail_next_sync(&self) {
        self.state
            .lock()
            .unwrap()
            .fail_next_sync
            .store(true, Ordering::Release);
    }

    fn set_sync_hook(&self, hook: impl FnOnce() -> VfsResult<()> + Send + 'static) {
        self.state.lock().unwrap().sync_hook = Some(Box::new(hook));
    }

    fn bytes(&self) -> Vec<u8> {
        self.state.lock().unwrap().data.clone()
    }
}

impl NodeOps for SyncBacking {
    fn inode(&self) -> u64 {
        7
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
            size: state.data.len() as u64,
            block_size: PAGE_SIZE as u64,
            blocks: (state.data.len() as u64).div_ceil(512),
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

    fn sync(&self, data_only: bool) -> VfsResult<()> {
        let (hook, fail) = {
            let mut state = self.state.lock().unwrap();
            state.sync_calls.push(data_only);
            let hook = state.sync_hook.take();
            let fail = state.fail_next_sync.swap(false, Ordering::AcqRel);
            (hook, fail)
        };
        if let Some(hook) = hook {
            hook()?;
        }
        if fail {
            return Err(VfsError::Io);
        }
        Ok(())
    }

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }

    fn flags(&self) -> NodeFlags {
        NodeFlags::empty()
    }

    fn writeback_policy(&self) -> VfsResult<WritebackPolicy> {
        Ok(self.state.lock().unwrap().policy)
    }
}

impl RegularFileOps for SyncBacking {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        let state = self.state.lock().unwrap();
        let offset = usize::try_from(offset).map_err(|_| VfsError::InvalidInput)?;
        if offset >= state.data.len() {
            return Ok(0);
        }
        let count = (state.data.len() - offset).min(buf.len());
        buf[..count].copy_from_slice(&state.data[offset..offset + count]);
        Ok(count)
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
        let mut state = self.state.lock().unwrap();
        let offset = usize::try_from(offset).map_err(|_| VfsError::InvalidInput)?;
        let end = offset
            .checked_add(buf.len())
            .ok_or(VfsError::InvalidInput)?;
        if state.data.len() < end {
            state.data.resize(end, 0);
        }
        state.data[offset..end].copy_from_slice(buf);
        Ok(buf.len())
    }

    fn append(&self, buf: &[u8]) -> VfsResult<(usize, u64)> {
        let offset = self.state.lock().unwrap().data.len() as u64;
        let written = self.write_at(buf, offset)?;
        Ok((written, offset + written as u64))
    }

    fn set_len(&self, len: u64) -> VfsResult<()> {
        let mut state = self.state.lock().unwrap();
        state.set_len_calls += 1;
        if len > state.capacity {
            return Err(VfsError::StorageFull);
        }
        if state.fail_next_set_len.swap(false, Ordering::AcqRel) {
            return Err(VfsError::Io);
        }
        let len = usize::try_from(len).map_err(|_| VfsError::InvalidInput)?;
        state.data.resize(len, 0);
        Ok(())
    }
}

fn open_cached(backing: Arc<SyncBacking>) -> CachedFile {
    let filesystem = Filesystem::new(
        crate::filesystem_domain(),
        Arc::new(CacheTestFilesystem {
            domain: crate::filesystem_domain().clone(),
            name: "cache-write-sync-test",
            capabilities: FilesystemCapabilities::empty(),
        }),
    );
    let entry = DirEntry::new_file(FileNode::new(backing), Reference::root());
    let mountpoint = Mountpoint::new_root(&filesystem);
    CachedFile::get_or_create(Location::new(mountpoint, entry)).unwrap()
}

fn make_file(initial: Vec<u8>, policy: WritebackPolicy) -> (Arc<SyncBacking>, File) {
    let backing = Arc::new(SyncBacking::new(initial, policy));
    let cached = open_cached(backing.clone());
    let file = File::new(
        FileBackend::Cached(cached),
        FileFlags::READ | FileFlags::WRITE,
    );
    (backing, file)
}

fn write_options(append: WriteAppendMode, sync: WriteSyncMode) -> WriteOptions {
    WriteOptions { append, sync }
}

#[test]
fn cached_write_rejects_over_capacity_before_committing_any_page() {
    with_test_page_provider(true, |_| {
        let initial = vec![42; PAGE_SIZE];
        let backing = Arc::new(SyncBacking::new(initial.clone(), WritebackPolicy::empty()));
        backing.state.lock().unwrap().capacity = (2 * PAGE_SIZE) as u64;
        let cached = open_cached(backing.clone());
        let epoch = cached.mapping_epoch();

        assert_eq!(
            cached.write_at(&vec![1; 3 * PAGE_SIZE][..], 0),
            Err(VfsError::StorageFull)
        );
        assert_eq!(backing.state.lock().unwrap().set_len_calls, 1);
        assert_eq!(cached.len(), initial.len() as u64);
        assert_eq!(backing.bytes(), initial);
        assert_eq!(cached.mapping_epoch(), epoch);
        assert!(cached.shared.page_cache.lock().is_empty());
    });
}

#[test]
fn cached_write_at_data_and_full_sync_once() {
    for (sync, expected_data_only) in [(WriteSyncMode::Data, true), (WriteSyncMode::Full, false)] {
        with_test_page_provider(true, |_| {
            let (backing, file) = make_file(Vec::new(), WritebackPolicy::empty());
            assert_eq!(
                file.write_at_with_options(
                    &b"data"[..],
                    0,
                    write_options(WriteAppendMode::Disable, sync),
                ),
                Ok(4)
            );
            assert_eq!(backing.sync_calls(), vec![expected_data_only]);
        });
    }
}

#[test]
fn cached_synchronous_policy_flushes_once_for_every_sync_mode() {
    for sync in [
        WriteSyncMode::None,
        WriteSyncMode::Data,
        WriteSyncMode::Full,
    ] {
        with_test_page_provider(true, |_| {
            let (backing, file) = make_file(Vec::new(), WritebackPolicy::SYNCHRONOUS);
            assert_eq!(
                file.write_at_with_options(
                    &b"sync"[..],
                    0,
                    write_options(WriteAppendMode::Disable, sync),
                ),
                Ok(4)
            );
            assert_eq!(backing.sync_calls(), vec![false]);
        });
    }
}

#[test]
fn cached_empty_and_failed_writes_never_sync() {
    with_test_page_provider(true, |_| {
        let (backing, file) = make_file(Vec::new(), WritebackPolicy::empty());
        let options = write_options(WriteAppendMode::Disable, WriteSyncMode::Full);
        assert_eq!(file.write_at_with_options(&[][..], 0, options), Ok(0));
        backing.fail_next_set_len();
        assert_eq!(
            file.write_at_with_options(&b"fail"[..], 0, options),
            Err(VfsError::Io)
        );
        assert!(backing.sync_calls().is_empty());
    });
}

struct FaultingSource;

impl ax_io::IoBuf for FaultingSource {
    fn remaining(&self) -> usize {
        1
    }
}

impl ax_io::Read for FaultingSource {
    fn read(&mut self, _: &mut [u8]) -> ax_io::Result<usize> {
        Err(ax_io::Error::Io)
    }
}

#[test]
fn cached_write_failure_before_progress_preserves_extent() {
    for budget in [None, Some(0), Some(1)] {
        with_test_page_provider(true, |provider| {
            let (backing, file) = make_file(Vec::new(), WritebackPolicy::empty());
            let FileBackend::Cached(cached) = file.backend().unwrap() else {
                unreachable!()
            };
            let epoch = cached.mapping_epoch();
            let options = write_options(WriteAppendMode::Disable, WriteSyncMode::Full);
            if let Some(budget) = budget {
                provider.fail_after(budget);
                assert_eq!(
                    file.write_at_with_options(&b"x"[..], 0, options),
                    Err(VfsError::NoMemory)
                );
            } else {
                assert_eq!(
                    file.write_at_with_options(FaultingSource, 0, options),
                    Err(VfsError::Io)
                );
            }
            assert_eq!(cached.len(), 0);
            assert!(backing.bytes().is_empty());
            assert_eq!(cached.mapping_epoch(), epoch);
            assert!(backing.sync_calls().is_empty());
        });
    }
}

#[cfg(feature = "vfs")]
#[test]
fn cached_growth_keeps_the_target_resident_during_backing_resize() {
    with_test_page_provider(true, |provider| {
        let backing = Arc::new(CacheTestFile::new(b"a".to_vec()));
        let cached = reopen_cached_file(backing.clone());
        drop(cached.pin_page_or_insert(0).unwrap());
        *backing.before_set_len.lock().unwrap() = Some(Box::new(|| {
            page_cache_reclaim(1);
        }));
        provider.fail_after(1);
        assert_eq!(cached.write_at(&b"b"[..], 1), Ok(1));
        assert_eq!(cached.len(), 2);
        provider.fail_after(usize::MAX);
        let mut bytes = [0; 2];
        assert_eq!(cached.read_at(&mut bytes[..], 0), Ok(2));
        assert_eq!(&bytes, b"ab");
    });
}

#[test]
fn cached_partial_write_stops_at_last_allocated_page() {
    with_test_page_provider(true, |provider| {
        let (backing, file) = make_file(Vec::new(), WritebackPolicy::empty());
        let FileBackend::Cached(cached) = file.backend().unwrap() else {
            unreachable!()
        };
        provider.fail_after(2);
        let data = vec![42; PAGE_SIZE + 1];
        assert_eq!(file.write_at(data.as_slice(), 0), Ok(PAGE_SIZE));
        assert_eq!(cached.len(), PAGE_SIZE as u64);
        assert_eq!(backing.bytes().len(), PAGE_SIZE);
    });
}

#[test]
fn cached_failed_growth_preserves_partial_tail() {
    with_test_page_provider(true, |_| {
        let (backing, file) = make_file(b"a".to_vec(), WritebackPolicy::empty());
        let FileBackend::Cached(cached) = file.backend().unwrap() else {
            unreachable!()
        };
        let epoch = cached.mapping_epoch();
        let pin = cached.pin_page_or_insert(0).unwrap();
        cached.shared.page_cache.lock().get_mut(&0).unwrap().data()[1] = 42;
        backing.fail_next_set_len();
        assert_eq!(
            file.write_at_with_options(
                &b"x"[..],
                2,
                write_options(WriteAppendMode::Disable, WriteSyncMode::Full)
            ),
            Err(VfsError::Io)
        );
        assert_eq!(
            cached.shared.page_cache.lock().get_mut(&0).unwrap().data()[1],
            42
        );
        assert_eq!(cached.len(), 1);
        assert_eq!(backing.bytes(), b"a");
        assert_eq!(cached.mapping_epoch(), epoch);
        assert!(backing.sync_calls().is_empty());
        drop(pin);
    });
}

#[test]
fn cached_failed_sync_keeps_cursor_and_written_data() {
    with_test_page_provider(true, |_| {
        let (backing, file) = make_file(Vec::new(), WritebackPolicy::empty());
        assert_eq!((&file).seek(SeekFrom::Start(4)).unwrap(), 4);
        backing.fail_next_sync();
        let mut cursor = file.lock_cursor().unwrap();
        assert_eq!(
            cursor.write_with_options(
                &b"abcd"[..],
                write_options(WriteAppendMode::Disable, WriteSyncMode::Full),
            ),
            Err(ax_io::Error::Io)
        );
        drop(cursor);
        assert_eq!(file.position(), Some(4));
        let mut buf = [0u8; 4];
        assert_eq!(file.read_at(&mut buf[..], 4).unwrap(), 4);
        assert_eq!(&buf, b"abcd");
    });

    with_test_page_provider(true, |_| {
        let (backing, file) = make_file(b"seed".to_vec(), WritebackPolicy::empty());
        assert_eq!((&file).seek(SeekFrom::Start(2)).unwrap(), 2);
        backing.fail_next_sync();
        let mut cursor = file.lock_cursor().unwrap();
        assert_eq!(
            cursor.write_with_options(
                &b"app"[..],
                write_options(WriteAppendMode::Force, WriteSyncMode::Full),
            ),
            Err(ax_io::Error::Io)
        );
        drop(cursor);
        assert_eq!(file.position(), Some(2));
        let mut buf = [0u8; 3];
        assert_eq!(file.read_at(&mut buf[..], 4).unwrap(), 3);
        assert_eq!(&buf, b"app");
        assert_eq!(backing.bytes(), b"seedapp");
    });
}

#[test]
fn cached_positioned_write_never_moves_cursor_with_full_sync() {
    for append in [
        WriteAppendMode::Inherit,
        WriteAppendMode::Disable,
        WriteAppendMode::Force,
    ] {
        with_test_page_provider(true, |_| {
            let (backing, file) = make_file(Vec::new(), WritebackPolicy::empty());
            assert_eq!((&file).seek(SeekFrom::Start(5)).unwrap(), 5);
            assert_eq!(
                file.write_at_with_options(
                    &b"xyz"[..],
                    2,
                    write_options(append, WriteSyncMode::Full),
                ),
                Ok(3)
            );
            assert_eq!(file.position(), Some(5));
            assert_eq!(backing.sync_calls(), vec![false]);
            let expected_offset = if append == WriteAppendMode::Force {
                0
            } else {
                2
            };
            let mut contents = [0u8; 3];
            assert_eq!(file.read_at(&mut contents[..], expected_offset).unwrap(), 3);
            assert_eq!(&contents, b"xyz");
        });
    }
}

#[test]
fn cached_shared_cursor_orders_a_failed_sync_before_the_next_writer() {
    with_test_page_provider(true, |_| {
        let (backing, file) = make_file(vec![0u8; 8], WritebackPolicy::empty());
        let old_pos = 4u64;
        assert_eq!((&file).seek(SeekFrom::Start(old_pos)).unwrap(), old_pos);
        let file = Arc::new(file);

        let (ready_tx, ready_rx) = mpsc::channel();
        let (attempt_tx, attempt_rx) = mpsc::channel();
        let (entered_tx, entered_rx) = mpsc::channel();
        backing.set_sync_hook(move || {
            ready_tx.send(()).unwrap();
            attempt_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(entered_rx.try_recv().is_err());
            Err(VfsError::Io)
        });

        let (result_tx, result_rx) = mpsc::channel();
        let a_file = file.clone();
        let a_tx = result_tx.clone();
        std::thread::spawn(move || {
            let result = a_file.lock_cursor().unwrap().write_with_options(
                &b"aaaa"[..],
                write_options(WriteAppendMode::Disable, WriteSyncMode::Full),
            );
            drop(a_file);
            let _ = a_tx.send((0u8, result));
        });
        let b_file = file.clone();
        let b_tx = result_tx.clone();
        std::thread::spawn(move || {
            ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            crate::file::handle::tests::CURSOR_ATTEMPT.set(Some(attempt_tx));
            let result = {
                let mut cursor = b_file.lock_cursor().unwrap();
                let _ = entered_tx.send(());
                cursor.write_with_options(
                    &b"bb"[..],
                    write_options(WriteAppendMode::Disable, WriteSyncMode::None),
                )
            };
            drop(b_file);
            let _ = b_tx.send((1u8, result));
        });
        drop(result_tx);

        let (mut a_result, mut b_result) = (None, None);
        for _ in 0..2 {
            let (label, result) = result_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("writer thread result");
            if label == 0 {
                a_result = Some(result);
            } else {
                b_result = Some(result);
            }
        }
        let a_result = a_result.expect("A result");
        let b_result = b_result.expect("B result");

        assert_eq!(a_result, Err(ax_io::Error::Io));
        assert_eq!(b_result, Ok(2));
        assert_eq!(file.position(), Some(old_pos + 2));
        let mut bytes = [0u8; 4];
        assert_eq!(file.read_at(&mut bytes[..], old_pos).unwrap(), 4);
        assert_eq!(&bytes, b"bbaa");
    });
}
