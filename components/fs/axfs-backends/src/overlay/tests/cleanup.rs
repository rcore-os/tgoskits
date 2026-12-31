use ax_fs_ng::os::memory::test_support::lock_test_page_provider;
use axfs_ng_vfs::{CreateSpec, InodeId, NamespaceOutcome, RenameEffect, SlotAfter};

use super::{
    super::{
        PrivateBackingRemoveFault, RetainedBinding,
        copy_up::{open_read, open_write},
        *,
    },
    support::{
        ATTR, RecordingObserver, isolated_root, list_work_backings, make_lower_hardlink_overlay,
    },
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

#[test]
fn overlay_private_backing_missing_or_replaced_preserves_visible_upper_on_reverse_unlink() {
    let _pages = lock_test_page_provider();
    let root = isolated_root();
    let domain = root.mountpoint().domain();
    let observer = RecordingObserver::register(domain);

    for replace in [false, true] {
        let tag = if replace {
            "reverse_replace"
        } else {
            "reverse_missing"
        };
        let (fs, mount, merged, work) = make_lower_hardlink_overlay(&root, tag, b"orig");
        let fs_id = merged.mountpoint().filesystem_id();
        let overlay_fs = merged.entry().downcast::<OverlayDir>().unwrap().fs.clone();

        let node_a = merged.lookup_no_follow("a").unwrap();
        let node_b = merged.lookup_no_follow("b").unwrap();
        let ino = node_a.inode();
        assert_eq!(node_b.inode(), ino);
        let old_owner = Arc::downgrade(&node_a.entry().downcast::<OverlayFile>().unwrap().owner);

        assert_eq!(
            open_write(node_a.clone())
                .unwrap()
                .write_at(b"copy".as_slice(), 0),
            Ok(4)
        );
        let backings = list_work_backings(&work);
        assert_eq!(backings.len(), 1);
        let backing_name = backings[0].clone();

        work.unlink(&backing_name, false).unwrap();
        if replace {
            let replacement = work
                .create(&backing_name, CreateSpec::Regular, ATTR)
                .unwrap();
            assert_eq!(
                open_write(replacement)
                    .unwrap()
                    .write_at(b"keep-reverse".as_slice(), 0),
                Ok(12)
            );
        }

        // Unlink `b` first while keeping `a` visible and `node_b` alive.
        // Without verifying `work_name` + `upper_key`, native upper nlink=1
        // would be mis-deducted to 0 and retire `a` prematurely.
        merged.unlink("b", false).unwrap();
        assert!(
            observer.take_for(fs_id).is_empty(),
            "[{tag}] unlinking b must not retire visible upper file a"
        );
        assert_eq!(
            node_a.metadata().unwrap().nlink,
            1,
            "[{tag}] visible upper file a must report nlink=1 after b is unlinked"
        );
        assert_eq!(node_a.inode(), ino, "[{tag}] a inode must stay unchanged");
        let mut buf = [0u8; 4];
        assert_eq!(
            open_read(node_a.clone())
                .unwrap()
                .read_at(buf.as_mut_slice(), 0),
            Ok(4)
        );
        assert_eq!(&buf, b"copy", "[{tag}] a content must stay unchanged");

        // Drop old owners and evict cache: still no retirement notification.
        drop(node_b);
        drop(node_a);
        merged.entry().as_dir().unwrap().clear_cached_entries();
        assert!(
            old_owner.upgrade().is_none(),
            "[{tag}] old InodeOwner must drop after cache eviction"
        );
        assert!(
            observer.take_for(fs_id).is_empty(),
            "[{tag}] dropping old owner while a remains linked must not emit retirement"
        );

        // Re-lookup `a`: same inode, nlink=1, and copied-up content.
        let a_again = merged.lookup_no_follow("a").unwrap();
        assert_eq!(a_again.inode(), ino, "[{tag}] a must keep its inode");
        assert_eq!(a_again.metadata().unwrap().nlink, 1);
        buf = [0u8; 4];
        assert_eq!(
            open_read(a_again.clone())
                .unwrap()
                .read_at(buf.as_mut_slice(), 0),
            Ok(4)
        );
        assert_eq!(&buf, b"copy");

        // Now unlink `a` while holding an open handle; retirement fires once
        // only when the final reference drops.
        let open_a = open_read(a_again).unwrap();
        merged.unlink("a", false).unwrap();
        assert!(
            observer.take_for(fs_id).is_empty(),
            "[{tag}] open unlinked a must defer retirement until final close"
        );
        assert_eq!(open_a.location().metadata().unwrap().nlink, 0);
        assert!(
            overlay_fs.retained_bindings.lock().is_empty(),
            "[{tag}] confirmed absent/replaced private backing must leave no stale retention"
        );

        drop(open_a);
        assert_eq!(
            observer.take_for(fs_id),
            alloc::vec![InodeId::new(ino)],
            "[{tag}] final close of unlinked a must emit retirement exactly once"
        );

        drop(overlay_fs);
        drop(merged);
        drop(mount);
        drop(fs);
        assert!(
            observer.take_for(fs_id).is_empty(),
            "[{tag}] unmount must not emit a duplicate retirement"
        );

        if replace {
            let kept = work
                .lookup_no_follow(&backing_name)
                .expect("same-name replacement must survive reverse unlink and unmount");
            let mut rbuf = [0u8; 12];
            assert_eq!(
                open_read(kept).unwrap().read_at(rbuf.as_mut_slice(), 0),
                Ok(12)
            );
            assert_eq!(&rbuf, b"keep-reverse");
        } else {
            assert!(list_work_backings(&work).is_empty());
        }
    }
}

#[test]
fn overlay_private_backing_verify_lookup_failure_preserves_state_and_recovery_fails_closed() {
    let _pages = lock_test_page_provider();
    let root = isolated_root();
    let domain = root.mountpoint().domain();
    let observer = RecordingObserver::register(domain);

    // 1. Lookup failure while verifying private backing during unlink must
    //    preserve state and avoid retiring as zero links.
    {
        let (fs, mount, merged, work) =
            make_lower_hardlink_overlay(&root, "verify_lookup_fault", b"orig");
        let fs_id = merged.mountpoint().filesystem_id();
        let overlay_fs = merged.entry().downcast::<OverlayDir>().unwrap().fs.clone();

        let node_a = merged.lookup_no_follow("a").unwrap();
        let node_b = merged.lookup_no_follow("b").unwrap();
        let ino = node_a.inode();
        assert_eq!(
            open_write(node_a.clone())
                .unwrap()
                .write_at(b"copy".as_slice(), 0),
            Ok(4)
        );
        let backings = list_work_backings(&work);
        assert_eq!(backings.len(), 1);
        let backing_name = backings[0].clone();

        // Replace the private backing, then inject a transient verify-lookup
        // error:
        work.unlink(&backing_name, false).unwrap();
        let replacement = work
            .create(&backing_name, CreateSpec::Regular, ATTR)
            .unwrap();
        assert_eq!(
            open_write(replacement)
                .unwrap()
                .write_at(b"keep-fault!!".as_slice(), 0),
            Ok(12)
        );

        // (a) lookup_no_follow("a") must report the error and preserve state;
        *overlay_fs.private_backing_remove_fault.lock() =
            Some(PrivateBackingRemoveFault::VerifyLookup(VfsError::Io));
        assert_eq!(merged.lookup_no_follow("a").err(), Some(VfsError::Io));
        assert!(overlay_fs.private_backing_remove_fault.lock().is_none());
        assert!(observer.take_for(fs_id).is_empty());
        assert_eq!(overlay_fs.retained_bindings.lock().len(), 1);

        // (b) unlink("b") with a verify-lookup error during revalidation must
        //     report the error and leave both `a` and `b` intact;
        *overlay_fs.private_backing_remove_fault.lock() =
            Some(PrivateBackingRemoveFault::VerifyLookup(VfsError::Io));
        assert_eq!(merged.unlink("b", false).err(), Some(VfsError::Io));
        assert!(overlay_fs.private_backing_remove_fault.lock().is_none());
        assert!(observer.take_for(fs_id).is_empty());
        assert_eq!(overlay_fs.retained_bindings.lock().len(), 1);

        // Once the fault clears before `b` is removed, cached lookup("a")
        // refreshes live private-backing presence via revalidate_child_in so
        // metadata reports nlink=2 (upper `a` + lower `b`).
        assert_eq!(
            merged
                .lookup_no_follow("a")
                .unwrap()
                .metadata()
                .unwrap()
                .nlink,
            2
        );

        // (c) verify-lookup failure directly inside `prepare_binding_removal`
        //     must fail closed with Io and keep Active state intact;
        {
            let file_b = node_b.entry().downcast::<OverlayFile>().unwrap();
            let binding_b = file_b.binding.lock().clone();
            let txn = domain.write_namespace();
            *overlay_fs.private_backing_remove_fault.lock() =
                Some(PrivateBackingRemoveFault::VerifyLookup(VfsError::Io));
            assert_eq!(
                file_b
                    .owner
                    .prepare_binding_removal(txn.access(), &overlay_fs, &binding_b)
                    .err(),
                Some(VfsError::Io)
            );
        }
        assert!(
            overlay_fs.private_backing_remove_fault.lock().is_none(),
            "injected verify-lookup fault must have been exercised"
        );
        assert!(
            observer.take_for(fs_id).is_empty(),
            "verify-lookup error must not retire visible upper file a"
        );
        assert_eq!(
            overlay_fs.retained_bindings.lock().len(),
            1,
            "verify-lookup error must retain Active binding"
        );

        // Once `b` is unlinked cleanly, cached lookup("a") reports nlink=1 and
        // unlinking `a` retires normally without touching the replacement file.
        merged.unlink("b", false).unwrap();
        drop(node_b);
        drop(node_a);
        let a_refreshed = merged.lookup_no_follow("a").unwrap();
        assert_eq!(a_refreshed.inode(), ino);
        assert_eq!(a_refreshed.metadata().unwrap().nlink, 1);
        drop(a_refreshed);
        merged.unlink("a", false).unwrap();
        assert_eq!(observer.take_for(fs_id), alloc::vec![InodeId::new(ino)]);
        assert!(overlay_fs.retained_bindings.lock().is_empty());

        drop(overlay_fs);
        drop(merged);
        drop(mount);
        drop(fs);
        let kept = work.lookup_no_follow(&backing_name).unwrap();
        let mut buf = [0u8; 12];
        assert_eq!(
            open_read(kept).unwrap().read_at(buf.as_mut_slice(), 0),
            Ok(12)
        );
        assert_eq!(&buf, b"keep-fault!!");
    }

    // 2. When private backing is missing after cache eviction, recovery from
    //    surviving lower alias `b` still fails closed with Io (never falls
    //    back to reading old lower `"orig"`).
    {
        let (fs, mount, merged, work) =
            make_lower_hardlink_overlay(&root, "missing_no_lower_fallback", b"orig");
        let node_a = merged.lookup_no_follow("a").unwrap();
        assert_eq!(
            open_write(node_a).unwrap().write_at(b"copy".as_slice(), 0),
            Ok(4)
        );
        let backings = list_work_backings(&work);
        assert_eq!(backings.len(), 1);
        let backing_name = backings[0].clone();

        // Remove `a` and also delete the private backing, then evict caches.
        merged.unlink("a", false).unwrap();
        work.unlink(&backing_name, false).unwrap();
        merged.entry().as_dir().unwrap().clear_cached_entries();

        // Looking up `b` must fail with Io and never silently read lower "orig".
        assert_eq!(merged.lookup_no_follow("b").err(), Some(VfsError::Io));

        drop(merged);
        drop(mount);
        drop(fs);
    }
}

#[test]
fn overlay_final_unlink_and_rename_overwrite_prepare_and_commit_retirement() {
    let _pages = lock_test_page_provider();
    let root = isolated_root();
    let domain = root.mountpoint().domain();
    let observer = RecordingObserver::register(domain);

    let has_active_binding = |overlay_fs: &OverlayFs| -> bool {
        overlay_fs
            .retained_bindings
            .lock()
            .values()
            .any(|binding| matches!(binding, RetainedBinding::Active(_)))
    };

    for use_rename in [false, true] {
        let mode = if use_rename { "rename" } else { "unlink" };

        // 1. Preparation failure before destructive mutation preserves the
        //    original visible binding; once preparation succeeds, even a
        //    subsequent cleanup lookup/unlink failure commits logical
        //    retirement, drops Active retention, notifies exactly once on
        //    final close (without another unlink or unmount), and preserves a
        //    same-name replacement in work_dir.
        for cleanup_fault_is_lookup in [false, true] {
            let tag = alloc::format!(
                "final_{mode}_cleanup_{}",
                if cleanup_fault_is_lookup {
                    "lookup"
                } else {
                    "unlink"
                }
            );
            let (fs, mount, merged, work) = make_lower_hardlink_overlay(&root, &tag, b"orig");
            let fs_id = merged.mountpoint().filesystem_id();
            let overlay_fs = merged.entry().downcast::<OverlayDir>().unwrap().fs.clone();

            let node_a = merged.lookup_no_follow("a").unwrap();
            let ino = node_a.inode();
            assert_eq!(
                open_write(node_a.clone())
                    .unwrap()
                    .write_at(b"copy".as_slice(), 0),
                Ok(4)
            );
            let backings = list_work_backings(&work);
            assert_eq!(backings.len(), 1);
            let backing_name = backings[0].clone();
            let open_a = open_read(node_a).unwrap();

            // Remove `b` cleanly first so `a` is the sole remaining visible link.
            merged.unlink("b", false).unwrap();
            assert!(observer.take_for(fs_id).is_empty());

            let src_name = "repl_src";
            if use_rename {
                let src = merged.create(src_name, CreateSpec::Regular, ATTR).unwrap();
                assert_eq!(
                    open_write(src).unwrap().write_at(b"new!".as_slice(), 0),
                    Ok(4)
                );
            }

            // (a) Preparation verify-lookup error fails closed BEFORE any
            //     destructive mutation: original name `a` stays intact.
            *overlay_fs.private_backing_remove_fault.lock() =
                Some(PrivateBackingRemoveFault::VerifyLookup(VfsError::Io));
            let prep_res = if use_rename {
                merged.rename(src_name, &merged, "a")
            } else {
                merged.unlink("a", false)
            };
            assert_eq!(
                prep_res.err(),
                Some(VfsError::Io),
                "[{tag}] preparation verify failure must return Io"
            );
            assert!(overlay_fs.private_backing_remove_fault.lock().is_none());
            assert!(observer.take_for(fs_id).is_empty());
            let still_a = merged
                .lookup_no_follow("a")
                .expect("failed preparation must keep original name intact");
            assert_eq!(still_a.inode(), ino);
            assert_eq!(still_a.metadata().unwrap().nlink, 1);
            let mut buf = [0u8; 4];
            assert_eq!(
                open_read(still_a).unwrap().read_at(buf.as_mut_slice(), 0),
                Ok(4)
            );
            assert_eq!(&buf, b"copy");
            if use_rename {
                assert!(merged.lookup_no_follow(src_name).is_ok());
            }

            // (b) Now allow preparation to succeed, and inject a post-commit
            //     cleanup fault (Lookup or Unlink): logical retirement must
            //     still commit immediately, leave no Active entry, and fire
            //     once on final close without waiting for unlink or unmount.
            *overlay_fs.private_backing_remove_fault.lock() = Some(if cleanup_fault_is_lookup {
                PrivateBackingRemoveFault::Lookup(VfsError::Io)
            } else {
                PrivateBackingRemoveFault::Unlink(VfsError::Io)
            });
            if use_rename {
                merged.rename(src_name, &merged, "a").unwrap();
                let replaced = merged.lookup_no_follow("a").unwrap();
                assert_ne!(replaced.inode(), ino);
                drop(replaced);
            } else {
                merged.unlink("a", false).unwrap();
                assert_eq!(merged.lookup_no_follow("a").err(), Some(VfsError::NotFound));
            }
            assert!(
                overlay_fs.private_backing_remove_fault.lock().is_none(),
                "[{tag}] cleanup fault must have been exercised"
            );
            assert!(
                !has_active_binding(&overlay_fs),
                "[{tag}] retired inode must leave no Active binding even when cleanup fails"
            );
            assert_eq!(
                overlay_fs.retained_bindings.lock().len(),
                1,
                "[{tag}] failed cleanup must keep CleanupPending for unmount retry"
            );
            assert_eq!(open_a.location().metadata().unwrap().nlink, 0);
            assert!(
                observer.take_for(fs_id).is_empty(),
                "[{tag}] open handle must defer retirement until close"
            );

            // Drop the final reference BEFORE any further unlink or unmount.
            drop(open_a);
            assert_eq!(
                observer.take_for(fs_id),
                alloc::vec![InodeId::new(ino)],
                "[{tag}] final close must notify retirement once without waiting for unmount"
            );

            // Replace the work_dir entry before unmount and verify unmount
            // retry preserves the same-name replacement and emits no duplicate
            // retirement notification.
            work.unlink(&backing_name, false).unwrap();
            let replacement = work
                .create(&backing_name, CreateSpec::Regular, ATTR)
                .unwrap();
            assert_eq!(
                open_write(replacement)
                    .unwrap()
                    .write_at(b"keep-after!!".as_slice(), 0),
                Ok(12)
            );
            drop(overlay_fs);
            drop(merged);
            drop(mount);
            drop(fs);
            assert!(
                observer.take_for(fs_id).is_empty(),
                "[{tag}] unmount must not emit a duplicate retirement"
            );
            let kept = work
                .lookup_no_follow(&backing_name)
                .expect("unmount retry must preserve same-name replacement");
            let mut rbuf = [0u8; 12];
            assert_eq!(
                open_read(kept).unwrap().read_at(rbuf.as_mut_slice(), 0),
                Ok(12)
            );
            assert_eq!(&rbuf, b"keep-after!!");
        }

        // 2. Regression for the baseline bug (pre-check succeeds, post-commit
        //    would fail if a second verify-lookup ran): verify only one
        //    work_dir verification runs in the transaction and final close
        //    always retires cleanly.
        {
            let tag = alloc::format!("final_{mode}_no_second_verify");
            let (fs, mount, merged, work) = make_lower_hardlink_overlay(&root, &tag, b"orig");
            let fs_id = merged.mountpoint().filesystem_id();
            let overlay_fs = merged.entry().downcast::<OverlayDir>().unwrap().fs.clone();

            let node_a = merged.lookup_no_follow("a").unwrap();
            let ino = node_a.inode();
            assert_eq!(
                open_write(node_a.clone())
                    .unwrap()
                    .write_at(b"copy".as_slice(), 0),
                Ok(4)
            );
            let open_a = open_read(node_a).unwrap();
            merged.unlink("b", false).unwrap();

            let src_name = "repl_src";
            if use_rename {
                let src = merged.create(src_name, CreateSpec::Regular, ATTR).unwrap();
                assert_eq!(
                    open_write(src).unwrap().write_at(b"new!".as_slice(), 0),
                    Ok(4)
                );
            }

            // Fail if a 2nd verify-lookup happens during the same mutation.
            *overlay_fs.private_backing_remove_fault.lock() = Some(
                PrivateBackingRemoveFault::VerifyLookupAfter(1, VfsError::Io),
            );
            if use_rename {
                merged.rename(src_name, &merged, "a").unwrap();
            } else {
                merged.unlink("a", false).unwrap();
            }
            assert!(
                overlay_fs.private_backing_remove_fault.lock().is_some(),
                "[{tag}] commit path must not trigger a second verify-lookup"
            );
            *overlay_fs.private_backing_remove_fault.lock() = None;
            assert!(overlay_fs.retained_bindings.lock().is_empty());
            assert!(list_work_backings(&work).is_empty());

            drop(open_a);
            assert_eq!(
                observer.take_for(fs_id),
                alloc::vec![InodeId::new(ino)],
                "[{tag}] final close must notify retirement once"
            );

            drop(overlay_fs);
            drop(merged);
            drop(mount);
            drop(fs);
        }
    }

    // 3. Rename effect semantics:
    //    - Indeterminate target effect must NOT infer zero links or retire.
    //    - Effective target replacement with a trailing completion error
    //      (`SlotAfter::Source` + `Err(Io)`) MUST still commit retirement.
    for target_indeterminate in [true, false] {
        let tag = if target_indeterminate {
            "rename_effect_indeterminate"
        } else {
            "rename_effect_source_with_err"
        };
        let (fs, mount, merged, work) = make_lower_hardlink_overlay(&root, tag, b"orig");
        let fs_id = merged.mountpoint().filesystem_id();
        let overlay_fs = merged.entry().downcast::<OverlayDir>().unwrap().fs.clone();

        let node_a = merged.lookup_no_follow("a").unwrap();
        let ino = node_a.inode();
        assert_eq!(
            open_write(node_a.clone())
                .unwrap()
                .write_at(b"copy".as_slice(), 0),
            Ok(4)
        );
        let open_a = open_read(node_a).unwrap();
        merged.unlink("b", false).unwrap();

        let src = merged.create("src", CreateSpec::Regular, ATTR).unwrap();
        assert_eq!(
            open_write(src).unwrap().write_at(b"src!".as_slice(), 0),
            Ok(4)
        );

        if target_indeterminate {
            *overlay_fs.fault.lock() = Some(Box::new(|_, _, _, _, _, _| {
                Ok(NamespaceOutcome::rejected(
                    RenameEffect {
                        source: SlotAfter::Source,
                        target: SlotAfter::Indeterminate,
                    },
                    VfsError::Io,
                ))
            }));
            assert_eq!(merged.rename("src", &merged, "a").err(), Some(VfsError::Io));
            assert!(
                overlay_fs.fault.lock().is_none(),
                "[{tag}] fault hook must be consumed"
            );
            assert!(has_active_binding(&overlay_fs));
            assert_eq!(open_a.location().metadata().unwrap().nlink, 1);
            assert!(observer.take_for(fs_id).is_empty());

            // Dropping the open handle must NOT fire retirement because the
            // indeterminate rename never deduced zero links; unmount still
            // cleans up the retained private backing.
            drop(open_a);
            assert!(
                observer.take_for(fs_id).is_empty(),
                "[{tag}] indeterminate rename must not retire inode on close"
            );
        } else {
            *overlay_fs.fault.lock() = Some(Box::new(|txn, source, from, target, to, options| {
                let mut outcome = source.rename_in(txn, from, target, to, options)?;
                assert!(matches!(outcome.effect.target, SlotAfter::Source));
                outcome.status = Err(VfsError::Io);
                Ok(outcome)
            }));
            assert_eq!(merged.rename("src", &merged, "a").err(), Some(VfsError::Io));
            assert!(
                overlay_fs.fault.lock().is_none(),
                "[{tag}] fault hook must be consumed"
            );
            assert!(!has_active_binding(&overlay_fs));
            assert!(overlay_fs.retained_bindings.lock().is_empty());
            assert!(list_work_backings(&work).is_empty());
            assert_eq!(open_a.location().metadata().unwrap().nlink, 0);
            assert!(observer.take_for(fs_id).is_empty());

            drop(open_a);
            assert_eq!(
                observer.take_for(fs_id),
                alloc::vec![InodeId::new(ino)],
                "[{tag}] final close must notify retirement once"
            );
        }

        drop(overlay_fs);
        drop(merged);
        drop(mount);
        drop(fs);
        assert!(
            list_work_backings(&work).is_empty(),
            "[{tag}] unmount must clean up any retained private backing"
        );
    }
}
