use core::{io::BorrowedBuf, mem::MaybeUninit};

use super::*;
use crate::file::FileBackend;

#[test]
fn resident_cache_hit_needs_no_scratch_page_or_backing_read() {
    with_test_page_provider(true, |provider| {
        let backing = Arc::new(CacheTestFile::new(vec![0x5a; PAGE_SIZE]));
        let cached = reopen_cached_file(backing.clone());
        let mut warm = [0; 1];
        cached.read_at(&mut warm[..], 0).unwrap();
        let allocations = provider.alloc_count();
        let reads = backing.state.lock().unwrap().read_calls;

        let mut bytes = [MaybeUninit::uninit(); PAGE_SIZE];
        let mut dst = BorrowedBuf::from(&mut bytes[..]);
        let backend = FileBackend::Cached(cached);
        assert_eq!(backend.read_buf_at(dst.unfilled(), 0), Ok(PAGE_SIZE));
        assert_eq!(dst.filled(), &[0x5a; PAGE_SIZE]);
        assert_eq!(backing.state.lock().unwrap().read_calls, reads);
        assert_eq!(
            provider.alloc_count(),
            allocations,
            "a resident cache hit allocated an unnecessary intermediate page",
        );
    });
}

#[test]
fn resident_read_preserves_prefix_and_clips_cross_page_eof() {
    with_test_page_provider(true, |_| {
        let contents = (0..PAGE_SIZE + 19)
            .map(|index| index as u8)
            .collect::<Vec<_>>();
        let backing = Arc::new(CacheTestFile::new(contents.clone()));
        let cached = reopen_cached_file(backing);
        let offset = PAGE_SIZE - 7;
        let mut bytes = [MaybeUninit::uninit(); 48];
        let mut dst = BorrowedBuf::from(&mut bytes[..]);
        dst.unfilled().append(b"prefix");

        assert_eq!(cached.read_buf_at(dst.unfilled(), offset as u64), Ok(26));
        assert_eq!(&dst.filled()[..6], b"prefix");
        assert_eq!(&dst.filled()[6..], &contents[offset..]);
        assert_eq!(
            cached.read_buf_at(dst.unfilled(), contents.len() as u64),
            Ok(0)
        );
        assert_eq!(dst.len(), 32);
    });
}

#[test]
fn resident_read_crosses_multiple_pages_without_skipping_bytes() {
    with_test_page_provider(true, |_| {
        let contents = (0..PAGE_SIZE * 3 + 13)
            .map(|index| (index / 31) as u8)
            .collect::<Vec<_>>();
        let backing = Arc::new(CacheTestFile::new(contents.clone()));
        let cached = reopen_cached_file(backing);
        let mut bytes = vec![MaybeUninit::uninit(); PAGE_SIZE * 2 + 5];
        let mut dst = BorrowedBuf::from(bytes.as_mut_slice());
        assert_eq!(cached.read_buf_at(dst.unfilled(), 7), Ok(PAGE_SIZE * 2 + 5));
        assert_eq!(dst.filled(), &contents[7..PAGE_SIZE * 2 + 12]);
    });
}

#[test]
fn empty_and_eof_reads_do_not_allocate_or_touch_storage() {
    with_test_page_provider(true, |provider| {
        let backing = Arc::new(CacheTestFile::new(vec![0x5a; 8]));
        let cached = reopen_cached_file(backing.clone());
        let mut bytes = [MaybeUninit::uninit(); 8];
        let mut empty = BorrowedBuf::from(&mut bytes[..0]);
        assert_eq!(cached.read_buf_at(empty.unfilled(), 0), Ok(0));
        let mut dst = BorrowedBuf::from(&mut bytes[..]);
        assert_eq!(cached.read_buf_at(dst.unfilled(), 8), Ok(0));
        assert_eq!(cached.read_buf_at(dst.unfilled(), u64::MAX), Ok(0));
        let mut generic = [0; 8];
        assert_eq!(cached.read_at(&mut generic[..], 8), Ok(0));
        assert_eq!(provider.alloc_count(), 0);
        assert_eq!(backing.state.lock().unwrap().read_calls, 0);
        assert_eq!(dst.len(), 0);
    });
}

#[test]
fn resident_cache_hit_does_not_take_unrelated_io_owner() {
    with_test_page_provider(true, |_| {
        let backing = Arc::new(CacheTestFile::new(vec![0x5a; PAGE_SIZE]));
        let cached = reopen_cached_file(backing);
        let mut warm = [0; 1];
        cached.read_at(&mut warm[..], 0).unwrap();
        let io = cached.shared.io_lock.lock();
        let (sender, receiver) = std::sync::mpsc::channel();
        let reader_file = cached.clone();
        let reader = std::thread::spawn(move || {
            let mut bytes = [MaybeUninit::uninit(); 16];
            let mut dst = BorrowedBuf::from(&mut bytes[..]);
            let result = reader_file.read_buf_at(dst.unfilled(), 32);
            sender.send((result, dst.filled().to_vec())).unwrap();
        });
        let result = receiver.recv_timeout(Duration::from_secs(1));
        drop(io);
        reader.join().unwrap();
        let (result, bytes) = result.expect("resident hit waited for unrelated backing I/O");
        assert_eq!(result, Ok(16));
        assert_eq!(bytes, [0x5a; 16]);
    });
}

#[test]
fn backing_failure_leaves_cursor_prefix_and_no_new_cached_page() {
    with_test_page_provider(true, |provider| {
        let backing = Arc::new(CacheTestFile::new(vec![0x5a; PAGE_SIZE]));
        let cached = reopen_cached_file(backing.clone());
        backing.fail_next_read.store(true, Ordering::Release);
        let mut bytes = [MaybeUninit::uninit(); 16];
        let mut dst = BorrowedBuf::from(&mut bytes[..]);
        dst.unfilled().append(b"prefix");
        assert_eq!(cached.read_buf_at(dst.unfilled(), 0), Err(VfsError::Io));
        assert_eq!(dst.filled(), b"prefix");
        assert_eq!(provider.alloc_count(), 0);
        assert!(cached.shared.page_cache.lock().is_empty());
        assert!(cached.shared.io_lock_is_free_for_test());
    });
}

#[test]
fn direct_backend_cursor_handles_short_reads_and_eof_incrementally() {
    with_test_page_provider(true, |_| {
        let backing = Arc::new(CacheTestFile::new(b"contents".to_vec()));
        backing.state.lock().unwrap().max_read = 2;
        let cached = reopen_cached_file(backing.clone());
        let backend = FileBackend::Direct(cached.location().clone());
        let mut bytes = [MaybeUninit::uninit(); 20];
        let mut dst = BorrowedBuf::from(&mut bytes[..]);
        dst.unfilled().append(b"prefix");
        assert_eq!(backend.read_buf_at(dst.unfilled(), 1), Ok(7));
        assert_eq!(dst.filled(), b"prefixontents");
        assert_eq!(backing.state.lock().unwrap().read_calls, 5);
        assert_eq!(backend.read_buf_at(dst.unfilled(), 8), Ok(0));
        assert_eq!(dst.filled(), b"prefixontents");
        backing.fail_next_read.store(true, Ordering::Release);
        assert_eq!(backend.read_buf_at(dst.unfilled(), 0), Err(VfsError::Io));
        assert_eq!(dst.filled(), b"prefixontents");
    });
}

#[test]
fn short_user_writer_can_reenter_cache_without_locks_or_lost_bytes() {
    with_test_page_provider(true, |_| {
        let contents = (0..PAGE_SIZE + 23)
            .map(|index| index as u8)
            .collect::<Vec<_>>();
        let backing = Arc::new(CacheTestFile::new(contents.clone()));
        let cached = reopen_cached_file(backing);
        let mut writer = ReentrantWriter {
            cached: &cached,
            received: Vec::new(),
            capacity: contents.len(),
        };
        assert_eq!(cached.read_at(&mut writer, 0), Ok(contents.len()));
        assert_eq!(writer.received, contents);
    });
}

struct ReentrantWriter<'a> {
    cached: &'a CachedFile,
    received: Vec<u8>,
    capacity: usize,
}

impl Write for ReentrantWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> ax_io::Result<usize> {
        assert!(self.cached.shared.io_lock_is_free_for_test());
        assert!(self.cached.shared.page_cache_lock_is_free_for_test());
        assert!(self.cached.shared.endpoint_lock_is_free_for_test());
        let mut probe = [MaybeUninit::uninit(); 1];
        let mut dst = BorrowedBuf::from(&mut probe[..]);
        assert_eq!(self.cached.read_buf_at(dst.unfilled(), 0), Ok(1));
        let accepted = bytes.len().min(3);
        self.received.extend_from_slice(&bytes[..accepted]);
        Ok(accepted)
    }

    fn flush(&mut self) -> ax_io::Result<()> {
        Ok(())
    }
}

impl IoBufMut for ReentrantWriter<'_> {
    fn remaining_mut(&self) -> usize {
        self.capacity - self.received.len()
    }
}

#[test]
fn direct_read_flushes_only_overlapping_dirty_cache_pages() {
    with_test_page_provider(true, |_| {
        let backing = Arc::new(CacheTestFile::new(vec![0u8; PAGE_SIZE * 3]));
        let cached = reopen_cached_file(backing.clone());
        let page0 = vec![0x11u8; PAGE_SIZE];
        let page1 = vec![0x22u8; PAGE_SIZE];
        let page2 = vec![0x33u8; PAGE_SIZE];
        assert_eq!(cached.write_at(&page0[..], 0), Ok(PAGE_SIZE));
        assert_eq!(cached.write_at(&page1[..], PAGE_SIZE as u64), Ok(PAGE_SIZE));
        assert_eq!(
            cached.write_at(&page2[..], (PAGE_SIZE * 2) as u64),
            Ok(PAGE_SIZE)
        );
        assert_eq!(cached.dirty_pages_in_range(0, 3).unwrap(), vec![0, 1, 2]);

        let direct = FileBackend::new_direct(cached.location().clone());
        let mut bytes = vec![MaybeUninit::uninit(); PAGE_SIZE];
        let mut dst = BorrowedBuf::from(&mut bytes[..]);
        assert_eq!(
            direct.read_buf_at(dst.unfilled(), PAGE_SIZE as u64),
            Ok(PAGE_SIZE)
        );
        assert_eq!(dst.filled(), &page1[..]);

        // Only page 1 should have been flushed to backing; pages 0 and 2 remain dirty.
        assert_eq!(cached.dirty_pages_in_range(0, 3).unwrap(), vec![0, 2]);
        let write_calls_after_first = backing.state.lock().unwrap().write_calls;
        assert_eq!(write_calls_after_first, 1);

        // Second direct read on clean page 1 must not trigger any extra backing write.
        let mut bytes2 = vec![MaybeUninit::uninit(); PAGE_SIZE];
        let mut dst2 = BorrowedBuf::from(&mut bytes2[..]);
        assert_eq!(
            direct.read_buf_at(dst2.unfilled(), PAGE_SIZE as u64),
            Ok(PAGE_SIZE)
        );
        assert_eq!(dst2.filled(), &page1[..]);
        assert_eq!(
            backing.state.lock().unwrap().write_calls,
            write_calls_after_first
        );
    });
}

#[test]
fn direct_write_and_append_keep_cached_file_coherent() {
    with_test_page_provider(true, |_| {
        let backing = Arc::new(CacheTestFile::new(vec![0u8; PAGE_SIZE * 2]));
        let cached = reopen_cached_file(backing);

        // Warm cached pages via buffered read.
        let mut warm = vec![0u8; PAGE_SIZE * 2];
        assert_eq!(cached.read_at(&mut warm[..], 0), Ok(PAGE_SIZE * 2));
        assert!(cached.is_page_cached(0));
        assert!(cached.is_page_cached(1));

        // Direct overwrite of page 1 must invalidate cached page 1 so buffered reads observe it.
        let direct = FileBackend::new_direct(cached.location().clone());
        let new_page1 = vec![0x44u8; PAGE_SIZE];
        assert_eq!(
            direct.write_at(&new_page1[..], PAGE_SIZE as u64),
            Ok(PAGE_SIZE)
        );
        let mut read_back = vec![0u8; PAGE_SIZE];
        assert_eq!(
            cached.read_at(&mut read_back[..], PAGE_SIZE as u64),
            Ok(PAGE_SIZE)
        );
        assert_eq!(read_back, new_page1);

        // Direct append must extend CachedFile len and expose appended bytes.
        let tail = vec![0x55u8; PAGE_SIZE];
        assert_eq!(
            direct.append(&tail[..]),
            Ok((PAGE_SIZE, (PAGE_SIZE * 3) as u64))
        );
        assert_eq!(cached.len(), (PAGE_SIZE * 3) as u64);
        let mut tail_read = vec![0u8; PAGE_SIZE];
        assert_eq!(
            cached.read_at(&mut tail_read[..], (PAGE_SIZE * 2) as u64),
            Ok(PAGE_SIZE)
        );
        assert_eq!(tail_read, tail);
    });
}

#[test]
fn direct_set_len_and_sync_delegate_to_existing_cache() {
    with_test_page_provider(true, |_| {
        let backing = Arc::new(CacheTestFile::new(vec![0u8; PAGE_SIZE * 2]));
        let cached = reopen_cached_file(backing.clone());
        let payload = vec![0x66u8; PAGE_SIZE * 2];
        assert_eq!(cached.write_at(&payload[..], 0), Ok(PAGE_SIZE * 2));
        assert_eq!(cached.dirty_pages_in_range(0, 2).unwrap(), vec![0, 1]);

        let direct = FileBackend::new_direct(cached.location().clone());
        assert_eq!(direct.sync(false), Ok(()));
        assert!(cached.dirty_pages_in_range(0, 2).unwrap().is_empty());
        assert_eq!(
            &backing.state.lock().unwrap().physical_data[..PAGE_SIZE * 2],
            &payload[..]
        );

        assert_eq!(direct.set_len(PAGE_SIZE as u64), Ok(()));
        assert_eq!(cached.len(), PAGE_SIZE as u64);
        assert!(!cached.is_page_cached(1));
        assert_eq!(backing.state.lock().unwrap().logical_len, PAGE_SIZE);
    });
}

#[test]
fn direct_write_serializes_with_concurrent_buffered_write() {
    with_test_page_provider(true, |_| {
        let backing = Arc::new(CacheTestFile::new(vec![0x11u8; PAGE_SIZE]));
        let cached = reopen_cached_file(backing.clone());
        let direct = FileBackend::new_direct(cached.location().clone());

        let direct_in_io = Arc::new(AtomicBool::new(false));
        let buffered_attempting = Arc::new(AtomicBool::new(false));
        let buffered_completed = Arc::new(AtomicBool::new(false));

        {
            let direct_in_io = direct_in_io.clone();
            let buffered_attempting = buffered_attempting.clone();
            let buffered_completed = buffered_completed.clone();
            let cached_probe = cached.clone();
            *backing.before_write.lock().unwrap() = Some(Box::new(move || {
                assert!(cached_probe.shared.direct_io_lock.try_lock().is_none());
                direct_in_io.store(true, Ordering::Release);
                while !buffered_attempting.load(Ordering::Acquire) {
                    std::thread::yield_now();
                }
                for _ in 0..32 {
                    std::thread::yield_now();
                }
                assert!(
                    !buffered_completed.load(Ordering::Acquire),
                    "buffered write completed while direct write held direct_io_lock"
                );
                Ok(())
            }));
        }

        let direct_payload = vec![0xAAu8; PAGE_SIZE];
        let buffered_payload = vec![0xBBu8; PAGE_SIZE];
        std::thread::scope(|scope| {
            let buffered = scope.spawn(|| {
                while !direct_in_io.load(Ordering::Acquire) {
                    std::thread::yield_now();
                }
                buffered_attempting.store(true, Ordering::Release);
                assert_eq!(cached.write_at(&buffered_payload[..], 0), Ok(PAGE_SIZE));
                buffered_completed.store(true, Ordering::Release);
            });
            assert_eq!(direct.write_at(&direct_payload[..], 0), Ok(PAGE_SIZE));
            buffered.join().unwrap();
        });

        assert_eq!(cached.sync(false), Ok(()));
        assert_eq!(
            &backing.state.lock().unwrap().physical_data[..PAGE_SIZE],
            &buffered_payload[..]
        );
        let mut read_back = vec![0u8; PAGE_SIZE];
        assert_eq!(cached.read_at(&mut read_back[..], 0), Ok(PAGE_SIZE));
        assert_eq!(read_back, buffered_payload);
    });
}

#[test]
fn direct_read_serializes_with_concurrent_buffered_write() {
    with_test_page_provider(true, |_| {
        let backing = Arc::new(CacheTestFile::new(vec![0u8; PAGE_SIZE]));
        let cached = reopen_cached_file(backing.clone());
        let initial_dirty = vec![0x11u8; PAGE_SIZE];
        assert_eq!(cached.write_at(&initial_dirty[..], 0), Ok(PAGE_SIZE));

        let direct = FileBackend::new_direct(cached.location().clone());
        let direct_in_read = Arc::new(AtomicBool::new(false));
        let buffered_attempting = Arc::new(AtomicBool::new(false));
        let buffered_completed = Arc::new(AtomicBool::new(false));

        backing.set_read_observer(Some(Arc::new({
            let direct_in_read = direct_in_read.clone();
            let buffered_attempting = buffered_attempting.clone();
            let buffered_completed = buffered_completed.clone();
            let cached_probe = cached.clone();
            move || {
                assert!(cached_probe.shared.direct_io_lock.try_lock().is_none());
                direct_in_read.store(true, Ordering::Release);
                while !buffered_attempting.load(Ordering::Acquire) {
                    std::thread::yield_now();
                }
                for _ in 0..32 {
                    std::thread::yield_now();
                }
                assert!(
                    !buffered_completed.load(Ordering::Acquire),
                    "buffered write completed while direct read held direct_io_lock"
                );
            }
        })));

        let later_buffered = vec![0x22u8; PAGE_SIZE];
        std::thread::scope(|scope| {
            let buffered = scope.spawn(|| {
                while !direct_in_read.load(Ordering::Acquire) {
                    std::thread::yield_now();
                }
                buffered_attempting.store(true, Ordering::Release);
                assert_eq!(cached.write_at(&later_buffered[..], 0), Ok(PAGE_SIZE));
                buffered_completed.store(true, Ordering::Release);
            });
            let mut bytes = vec![MaybeUninit::uninit(); PAGE_SIZE];
            let mut dst = BorrowedBuf::from(&mut bytes[..]);
            assert_eq!(direct.read_buf_at(dst.unfilled(), 0), Ok(PAGE_SIZE));
            assert_eq!(dst.filled(), &initial_dirty[..]);
            buffered.join().unwrap();
        });

        backing.set_read_observer(None);
        let mut bytes2 = vec![MaybeUninit::uninit(); PAGE_SIZE];
        let mut dst2 = BorrowedBuf::from(&mut bytes2[..]);
        assert_eq!(direct.read_buf_at(dst2.unfilled(), 0), Ok(PAGE_SIZE));
        assert_eq!(dst2.filled(), &later_buffered[..]);
    });
}

#[test]
fn direct_write_falls_back_to_cached_when_pre_invalidation_is_busy() {
    with_test_page_provider(true, |_| {
        let backing = Arc::new(CacheTestFile::new(vec![0x11u8; PAGE_SIZE * 2]));
        let cached = reopen_cached_file(backing.clone());
        let pin = cached.pin_page_or_insert(0).unwrap();

        // Direct preparation must surface ResourceBusy when an overlapping page is pinned.
        {
            let guard = cached.begin_direct_write().unwrap();
            assert_eq!(
                cached.prepare_direct_write(&guard, 0, PAGE_SIZE),
                Err(VfsError::ResourceBusy)
            );
        }

        let direct = FileBackend::new_direct(cached.location().clone());
        let new_page0 = vec![0xDDu8; PAGE_SIZE];
        assert_eq!(direct.write_at(&new_page0[..], 0), Ok(PAGE_SIZE));
        assert_eq!(
            &backing.state.lock().unwrap().physical_data[..PAGE_SIZE],
            &new_page0[..]
        );
        let mut read_back = vec![0u8; PAGE_SIZE];
        assert_eq!(cached.read_at(&mut read_back[..], 0), Ok(PAGE_SIZE));
        assert_eq!(read_back, new_page0);
        drop(pin);

        // Mapping-endpoint busy eviction must also trigger the safe fallback.
        let endpoint = test_mapping_endpoint(|event| match event {
            CacheMappingEvent::Evict(_) => CacheMappingResult::Busy,
            CacheMappingEvent::WritebackProtect(_) => CacheMappingResult::Protected,
        });
        cached.install_mapping_endpoint(&endpoint).unwrap();
        let next_page0 = vec![0xCCu8; PAGE_SIZE];
        assert_eq!(direct.write_at(&next_page0[..], 0), Ok(PAGE_SIZE));
        assert_eq!(
            &backing.state.lock().unwrap().physical_data[..PAGE_SIZE],
            &next_page0[..]
        );
        assert_eq!(cached.read_at(&mut read_back[..], 0), Ok(PAGE_SIZE));
        assert_eq!(read_back, next_page0);
    });
}

#[test]
fn post_direct_write_invalidation_failure_refreshes_surviving_cache_pages() {
    with_test_page_provider(true, |_| {
        let backing = Arc::new(CacheTestFile::new(vec![0x11u8; PAGE_SIZE]));
        let cached = reopen_cached_file(backing.clone());
        let mut warm = vec![0u8; PAGE_SIZE];
        assert_eq!(cached.read_at(&mut warm[..], 0), Ok(PAGE_SIZE));
        assert!(cached.is_page_cached(0));

        let endpoint = test_mapping_endpoint(|event| match event {
            CacheMappingEvent::Evict(_) => CacheMappingResult::Failed,
            CacheMappingEvent::WritebackProtect(_) => CacheMappingResult::Protected,
        });
        cached.install_mapping_endpoint(&endpoint).unwrap();

        let updated = vec![0xEEu8; PAGE_SIZE];
        assert_eq!(cached.file.write_at(&updated[..], 0), Ok(PAGE_SIZE));
        {
            let guard = cached.begin_direct_write().unwrap();
            cached.finish_direct_write(&guard, 0, PAGE_SIZE);
        }

        let mut observed = vec![0u8; PAGE_SIZE];
        assert_eq!(cached.read_at(&mut observed[..], 0), Ok(PAGE_SIZE));
        assert_eq!(observed, updated);
    });
}

#[test]
fn direct_write_without_existing_owner_serializes_with_new_buffered_owner() {
    with_test_page_provider(true, |_| {
        let backing = Arc::new(CacheTestFile::new(vec![0x11u8; PAGE_SIZE]));
        let location = location_without_cache(backing.clone());
        assert!(CachedFile::lookup_existing(&location).is_none());
        let direct = FileBackend::new_direct(location.clone());

        let direct_in_io = Arc::new(AtomicBool::new(false));
        let buffered_attempting = Arc::new(AtomicBool::new(false));
        let buffered_completed = Arc::new(AtomicBool::new(false));
        {
            let direct_in_io = direct_in_io.clone();
            let buffered_attempting = buffered_attempting.clone();
            let buffered_completed = buffered_completed.clone();
            let probe_location = location.clone();
            *backing.before_write.lock().unwrap() = Some(Box::new(move || {
                // The Direct operation created (or joined) the shared owner
                // before touching backing, and still holds its gate.
                let owner = CachedFile::lookup_existing(&probe_location).unwrap();
                assert!(owner.shared.direct_io_lock.try_lock().is_none());
                direct_in_io.store(true, Ordering::Release);
                while !buffered_attempting.load(Ordering::Acquire) {
                    std::thread::yield_now();
                }
                for _ in 0..32 {
                    std::thread::yield_now();
                }
                assert!(
                    !buffered_completed.load(Ordering::Acquire),
                    "a late buffered owner wrote while the Direct write was in flight"
                );
                Ok(())
            }));
        }

        let direct_payload = vec![0xAAu8; PAGE_SIZE];
        let buffered_payload = vec![0xBBu8; PAGE_SIZE];
        std::thread::scope(|scope| {
            let buffered = scope.spawn(|| {
                while !direct_in_io.load(Ordering::Acquire) {
                    std::thread::yield_now();
                }
                let owner = CachedFile::get_or_create(location.clone()).unwrap();
                buffered_attempting.store(true, Ordering::Release);
                assert_eq!(owner.write_at(&buffered_payload[..], 0), Ok(PAGE_SIZE));
                buffered_completed.store(true, Ordering::Release);
            });
            assert_eq!(direct.write_at(&direct_payload[..], 0), Ok(PAGE_SIZE));
            buffered.join().unwrap();
        });

        let owner = CachedFile::lookup_existing(&location).unwrap();
        assert_eq!(owner.sync(false), Ok(()));
        assert_eq!(
            &backing.state.lock().unwrap().physical_data[..PAGE_SIZE],
            &buffered_payload[..]
        );
    });
}

#[test]
fn direct_read_without_existing_owner_sees_dirty_pages_of_a_late_owner() {
    with_test_page_provider(true, |_| {
        let backing = Arc::new(CacheTestFile::new(vec![0u8; PAGE_SIZE]));
        let location = location_without_cache(backing.clone());
        let direct = FileBackend::new_direct(location.clone());

        // A buffered owner created after the Direct handle was opened must be
        // visible to the Direct read (its dirty page is flushed first).
        let owner = CachedFile::get_or_create(location.clone()).unwrap();
        let payload = vec![0x5Cu8; PAGE_SIZE];
        assert_eq!(owner.write_at(&payload[..], 0), Ok(PAGE_SIZE));

        let mut bytes = vec![MaybeUninit::uninit(); PAGE_SIZE];
        let mut dst = BorrowedBuf::from(&mut bytes[..]);
        assert_eq!(direct.read_buf_at(dst.unfilled(), 0), Ok(PAGE_SIZE));
        assert_eq!(dst.filled(), &payload[..]);
    });
}

#[test]
fn direct_write_blocks_mapping_publication_until_it_finishes() {
    with_test_page_provider(true, |_| {
        let backing = Arc::new(CacheTestFile::new(vec![0x11u8; PAGE_SIZE]));
        let cached = reopen_cached_file(backing.clone());
        let direct = FileBackend::new_direct(cached.location().clone());

        let probe = cached.clone();
        *backing.before_write.lock().unwrap() = Some(Box::new(move || {
            // A MAP_SHARED fault must neither populate from the stale backing
            // nor dirty a page while the Direct write is in flight.
            assert_eq!(
                probe.pin_page_or_insert(0).err(),
                Some(VfsError::ResourceBusy)
            );
            assert_eq!(probe.mark_mmap_dirty_page(0), Err(VfsError::ResourceBusy));
            Ok(())
        }));

        let payload = vec![0xDDu8; PAGE_SIZE];
        assert_eq!(direct.write_at(&payload[..], 0), Ok(PAGE_SIZE));

        // After the Direct write the fault path observes the new bytes.
        let pin = cached.pin_page_or_insert(0).unwrap();
        drop(pin);
        assert_eq!(cached.mark_mmap_dirty_page(0), Ok(()));
        let mut read_back = vec![0u8; PAGE_SIZE];
        assert_eq!(cached.read_at(&mut read_back[..], 0), Ok(PAGE_SIZE));
        assert_eq!(read_back, payload);
    });
}

#[test]
fn direct_read_allows_reentrant_writer_to_write_same_cached_file() {
    with_test_page_provider(true, |_| {
        let initial: Vec<u8> = (0..PAGE_SIZE + 23).map(|i| (i & 0xff) as u8).collect();
        let backing = Arc::new(CacheTestFile::new(initial.clone()));
        let cached = reopen_cached_file(backing);
        let direct = FileBackend::new_direct(cached.location().clone());

        struct DirectReentrantWriter<'a> {
            cached: &'a CachedFile,
            offset: u64,
            received: Vec<u8>,
            capacity: usize,
            reentered: bool,
        }

        impl Write for DirectReentrantWriter<'_> {
            fn write(&mut self, bytes: &[u8]) -> ax_io::Result<usize> {
                assert!(self.cached.shared.direct_io_lock_is_free_for_test());
                if !self.reentered {
                    self.reentered = true;
                    assert_eq!(
                        self.cached
                            .write_at(&b"NEW!"[..], self.offset)
                            .map_err(|_| ()),
                        Ok(4)
                    );
                }
                let accepted = bytes.len().min(3);
                self.received.extend_from_slice(&bytes[..accepted]);
                Ok(accepted)
            }

            fn flush(&mut self) -> ax_io::Result<()> {
                Ok(())
            }
        }

        impl IoBufMut for DirectReentrantWriter<'_> {
            fn remaining_mut(&self) -> usize {
                self.capacity - self.received.len()
            }
        }

        let reentrant_offset = (PAGE_SIZE + 64) as u64;
        let mut writer = DirectReentrantWriter {
            cached: &cached,
            offset: reentrant_offset,
            received: Vec::new(),
            capacity: initial.len() + 32,
            reentered: false,
        };
        assert_eq!(direct.read_at(&mut writer, 0), Ok(initial.len()));
        assert!(writer.reentered);
        assert_eq!(writer.received, initial);

        let mut verify = [0u8; 4];
        assert_eq!(cached.read_at(&mut verify[..], reentrant_offset), Ok(4));
        assert_eq!(&verify, b"NEW!");

        // Also check Writer error semantics: 0 bytes written -> Err, partial -> Ok(partial).
        struct FailingWriter {
            fail_after: usize,
            received: Vec<u8>,
            capacity: usize,
        }

        impl Write for FailingWriter {
            fn write(&mut self, bytes: &[u8]) -> ax_io::Result<usize> {
                if self.received.len() >= self.fail_after {
                    return Err(ax_io::Error::InvalidInput);
                }
                let take = bytes.len().min(self.fail_after - self.received.len());
                self.received.extend_from_slice(&bytes[..take]);
                Ok(take)
            }

            fn flush(&mut self) -> ax_io::Result<()> {
                Ok(())
            }
        }

        impl IoBufMut for FailingWriter {
            fn remaining_mut(&self) -> usize {
                self.capacity - self.received.len()
            }
        }

        let mut fail_first = FailingWriter {
            fail_after: 0,
            received: Vec::new(),
            capacity: 16,
        };
        assert_eq!(
            direct.read_at(&mut fail_first, 0),
            Err(VfsError::InvalidInput)
        );

        let mut fail_partial = FailingWriter {
            fail_after: 5,
            received: Vec::new(),
            capacity: 16,
        };
        assert_eq!(direct.read_at(&mut fail_partial, 0), Ok(5));
        assert_eq!(fail_partial.received, &initial[..5]);
    });
}

#[test]
fn direct_backend_write_and_append_work_on_resident_memory_files() {
    with_test_page_provider(true, |_| {
        for fs in [crate::test_memory::tmpfs(), crate::test_memory::ramfs()] {
            let root = Mountpoint::new_root(&fs).root_location();
            let loc = root
                .create(
                    "resident_direct.bin",
                    axfs_ng_vfs::CreateSpec::Regular,
                    axfs_ng_vfs::CreateAttr::new(NodePermission::default(), 0, 0),
                )
                .unwrap();
            let direct = FileBackend::new_direct(loc.clone());
            let cached = FileBackend::new_cached(loc).unwrap();

            assert_eq!(direct.write_at(&b"hello-"[..], 0), Ok(6));
            assert_eq!(direct.append(&b"resident"[..]), Ok((8, 14)));
            assert_eq!(direct.len(), Ok(14));
            assert_eq!(cached.len(), Ok(14));

            let mut direct_buf = [0u8; 14];
            assert_eq!(direct.read_at(&mut direct_buf[..], 0), Ok(14));
            assert_eq!(&direct_buf, b"hello-resident");

            let mut cached_buf = [0u8; 14];
            assert_eq!(cached.read_at(&mut cached_buf[..], 0), Ok(14));
            assert_eq!(&cached_buf, b"hello-resident");
        }
    });
}

#[test]
fn direct_write_and_append_busy_fallback_commit_once_when_flush_fails() {
    with_test_page_provider(true, |_| {
        let initial_len = PAGE_SIZE - 16;
        let backing = Arc::new(CacheTestFile::new(vec![0x11u8; initial_len]));
        let cached = reopen_cached_file(backing.clone());
        let direct = FileBackend::new_direct(cached.location().clone());

        // Pin page 0 so both offset-0 overwrite and tail append inside page 0
        // take the busy fallback path.
        let pin = cached.pin_page_or_insert(0).unwrap();
        backing.fail_next_write();

        assert_eq!(direct.write_at(&b"fallback"[..], 0), Ok(8));
        let mut buf = [0u8; 8];
        assert_eq!(cached.read_at(&mut buf[..], 0), Ok(8));
        assert_eq!(&buf, b"fallback");
        assert!(!cached.dirty_pages_in_range(0, 1).unwrap().is_empty());
        backing.fail_next_write();
        assert_eq!(cached.sync(false), Err(VfsError::Io));
        // Clean page 0 while still pinned so prepare_direct_append reaches the
        // busy fallback instead of failing pre-write flush of the earlier dirty page.
        assert_eq!(cached.sync(false), Ok(()));

        let expected_end = (initial_len + 5) as u64;
        backing.fail_next_write();
        assert_eq!(direct.append(&b"-tail"[..]), Ok((5, expected_end)));
        assert_eq!(cached.len(), expected_end);
        let mut tail = [0u8; 5];
        assert_eq!(cached.read_at(&mut tail[..], initial_len as u64), Ok(5));
        assert_eq!(&tail, b"-tail");
        backing.fail_next_write();
        assert_eq!(cached.sync(false), Err(VfsError::Io));

        // Explicit sync flushes both fallback writes once without fault injection.
        drop(pin);
        assert_eq!(cached.sync(false), Ok(()));

        let physical = &backing.state.lock().unwrap().physical_data;
        assert_eq!(physical.len(), expected_end as usize);
        assert_eq!(&physical[..8], b"fallback");
        assert_eq!(&physical[initial_len..expected_end as usize], b"-tail");
    });
}
