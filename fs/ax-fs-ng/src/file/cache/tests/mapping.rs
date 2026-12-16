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
            assert_eq!(
                cached.with_current_writable_backing(0, || Ok::<_, VfsError>(7)),
                Ok(Some(7))
            );
            let update_guard = cached.io.shared.lock_for_update();
            assert_eq!(
                cached.with_current_writable_backing(0, || -> VfsResult<()> {
                    panic!("writable backing published during active cache update")
                }),
                Ok(None)
            );
            drop(update_guard);
            assert_eq!(
                cached.with_current_writable_backing(0, || Ok::<_, VfsError>(9)),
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
