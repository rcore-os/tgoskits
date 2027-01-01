//! Backend-owned EOF sanitation and cache publication.

use core::{
    pin::pin,
    task::{Context, Poll, Waker},
};

use super::*;

#[test]
fn backend_resize_never_writes_a_tail_before_commit_or_fills_a_hole() {
    with_test_page_provider(true, |_| {
        let backing = Arc::new(CacheTestFile::new(vec![0xa5; PAGE_SIZE]));
        backing.resize_zeroes_tail.store(true, Ordering::Release);
        let cached = reopen_cached_file(backing.clone());
        backing.fail_next_set_len();
        assert_eq!(cached.set_len(17), Err(VfsError::Io));
        assert_eq!(cached.len(), PAGE_SIZE as u64);
        assert_eq!(
            backing.state.lock().unwrap().physical_data,
            vec![0xa5; PAGE_SIZE]
        );

        cached.set_len(17).unwrap();
        let mut cx = Context::from_waker(Waker::noop());
        let end = 16 * PAGE_SIZE as u64;
        let mut grow = pin!(cached.set_len_async(end));
        assert!(grow.as_mut().poll(&mut cx).is_pending());
        assert_eq!(grow.as_mut().poll(&mut cx), Poll::Ready(Ok(())));
        assert_eq!(cached.len(), end);
        cached.sync(false).unwrap();
        let state = backing.state.lock().unwrap();
        assert_eq!((state.read_calls, state.write_calls), (0, 0));
    });
}

#[test]
fn cancelled_backend_shrink_preserves_only_the_dirty_prefix_on_regrowth() {
    with_test_page_provider(true, |_| {
        let backing = Arc::new(CacheTestFile::new(vec![1; PAGE_SIZE]));
        backing.resize_zeroes_tail.store(true, Ordering::Release);
        let cached = reopen_cached_file(backing.clone());
        cached.write_at(&[2; PAGE_SIZE][..], 0).unwrap();
        {
            let mut cx = Context::from_waker(Waker::noop());
            assert!(pin!(cached.set_len_async(17)).poll(&mut cx).is_pending());
        }
        cached.set_len(PAGE_SIZE as u64).unwrap();
        assert_eq!(cached.dirty_pages_in_range(0, 1).unwrap(), vec![0]);
        assert_eq!(backing.state.lock().unwrap().write_calls, 0);
        cached.sync(false).unwrap();
        {
            let state = backing.state.lock().unwrap();
            assert_eq!(state.physical_data.len(), PAGE_SIZE);
            assert_eq!(&state.physical_data[..17], &[2; 17]);
            assert!(state.physical_data[17..].iter().all(|&b| b == 0));
        }
        cached.set_len(9).unwrap();
        cached.set_len(PAGE_SIZE as u64).unwrap();
        assert!(cached.dirty_pages_in_range(0, 1).unwrap().is_empty());
        let mut byte = [1];
        assert_eq!(cached.read_at(&mut byte[..], 9), Ok(1));
        assert_eq!(byte, [0]);
    });
}

#[test]
fn growing_past_a_partial_mapped_page_does_not_publish_its_padding() {
    with_test_page_provider(true, |_| {
        for operation in [
            None,
            Some(FileRangeOperation::ZeroRange(PreallocationMode::ExtendSize)),
            Some(FileRangeOperation::Allocate(PreallocationMode::ExtendSize)),
        ] {
            let backing = Arc::new(CacheTestFile::new(vec![1]));
            let cached = reopen_cached_file(backing.clone());
            drop(cached.pin_page_or_insert(0).unwrap());
            cached.mark_mmap_dirty_page(0).unwrap();
            // A writable PTE covers the whole last page, including padding.
            {
                let mut cache = cached.shared.page_cache.lock();
                let mut page = cache.get_mut(&0).unwrap();
                page.data()[0] = 2;
                page.data()[100] = 3;
            }
            if let Some(op) = operation {
                cached
                    .operate_range(PAGE_SIZE as u64, PAGE_SIZE as u64, op)
                    .unwrap();
            } else {
                cached
                    .write_direct(&[4; PAGE_SIZE], Some(PAGE_SIZE as u64))
                    .unwrap();
            }
            let mut data = [0; 101];
            assert_eq!(cached.read_at(&mut data[..], 0), Ok(data.len()));
            assert_eq!(data[0], 2);
            assert_eq!(data[100], 0, "{operation:?}");
            cached.sync(false).unwrap();
            let state = backing.state.lock().unwrap();
            assert_eq!(state.physical_data[0], 2);
            assert_eq!(state.physical_data.get(100).copied().unwrap_or(0), 0);
        }
    });
}
