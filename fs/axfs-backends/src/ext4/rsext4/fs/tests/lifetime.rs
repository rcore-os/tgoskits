//! Allocation references exist independently of VFS wrapper publication.

#[cfg(feature = "vfs")]
use alloc::{format, vec};

use ax_fs_ng::file::CachedFile;
use rsext4::{FileName, FilePermissions, MutationContext};

use super::*;

#[test]
fn unlink_reaps_a_closed_clean_cached_inode_before_the_next_unlink() {
    let (filesystem, root, _) = sync_policy::background_mount();
    let first = root
        .create(
            "first",
            CreateSpec::Regular,
            CreateAttr::new(axfs_ng_vfs::NodePermission::default(), 0, 0),
        )
        .unwrap();
    let number = InodeNumber::new(first.inode() as u32).unwrap();
    let cached = CachedFile::get_or_create(first.clone()).unwrap();
    drop(cached);
    drop(first);
    root.unlink("first", false).unwrap();

    let second = root
        .create(
            "second",
            CreateSpec::Regular,
            CreateAttr::new(axfs_ng_vfs::NodePermission::default(), 0, 0),
        )
        .unwrap();
    drop(second);
    root.unlink("second", false).unwrap();

    let mut state = filesystem.lock();
    assert!(!state.lifetimes.zero_link.contains(&number));
    assert_eq!(
        state.ext4.inode(number).unwrap_err().kind(),
        rsext4::Ext4ErrorKind::NotFound
    );
}

#[test]
fn unwrapped_inode_reference_prevents_reap_until_the_last_owner_is_dropped() {
    let (filesystem, _) = test_filesystem(false);
    let filesystem = Arc::new(filesystem);
    let (first, second) = {
        let mut state = filesystem.lock();
        let root = state.ext4.root_inode();
        let created = state
            .ext4
            .create_regular_file(
                MutationContext::new(0, 0, 0, 0),
                root,
                FileName::new(b"pending-publication").unwrap(),
                FilePermissions::new(0o600).unwrap(),
            )
            .unwrap();
        (
            state.retain_inode(&filesystem, created.number),
            state.retain_inode(&filesystem, created.number),
        )
    };
    let number = first.number();
    assert!(Arc::ptr_eq(first.content_access(), second.content_access()));
    {
        let mut state = filesystem.lock();
        let root = state.ext4.root_inode();
        let outcome = state
            .ext4
            .unlink(root, FileName::new(b"pending-publication").unwrap())
            .unwrap();
        assert!(outcome.requires_reap());
        assert_eq!(state.publish_zero_link(number), None);
        assert!(state.claim_pending_reap().is_none());
    }

    assert_eq!(first.metadata().unwrap().links, 0);
    drop(first);
    assert!(filesystem.lock().claim_pending_reap().is_none());
    assert_eq!(second.metadata().unwrap().links, 0);
    drop(second);

    let mut state = filesystem.lock();
    assert!(!state.has_pending_reaps());
    assert_eq!(
        state.ext4.inode(number).unwrap_err().kind(),
        rsext4::Ext4ErrorKind::NotFound
    );
}

#[test]
fn freed_inode_number_does_not_carry_an_old_reap_into_its_next_allocation() {
    let (filesystem, _) = test_filesystem(false);
    let mut state = filesystem.lock();
    let root = state.ext4.root_inode();
    let create = |state: &mut Ext4State, name| {
        state
            .ext4
            .create_regular_file(
                MutationContext::new(0, 0, 0, 0),
                root,
                FileName::new(name).unwrap(),
                FilePermissions::new(0o600).unwrap(),
            )
            .unwrap()
            .number
    };
    let old = create(&mut state, b"old-orphan");
    let removed = state
        .ext4
        .unlink(root, FileName::new(b"old-orphan").unwrap())
        .unwrap();
    assert!(removed.requires_reap());
    let old_claim = state.publish_zero_link(old).unwrap();
    state
        .try_reap_unlinked(filesystem.cache.as_ref(), filesystem.id, old_claim)
        .unwrap()
        .unwrap();
    assert_eq!(
        state.ext4.inode(old).unwrap_err().kind(),
        rsext4::Ext4ErrorKind::NotFound
    );

    // Schedule the next allocation and unlink immediately at the publication
    // boundary, before an unlocked cleanup of the old claim could execute.
    let new = create(&mut state, b"new-orphan");
    assert_eq!(new, old, "fixture must reuse the just-freed inode number");
    let removed = state
        .ext4
        .unlink(root, FileName::new(b"new-orphan").unwrap())
        .unwrap();
    assert!(removed.requires_reap());
    let new_claim = state
        .publish_zero_link(new)
        .expect("the new allocation must be able to claim its own reap");
    state
        .try_reap_unlinked(filesystem.cache.as_ref(), filesystem.id, new_claim)
        .unwrap()
        .unwrap();
    assert!(!state.has_pending_reaps());
}

#[test]
fn moving_an_allocation_reference_into_a_wrapper_does_not_register_it_twice() {
    let (filesystem, _) = test_filesystem(false);
    let filesystem = Arc::new(filesystem);
    let lifetime = {
        let mut state = filesystem.lock();
        let root = state.ext4.root_inode();
        state.retain_inode(&filesystem, root)
    };
    let number = lifetime.number();
    assert_eq!(filesystem.lock().lifetimes.live_refs.get(&number), Some(&1));
    let inode = Inode::new(lifetime, None);
    assert_eq!(filesystem.lock().lifetimes.live_refs.get(&number), Some(&1));
    drop(inode);
    assert!(!filesystem.lock().lifetimes.live_refs.contains_key(&number));
}

#[cfg(feature = "vfs")]
fn create_regular(root: &axfs_ng_vfs::Location, name: &str) -> axfs_ng_vfs::Location {
    root.create(
        name,
        CreateSpec::Regular,
        CreateAttr::new(axfs_ng_vfs::NodePermission::from_bits_truncate(0o644), 0, 0),
    )
    .unwrap()
}

#[cfg(feature = "vfs")]
#[test]
fn unlink_reaps_closed_dirty_cached_file_without_writeback() {
    use ax_fs_ng::os::memory::test_support::with_test_page_provider;

    with_test_page_provider(true, |_| {
        let (filesystem, root, _) = sync_policy::background_mount();
        let before_free = filesystem.stat().unwrap().blocks_free;
        let file = create_regular(&root, "dirty");
        let number = InodeNumber::new(file.inode() as u32).unwrap();
        let cached = CachedFile::get_or_create(file.clone()).unwrap();
        let payload = vec![0x5au8; 64 * 1024];
        assert_eq!(cached.write_at(payload.as_slice(), 0), Ok(payload.len()));
        drop(cached);
        drop(file);

        root.unlink("dirty", false).unwrap();

        {
            let mut state = filesystem.lock();
            assert!(!state.lifetimes.zero_link.contains(&number));
            assert_eq!(
                state.ext4.inode(number).unwrap_err().kind(),
                rsext4::Ext4ErrorKind::NotFound
            );
        }
        filesystem.periodic_writeback().unwrap();
        assert_eq!(filesystem.stat().unwrap().blocks_free, before_free);
    });
}

#[cfg(feature = "vfs")]
#[test]
fn unlink_reaps_closed_clean_cached_file_immediately() {
    use ax_fs_ng::os::memory::test_support::with_test_page_provider;

    with_test_page_provider(true, |_| {
        let (filesystem, root, _) = sync_policy::background_mount();
        let before_free = filesystem.stat().unwrap().blocks_free;
        let file = create_regular(&root, "clean");
        let number = InodeNumber::new(file.inode() as u32).unwrap();
        let cached = CachedFile::get_or_create(file.clone()).unwrap();
        let payload = vec![0x33u8; 64 * 1024];
        assert_eq!(cached.write_at(payload.as_slice(), 0), Ok(payload.len()));
        cached.sync(false).unwrap();
        drop(cached);
        drop(file);

        let after_sync_free = filesystem.stat().unwrap().blocks_free;
        assert!(after_sync_free < before_free);

        root.unlink("clean", false).unwrap();

        {
            let mut state = filesystem.lock();
            assert!(!state.lifetimes.zero_link.contains(&number));
            assert_eq!(
                state.ext4.inode(number).unwrap_err().kind(),
                rsext4::Ext4ErrorKind::NotFound
            );
        }
        assert_eq!(filesystem.stat().unwrap().blocks_free, before_free);
    });
}

#[cfg(feature = "vfs")]
#[test]
fn rename_replacement_reaps_closed_dirty_cached_target_immediately() {
    use ax_fs_ng::os::memory::test_support::with_test_page_provider;

    with_test_page_provider(true, |_| {
        let (filesystem, root, _) = sync_policy::background_mount();
        let target = create_regular(&root, "target");
        let target_ino = InodeNumber::new(target.inode() as u32).unwrap();
        let cached = CachedFile::get_or_create(target.clone()).unwrap();
        let payload = vec![0x77u8; 64 * 1024];
        assert_eq!(cached.write_at(payload.as_slice(), 0), Ok(payload.len()));
        drop(cached);
        drop(target);

        let replacement = create_regular(&root, "replacement");
        drop(replacement);
        root.rename("replacement", &root, "target").unwrap();

        let mut state = filesystem.lock();
        assert!(!state.lifetimes.zero_link.contains(&target_ino));
        assert_eq!(
            state.ext4.inode(target_ino).unwrap_err().kind(),
            rsext4::Ext4ErrorKind::NotFound
        );
    });
}

#[cfg(feature = "vfs")]
#[test]
fn open_unlinked_dirty_file_flushes_while_open_and_reaps_on_final_close() {
    use ax_fs_ng::os::memory::test_support::with_test_page_provider;

    with_test_page_provider(true, |_| {
        let (filesystem, root, _) = sync_policy::background_mount();
        let before_free = filesystem.stat().unwrap().blocks_free;
        let file = create_regular(&root, "open-orphan");
        let number = InodeNumber::new(file.inode() as u32).unwrap();
        let cached = CachedFile::get_or_create(file.clone()).unwrap();
        drop(file);

        root.unlink("open-orphan", false).unwrap();
        assert_eq!(cached.write_at(&[0xaau8; 8192][..], 0), Ok(8192));

        // While open, periodic writeback still flushes the unlinked inode.
        filesystem.periodic_writeback().unwrap();
        assert!(cached.dirty_pages_in_range(0, 2).unwrap().is_empty());
        assert!(filesystem.lock().lifetimes.zero_link.contains(&number));

        // Dirty again and close the final handle: must reap immediately.
        assert_eq!(cached.write_at(&[0xbbu8; 8192][..], 8192), Ok(8192));
        drop(cached);

        {
            let mut state = filesystem.lock();
            assert!(!state.lifetimes.zero_link.contains(&number));
            assert_eq!(
                state.ext4.inode(number).unwrap_err().kind(),
                rsext4::Ext4ErrorKind::NotFound
            );
        }
        assert_eq!(filesystem.stat().unwrap().blocks_free, before_free);
    });
}

#[cfg(feature = "vfs")]
#[test]
fn hardlink_unlink_preserves_dirty_cache_until_final_link_removed() {
    use ax_fs_ng::os::memory::test_support::with_test_page_provider;

    with_test_page_provider(true, |_| {
        let (filesystem, root, _) = sync_policy::background_mount();
        let original = create_regular(&root, "orig");
        let number = InodeNumber::new(original.inode() as u32).unwrap();
        let alias = root.link("alias", &original).unwrap();
        let cached = CachedFile::get_or_create(original.clone()).unwrap();
        assert_eq!(cached.write_at(b"hardlink-dirty".as_slice(), 0), Ok(14));
        drop(cached);
        drop(original);

        root.unlink("orig", false).unwrap();
        assert!(!filesystem.lock().lifetimes.zero_link.contains(&number));

        let via_alias = CachedFile::get_or_create(alias.clone()).unwrap();
        let mut buf = [0u8; 14];
        assert_eq!(via_alias.read_at(buf.as_mut_slice(), 0), Ok(14));
        assert_eq!(&buf, b"hardlink-dirty");
        drop(via_alias);
        drop(alias);

        root.unlink("alias", false).unwrap();
        let mut state = filesystem.lock();
        assert!(!state.lifetimes.zero_link.contains(&number));
        assert_eq!(
            state.ext4.inode(number).unwrap_err().kind(),
            rsext4::Ext4ErrorKind::NotFound
        );
    });
}

#[cfg(feature = "vfs")]
#[test]
fn seeded_concurrent_unlink_rename_and_periodic_writeback_avoid_enospc() {
    use alloc::sync::Arc;
    use core::sync::atomic::{AtomicBool, Ordering};

    use ax_fs_ng::os::memory::test_support::with_test_page_provider;

    with_test_page_provider(true, |_| {
        let (filesystem, root, _) = sync_policy::background_mount();
        let initial_free = filesystem.stat().unwrap().blocks_free;
        // Total writes exceed free image space several times over; retaining
        // closed unlinked dirty caches causes periodic writeback StorageFull.
        let chunk_size = 256 * 1024;
        let payload = vec![0x42u8; chunk_size];
        // Burst phase: create, dirty, close, and unlink files totaling > 2x
        // free disk space before writeback runs. Retaining closed unlinked
        // dirty caches causes writeback to flush ghost data and hit StorageFull.
        let burst_count = ((initial_free as usize * 4096) * 2 / chunk_size).max(8);
        for i in 0..burst_count {
            let name = format!("burst_{i}");
            let loc = create_regular(&root, &name);
            let cached = CachedFile::get_or_create(loc.clone()).unwrap();
            assert_eq!(cached.write_at(payload.as_slice(), 0), Ok(chunk_size));
            drop(cached);
            drop(loc);
            root.unlink(&name, false).unwrap();
        }
        filesystem
            .periodic_writeback()
            .expect("burst unlinked dirty files must not cause periodic writeback StorageFull");
        assert!(!filesystem.lock().has_pending_reaps());
        assert_eq!(filesystem.stat().unwrap().blocks_free, initial_free);

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let fs_bg = filesystem.clone();

        let writeback_thread = std::thread::spawn(move || {
            let mut passes = 0usize;
            while passes == 0 || !stop_bg.load(Ordering::Acquire) {
                fs_bg
                    .periodic_writeback()
                    .expect("periodic writeback must not hit StorageFull on unlinked files");
                passes += 1;
                std::thread::yield_now();
            }
            passes
        });

        let mut rng: u64 = 0x5e74_2026_cafe_u64;
        let mut next = || {
            rng = rng.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = rng;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        };

        // Drive > 3x total free space through closed-unlink, rename-replace,
        // and open-unlink-write-close cycles with deterministic seeded choices.
        let total_bytes = (initial_free as usize * 4096) * 3;
        let iters = (total_bytes / chunk_size).clamp(24, 96);
        for i in 0..iters {
            let mode = next() % 3;
            let name = format!("f_{i}");
            match mode {
                0 => {
                    let loc = create_regular(&root, &name);
                    let cached = CachedFile::get_or_create(loc.clone()).unwrap();
                    assert_eq!(cached.write_at(payload.as_slice(), 0), Ok(chunk_size));
                    drop(cached);
                    drop(loc);
                    root.unlink(&name, false).unwrap();
                }
                1 => {
                    let target = create_regular(&root, &name);
                    let cached = CachedFile::get_or_create(target.clone()).unwrap();
                    assert_eq!(cached.write_at(payload.as_slice(), 0), Ok(chunk_size));
                    drop(cached);
                    drop(target);
                    let repl_name = format!("r_{i}");
                    let repl = create_regular(&root, &repl_name);
                    drop(repl);
                    root.rename(&repl_name, &root, &name).unwrap();
                    root.unlink(&name, false).unwrap();
                }
                _ => {
                    let loc = create_regular(&root, &name);
                    let cached = CachedFile::get_or_create(loc.clone()).unwrap();
                    drop(loc);
                    root.unlink(&name, false).unwrap();
                    assert_eq!(cached.write_at(&payload[..64 * 1024], 0), Ok(64 * 1024));
                    drop(cached);
                }
            }
        }

        stop.store(true, Ordering::Release);
        let passes = writeback_thread.join().unwrap();
        assert!(
            passes > 0,
            "concurrent periodic writeback thread must run at least once"
        );
        filesystem.periodic_writeback().unwrap();
        filesystem.sync_to_disk().unwrap();

        assert!(!filesystem.lock().has_pending_reaps());
        let final_free = filesystem.stat().unwrap().blocks_free;
        // Allow up to 16 blocks for ext4 root-directory block expansion across churn.
        assert!(
            final_free + 16 >= initial_free,
            "blocks leaked after churn: initial_free={initial_free} final_free={final_free}"
        );
    });
}

#[cfg(feature = "vfs")]
#[test]
fn unlink_preserves_dirty_cache_while_uncached_hardlink_survives_and_reaps_on_drop() {
    use ax_fs_ng::os::memory::test_support::with_test_page_provider;

    with_test_page_provider(true, |_| {
        let (filesystem, root, _) = sync_policy::background_mount();
        let orig = create_regular(&root, "orig");
        let alias = root.link("alias", &orig).unwrap();

        let cached = CachedFile::get_or_create(orig.clone()).unwrap();
        let payload = b"retained-across-unlink";
        assert_eq!(cached.write_at(payload.as_slice(), 0), Ok(payload.len()));
        drop(cached);
        drop(orig);

        // Unlink both names while `alias` (an uncached Location, e.g. O_PATH)
        // still retains the inode. Dirty data must survive until `alias` drops.
        root.unlink("orig", false).unwrap();
        root.unlink("alias", false).unwrap();

        let reopened = CachedFile::get_or_create(alias.clone()).unwrap();
        let mut buf = [0u8; 22];
        assert_eq!(reopened.read_at(&mut buf[..], 0), Ok(payload.len()));
        assert_eq!(&buf, payload);

        drop(reopened);
        drop(alias);

        assert!(!filesystem.lock().has_pending_reaps());
    });
}

#[cfg(feature = "vfs")]
#[test]
fn rename_and_unlink_preserve_dirty_cache_for_retained_old_location() {
    use ax_fs_ng::os::memory::test_support::with_test_page_provider;

    with_test_page_provider(true, |_| {
        let (filesystem, root, _) = sync_policy::background_mount();

        // Case A: retained Location created before cache publication, dirtied via renamed entry.
        let retained_a = create_regular(&root, "fa");
        root.rename("fa", &root, "ga").unwrap();
        let ga = root.lookup_no_follow("ga").unwrap();
        let cached_a = CachedFile::get_or_create(ga.clone()).unwrap();
        let payload_a = b"dirty-after-rename-a";
        assert_eq!(
            cached_a.write_at(payload_a.as_slice(), 0),
            Ok(payload_a.len())
        );
        drop(cached_a);
        drop(ga);
        root.unlink("ga", false).unwrap();

        let reopened_a = CachedFile::get_or_create(retained_a.clone()).unwrap();
        let mut buf_a = [0u8; 20];
        assert_eq!(reopened_a.read_at(&mut buf_a[..], 0), Ok(payload_a.len()));
        assert_eq!(&buf_a, payload_a);
        drop(reopened_a);
        drop(retained_a);
        assert!(!filesystem.lock().has_pending_reaps());

        // Case B: retained Location dirtied BEFORE rename, then renamed entry unlinked.
        let retained_b = create_regular(&root, "fb");
        let cached_b = CachedFile::get_or_create(retained_b.clone()).unwrap();
        let payload_b = b"dirty-before-rename!";
        assert_eq!(
            cached_b.write_at(payload_b.as_slice(), 0),
            Ok(payload_b.len())
        );
        drop(cached_b);
        root.rename("fb", &root, "gb").unwrap();
        root.unlink("gb", false).unwrap();

        let reopened_b = CachedFile::get_or_create(retained_b.clone()).unwrap();
        let mut buf_b = [0u8; 20];
        assert_eq!(reopened_b.read_at(&mut buf_b[..], 0), Ok(payload_b.len()));
        assert_eq!(&buf_b, payload_b);
        drop(reopened_b);
        drop(retained_b);
        assert!(!filesystem.lock().has_pending_reaps());
    });
}

#[cfg(feature = "vfs")]
#[test]
fn open_after_unlink_reaps_on_final_close_only_when_sole_reference() {
    use ax_fs_ng::os::memory::test_support::with_test_page_provider;

    with_test_page_provider(true, |_| {
        let (filesystem, root, _) = sync_policy::background_mount();
        let initial_free = filesystem.stat().unwrap().blocks_free;

        // Subcase A: single uncached Location survives unlink, then opens cached,
        // writes dirty pages, and closes -> must discard and reap immediately.
        let sole = create_regular(&root, "sole");
        root.unlink("sole", false).unwrap();
        let cached_sole = CachedFile::get_or_create(sole.clone()).unwrap();
        let dirty = vec![0x6du8; 512 * 1024];
        assert_eq!(cached_sole.write_at(dirty.as_slice(), 0), Ok(dirty.len()));
        drop(cached_sole);
        drop(sole);

        assert!(!filesystem.lock().has_pending_reaps());
        filesystem.periodic_writeback().unwrap();
        filesystem.sync_to_disk().unwrap();
        let after_sole_free = filesystem.stat().unwrap().blocks_free;
        assert!(
            after_sole_free + 16 >= initial_free,
            "sole open-after-unlink leaked blocks: initial={initial_free} after={after_sole_free}"
        );

        // Subcase B: two distinct uncached Locations survive unlink; opening,
        // dirtying, and closing the first must NOT discard dirty data visible to the second.
        let d1 = create_regular(&root, "dual1");
        let d2 = root.link("dual2", &d1).unwrap();
        root.unlink("dual1", false).unwrap();
        root.unlink("dual2", false).unwrap();

        let cached_d1 = CachedFile::get_or_create(d1.clone()).unwrap();
        let payload = b"shared-between-two-opaths";
        assert_eq!(cached_d1.write_at(payload.as_slice(), 0), Ok(payload.len()));
        drop(cached_d1);
        drop(d1);

        let cached_d2 = CachedFile::get_or_create(d2.clone()).unwrap();
        let mut buf = [0u8; 25];
        assert_eq!(cached_d2.read_at(&mut buf[..], 0), Ok(payload.len()));
        assert_eq!(&buf, payload);
        drop(cached_d2);
        drop(d2);

        assert!(!filesystem.lock().has_pending_reaps());
    });
}

#[cfg(feature = "vfs")]
#[test]
fn rename_dirty_source_over_dirty_target_reaps_target_and_keeps_source() {
    use ax_fs_ng::os::memory::test_support::with_test_page_provider;

    with_test_page_provider(true, |_| {
        let (filesystem, root, _) = sync_policy::background_mount();
        let initial_free = filesystem.stat().unwrap().blocks_free;

        let target = create_regular(&root, "target");
        let target_cached = CachedFile::get_or_create(target.clone()).unwrap();
        let target_payload = vec![0x33u8; 512 * 1024];
        assert_eq!(
            target_cached.write_at(target_payload.as_slice(), 0),
            Ok(target_payload.len())
        );
        drop(target_cached);
        drop(target);

        let src = create_regular(&root, "src");
        let src_cached = CachedFile::get_or_create(src.clone()).unwrap();
        let src_payload = vec![0x77u8; 64 * 1024];
        assert_eq!(
            src_cached.write_at(src_payload.as_slice(), 0),
            Ok(src_payload.len())
        );
        drop(src_cached);
        drop(src);

        root.rename("src", &root, "target").unwrap();
        assert!(!filesystem.lock().has_pending_reaps());

        filesystem.periodic_writeback().unwrap();
        filesystem.sync_to_disk().unwrap();

        let after_rename_free = filesystem.stat().unwrap().blocks_free;
        // Only the 64 KiB source (16 blocks) + minor metadata should be allocated, not the 512 KiB target.
        assert!(
            after_rename_free + 48 >= initial_free,
            "replaced target leaked blocks: initial={initial_free} after={after_rename_free}"
        );

        let surviving = root.lookup_no_follow("target").unwrap();
        let surviving_cached = CachedFile::get_or_create(surviving.clone()).unwrap();
        let mut read_back = vec![0u8; src_payload.len()];
        assert_eq!(
            surviving_cached.read_at(read_back.as_mut_slice(), 0),
            Ok(src_payload.len())
        );
        assert_eq!(read_back, src_payload);
    });
}

#[cfg(feature = "vfs")]
#[test]
fn dropping_uncached_surviving_alias_reaps_dirty_file_immediately() {
    use ax_fs_ng::os::memory::test_support::with_test_page_provider;

    with_test_page_provider(true, |_| {
        let (filesystem, root, _) = sync_policy::background_mount();
        let before_free = filesystem.stat().unwrap().blocks_free;

        let orig = create_regular(&root, "orig");
        // Create and look up the hardlink before CachedFile::get_or_create so `alias`
        // holds a raw backend FileNode with empty user_data (O_PATH-style alias).
        root.link("alias", &orig).unwrap();
        let alias = root.lookup_no_follow("alias").unwrap();
        let orig_cached = CachedFile::get_or_create(orig.clone()).unwrap();
        let payload = vec![0x6bu8; 128 * 1024];
        assert_eq!(
            orig_cached.write_at(payload.as_slice(), 0),
            Ok(payload.len())
        );
        let number = InodeNumber::new(orig.inode() as u32).unwrap();

        drop(orig_cached);
        drop(orig);

        root.unlink("orig", false).unwrap();
        root.unlink("alias", false).unwrap();
        assert!(
            filesystem.lock().has_pending_reaps(),
            "surviving uncached alias must keep inode alive until dropped"
        );

        // Drop the uncached alias directly without ever calling CachedFile::get_or_create:
        // InodeLifetime::drop transitions live_refs 2 -> 1 and mark_cached_file_unlinked
        // must immediately reclaim the closed dirty cache and reap the inode.
        drop(alias);

        assert!(
            !filesystem.lock().has_pending_reaps(),
            "dropping final uncached alias must reap dirty inode immediately"
        );
        assert_eq!(
            filesystem.lock().ext4.inode(number).unwrap_err().kind(),
            rsext4::Ext4ErrorKind::NotFound
        );
        let after_free = filesystem.stat().unwrap().blocks_free;
        assert!(
            after_free + 4 >= before_free,
            "blocks leaked after uncached alias drop: before={before_free} after={after_free}"
        );
    });
}

#[cfg(feature = "vfs")]
#[test]
fn ext4_inode_lifecycle_observer_fires_once_after_final_reference_drops() {
    use alloc::{sync::Arc, vec::Vec};

    use ax_fs_ng::os::memory::test_support::with_test_page_provider;
    use ax_sync::Mutex;
    use axfs_ng_vfs::{FilesystemId, InodeId, InodeLifecycleObserver};

    struct RecordingObserver(Mutex<Vec<(FilesystemId, InodeId)>>);
    impl InodeLifecycleObserver for RecordingObserver {
        fn on_inode_retired(&self, filesystem: FilesystemId, inode: InodeId) {
            self.0.lock().push((filesystem, inode));
        }
    }

    with_test_page_provider(true, |_| {
        let (_filesystem, root, _) = sync_policy::background_mount();
        let fs_id = root.mountpoint().filesystem_id();
        let observer = Arc::new(RecordingObserver(Mutex::new(Vec::new())));
        let weak: alloc::sync::Weak<dyn InodeLifecycleObserver> =
            Arc::downgrade(&observer) as alloc::sync::Weak<dyn InodeLifecycleObserver>;
        root.mountpoint()
            .domain()
            .register_inode_lifecycle_observer(weak);

        let file = create_regular(&root, "watched-open");
        let expected_inode = InodeId::new(file.inode());
        let cached = CachedFile::get_or_create(file.clone()).unwrap();
        drop(file);

        root.unlink("watched-open", false).unwrap();
        assert!(
            observer.0.lock().is_empty(),
            "open cached file must defer inode retirement across unlink"
        );

        drop(cached);
        let retired = core::mem::take(&mut *observer.0.lock());
        assert_eq!(retired, vec![(fs_id, expected_inode)]);
    });
}
