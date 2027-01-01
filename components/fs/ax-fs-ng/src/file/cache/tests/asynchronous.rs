//! Deterministic suspension points at backing I/O boundaries.

use core::{
    future::poll_fn,
    pin::pin,
    task::{Context, Poll, Waker},
};

use super::*;

pub(super) async fn suspend_once() {
    let mut pending = true;
    poll_fn(|cx| {
        if core::mem::take(&mut pending) {
            cx.waker().wake_by_ref();
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    })
    .await;
}

#[test]
fn coalesced_fill_rechecks_a_sync_overwrite_before_publishing() {
    with_test_page_provider(true, |_| {
        let backing = Arc::new(CacheTestFile::new(vec![1; PAGE_SIZE]));
        let cached = reopen_cached_file(backing.clone());
        let mut cx = Context::from_waker(Waker::noop());
        let mut first = [0];
        let mut second = [0];
        {
            let mut owner = pin!(cached.read_at_async(&mut first, 0));
            let mut joined = pin!(cached.read_at_async(&mut second, 0));
            assert!(owner.as_mut().poll(&mut cx).is_pending());
            assert!(joined.as_mut().poll(&mut cx).is_pending());
            assert_eq!(backing.state.lock().unwrap().read_calls, 1);
            cached.write_at(&[2; PAGE_SIZE][..], 0).unwrap();
            assert_eq!(owner.as_mut().poll(&mut cx), Poll::Ready(Ok(1)));
            assert_eq!(joined.as_mut().poll(&mut cx), Poll::Ready(Ok(1)));
        }
        assert_eq!((first, second), ([2], [2]));
        cached.sync(false).unwrap();
    });
}

#[test]
fn writeback_cancellation_and_redirty_retain_the_newest_generation() {
    with_test_page_provider(true, |_| {
        let backing = Arc::new(CacheTestFile::new(vec![1; PAGE_SIZE]));
        let cached = reopen_cached_file(backing.clone());
        let mut cx = Context::from_waker(Waker::noop());
        cached.write_at(&[2; PAGE_SIZE][..], 0).unwrap();
        {
            let mut cancelled = pin!(cached.sync_async(false));
            assert!(cancelled.as_mut().poll(&mut cx).is_pending());
        }
        let mut sync = pin!(cached.sync_async(false));
        assert!(sync.as_mut().poll(&mut cx).is_pending());
        assert_eq!(
            pin!(cached.write_at_async(&[3], 0)).poll(&mut cx),
            Poll::Ready(Ok(1))
        );
        assert_eq!(sync.as_mut().poll(&mut cx), Poll::Ready(Ok(())));
        assert_eq!(backing.state.lock().unwrap().physical_data[0], 2);
        assert_eq!(cached.dirty_pages_in_range(0, 1).unwrap(), vec![0]);
        cached.sync(false).unwrap();
        assert_eq!(backing.state.lock().unwrap().physical_data[0], 3);
    });
}

#[test]
fn cancelled_range_preserves_dirty_neighbors_and_refetches_committed_bytes() {
    with_test_page_provider(true, |_| {
        let backing = Arc::new(CacheTestFile::new(vec![1; 2 * PAGE_SIZE]));
        let cached = reopen_cached_file(backing.clone());
        let mut cx = Context::from_waker(Waker::noop());
        cached.write_at(&[2, 3, 4][..], 0).unwrap();
        {
            let mut punch = pin!(cached.operate_range_async(1, 1, FileRangeOperation::PunchHole));
            assert!(punch.as_mut().poll(&mut cx).is_pending());
        }
        assert_eq!(cached.dirty_pages_in_range(0, 1).unwrap(), vec![0]);
        assert_eq!(backing.state.lock().unwrap().physical_data[1], 1);
        let epoch = cached.mapping_epoch();
        {
            let mut punch = pin!(cached.operate_range_async(1, 1, FileRangeOperation::PunchHole));
            assert!(punch.as_mut().poll(&mut cx).is_pending());
            assert!(punch.as_mut().poll(&mut cx).is_pending());
            assert_eq!(
                &backing.state.lock().unwrap().physical_data[..3],
                &[2, 0, 4]
            );
            assert_eq!(
                cached.pin_page_or_insert(0).err(),
                Some(VfsError::ResourceBusy)
            );
        }
        // A private fault may be the first user after cancellation. No
        // explicit read or sync should be needed to reopen the mapping.
        drop(cached.pin_read_page(0).unwrap().unwrap());
        let mut bytes = [0; 3];
        assert_eq!(cached.read_at(&mut bytes[..], 0), Ok(3));
        assert_eq!(bytes, [2, 0, 4]);
        assert!(cached.mapping_epoch() > epoch);
        {
            let mut insert = pin!(cached.operate_range_async(
                0,
                PAGE_SIZE as u64,
                FileRangeOperation::InsertRange
            ));
            assert!(insert.as_mut().poll(&mut cx).is_pending());
        }
        assert_eq!(
            pin!(cached.sync_async(false)).poll(&mut cx),
            Poll::Ready(Ok(()))
        );
        assert_eq!(cached.len(), (3 * PAGE_SIZE) as u64);
        assert_eq!(cached.read_at(&mut bytes[..], 0), Ok(3));
        assert_eq!(bytes, [0; 3]);
        assert_eq!(cached.read_at(&mut bytes[..], PAGE_SIZE as u64), Ok(3));
        assert_eq!(bytes, [2, 0, 4]);
    });
}

#[test]
fn a_write_fault_can_settle_a_cancelled_change_on_another_page() {
    with_test_page_provider(true, |_| {
        let cached = reopen_cached_file(Arc::new(CacheTestFile::new(vec![1; PAGE_SIZE * 2])));
        drop(cached.pin_page_or_insert(0).unwrap());
        {
            let mut cx = Context::from_waker(Waker::noop());
            let mut punch = pin!(cached.operate_range_async(
                PAGE_SIZE as u64,
                1,
                FileRangeOperation::PunchHole
            ));
            assert!(punch.as_mut().poll(&mut cx).is_pending());
            assert_eq!(cached.mark_mmap_dirty_page(0), Err(VfsError::ResourceBusy));
        }
        cached.mark_mmap_dirty_page(0).unwrap();
        assert_eq!(cached.dirty_pages_in_range(0, 1).unwrap(), vec![0]);
        cached.sync(false).unwrap();
    });
}

#[test]
fn cancelled_truncate_settles_before_append_selects_eof() {
    with_test_page_provider(true, |_| {
        let backing = Arc::new(CacheTestFile::new(vec![1; PAGE_SIZE]));
        let cached = reopen_cached_file(backing.clone());
        let mut cx = Context::from_waker(Waker::noop());
        cached.write_at(&[2; PAGE_SIZE][..], 0).unwrap();
        crate::os::task::install_test_runtime_ops();
        let (waiting, registered) = std::sync::mpsc::channel();
        cached
            .shared
            .writeback_lock
            .on_wait(move || waiting.send(()).unwrap());
        let reader = {
            let mut truncate = pin!(cached.set_len_async(0));
            assert!(truncate.as_mut().poll(&mut cx).is_pending());
            let other = cached.clone();
            let reader = std::thread::spawn(move || other.read_at(&mut [0][..], 0));
            // Registration proves the synchronous reader really observed the
            // pending resize. Cancellation must wake it and allow settlement.
            registered.recv_timeout(Duration::from_secs(2)).unwrap();
            reader
        };
        assert_eq!(reader.join().unwrap(), Ok(0));
        let mut append = pin!(cached.append_async(&[3]));
        assert!(append.as_mut().poll(&mut cx).is_pending());
        assert_eq!(append.as_mut().poll(&mut cx), Poll::Ready(Ok((1, 1))));
        cached.sync(false).unwrap();
        assert_eq!(cached.len(), 1);
        assert_eq!(backing.state.lock().unwrap().physical_data[0], 3);
    });
}

#[test]
fn cancelling_after_a_resident_prefix_releases_the_next_fill() {
    with_test_page_provider(true, |_| {
        let backing = Arc::new(CacheTestFile::new(vec![3; 2 * PAGE_SIZE]));
        let cached = reopen_cached_file(backing);
        cached.write_at(&[2; PAGE_SIZE][..], 0).unwrap();
        let mut cx = Context::from_waker(Waker::noop());
        let mut prefix = [0; 2];
        let mut byte = [0];
        {
            let mut joined = pin!(cached.read_at_async(&mut byte, PAGE_SIZE as u64));
            {
                let mut owner = pin!(cached.read_at_async(&mut prefix, PAGE_SIZE as u64 - 1));
                assert!(owner.as_mut().poll(&mut cx).is_pending());
                assert!(joined.as_mut().poll(&mut cx).is_pending());
            }
            assert_eq!(prefix, [2, 0]);
            assert_eq!(
                joined.as_mut().poll(&mut cx),
                Poll::Ready(Err(VfsError::Interrupted))
            );
        }
        assert_eq!(cached.read_at(&mut prefix[..], PAGE_SIZE as u64 - 1), Ok(2));
        assert_eq!(prefix, [2, 3]);
    });
}

#[test]
fn cancelled_growth_keeps_data_if_and_only_if_backing_eof_was_published() {
    with_test_page_provider(true, |_| {
        let backing = Arc::new(CacheTestFile::new(Vec::new()));
        let cached = reopen_cached_file(backing.clone());
        let mut cx = Context::from_waker(Waker::noop());
        for committed in [false, true] {
            if !committed {
                backing.fail_next_set_len();
            }
            {
                let mut pending = pin!(cached.write_at_async(b"prefix", 7));
                // The backend suspends after attempting to change its length.
                assert!(pending.as_mut().poll(&mut cx).is_pending());
                assert!(cached.shared.layout_pending.load(Ordering::Acquire));
            }
            cached.sync(false).unwrap();
            assert!(!cached.shared.layout_pending.load(Ordering::Acquire));
            if !committed {
                assert_eq!(cached.len(), 0);
                assert!(!cached.is_page_cached(0));
                assert!(backing.state.lock().unwrap().write_lengths.is_empty());
            }
        }
        assert_eq!(cached.append(&b"!"[..]), Ok((1, 14)));
        cached.sync(false).unwrap();
        drop(cached);
        let reopened = reopen_cached_file(backing);
        let mut data = [0xff; 14];
        assert_eq!(reopened.read_at(&mut data[..], 0), Ok(data.len()));
        assert_eq!(&data, b"\0\0\0\0\0\0\0prefix!");
    });
}
