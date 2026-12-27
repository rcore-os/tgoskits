use ax_fs_ng::os::memory::test_support::lock_test_page_provider;
use axfs_ng_vfs::{CreateSpec, InodeId, Mountpoint, RenameOptions};

use super::{
    super::{
        copy_up::{open_read, open_write},
        *,
    },
    support::{ATTR, RecordingObserver, isolated_root, tmpfs_in},
};

#[test]
fn overlay_inode_identity_survives_cache_eviction_and_copy_up() {
    let _pages = lock_test_page_provider();
    let root = isolated_root();
    let domain = root.mountpoint().domain();
    let observer = RecordingObserver::register(domain);

    let lower = Mountpoint::new_root(&tmpfs_in(domain, None)).root_location();
    let upper = root.create("upper", CreateSpec::Directory, ATTR).unwrap();
    let work = root.create("work", CreateSpec::Directory, ATTR).unwrap();
    let lower_dir = lower.create("sub", CreateSpec::Directory, ATTR).unwrap();
    let lower_file = lower_dir
        .create("item.txt", CreateSpec::Regular, ATTR)
        .unwrap();
    assert_eq!(
        open_write(lower_file)
            .unwrap()
            .write_at(b"v1".as_slice(), 0),
        Ok(2)
    );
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

    let sub = merged.lookup_no_follow("sub").unwrap();
    let item = sub.lookup_no_follow("item.txt").unwrap();
    let sub_ino = sub.inode();
    let item_ino = item.inode();
    let sub_token = sub
        .entry()
        .retain_inode_identity()
        .expect("overlay dir must provide identity token");
    let item_token = item
        .entry()
        .retain_inode_identity()
        .expect("overlay file must provide identity token");
    drop(item);
    drop(sub);

    // Evict cached overlay dentries while still linked: no retirement, same inodes on lookup.
    merged.entry().as_dir().unwrap().clear_cached_entries();
    assert!(observer.take_for(fs_id).is_empty());

    let sub_again = merged.lookup_no_follow("sub").unwrap();
    let item_again = sub_again.lookup_no_follow("item.txt").unwrap();
    assert_eq!(sub_again.inode(), sub_ino);
    assert_eq!(item_again.inode(), item_ino);

    // Copy-up via write, then evict again: inode identities stay identical across upper promotion.
    assert_eq!(
        open_write(item_again)
            .unwrap()
            .write_at(b"v2".as_slice(), 0),
        Ok(2)
    );
    drop(sub_again);
    merged.entry().as_dir().unwrap().clear_cached_entries();
    assert!(observer.take_for(fs_id).is_empty());

    let sub_copied = merged.lookup_no_follow("sub").unwrap();
    let item_copied = sub_copied.lookup_no_follow("item.txt").unwrap();
    assert_eq!(sub_copied.inode(), sub_ino);
    assert_eq!(item_copied.inode(), item_ino);

    // Unlink item while open defers retirement until final ref drops.
    let open_item = open_read(item_copied).unwrap();
    sub_copied.unlink("item.txt", false).unwrap();
    assert!(observer.take_for(fs_id).is_empty());
    drop(open_item);
    assert_eq!(
        observer.take_for(fs_id),
        alloc::vec![InodeId::new(item_ino)]
    );

    // Recreating at the same name receives a new inode even while old token is still held.
    let recreated = sub_copied
        .create("item.txt", CreateSpec::Regular, ATTR)
        .unwrap();
    assert_ne!(recreated.inode(), item_ino);
    drop(recreated);
    drop(sub_copied);

    // Unmount proceeds cleanly even while tokens remain alive.
    drop(merged);
    drop(mount);
    drop(fs);
    drop(item_token);
    drop(sub_token);
}

#[test]
fn overlay_rename_overwrite_and_lower_hardlink_retirement() {
    let _pages = lock_test_page_provider();
    let root = isolated_root();
    let domain = root.mountpoint().domain();
    let observer = RecordingObserver::register(domain);

    let lower = Mountpoint::new_root(&tmpfs_in(domain, None)).root_location();
    let upper = root.create("upper", CreateSpec::Directory, ATTR).unwrap();
    let work = root.create("work", CreateSpec::Directory, ATTR).unwrap();

    // Seed lower with a two-link hardlink pair and a single-link target for rename overwrite.
    let hl_a = lower.create("hl_a", CreateSpec::Regular, ATTR).unwrap();
    assert_eq!(
        open_write(hl_a.clone())
            .unwrap()
            .write_at(b"hl".as_slice(), 0),
        Ok(2)
    );
    lower.link("hl_b", &hl_a).unwrap();
    let lower_victim = lower
        .create("lower_victim", CreateSpec::Regular, ATTR)
        .unwrap();
    assert_eq!(
        open_write(lower_victim)
            .unwrap()
            .write_at(b"lv".as_slice(), 0),
        Ok(2)
    );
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

    // 1. Rename overwrite of an open lower-only target defers retirement until close.
    let src = merged.create("src", CreateSpec::Regular, ATTR).unwrap();
    let victim = merged.lookup_no_follow("lower_victim").unwrap();
    let victim_ino = victim.inode();
    let open_victim = open_read(victim).unwrap();
    merged.rename("src", &merged, "lower_victim").unwrap();
    assert!(
        observer.take_for(fs_id).is_empty(),
        "open overwritten overlay target must not retire before close"
    );
    drop(open_victim);
    assert_eq!(
        observer.take_for(fs_id),
        alloc::vec![InodeId::new(victim_ino)]
    );

    // 2. Same-inode hardlink rename no-op and rejected RENAME_EXCHANGE must not retire.
    merged.link("src_alias", &src).unwrap();
    let src_ino = src.inode();
    merged.rename("lower_victim", &merged, "src_alias").unwrap();
    assert!(observer.take_for(fs_id).is_empty());
    let other = merged.create("other", CreateSpec::Regular, ATTR).unwrap();
    assert_eq!(
        merged.rename_with_options("lower_victim", &merged, "other", RenameOptions::EXCHANGE),
        Err(VfsError::OperationNotSupported)
    );
    assert!(observer.take_for(fs_id).is_empty());
    assert_eq!(
        merged.lookup_no_follow("lower_victim").unwrap().inode(),
        src_ino
    );
    drop(src);
    drop(other);

    // 3. Moving an upper directory does not retire the moved dir; overwriting an empty dir retires the victim dir.
    let dir_src = merged
        .create("dir_src", CreateSpec::Directory, ATTR)
        .unwrap();
    let dir_dst = merged
        .create("dir_dst", CreateSpec::Directory, ATTR)
        .unwrap();
    let dir_src_ino = dir_src.inode();
    let dir_dst_ino = dir_dst.inode();
    drop(dir_dst);
    merged.rename("dir_src", &merged, "dir_dst").unwrap();
    assert_eq!(
        observer.take_for(fs_id),
        alloc::vec![InodeId::new(dir_dst_ino)]
    );
    assert_eq!(
        merged.lookup_no_follow("dir_dst").unwrap().inode(),
        dir_src_ino
    );
    drop(dir_src);

    // 4. Lower-only hardlink pair: unlinking first alias does NOT retire while second alias remains.
    let ovl_a = merged.lookup_no_follow("hl_a").unwrap();
    let ovl_b = merged.lookup_no_follow("hl_b").unwrap();
    let hl_ino = ovl_a.inode();
    assert_eq!(ovl_b.inode(), hl_ino);
    drop(ovl_a);
    drop(ovl_b);
    merged.unlink("hl_a", false).unwrap();
    assert!(
        observer.take_for(fs_id).is_empty(),
        "unlinking one lower hardlink alias must not retire while another alias exists"
    );
    merged.unlink("hl_b", false).unwrap();
    assert_eq!(observer.take_for(fs_id), alloc::vec![InodeId::new(hl_ino)]);
}

#[test]
fn overlay_over_fat_retains_native_identity_across_cache_eviction_and_copy_up() {
    let _pages = lock_test_page_provider();
    let domain = VfsDomain::new();
    let observer = RecordingObserver::register(&domain);

    // 1. Overlay with both lower and upper backed by FAT: verifies that overlay
    //    watch identity tokens propagate native FAT reservations for lower,
    //    upper, directories, and copy-up targets across full cache eviction
    //    and FAT slab ID reuse, without pinning FAT unmount or block storage.
    let (lower_fat, lower_storage) = crate::fat::test_memory_fat_filesystem(&domain);
    let lower_mount = Mountpoint::new_root(&lower_fat);
    let lower_root = lower_mount.root_location();
    let lower_sub = lower_root
        .create("sub", CreateSpec::Directory, ATTR)
        .unwrap();
    let lower_target = lower_sub
        .create("watched.txt", CreateSpec::Regular, ATTR)
        .unwrap();
    assert_eq!(
        open_write(lower_target)
            .unwrap()
            .write_at(b"fat-v1".as_slice(), 0),
        Ok(6)
    );
    let unrelated_lower = ["u1.txt", "u2.txt", "u3.txt", "u4.txt", "u5.txt", "u6.txt"];
    for name in unrelated_lower {
        let entry = lower_root.create(name, CreateSpec::Regular, ATTR).unwrap();
        drop(entry);
    }
    drop(lower_sub);
    lower_root.entry().as_dir().unwrap().clear_cached_entries();
    lower_root.mountpoint().set_readonly(true).unwrap();

    let (upper_fat, upper_storage) = crate::fat::test_memory_fat_filesystem(&domain);
    let upper_mount = Mountpoint::new_root(&upper_fat);
    let upper_root = upper_mount.root_location();
    let upper_dir = upper_root
        .create("upper", CreateSpec::Directory, ATTR)
        .unwrap();
    let work_dir = upper_root
        .create("work", CreateSpec::Directory, ATTR)
        .unwrap();
    let upper_target = upper_dir
        .create("upper_only.txt", CreateSpec::Regular, ATTR)
        .unwrap();
    drop(upper_target);
    let unrelated_upper = ["x1.txt", "x2.txt", "x3.txt", "x4.txt", "x5.txt", "x6.txt"];
    for name in unrelated_upper {
        let entry = upper_dir.create(name, CreateSpec::Regular, ATTR).unwrap();
        drop(entry);
    }

    let overlay_fs = new_overlayfs(
        &domain,
        OverlayOptions {
            lower_dirs: alloc::vec![lower_root.clone()],
            upper_dir: Some(upper_dir.clone()),
            work_dir: Some(work_dir.clone()),
        },
    )
    .unwrap();
    let overlay_mount = Mountpoint::new_root(&overlay_fs);
    let merged = overlay_mount.root_location();
    let overlay_fs_id = merged.mountpoint().filesystem_id();

    let sub = merged.lookup_no_follow("sub").unwrap();
    let watched_lower = sub.lookup_no_follow("watched.txt").unwrap();
    let watched_upper = merged.lookup_no_follow("upper_only.txt").unwrap();
    let sub_ino = sub.inode();
    let lower_ino = watched_lower.inode();
    let upper_ino = watched_upper.inode();
    let sub_token = sub
        .entry()
        .retain_inode_identity()
        .expect("overlay dir over FAT must retain identity");
    let lower_token = watched_lower
        .entry()
        .retain_inode_identity()
        .expect("overlay lower file over FAT must retain identity");
    let upper_token = watched_upper
        .entry()
        .retain_inode_identity()
        .expect("overlay upper file over FAT must retain identity");
    drop(watched_lower);
    drop(watched_upper);
    drop(sub);

    // Clear both overlay and native FAT caches so unreserved FAT IDs return to the slab.
    merged.entry().as_dir().unwrap().clear_cached_entries();
    lower_root.entry().as_dir().unwrap().clear_cached_entries();
    upper_dir.entry().as_dir().unwrap().clear_cached_entries();
    assert!(observer.take_for(overlay_fs_id).is_empty());

    // Look up unrelated files to force FAT slab ID allocation/reuse and verify
    // none collide with the retained overlay identities.
    for name in unrelated_lower.into_iter().chain(unrelated_upper) {
        let other = merged.lookup_no_follow(name).unwrap();
        assert_ne!(other.inode(), sub_ino);
        assert_ne!(other.inode(), lower_ino);
        assert_ne!(other.inode(), upper_ino);
        drop(other);
    }
    merged.entry().as_dir().unwrap().clear_cached_entries();
    lower_root.entry().as_dir().unwrap().clear_cached_entries();
    upper_dir.entry().as_dir().unwrap().clear_cached_entries();

    let sub_again = merged.lookup_no_follow("sub").unwrap();
    let lower_again = sub_again.lookup_no_follow("watched.txt").unwrap();
    let upper_again = merged.lookup_no_follow("upper_only.txt").unwrap();
    assert_eq!(sub_again.inode(), sub_ino);
    assert_eq!(lower_again.inode(), lower_ino);
    assert_eq!(upper_again.inode(), upper_ino);
    drop(lower_again);
    drop(upper_again);
    drop(sub_again);

    // Unlink upper-only file over FAT retires exactly once and recreation gets a fresh inode.
    merged.unlink("upper_only.txt", false).unwrap();
    assert_eq!(
        observer.take_for(overlay_fs_id),
        alloc::vec![InodeId::new(upper_ino)]
    );
    let recreated_upper = merged
        .create("upper_only.txt", CreateSpec::Regular, ATTR)
        .unwrap();
    assert_ne!(recreated_upper.inode(), upper_ino);
    drop(recreated_upper);

    // Unmounting overlay and both FAT backends succeeds while watch tokens remain alive.
    drop(merged);
    drop(overlay_mount);
    drop(overlay_fs);
    drop(upper_dir);
    drop(work_dir);
    drop(upper_root);
    drop(upper_mount);
    drop(upper_fat);
    drop(lower_root);
    drop(lower_mount);
    drop(lower_fat);
    assert_eq!(
        Arc::strong_count(&lower_storage),
        1,
        "overlay watch tokens must not pin lower FAT mount or storage"
    );
    assert_eq!(
        Arc::strong_count(&upper_storage),
        1,
        "overlay watch tokens must not pin upper FAT mount or storage"
    );
    drop(sub_token);
    drop(lower_token);
    drop(upper_token);

    // 2. Overlay with lower FAT and writable tmpfs upper: verifies copy-up from
    //    lower FAT preserves overlay identity across cache eviction & FAT slab
    //    churn, and whiteout unlink retires exactly once without pinning FAT.
    let (copy_fat, copy_storage) = crate::fat::test_memory_fat_filesystem(&domain);
    let copy_lower_mount = Mountpoint::new_root(&copy_fat);
    let copy_lower_root = copy_lower_mount.root_location();
    let copy_lower_sub = copy_lower_root
        .create("sub", CreateSpec::Directory, ATTR)
        .unwrap();
    let copy_lower_file = copy_lower_sub
        .create("watched.txt", CreateSpec::Regular, ATTR)
        .unwrap();
    assert_eq!(
        open_write(copy_lower_file)
            .unwrap()
            .write_at(b"fat-v1".as_slice(), 0),
        Ok(6)
    );
    for name in unrelated_lower {
        let entry = copy_lower_root
            .create(name, CreateSpec::Regular, ATTR)
            .unwrap();
        drop(entry);
    }
    drop(copy_lower_sub);
    copy_lower_root
        .entry()
        .as_dir()
        .unwrap()
        .clear_cached_entries();
    copy_lower_root.mountpoint().set_readonly(true).unwrap();

    let tmp_root = Mountpoint::new_root(&tmpfs_in(&domain, None)).root_location();
    let tmp_upper = tmp_root
        .create("upper", CreateSpec::Directory, ATTR)
        .unwrap();
    let tmp_work = tmp_root
        .create("work", CreateSpec::Directory, ATTR)
        .unwrap();

    let copy_overlay_fs = new_overlayfs(
        &domain,
        OverlayOptions {
            lower_dirs: alloc::vec![copy_lower_root.clone()],
            upper_dir: Some(tmp_upper),
            work_dir: Some(tmp_work),
        },
    )
    .unwrap();
    let copy_overlay_mount = Mountpoint::new_root(&copy_overlay_fs);
    let copy_merged = copy_overlay_mount.root_location();
    let copy_fs_id = copy_merged.mountpoint().filesystem_id();

    let c_sub = copy_merged.lookup_no_follow("sub").unwrap();
    let c_file = c_sub.lookup_no_follow("watched.txt").unwrap();
    let c_sub_ino = c_sub.inode();
    let c_file_ino = c_file.inode();
    let c_sub_token = c_sub.entry().retain_inode_identity().unwrap();
    let c_file_token = c_file.entry().retain_inode_identity().unwrap();
    drop(c_file);
    drop(c_sub);

    // Evict caches, churn FAT IDs, verify stable overlay identity before copy-up.
    copy_merged.entry().as_dir().unwrap().clear_cached_entries();
    copy_lower_root
        .entry()
        .as_dir()
        .unwrap()
        .clear_cached_entries();
    for name in unrelated_lower {
        let other = copy_merged.lookup_no_follow(name).unwrap();
        assert_ne!(other.inode(), c_sub_ino);
        assert_ne!(other.inode(), c_file_ino);
        drop(other);
    }
    let c_sub_before = copy_merged.lookup_no_follow("sub").unwrap();
    let c_file_before = c_sub_before.lookup_no_follow("watched.txt").unwrap();
    assert_eq!(c_sub_before.inode(), c_sub_ino);
    assert_eq!(c_file_before.inode(), c_file_ino);

    // Copy-up lower FAT directory `sub` onto tmpfs upper (by creating a child
    // inside `sub`), then evict caches and churn FAT slab IDs again.
    let upper_child = c_sub_before
        .create("child_upper.txt", CreateSpec::Regular, ATTR)
        .unwrap();
    let upper_child_ino = upper_child.inode();
    let upper_child_token = upper_child.entry().retain_inode_identity().unwrap();
    drop(upper_child);
    drop(c_file_before);
    drop(c_sub_before);
    copy_merged.entry().as_dir().unwrap().clear_cached_entries();
    copy_lower_root
        .entry()
        .as_dir()
        .unwrap()
        .clear_cached_entries();
    for name in unrelated_lower {
        let other = copy_merged.lookup_no_follow(name).unwrap();
        assert_ne!(other.inode(), c_sub_ino);
        assert_ne!(other.inode(), c_file_ino);
        assert_ne!(other.inode(), upper_child_ino);
        drop(other);
    }
    let c_sub_after = copy_merged.lookup_no_follow("sub").unwrap();
    let c_file_after = c_sub_after.lookup_no_follow("watched.txt").unwrap();
    let c_upper_child_after = c_sub_after.lookup_no_follow("child_upper.txt").unwrap();
    assert_eq!(c_sub_after.inode(), c_sub_ino);
    assert_eq!(c_file_after.inode(), c_file_ino);
    assert_eq!(c_upper_child_after.inode(), upper_child_ino);
    drop(c_upper_child_after);

    // Whiteout unlink of lower FAT file defers retirement until final open handle drops.
    let open_lower = open_read(c_file_after).unwrap();
    c_sub_after.unlink("watched.txt", false).unwrap();
    assert!(observer.take_for(copy_fs_id).is_empty());
    drop(open_lower);
    assert_eq!(
        observer.take_for(copy_fs_id),
        alloc::vec![InodeId::new(c_file_ino)]
    );
    drop(c_sub_after);

    // Unmount overlay and lower FAT while watch tokens remain alive.
    drop(copy_merged);
    drop(copy_overlay_mount);
    drop(copy_overlay_fs);
    drop(copy_lower_root);
    drop(copy_lower_mount);
    drop(copy_fat);
    assert_eq!(
        Arc::strong_count(&copy_storage),
        1,
        "overlay copy-up watch tokens must not pin lower FAT mount or storage"
    );
    drop(upper_child_token);
    drop(c_sub_token);
    drop(c_file_token);

    // 3. Overlay with lower tmpfs and upper FAT: copy-up a directory onto upper
    //    FAT, evict all caches, churn upper FAT slab IDs, and verify the copied-up
    //    directory and new upper FAT file preserve their overlay identities.
    let tmp_lower_root = Mountpoint::new_root(&tmpfs_in(&domain, None)).root_location();
    tmp_lower_root
        .create("promoted_dir", CreateSpec::Directory, ATTR)
        .unwrap();
    tmp_lower_root.mountpoint().set_readonly(true).unwrap();

    let (fat_up, fat_up_storage) = crate::fat::test_memory_fat_filesystem(&domain);
    let fat_up_mount = Mountpoint::new_root(&fat_up);
    let fat_up_root = fat_up_mount.root_location();
    let fat_upper_dir = fat_up_root
        .create("upper", CreateSpec::Directory, ATTR)
        .unwrap();
    let fat_work_dir = fat_up_root
        .create("work", CreateSpec::Directory, ATTR)
        .unwrap();
    for name in unrelated_upper {
        let entry = fat_upper_dir
            .create(name, CreateSpec::Regular, ATTR)
            .unwrap();
        drop(entry);
    }

    let up_overlay_fs = new_overlayfs(
        &domain,
        OverlayOptions {
            lower_dirs: alloc::vec![tmp_lower_root],
            upper_dir: Some(fat_upper_dir.clone()),
            work_dir: Some(fat_work_dir.clone()),
        },
    )
    .unwrap();
    let up_overlay_mount = Mountpoint::new_root(&up_overlay_fs);
    let up_merged = up_overlay_mount.root_location();

    let pdir = up_merged.lookup_no_follow("promoted_dir").unwrap();
    let pdir_ino = pdir.inode();
    let pdir_token = pdir.entry().retain_inode_identity().unwrap();
    // Creating a file inside `promoted_dir` copies `promoted_dir` up onto FAT upper
    // and binds the new FAT upper key + reservation to the existing OverlayIdentity.
    let pfile = pdir
        .create("in_fat_upper.txt", CreateSpec::Regular, ATTR)
        .unwrap();
    let pfile_ino = pfile.inode();
    let pfile_token = pfile.entry().retain_inode_identity().unwrap();
    drop(pfile);
    drop(pdir);

    up_merged.entry().as_dir().unwrap().clear_cached_entries();
    fat_upper_dir
        .entry()
        .as_dir()
        .unwrap()
        .clear_cached_entries();
    for name in unrelated_upper {
        let other = up_merged.lookup_no_follow(name).unwrap();
        assert_ne!(other.inode(), pdir_ino);
        assert_ne!(other.inode(), pfile_ino);
        drop(other);
    }
    let pdir_again = up_merged.lookup_no_follow("promoted_dir").unwrap();
    let pfile_again = pdir_again.lookup_no_follow("in_fat_upper.txt").unwrap();
    assert_eq!(pdir_again.inode(), pdir_ino);
    assert_eq!(pfile_again.inode(), pfile_ino);
    drop(pfile_again);
    drop(pdir_again);

    drop(up_merged);
    drop(up_overlay_mount);
    drop(up_overlay_fs);
    drop(fat_upper_dir);
    drop(fat_work_dir);
    drop(fat_up_root);
    drop(fat_up_mount);
    drop(fat_up);
    assert_eq!(
        Arc::strong_count(&fat_up_storage),
        1,
        "upper-FAT copy-up watch tokens must not pin FAT mount or storage"
    );
    drop(pfile_token);
    drop(pdir_token);
}

#[test]
fn overlay_copied_slot_rejection_drops_last_identity_outside_registry_lock() {
    let _pages = lock_test_page_provider();
    let root = isolated_root();
    let domain = root.mountpoint().domain();

    let lower = Mountpoint::new_root(&tmpfs_in(domain, None)).root_location();
    let upper = root.create("upper", CreateSpec::Directory, ATTR).unwrap();
    let work = root.create("work", CreateSpec::Directory, ATTR).unwrap();

    let lower_file = lower.create("victim", CreateSpec::Regular, ATTR).unwrap();
    assert_eq!(
        open_write(lower_file)
            .unwrap()
            .write_at(b"lower-data".as_slice(), 0),
        Ok(10)
    );
    lower.mountpoint().set_readonly(true).unwrap();

    let fs = new_overlayfs(
        domain,
        OverlayOptions {
            lower_dirs: alloc::vec![lower],
            upper_dir: Some(upper.clone()),
            work_dir: Some(work),
        },
    )
    .unwrap();
    let mount = Mountpoint::new_root(&fs);
    let merged = mount.root_location();

    // Copy-up `victim`, retain a watch token, then evict all overlay dentries/owners.
    let copied = merged.lookup_no_follow("victim").unwrap();
    let old_ino = copied.inode();
    let token = copied.entry().retain_inode_identity().unwrap();
    assert_eq!(
        open_write(copied)
            .unwrap()
            .write_at(b"upper-data".as_slice(), 0),
        Ok(10)
    );
    merged.entry().as_dir().unwrap().clear_cached_entries();

    // Externally remove the copied upper entry without a whiteout to expose
    // the copied lower slot again.
    upper.unlink("victim", false).unwrap();

    // Drop the watch token right before `get_or_create_for_file` drops the
    // rejected `Arc<OverlayIdentity>`. If `rejected` were still dropped under
    // `identities.0`, `OverlayIdentity::drop` would re-enter `identities.0`
    // and self-deadlock deterministically.
    let overlay_fs = merged.entry().downcast::<OverlayDir>().unwrap().fs.clone();
    let token_slot = Arc::new(ax_sync::Mutex::new_initialized(Some(token)));
    let token_for_hook = token_slot.clone();
    *overlay_fs.identity_rejected_drop_hook.lock() = Some(Box::new(move || {
        drop(token_for_hook.lock().take());
    }));

    let revealed = merged.lookup_no_follow("victim").unwrap();
    assert!(
        token_slot.lock().is_none(),
        "hook must have dropped the external watch token during copied-slot rejection"
    );
    assert_ne!(
        revealed.inode(),
        old_ino,
        "externally revealed copied lower slot must not reuse the old identity"
    );
    let mut buf = [0u8; 10];
    assert_eq!(
        open_read(revealed).unwrap().read_at(buf.as_mut_slice(), 0),
        Ok(10)
    );
    assert_eq!(&buf, b"lower-data");
}

#[test]
fn overlay_concurrent_owner_publication_shares_single_owner_and_retires_once() {
    let _pages = lock_test_page_provider();
    let root = isolated_root();
    let domain = root.mountpoint().domain();
    let observer = RecordingObserver::register(domain);

    let lower = Mountpoint::new_root(&tmpfs_in(domain, None)).root_location();
    let upper = root.create("upper", CreateSpec::Directory, ATTR).unwrap();
    let work = root.create("work", CreateSpec::Directory, ATTR).unwrap();
    let lower_a = lower.create("shared_a", CreateSpec::Regular, ATTR).unwrap();
    assert_eq!(
        open_write(lower_a.clone())
            .unwrap()
            .write_at(b"race".as_slice(), 0),
        Ok(4)
    );
    lower.link("shared_b", &lower_a).unwrap();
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
    let overlay_fs = merged.entry().downcast::<OverlayDir>().unwrap().fs.clone();

    // Seed identity, keep it alive via a watch token, then evict the cached
    // dentry/owner so concurrent threads race to publish the replacement owner.
    let initial = merged.lookup_no_follow("shared_a").unwrap();
    let ino = initial.inode();
    let token = initial.entry().retain_inode_identity().unwrap();
    let identity = {
        let file = initial.entry().downcast::<OverlayFile>().unwrap();
        let binding = file.binding.lock().clone();
        let loc = binding.selected().unwrap().clone();
        let (identity, registered) =
            overlay_fs
                .identities
                .get_or_create_for_file(&overlay_fs, &loc, false, None);
        assert!(registered);
        (identity, loc)
    };
    let (identity, origin_loc) = identity;
    drop(initial);
    merged.entry().as_dir().unwrap().clear_cached_entries();
    assert_eq!(identity.live_owner_count(), 0);

    // 1. Race 4 threads directly on `InodeOwners::publish_owner` to guarantee
    //    the pre-registration + unlock rollback path executes concurrently.
    let barrier = std::sync::Barrier::new(4);
    let published: Vec<Arc<owner::InodeOwner>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let overlay_fs = overlay_fs.clone();
                let identity = identity.clone();
                let origin_loc = origin_loc.clone();
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    overlay_fs.owners.publish_owner(
                        &overlay_fs,
                        None,
                        identity,
                        true,
                        Some(origin_loc),
                        false,
                        None,
                    )
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    for owner in &published[1..] {
        assert!(
            Arc::ptr_eq(&published[0], owner),
            "concurrent publish_owner must share a single live InodeOwner"
        );
    }
    assert_eq!(
        identity.live_owner_count(),
        1,
        "losing concurrent pre-registrations must roll back live_owners to 1"
    );
    drop(published);
    assert_eq!(identity.live_owner_count(), 0);
    assert!(observer.take_for(fs_id).is_empty());

    // 2. Concurrent merged lookups across both hardlink aliases must also
    //    converge on a single InodeOwner and retire exactly once after unlinks.
    let lookup_barrier = std::sync::Barrier::new(4);
    let looked_up: Vec<Location> = std::thread::scope(|scope| {
        let names = ["shared_a", "shared_b", "shared_a", "shared_b"];
        let handles: Vec<_> = names
            .into_iter()
            .map(|name| {
                let merged = merged.clone();
                let barrier = &lookup_barrier;
                scope.spawn(move || {
                    barrier.wait();
                    merged.lookup_no_follow(name).unwrap()
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let first_owner = looked_up[0]
        .entry()
        .downcast::<OverlayFile>()
        .unwrap()
        .owner
        .clone();
    for loc in &looked_up {
        assert_eq!(loc.inode(), ino);
        let owner = loc.entry().downcast::<OverlayFile>().unwrap().owner.clone();
        assert!(
            Arc::ptr_eq(&first_owner, &owner),
            "concurrent lookups across aliases must share one InodeOwner"
        );
    }
    assert_eq!(identity.live_owner_count(), 1);

    merged.unlink("shared_a", false).unwrap();
    merged.unlink("shared_b", false).unwrap();
    assert!(
        observer.take_for(fs_id).is_empty(),
        "retirement must wait until all live owner references drop"
    );
    drop(first_owner);
    drop(looked_up);
    assert_eq!(
        observer.take_for(fs_id),
        alloc::vec![InodeId::new(ino)],
        "concurrently looked-up inode must notify retirement exactly once"
    );
    assert_eq!(identity.live_owner_count(), 0);

    drop(identity);
    drop(overlay_fs);
    drop(merged);
    drop(mount);
    drop(fs);
    drop(token);
}
