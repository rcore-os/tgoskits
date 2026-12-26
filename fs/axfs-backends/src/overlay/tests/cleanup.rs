use ax_fs_ng::os::memory::test_support::lock_test_page_provider;
use axfs_ng_vfs::CreateSpec;

use super::{
    super::{
        PrivateBackingRemoveFault,
        copy_up::{open_read, open_write},
        *,
    },
    support::{ATTR, isolated_root, list_work_backings, make_lower_hardlink_overlay},
};

#[test]
fn overlay_private_backing_cleanup_verifies_inode_and_retries_after_failure() {
    let _pages = lock_test_page_provider();
    let root = isolated_root();

    let setup_pair = |tag: &str| {
        let (fs, mount, merged, work) = make_lower_hardlink_overlay(&root, tag, b"orig");
        let node_a = merged.lookup_no_follow("a").unwrap();
        let node_b = merged.lookup_no_follow("b").unwrap();
        let token = node_a.entry().retain_inode_identity().unwrap();
        assert_eq!(
            open_write(node_a).unwrap().write_at(b"copy".as_slice(), 0),
            Ok(4)
        );
        let backings = list_work_backings(&work);
        assert_eq!(backings.len(), 1);
        (fs, mount, merged, work, node_b, token, backings[0].clone())
    };

    // 1. Same-name replacement in work_dir must be preserved during unmount cleanup.
    {
        let (fs, mount, merged, work, node_b, token, backing_name) = setup_pair("replace_unmount");
        work.unlink(&backing_name, false).unwrap();
        let replacement = work
            .create(&backing_name, CreateSpec::Regular, ATTR)
            .unwrap();
        assert_eq!(
            open_write(replacement)
                .unwrap()
                .write_at(b"keep-unmount".as_slice(), 0),
            Ok(12)
        );

        drop(node_b);
        drop(merged);
        drop(mount);
        drop(fs);
        drop(token);

        let kept = work
            .lookup_no_follow(&backing_name)
            .expect("unmount cleanup must not unlink a same-name replacement inode");
        let mut buf = [0u8; 12];
        assert_eq!(
            open_read(kept).unwrap().read_at(buf.as_mut_slice(), 0),
            Ok(12)
        );
        assert_eq!(&buf, b"keep-unmount");
    }

    // 2. Same-name replacement must be preserved during normal retirement,
    //    drop the stale registration, and stay preserved across unmount.
    {
        let (fs, mount, merged, work, node_b, token, backing_name) = setup_pair("replace_retire");
        let overlay_fs = merged.entry().downcast::<OverlayDir>().unwrap().fs.clone();
        work.unlink(&backing_name, false).unwrap();
        let replacement = work
            .create(&backing_name, CreateSpec::Regular, ATTR)
            .unwrap();
        assert_eq!(
            open_write(replacement)
                .unwrap()
                .write_at(b"keep-retire!".as_slice(), 0),
            Ok(12)
        );

        merged.unlink("a", false).unwrap();
        merged.unlink("b", false).unwrap();
        assert!(
            overlay_fs.retained_bindings.lock().is_empty(),
            "confirmed replacement must remove stale private backing registration"
        );
        drop(node_b);
        drop(overlay_fs);
        drop(merged);
        drop(mount);
        drop(fs);
        drop(token);

        let kept = work
            .lookup_no_follow(&backing_name)
            .expect("normal retirement and unmount must preserve same-name replacement");
        let mut buf = [0u8; 12];
        assert_eq!(
            open_read(kept).unwrap().read_at(buf.as_mut_slice(), 0),
            Ok(12)
        );
        assert_eq!(&buf, b"keep-retire!");
    }

    // 3. Transient unlink failure during normal retirement retains registration
    //    so unmount cleanup retries and removes the matching private backing.
    {
        let (fs, mount, merged, work, node_b, token, backing_name) = setup_pair("retry_unlink");
        let overlay_fs = merged.entry().downcast::<OverlayDir>().unwrap().fs.clone();
        *overlay_fs.private_backing_remove_fault.lock() =
            Some(PrivateBackingRemoveFault::Unlink(VfsError::Io));

        merged.unlink("a", false).unwrap();
        merged.unlink("b", false).unwrap();
        assert!(
            overlay_fs.private_backing_remove_fault.lock().is_none(),
            "injected unlink fault must have been exercised by normal retirement"
        );
        assert_eq!(
            overlay_fs.retained_bindings.lock().len(),
            1,
            "temporary unlink failure must retain registration for unmount retry"
        );
        assert!(
            work.lookup_no_follow(&backing_name).is_ok(),
            "backing entry should still exist after injected unlink failure"
        );
        drop(node_b);
        drop(overlay_fs);
        drop(merged);
        drop(mount);
        drop(fs);
        drop(token);

        assert!(
            list_work_backings(&work).is_empty(),
            "unmount cleanup must retry and unlink matching private backing after transient \
             failure"
        );
    }

    // 4. Transient lookup failure during normal retirement retains registration
    //    so unmount cleanup retries and removes the matching private backing.
    {
        let (fs, mount, merged, work, node_b, token, backing_name) = setup_pair("retry_lookup");
        let overlay_fs = merged.entry().downcast::<OverlayDir>().unwrap().fs.clone();
        *overlay_fs.private_backing_remove_fault.lock() =
            Some(PrivateBackingRemoveFault::Lookup(VfsError::Io));

        merged.unlink("a", false).unwrap();
        merged.unlink("b", false).unwrap();
        assert!(
            overlay_fs.private_backing_remove_fault.lock().is_none(),
            "injected lookup fault must have been exercised by normal retirement"
        );
        assert_eq!(
            overlay_fs.retained_bindings.lock().len(),
            1,
            "temporary lookup failure must retain registration for unmount retry"
        );
        assert!(work.lookup_no_follow(&backing_name).is_ok());
        drop(node_b);
        drop(overlay_fs);
        drop(merged);
        drop(mount);
        drop(fs);
        drop(token);

        assert!(
            list_work_backings(&work).is_empty(),
            "unmount cleanup must retry and unlink matching private backing after transient \
             lookup failure"
        );
    }

    // 5. If initial removal fails transiently and the entry is later replaced
    //    before unmount, unmount retry must still check NativeInode and preserve
    //    the replacement.
    {
        let (fs, mount, merged, work, node_b, token, backing_name) =
            setup_pair("retry_then_replace");
        let overlay_fs = merged.entry().downcast::<OverlayDir>().unwrap().fs.clone();
        *overlay_fs.private_backing_remove_fault.lock() =
            Some(PrivateBackingRemoveFault::Unlink(VfsError::Io));

        merged.unlink("a", false).unwrap();
        merged.unlink("b", false).unwrap();
        assert!(
            overlay_fs.private_backing_remove_fault.lock().is_none(),
            "injected unlink fault must have been exercised by normal retirement"
        );
        assert_eq!(overlay_fs.retained_bindings.lock().len(), 1);

        work.unlink(&backing_name, false).unwrap();
        let replacement = work
            .create(&backing_name, CreateSpec::Regular, ATTR)
            .unwrap();
        assert_eq!(
            open_write(replacement)
                .unwrap()
                .write_at(b"retry-keep!!".as_slice(), 0),
            Ok(12)
        );
        drop(node_b);
        drop(overlay_fs);
        drop(merged);
        drop(mount);
        drop(fs);
        drop(token);

        let kept = work
            .lookup_no_follow(&backing_name)
            .expect("unmount retry must verify NativeInode and preserve replacement");
        let mut buf = [0u8; 12];
        assert_eq!(
            open_read(kept).unwrap().read_at(buf.as_mut_slice(), 0),
            Ok(12)
        );
        assert_eq!(&buf, b"retry-keep!!");
    }
}
