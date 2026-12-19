use core::io::BorrowedBuf;

use super::*;

#[test]
fn complete_read_backing_requires_current_cache_identity_and_eof() {
    with_test_page_provider(true, |_| {
        let backing = Arc::new(CacheTestFile::new(vec![0x41; PAGE_SIZE + 9]));
        let cached = reopen_cached_file(backing);
        let pin = cached.pin_read_page(0).unwrap().unwrap();
        assert!(cached.pin_read_page(1).unwrap().is_none());
        let old = pin.backing();
        let epoch = cached.mapping_epoch();
        assert_eq!(
            cached.with_current_read_backing(0, epoch, &old, || Ok::<_, VfsError>(42)),
            Ok(Some(42))
        );
        // Physical retention is separate from a transient publication pin.
        // Truncate must first reject that publication, then invalidate it once
        // the transient pin is released without freeing retained source bytes.
        assert_eq!(cached.set_len(0), Err(VfsError::ResourceBusy));
        drop(pin);
        cached.set_len(0).unwrap();
        assert_eq!(
            cached.with_current_read_backing(0, epoch, &old, || -> VfsResult<()> {
                panic!("stale backing published")
            }),
            Ok(None)
        );
        let mut bytes = [0; PAGE_SIZE];
        old.copy_to(BorrowedBuf::from(&mut bytes[..]).unfilled())
            .unwrap();
        assert_eq!(bytes, [0x41; PAGE_SIZE]);
        cached.write_at(&[0x72; PAGE_SIZE][..], 0).unwrap();
        let new = cached.pin_read_page(0).unwrap().unwrap();
        let current_epoch = cached.mapping_epoch();
        assert_eq!(
            cached.with_current_read_backing(0, current_epoch, &old, || -> VfsResult<()> {
                panic!("replaced backing published")
            }),
            Ok(None)
        );
        assert_eq!(
            cached.with_current_read_backing(
                0,
                current_epoch,
                &new.backing(),
                || Ok::<_, VfsError>(())
            ),
            Ok(Some(()))
        );
        drop(new);
        cached.sync(false).unwrap();
    });
}

#[test]
fn writable_backing_publication_retries_while_cache_update_is_in_progress() {
    with_test_page_provider(true, |_| {
        let assert_writable_gated = |cached: &CachedFile| {
            let protect_epoch = cached.mtime_protect_epoch();
            assert_eq!(
                cached.with_current_writable_backing(0, protect_epoch, || Ok::<_, VfsError>(7)),
                Ok(Some(7))
            );
            let update_guard = cached.io.shared.lock_for_update();
            assert_eq!(
                cached.with_current_writable_backing(0, protect_epoch, || -> VfsResult<()> {
                    panic!("writable backing published during active cache update")
                }),
                Ok(None)
            );
            drop(update_guard);
            assert_eq!(
                cached.with_current_writable_backing(0, protect_epoch, || Ok::<_, VfsError>(9)),
                Ok(Some(9))
            );
        };

        // Disk-backed cached file with a dirty page.
        let backing = Arc::new(CacheTestFile::new(vec![0x41; PAGE_SIZE]));
        let disk = reopen_cached_file(backing);
        disk.write_at(&[0x52; 4][..], 0).unwrap();
        assert_writable_gated(&disk);
        disk.sync(false).unwrap();

        // In-memory cached file (tmpfs).
        let filesystem = crate::test_memory::tmpfs();
        let root = Mountpoint::new_root(&filesystem).root_location();
        let location = root
            .create(
                "writable-gate-mem",
                axfs_ng_vfs::CreateSpec::Regular,
                axfs_ng_vfs::CreateAttr::new(NodePermission::default(), 0, 0),
            )
            .unwrap();
        let mem = CachedFile::get_or_create(location).unwrap();
        assert!(mem.in_memory());
        mem.write_at(&[0x63; PAGE_SIZE][..], 0).unwrap();
        assert_writable_gated(&mem);
    });
}

#[test]
fn writeback_location_advances_mtime_protect_epoch_and_retries_transient_busy() {
    with_test_page_provider(true, |_| {
        // In-memory (ResidentPages) file: writeback_location advances
        // mtime_protect_epoch, rejects stale-epoch writable PTE publication,
        // and retries transient Busy responses without leaking ResourceBusy.
        let filesystem = crate::test_memory::tmpfs();
        let root = Mountpoint::new_root(&filesystem).root_location();
        let mem_loc = root
            .create(
                "mtime-protect-mem",
                axfs_ng_vfs::CreateSpec::Regular,
                axfs_ng_vfs::CreateAttr::new(NodePermission::default(), 0, 0),
            )
            .unwrap();
        let mem = CachedFile::get_or_create(mem_loc.clone()).unwrap();
        assert!(mem.in_memory());
        mem.write_at(&[0x63; PAGE_SIZE][..], 0).unwrap();

        let mem_busy = Arc::new(AtomicUsize::new(3));
        let mem_busy_cb = Arc::clone(&mem_busy);
        let mem_endpoint = test_mapping_endpoint(move |event| {
            if matches!(event, CacheMappingEvent::WritebackProtect(_))
                && mem_busy_cb
                    .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
                    .is_ok()
            {
                CacheMappingResult::Busy
            } else {
                CacheMappingResult::Protected
            }
        });
        mem.install_mapping_endpoint(&mem_endpoint).unwrap();

        let stale_mem_epoch = mem.mark_mmap_dirty_page(0).unwrap();
        CachedFile::writeback_location(&mem_loc).unwrap();
        assert_eq!(mem_busy.load(Ordering::Acquire), 0);
        let fresh_mem_epoch = mem.mtime_protect_epoch();
        assert!(fresh_mem_epoch > stale_mem_epoch);
        assert_eq!(
            mem.with_current_writable_backing(0, stale_mem_epoch, || -> VfsResult<()> {
                panic!("stale mtime_protect_epoch published writable PTE for in-memory file")
            }),
            Ok(None)
        );
        assert_eq!(
            mem.with_current_writable_backing(0, fresh_mem_epoch, || Ok::<_, VfsError>(11)),
            Ok(Some(11))
        );
        drop(mem_endpoint);

        // Disk-backed cached file: writeback_location advances
        // mtime_protect_epoch, rejects stale-epoch writable PTE publication,
        // and retries transient Busy responses without leaking ResourceBusy.
        let backing = Arc::new(CacheTestFile::new(vec![0x41; PAGE_SIZE]));
        let disk = reopen_cached_file(backing);
        let _pin = disk.pin_page_or_insert(0).unwrap();
        drop(_pin);

        let disk_busy = Arc::new(AtomicUsize::new(3));
        let disk_busy_cb = Arc::clone(&disk_busy);
        let disk_endpoint = test_mapping_endpoint(move |event| {
            if matches!(event, CacheMappingEvent::WritebackProtect(_))
                && disk_busy_cb
                    .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
                    .is_ok()
            {
                CacheMappingResult::Busy
            } else {
                CacheMappingResult::Protected
            }
        });
        disk.install_mapping_endpoint(&disk_endpoint).unwrap();

        let stale_disk_epoch = disk.mark_mmap_dirty_page(0).unwrap();
        CachedFile::writeback_location(disk.location()).unwrap();
        assert_eq!(disk_busy.load(Ordering::Acquire), 0);
        let fresh_disk_epoch = disk.mtime_protect_epoch();
        assert!(fresh_disk_epoch > stale_disk_epoch);
        // Even if the page is re-dirtied concurrently, the pre-writeback epoch
        // must not upgrade a PTE to writable.
        let new_epoch = disk.mark_mmap_dirty_page(0).unwrap();
        assert_eq!(new_epoch, fresh_disk_epoch);
        assert_eq!(
            disk.with_current_writable_backing(0, stale_disk_epoch, || -> VfsResult<()> {
                panic!("stale mtime_protect_epoch published writable PTE for disk-backed file")
            }),
            Ok(None)
        );
        assert_eq!(
            disk.with_current_writable_backing(0, new_epoch, || Ok::<_, VfsError>(13)),
            Ok(Some(13))
        );
        drop(disk_endpoint);
        disk.sync(false).unwrap();
    });
}
