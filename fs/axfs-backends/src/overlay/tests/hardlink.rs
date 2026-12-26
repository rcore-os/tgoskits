use ax_fs_ng::os::memory::test_support::lock_test_page_provider;
use axfs_ng_vfs::{CreateSpec, InodeId, Mountpoint};

use super::{
    super::{
        copy_up::{open_read, open_write},
        *,
    },
    support::{
        ATTR, RecordingObserver, isolated_root, list_work_backings, make_lower_hardlink_overlay,
        tmpfs_in,
    },
};

#[test]
fn overlay_lower_hardlink_alias_state_survives_owner_eviction_and_copy_up() {
    let _pages = lock_test_page_provider();
    let root = isolated_root();
    let domain = root.mountpoint().domain();
    let observer = RecordingObserver::register(domain);

    let lower = Mountpoint::new_root(&tmpfs_in(domain, None)).root_location();
    let upper = root.create("upper", CreateSpec::Directory, ATTR).unwrap();
    let work = root.create("work", CreateSpec::Directory, ATTR).unwrap();

    // Seed three lower hardlink pairs for:
    // (a/b) pure lower unlink across cache eviction,
    // (c/d) copy-up + unlink across cache eviction,
    // (e/f) copy-up + rename overwrite across cache eviction.
    for (first, second, payload) in [
        ("a", "b", b"ab".as_slice()),
        ("c", "d", b"cd".as_slice()),
        ("e", "f", b"ef".as_slice()),
    ] {
        let f = lower.create(first, CreateSpec::Regular, ATTR).unwrap();
        assert_eq!(open_write(f.clone()).unwrap().write_at(payload, 0), Ok(2));
        lower.link(second, &f).unwrap();
    }
    lower.mountpoint().set_readonly(true).unwrap();

    let fs = new_overlayfs(
        domain,
        OverlayOptions {
            lower_dirs: alloc::vec![lower],
            upper_dir: Some(upper),
            work_dir: Some(work),
        },
    )
    .unwrap();
    let mount = Mountpoint::new_root(&fs);
    let merged = mount.root_location();
    let fs_id = merged.mountpoint().filesystem_id();

    // 1. Pure lower hardlinks a/b: unlink a, evict all live dentries/owners, lookup b, unlink b.
    let node_a = merged.lookup_no_follow("a").unwrap();
    let ino_ab = node_a.inode();
    let token_ab = node_a.entry().retain_inode_identity().unwrap();
    drop(node_a);

    merged.unlink("a", false).unwrap();
    assert!(
        observer.take_for(fs_id).is_empty(),
        "unlinking first lower hardlink must not retire"
    );
    merged.entry().as_dir().unwrap().clear_cached_entries();

    let node_b = merged.lookup_no_follow("b").unwrap();
    assert_eq!(node_b.inode(), ino_ab);
    let open_b = open_read(node_b).unwrap();
    merged.unlink("b", false).unwrap();
    assert!(
        observer.take_for(fs_id).is_empty(),
        "open handle on final lower hardlink must defer retirement"
    );
    drop(open_b);
    assert_eq!(
        observer.take_for(fs_id),
        alloc::vec![InodeId::new(ino_ab)],
        "final owner drop after cache eviction must retire exactly once"
    );
    drop(token_ab);
    assert!(observer.take_for(fs_id).is_empty());

    // 2. Copy-up c, unlink c, evict owner/cache, lookup d (same inode), unlink d -> retire once.
    let node_c = merged.lookup_no_follow("c").unwrap();
    let ino_cd = node_c.inode();
    let token_cd = node_c.entry().retain_inode_identity().unwrap();
    assert_eq!(
        open_write(node_c).unwrap().write_at(b"c2".as_slice(), 0),
        Ok(2)
    );
    merged.unlink("c", false).unwrap();
    assert!(
        observer.take_for(fs_id).is_empty(),
        "unlinking copied-up alias must not retire while lower peer d remains"
    );
    merged.entry().as_dir().unwrap().clear_cached_entries();

    let node_d = merged.lookup_no_follow("d").unwrap();
    assert_eq!(node_d.inode(), ino_cd);
    let mut c_buf = [0u8; 2];
    assert_eq!(
        open_read(node_d.clone())
            .unwrap()
            .read_at(c_buf.as_mut_slice(), 0),
        Ok(2)
    );
    assert_eq!(
        &c_buf, b"c2",
        "remaining lower alias must preserve copied-up content after upper unlink + eviction"
    );
    drop(node_d);
    merged.unlink("d", false).unwrap();
    assert_eq!(
        observer.take_for(fs_id),
        alloc::vec![InodeId::new(ino_cd)],
        "removing remaining lower alias after copy-up + eviction must retire exactly once"
    );
    drop(token_cd);
    assert!(observer.take_for(fs_id).is_empty());

    // 3. Copy-up e, overwrite e via rename, evict owner/cache, lookup f (same inode), unlink f -> retire once.
    let node_e = merged.lookup_no_follow("e").unwrap();
    let ino_ef = node_e.inode();
    let token_ef = node_e.entry().retain_inode_identity().unwrap();
    assert_eq!(
        open_write(node_e).unwrap().write_at(b"e2".as_slice(), 0),
        Ok(2)
    );
    let repl = merged.create("repl", CreateSpec::Regular, ATTR).unwrap();
    drop(repl);
    merged.rename("repl", &merged, "e").unwrap();
    assert!(
        observer.take_for(fs_id).is_empty(),
        "rename-overwriting copied-up alias must not retire while lower peer f remains"
    );
    merged.entry().as_dir().unwrap().clear_cached_entries();

    let node_f = merged.lookup_no_follow("f").unwrap();
    assert_eq!(node_f.inode(), ino_ef);
    let mut e_buf = [0u8; 2];
    assert_eq!(
        open_read(node_f.clone())
            .unwrap()
            .read_at(e_buf.as_mut_slice(), 0),
        Ok(2)
    );
    assert_eq!(
        &e_buf, b"e2",
        "remaining lower alias must preserve copied-up content after rename overwrite + eviction"
    );
    drop(node_f);
    merged.unlink("f", false).unwrap();
    assert_eq!(
        observer.take_for(fs_id),
        alloc::vec![InodeId::new(ino_ef)],
        "removing final lower alias after copy-up + rename overwrite + eviction must retire \
         exactly once"
    );
    drop(token_ef);
    assert!(observer.take_for(fs_id).is_empty());
}

#[test]
fn overlay_reconstructed_upper_and_lower_aliases_share_owner_data_and_retirement() {
    let _pages = lock_test_page_provider();
    let root = isolated_root();
    let domain = root.mountpoint().domain();
    let observer = RecordingObserver::register(domain);

    let lower = Mountpoint::new_root(&tmpfs_in(domain, None)).root_location();
    let upper = root.create("upper", CreateSpec::Directory, ATTR).unwrap();
    let work = root.create("work", CreateSpec::Directory, ATTR).unwrap();

    // Four lower hardlink pairs covering all combinations of:
    // - lookup order: (upper then lower) vs (lower then upper)
    // - FD close order: (upper FD first) vs (lower FD first)
    let cases = [
        ("u1", "l1", false, true),
        ("u2", "l2", false, false),
        ("u3", "l3", true, true),
        ("u4", "l4", true, false),
    ];
    for (first, second, ..) in cases {
        let f = lower.create(first, CreateSpec::Regular, ATTR).unwrap();
        assert_eq!(
            open_write(f.clone())
                .unwrap()
                .write_at(b"orig".as_slice(), 0),
            Ok(4)
        );
        lower.link(second, &f).unwrap();
    }
    // Additional lower hardlink pairs for:
    // - (pa, pb): cross-dir rename into upper-only dir `d`, then rename `d` -> `e`,
    //   evict all caches, lower-first lookup on `pb`
    // - (ua, ub): unlink last visible upper alias `ua`, evict all caches,
    //   lower-first lookup on `ub`
    // - (ma, mb): missing private backing in work_dir propagates error
    for (first, second) in [("pa", "pb"), ("ua", "ub"), ("ma", "mb")] {
        let f = lower.create(first, CreateSpec::Regular, ATTR).unwrap();
        assert_eq!(
            open_write(f.clone())
                .unwrap()
                .write_at(b"orig".as_slice(), 0),
            Ok(4)
        );
        lower.link(second, &f).unwrap();
    }
    lower.mountpoint().set_readonly(true).unwrap();

    let fs = new_overlayfs(
        domain,
        OverlayOptions {
            lower_dirs: alloc::vec![lower],
            upper_dir: Some(upper),
            work_dir: Some(work.clone()),
        },
    )
    .unwrap();
    let mount = Mountpoint::new_root(&fs);
    let merged = mount.root_location();
    let fs_id = merged.mountpoint().filesystem_id();

    for (upper_name, lower_name, lookup_lower_first, close_upper_first) in cases {
        // Copy-up `upper_name`, keep only a watch token, then evict all cached dentries/owners.
        let initial = merged.lookup_no_follow(upper_name).unwrap();
        let ino = initial.inode();
        let token = initial.entry().retain_inode_identity().unwrap();
        assert_eq!(
            open_write(initial).unwrap().write_at(b"up01".as_slice(), 0),
            Ok(4)
        );
        merged.entry().as_dir().unwrap().clear_cached_entries();
        assert!(observer.take_for(fs_id).is_empty());

        // Reconstruct both aliases after eviction in the chosen lookup order.
        let (upper_loc, lower_loc) = if lookup_lower_first {
            let lower_loc = merged.lookup_no_follow(lower_name).unwrap();
            assert_eq!(lower_loc.inode(), ino);
            // Reading the lower alias immediately sees the promoted upper data
            // even before the upper path itself is looked up again.
            let mut buf = [0u8; 4];
            assert_eq!(
                open_read(lower_loc.clone())
                    .unwrap()
                    .read_at(buf.as_mut_slice(), 0),
                Ok(4)
            );
            assert_eq!(&buf, b"up01");

            let upper_loc = merged.lookup_no_follow(upper_name).unwrap();
            assert_eq!(upper_loc.inode(), ino);
            (upper_loc, lower_loc)
        } else {
            let upper_loc = merged.lookup_no_follow(upper_name).unwrap();
            let lower_loc = merged.lookup_no_follow(lower_name).unwrap();
            assert_eq!(upper_loc.inode(), ino);
            assert_eq!(lower_loc.inode(), ino);
            (upper_loc, lower_loc)
        };

        // Both aliases must share a single live owner and stay data-consistent.
        let upper_file = open_write(upper_loc.clone()).unwrap();
        let lower_file = open_write(lower_loc.clone()).unwrap();
        assert_eq!(upper_file.write_at(b"from".as_slice(), 0), Ok(4));
        let mut buf = [0u8; 4];
        assert_eq!(
            open_read(lower_loc.clone())
                .unwrap()
                .read_at(buf.as_mut_slice(), 0),
            Ok(4)
        );
        assert_eq!(&buf, b"from");

        assert_eq!(lower_file.write_at(b"peer".as_slice(), 0), Ok(4));
        assert_eq!(
            open_read(upper_loc.clone())
                .unwrap()
                .read_at(buf.as_mut_slice(), 0),
            Ok(4)
        );
        assert_eq!(&buf, b"peer");

        drop(upper_loc);
        drop(lower_loc);

        // Unlink both logical names while both FDs remain open.
        merged.unlink(upper_name, false).unwrap();
        assert!(observer.take_for(fs_id).is_empty());
        merged.unlink(lower_name, false).unwrap();
        assert!(
            observer.take_for(fs_id).is_empty(),
            "retirement must wait while both FDs are open"
        );
        merged.entry().as_dir().unwrap().clear_cached_entries();

        // Closing the first FD (in either order) must NOT retire; closing the
        // last FD must emit retirement exactly once.
        if close_upper_first {
            drop(upper_file);
            assert!(
                observer.take_for(fs_id).is_empty(),
                "closing upper FD while lower alias FD is still open must not retire"
            );
            drop(lower_file);
        } else {
            drop(lower_file);
            assert!(
                observer.take_for(fs_id).is_empty(),
                "closing lower alias FD while upper FD is still open must not retire"
            );
            drop(upper_file);
        }
        assert_eq!(
            observer.take_for(fs_id),
            alloc::vec![InodeId::new(ino)],
            "closing final open FD must emit retirement exactly once"
        );
        drop(token);
        assert!(observer.take_for(fs_id).is_empty());
        assert!(
            list_work_backings(&work).is_empty(),
            "private work_dir backing link must be removed when last logical link disappears"
        );
    }

    // 5. Cross-dir rename into an upper-only directory `d`, then rename `d` -> `e`,
    //    retain pure token, evict all caches, and lookup lower alias `pb` FIRST.
    {
        let node_pa = merged.lookup_no_follow("pa").unwrap();
        let ino = node_pa.inode();
        let token = node_pa.entry().retain_inode_identity().unwrap();
        assert_eq!(
            open_write(node_pa).unwrap().write_at(b"mv01".as_slice(), 0),
            Ok(4)
        );
        let dir_d = merged.create("d", CreateSpec::Directory, ATTR).unwrap();
        merged.rename("pa", &dir_d, "pa").unwrap();
        drop(dir_d);
        merged.rename("d", &merged, "e").unwrap();
        merged.entry().as_dir().unwrap().clear_cached_entries();
        assert!(observer.take_for(fs_id).is_empty());

        let loc_pb = merged.lookup_no_follow("pb").unwrap();
        assert_eq!(loc_pb.inode(), ino);
        assert_eq!(
            loc_pb.metadata().unwrap().nlink,
            2,
            "hidden work_dir backing link must not inflate logical nlink"
        );
        let mut buf = [0u8; 4];
        assert_eq!(
            open_read(loc_pb.clone())
                .unwrap()
                .read_at(buf.as_mut_slice(), 0),
            Ok(4)
        );
        assert_eq!(
            &buf, b"mv01",
            "lower-first read after upper-only parent directory rename must observe copied-up data"
        );

        let dir_e = merged.lookup_no_follow("e").unwrap();
        let loc_ea = dir_e.lookup_no_follow("pa").unwrap();
        assert_eq!(loc_ea.inode(), ino);
        assert_eq!(loc_ea.metadata().unwrap().nlink, 2);

        let fd_pb = open_write(loc_pb.clone()).unwrap();
        let fd_ea = open_write(loc_ea.clone()).unwrap();
        assert_eq!(fd_pb.write_at(b"mv02".as_slice(), 0), Ok(4));
        assert_eq!(
            open_read(loc_ea.clone())
                .unwrap()
                .read_at(buf.as_mut_slice(), 0),
            Ok(4)
        );
        assert_eq!(&buf, b"mv02");
        assert_eq!(fd_ea.write_at(b"mv03".as_slice(), 0), Ok(4));
        assert_eq!(
            open_read(loc_pb.clone())
                .unwrap()
                .read_at(buf.as_mut_slice(), 0),
            Ok(4)
        );
        assert_eq!(&buf, b"mv03");

        drop(loc_pb);
        drop(loc_ea);
        dir_e.unlink("pa", false).unwrap();
        assert!(observer.take_for(fs_id).is_empty());
        merged.unlink("pb", false).unwrap();
        assert!(observer.take_for(fs_id).is_empty());
        assert!(list_work_backings(&work).is_empty());
        drop(dir_e);
        merged.entry().as_dir().unwrap().clear_cached_entries();

        drop(fd_pb);
        assert!(observer.take_for(fs_id).is_empty());
        drop(fd_ea);
        assert_eq!(observer.take_for(fs_id), alloc::vec![InodeId::new(ino)]);
        drop(token);
        assert!(observer.take_for(fs_id).is_empty());
    }

    // 6. Unlink the last visible upper alias `ua`, evict all caches, then lookup
    //    the remaining lower alias `ub` and verify data preservation and single retirement.
    {
        let node_ua = merged.lookup_no_follow("ua").unwrap();
        let ino = node_ua.inode();
        let token = node_ua.entry().retain_inode_identity().unwrap();
        assert_eq!(
            open_write(node_ua).unwrap().write_at(b"ul01".as_slice(), 0),
            Ok(4)
        );
        merged.unlink("ua", false).unwrap();
        assert!(observer.take_for(fs_id).is_empty());
        merged.entry().as_dir().unwrap().clear_cached_entries();

        let loc_ub = merged.lookup_no_follow("ub").unwrap();
        assert_eq!(loc_ub.inode(), ino);
        assert_eq!(loc_ub.metadata().unwrap().nlink, 1);
        let mut buf = [0u8; 4];
        assert_eq!(
            open_read(loc_ub.clone())
                .unwrap()
                .read_at(buf.as_mut_slice(), 0),
            Ok(4)
        );
        assert_eq!(
            &buf, b"ul01",
            "lower alias must retain copied-up data after last visible upper link is unlinked"
        );

        let fd_ub = open_write(loc_ub.clone()).unwrap();
        assert_eq!(fd_ub.write_at(b"ul02".as_slice(), 0), Ok(4));
        assert_eq!(
            open_read(loc_ub.clone())
                .unwrap()
                .read_at(buf.as_mut_slice(), 0),
            Ok(4)
        );
        assert_eq!(&buf, b"ul02");
        drop(loc_ub);

        merged.unlink("ub", false).unwrap();
        assert!(observer.take_for(fs_id).is_empty());
        assert!(list_work_backings(&work).is_empty());
        assert_eq!(fd_ub.location().metadata().unwrap().nlink, 0);
        drop(fd_ub);
        assert_eq!(observer.take_for(fs_id), alloc::vec![InodeId::new(ino)]);
        drop(token);
        assert!(observer.take_for(fs_id).is_empty());
    }

    // 7. Missing promoted private backing must propagate an error rather than
    //    silently falling back to stale lower content.
    {
        let node_ma = merged.lookup_no_follow("ma").unwrap();
        let token = node_ma.entry().retain_inode_identity().unwrap();
        assert_eq!(
            open_write(node_ma).unwrap().write_at(b"ms01".as_slice(), 0),
            Ok(4)
        );
        merged.entry().as_dir().unwrap().clear_cached_entries();

        let backings = list_work_backings(&work);
        assert_eq!(backings.len(), 1);
        work.unlink(&backings[0], false).unwrap();

        assert_eq!(
            merged.lookup_no_follow("mb").err(),
            Some(VfsError::Io),
            "missing private backing for promoted identity must return error, not stale lower data"
        );
        drop(token);
    }

    // 8. Unmounting an overlay with an active private backing link cleans up
    //    work_dir without being pinned by a retained watch token.
    {
        let u_lower = Mountpoint::new_root(&tmpfs_in(domain, None)).root_location();
        let f = u_lower.create("x", CreateSpec::Regular, ATTR).unwrap();
        assert_eq!(
            open_write(f.clone())
                .unwrap()
                .write_at(b"old!".as_slice(), 0),
            Ok(4)
        );
        u_lower.link("y", &f).unwrap();
        u_lower.mountpoint().set_readonly(true).unwrap();

        let u_upper = root.create("u_upper", CreateSpec::Directory, ATTR).unwrap();
        let u_work = root.create("u_work", CreateSpec::Directory, ATTR).unwrap();
        let u_fs = new_overlayfs(
            domain,
            OverlayOptions {
                lower_dirs: alloc::vec![u_lower],
                upper_dir: Some(u_upper),
                work_dir: Some(u_work.clone()),
            },
        )
        .unwrap();
        let u_mount = Mountpoint::new_root(&u_fs);
        let u_merged = u_mount.root_location();

        let node_x = u_merged.lookup_no_follow("x").unwrap();
        let token = node_x.entry().retain_inode_identity().unwrap();
        assert_eq!(
            open_write(node_x).unwrap().write_at(b"new!".as_slice(), 0),
            Ok(4)
        );
        drop(u_merged);
        drop(u_mount);
        drop(u_fs);

        let mut leftover = alloc::vec::Vec::new();
        u_work
            .read_dir(
                axfs_ng_vfs::DirectoryCursor::START,
                &mut |name: &[u8], _, _, _| {
                    if let Ok(name) = core::str::from_utf8(name)
                        && name.starts_with(".overlay-backing-")
                    {
                        leftover.push(alloc::string::String::from(name));
                    }
                    true
                },
            )
            .unwrap();
        assert!(
            leftover.is_empty(),
            "unmounting overlay must clean up private backing links even while watch token is held"
        );
        drop(token);
    }

    // 9. Upper backend without hardlink support (FAT) must explicitly reject
    //    copy-up of a multi-link lower file rather than succeeding without
    //    shared backing guarantees.
    {
        let fat_lower = Mountpoint::new_root(&tmpfs_in(domain, None)).root_location();
        let f = fat_lower.create("hl1", CreateSpec::Regular, ATTR).unwrap();
        assert_eq!(
            open_write(f.clone())
                .unwrap()
                .write_at(b"orig".as_slice(), 0),
            Ok(4)
        );
        fat_lower.link("hl2", &f).unwrap();
        fat_lower.mountpoint().set_readonly(true).unwrap();

        let (fat_fs, _fat_storage) = crate::fat::test_memory_fat_filesystem(domain);
        let fat_root = Mountpoint::new_root(&fat_fs).root_location();
        let fat_upper = fat_root
            .create("upper", CreateSpec::Directory, ATTR)
            .unwrap();
        let fat_work = fat_root
            .create("work", CreateSpec::Directory, ATTR)
            .unwrap();

        let ovl = new_overlayfs(
            domain,
            OverlayOptions {
                lower_dirs: alloc::vec![fat_lower],
                upper_dir: Some(fat_upper),
                work_dir: Some(fat_work),
            },
        )
        .unwrap();
        let ovl_mount = Mountpoint::new_root(&ovl);
        let ovl_merged = ovl_mount.root_location();
        let node_hl1 = ovl_merged.lookup_no_follow("hl1").unwrap();
        assert!(
            open_write(node_hl1)
                .unwrap()
                .write_at(b"fail".as_slice(), 0)
                .is_err(),
            "copy-up of multi-link lower file on non-hardlink upper backend must be rejected"
        );
    }
}

#[test]
fn overlay_hardlink_recovery_without_watch_token_and_pure_lower_hide() {
    #[derive(Clone, Copy, Debug)]
    enum TokenMode {
        NoToken,
        DropBeforeEvict,
        HoldToken,
    }

    let _pages = lock_test_page_provider();
    let root = isolated_root();
    let domain = root.mountpoint().domain();

    // 1. Copy-up `a` to "ul01", unlink `a`, evict caches, lookup `b` across all 3 token modes.
    for (idx, mode) in [
        TokenMode::NoToken,
        TokenMode::DropBeforeEvict,
        TokenMode::HoldToken,
    ]
    .into_iter()
    .enumerate()
    {
        let (fs, mount, merged, work) =
            make_lower_hardlink_overlay(&root, &alloc::format!("unlink_a_{idx}"), b"orig");
        let node_a = merged.lookup_no_follow("a").unwrap();
        let ino = node_a.inode();
        let old_owner = Arc::downgrade(&node_a.entry().downcast::<OverlayFile>().unwrap().owner);
        let token = match mode {
            TokenMode::NoToken => None,
            TokenMode::DropBeforeEvict | TokenMode::HoldToken => {
                Some(node_a.entry().retain_inode_identity().unwrap())
            }
        };
        assert_eq!(
            open_write(node_a).unwrap().write_at(b"ul01".as_slice(), 0),
            Ok(4)
        );
        merged.unlink("a", false).unwrap();
        let held_token = match mode {
            TokenMode::NoToken => None,
            TokenMode::DropBeforeEvict => {
                drop(token);
                None
            }
            TokenMode::HoldToken => token,
        };
        merged.entry().as_dir().unwrap().clear_cached_entries();
        assert!(
            old_owner.upgrade().is_none(),
            "[{mode:?}] old InodeOwner must be evicted after cache clear"
        );

        let loc_b = merged.lookup_no_follow("b").unwrap();
        let mut buf = [0u8; 4];
        assert_eq!(
            open_read(loc_b.clone())
                .unwrap()
                .read_at(buf.as_mut_slice(), 0),
            Ok(4)
        );
        assert_eq!(
            &buf, b"ul01",
            "[{mode:?}] lower alias `b` must read copied-up `ul01` after `a` unlink + eviction"
        );
        assert_eq!(
            loc_b.inode(),
            ino,
            "[{mode:?}] lower alias `b` must keep logical inode after eviction"
        );
        assert_eq!(
            loc_b.metadata().unwrap().nlink,
            1,
            "[{mode:?}] logical nlink of `b` must be 1 (excluding private backing link)"
        );

        // Further write + evict must stay consistent.
        assert_eq!(
            open_write(loc_b).unwrap().write_at(b"ul02".as_slice(), 0),
            Ok(4)
        );
        merged.entry().as_dir().unwrap().clear_cached_entries();
        let loc_b2 = merged.lookup_no_follow("b").unwrap();
        assert_eq!(
            open_read(loc_b2.clone())
                .unwrap()
                .read_at(buf.as_mut_slice(), 0),
            Ok(4)
        );
        assert_eq!(
            &buf, b"ul02",
            "[{mode:?}] second write must survive eviction"
        );
        assert_eq!(loc_b2.metadata().unwrap().nlink, 1);
        drop(loc_b2);

        merged.unlink("b", false).unwrap();
        assert!(
            list_work_backings(&work).is_empty(),
            "[{mode:?}] private backing link must be removed once last logical link disappears"
        );
        drop(held_token);
        drop(merged);
        drop(mount);
        drop(fs);
    }

    // 2. Keep `a` linked, copy-up `a` to "ul01", evict caches, check both upper-first and lower-first
    //    reconstructions across all 3 token modes.
    for (idx, mode) in [
        TokenMode::NoToken,
        TokenMode::DropBeforeEvict,
        TokenMode::HoldToken,
    ]
    .into_iter()
    .enumerate()
    {
        for lower_first in [false, true] {
            let (fs, mount, merged, work) = make_lower_hardlink_overlay(
                &root,
                &alloc::format!("keep_a_{idx}_{}", usize::from(lower_first)),
                b"orig",
            );
            let node_a = merged.lookup_no_follow("a").unwrap();
            let ino = node_a.inode();
            let old_owner =
                Arc::downgrade(&node_a.entry().downcast::<OverlayFile>().unwrap().owner);
            let token = match mode {
                TokenMode::NoToken => None,
                TokenMode::DropBeforeEvict | TokenMode::HoldToken => {
                    Some(node_a.entry().retain_inode_identity().unwrap())
                }
            };
            assert_eq!(
                open_write(node_a).unwrap().write_at(b"ul01".as_slice(), 0),
                Ok(4)
            );
            let held_token = match mode {
                TokenMode::NoToken => None,
                TokenMode::DropBeforeEvict => {
                    drop(token);
                    None
                }
                TokenMode::HoldToken => token,
            };
            merged.entry().as_dir().unwrap().clear_cached_entries();
            assert!(
                old_owner.upgrade().is_none(),
                "[{mode:?} lower_first={lower_first}] old owner must be dropped"
            );

            let (loc_a, loc_b) = if lower_first {
                let b = merged.lookup_no_follow("b").unwrap();
                let mut buf = [0u8; 4];
                assert_eq!(
                    open_read(b.clone()).unwrap().read_at(buf.as_mut_slice(), 0),
                    Ok(4)
                );
                assert_eq!(&buf, b"ul01");
                let a = merged.lookup_no_follow("a").unwrap();
                (a, b)
            } else {
                let a = merged.lookup_no_follow("a").unwrap();
                let b = merged.lookup_no_follow("b").unwrap();
                (a, b)
            };
            assert_eq!(loc_a.inode(), ino);
            assert_eq!(loc_b.inode(), ino);
            assert_eq!(loc_a.metadata().unwrap().nlink, 2);
            assert_eq!(loc_b.metadata().unwrap().nlink, 2);

            let mut buf = [0u8; 4];
            assert_eq!(
                open_write(loc_b.clone())
                    .unwrap()
                    .write_at(b"ul02".as_slice(), 0),
                Ok(4)
            );
            assert_eq!(
                open_read(loc_a.clone())
                    .unwrap()
                    .read_at(buf.as_mut_slice(), 0),
                Ok(4)
            );
            assert_eq!(&buf, b"ul02");
            drop(loc_a);
            drop(loc_b);
            merged.unlink("a", false).unwrap();
            merged.unlink("b", false).unwrap();
            assert!(list_work_backings(&work).is_empty());
            drop(held_token);
            drop(merged);
            drop(mount);
            drop(fs);
        }
    }

    // 3. Pure-lower hide `a` (without copy-up), evict caches, then write `b`:
    //    consumed lower slot `a` must not be forgotten, so writing `b` must not create
    //    an unnecessary private backing link.
    {
        let (fs, mount, merged, work) =
            make_lower_hardlink_overlay(&root, "pure_lower_hide", b"orig");
        let node_a = merged.lookup_no_follow("a").unwrap();
        let old_owner = Arc::downgrade(&node_a.entry().downcast::<OverlayFile>().unwrap().owner);
        drop(node_a);
        merged.unlink("a", false).unwrap();
        merged.entry().as_dir().unwrap().clear_cached_entries();
        assert!(
            old_owner.upgrade().is_none(),
            "old owner must be evicted after pure-lower hide + cache clear"
        );

        let loc_b = merged.lookup_no_follow("b").unwrap();
        assert_eq!(
            loc_b.metadata().unwrap().nlink,
            1,
            "pure-lower alias `b` must report nlink=1 after sibling `a` was hidden and evicted"
        );
        assert_eq!(
            open_write(loc_b.clone())
                .unwrap()
                .write_at(b"solo".as_slice(), 0),
            Ok(4)
        );
        assert!(
            list_work_backings(&work).is_empty(),
            "writing sole remaining lower alias after sibling was hidden must not create a \
             private backing link"
        );
        let overlay_fs = merged.entry().downcast::<OverlayDir>().unwrap().fs.clone();
        assert!(
            overlay_fs.retained_bindings.lock().is_empty(),
            "once all lower aliases are consumed without a private backing link, Active retention \
             must be released"
        );
        drop(overlay_fs);
        drop(loc_b);
        merged.unlink("b", false).unwrap();
        assert!(list_work_backings(&work).is_empty());
        drop(merged);
        drop(mount);
        drop(fs);
    }

    // 4. Plain lookups, unmodified multi-link files, and single-link normal copy-up
    //    must not accumulate permanent mount-scoped Active retention entries.
    {
        let lower = Mountpoint::new_root(&tmpfs_in(domain, None)).root_location();
        let single = lower.create("single", CreateSpec::Regular, ATTR).unwrap();
        assert_eq!(
            open_write(single).unwrap().write_at(b"one!".as_slice(), 0),
            Ok(4)
        );
        let pair = lower.create("p1", CreateSpec::Regular, ATTR).unwrap();
        assert_eq!(
            open_write(pair.clone())
                .unwrap()
                .write_at(b"two!".as_slice(), 0),
            Ok(4)
        );
        lower.link("p2", &pair).unwrap();
        lower.mountpoint().set_readonly(true).unwrap();

        let upper = root
            .create("no_retain_upper", CreateSpec::Directory, ATTR)
            .unwrap();
        let work = root
            .create("no_retain_work", CreateSpec::Directory, ATTR)
            .unwrap();
        let fs = new_overlayfs(
            domain,
            OverlayOptions {
                lower_dirs: alloc::vec![lower],
                upper_dir: Some(upper),
                work_dir: Some(work.clone()),
            },
        )
        .unwrap();
        let mount = Mountpoint::new_root(&fs);
        let merged = mount.root_location();
        let overlay_fs = merged.entry().downcast::<OverlayDir>().unwrap().fs.clone();

        // Plain lookup of unmodified single-link and multi-link files.
        let _ = merged.lookup_no_follow("single").unwrap();
        let _ = merged.lookup_no_follow("p1").unwrap();
        let _ = merged.lookup_no_follow("p2").unwrap();
        assert!(overlay_fs.retained_bindings.lock().is_empty());

        // Single-link normal copy-up must not retain Active or create a private link.
        let s = merged.lookup_no_follow("single").unwrap();
        assert_eq!(
            open_write(s).unwrap().write_at(b"edit".as_slice(), 0),
            Ok(4)
        );
        assert!(overlay_fs.retained_bindings.lock().is_empty());
        assert!(list_work_backings(&work).is_empty());

        drop(overlay_fs);
        drop(merged);
        drop(mount);
        drop(fs);
    }
}
