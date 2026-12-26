//! Completion must preserve metadata changed while file data owns its mapping.

use core::sync::atomic::{AtomicI64, Ordering};

use super::*;

#[test]
fn external_extent_conversion_preserves_concurrent_links_owner_and_xattr_blocks() {
    let (mut mount, number) = shared_file();
    for block in (0..16).step_by(2) {
        mount
            .preallocate_inode(number, block * 4096, 4096, PreallocationOptions::KEEP_SIZE)
            .unwrap();
    }
    let mut inode = mount
        .filesystem
        .get_inode_by_num(&mut mount.device, number)
        .unwrap();
    assert!(
        crate::extents_tree::ExtentTree::with_filesystem(&mut inode, &mount.filesystem, number)
            .load_root_from_inode()
            .unwrap()
            .header()
            .eh_depth
            > 0
    );
    let input = alloc::vec![0x83; 16 * 4096];
    let prepared = mount
        .prepare_inode_write(number, 0, &input)
        .unwrap()
        .unwrap();
    mount
        .hard_link(
            number,
            mount.root_inode(),
            FileName::new(b"second").unwrap(),
        )
        .unwrap();
    mount
        .update_inode_metadata(
            number,
            InodeMetadataUpdate {
                owner: Some((73, 91)),
                ..Default::default()
            },
        )
        .unwrap();
    let attribute = alloc::vec![0xc5; 1024];
    mount
        .set_xattr(
            number,
            XattrNamespace::User,
            b"concurrent",
            &attribute,
            XattrSetMode::Create,
        )
        .unwrap();
    let before = mount.inode(number).unwrap();
    let mut completed = prepared.execute();
    mount.finish_inode_write(&mut completed).unwrap();
    let after = mount.inode(number).unwrap();
    assert_eq!(after.links, 2);
    assert_eq!((after.uid, after.gid), (73, 91));
    assert_eq!(after.blocks, before.blocks);
    assert_eq!(
        mount
            .get_xattr(number, XattrNamespace::User, b"concurrent")
            .unwrap(),
        attribute
    );
    assert_contents(&mut mount, number, &input);
    mount.sync().unwrap();
}

struct CountingTestClock(Arc<AtomicI64>);

impl Clock for CountingTestClock {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        let seconds = self.0.fetch_add(1, Ordering::SeqCst);
        Ok(Ext4Timestamp::new(seconds, 0))
    }
}

fn shared_counting_mount() -> (TestMount, Arc<AtomicI64>) {
    let ticks = Arc::new(AtomicI64::new(1_800_000_000));
    let device = MemoryDevice {
        bytes: Arc::new(Mutex::new(alloc::vec![0; 64 * 1024 * 1024])),
    };
    let device = format(device, TestClock, MkfsOptions::default()).unwrap();
    let mut mount = Ext4::mount(
        device,
        MountServices::new(CountingTestClock(ticks.clone()), (), NoopObserver),
        MountOptions::read_write(),
    )
    .unwrap();
    mount.use_shared_device_cache().unwrap();
    (mount, ticks)
}

#[test]
fn detached_write_over_hole_preserves_metadata_on_cancel_and_updates_once_on_finish() {
    let (mut mount, ticks) = shared_counting_mount();
    let fixed_atime = Ext4Timestamp::new(1_111_000_000, 111);
    let fixed_mtime = Ext4Timestamp::new(1_222_000_000, 222);
    let fixed_ctime = Ext4Timestamp::new(1_333_000_000, 333);

    // 1. Preparing a detached write over a real hole allocates unwritten extents
    //    without touching logical timestamps, set-id bits, or the clock; cancelling
    //    must keep them unchanged.
    let cancel_file = another_file(&mut mount, b"hole-cancel");
    mount
        .update_inode_metadata(
            cancel_file,
            InodeMetadataUpdate {
                permissions: Some(FilePermissions::new(0o6755).unwrap()),
                atime: Some(fixed_atime),
                mtime: Some(fixed_mtime),
                ctime: Some(Ext4TimeSpec::Set(fixed_ctime)),
                ..Default::default()
            },
        )
        .unwrap();
    let before_cancel = mount.inode(cancel_file).unwrap();
    assert_eq!(before_cancel.blocks, 0);

    let ticks_before = ticks.load(Ordering::SeqCst);
    let input = alloc::vec![0x99; 8192];
    let prepared = mount
        .prepare_inode_write(cancel_file, 0, &input)
        .unwrap()
        .unwrap();
    let after_prepare = mount.inode(cancel_file).unwrap();
    assert!(
        after_prepare.blocks > before_cancel.blocks,
        "prepare over hole must allocate unwritten extents"
    );
    assert_eq!(ticks.load(Ordering::SeqCst), ticks_before);
    assert_eq!(after_prepare.mode & 0o7777, 0o6755);
    assert_eq!(after_prepare.atime, fixed_atime);
    assert_eq!(after_prepare.mtime, fixed_mtime);
    assert_eq!(after_prepare.ctime, fixed_ctime);

    let mut cancelled = prepared.cancel();
    let err = mount
        .finish_inode_write(&mut cancelled)
        .expect_err("cancelled write must fail finish");
    assert_eq!(err.kind(), Ext4ErrorKind::Busy);

    let after_cancel = mount.inode(cancel_file).unwrap();
    assert_eq!(ticks.load(Ordering::SeqCst), ticks_before);
    assert_eq!(after_cancel.mode & 0o7777, 0o6755);
    assert_eq!(after_cancel.atime, fixed_atime);
    assert_eq!(after_cancel.mtime, fixed_mtime);
    assert_eq!(after_cancel.ctime, fixed_ctime);

    // 2. Under the same hole condition, completing execute + finish clears set-id
    //    and advances mtime/ctime exactly once during completion.
    let finish_file = another_file(&mut mount, b"hole-finish");
    mount
        .update_inode_metadata(
            finish_file,
            InodeMetadataUpdate {
                permissions: Some(FilePermissions::new(0o6755).unwrap()),
                atime: Some(fixed_atime),
                mtime: Some(fixed_mtime),
                ctime: Some(Ext4TimeSpec::Set(fixed_ctime)),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(mount.inode(finish_file).unwrap().blocks, 0);

    let ticks_before = ticks.load(Ordering::SeqCst);
    let prepared = mount
        .prepare_inode_write(finish_file, 0, &input)
        .unwrap()
        .unwrap();
    let after_prepare = mount.inode(finish_file).unwrap();
    assert!(after_prepare.blocks > 0);
    assert_eq!(ticks.load(Ordering::SeqCst), ticks_before);
    assert_eq!(after_prepare.mode & 0o7777, 0o6755);
    assert_eq!(after_prepare.mtime, fixed_mtime);
    assert_eq!(after_prepare.ctime, fixed_ctime);

    let mut completed = prepared.execute();
    assert_eq!(ticks.load(Ordering::SeqCst), ticks_before);
    mount.finish_inode_write(&mut completed).unwrap();

    let after_finish = mount.inode(finish_file).unwrap();
    assert_eq!(ticks.load(Ordering::SeqCst), ticks_before + 1);
    assert_eq!(after_finish.mode & 0o7777, 0o0755);
    assert_eq!(after_finish.atime, fixed_atime);
    assert_eq!(after_finish.mtime, Ext4Timestamp::new(ticks_before, 0));
    assert_eq!(after_finish.ctime, Ext4Timestamp::new(ticks_before, 0));
    assert_contents(&mut mount, finish_file, &input);
}

#[test]
fn cancelled_detached_write_on_preallocated_range_preserves_metadata_and_setid() {
    let (mut mount, number) = shared_file();
    mount
        .preallocate_inode(number, 0, 8192, PreallocationOptions::KEEP_SIZE)
        .unwrap();
    let fixed_atime = Ext4Timestamp::new(1_111_000_000, 111);
    let fixed_mtime = Ext4Timestamp::new(1_222_000_000, 222);
    let fixed_ctime = Ext4Timestamp::new(1_333_000_000, 333);
    mount
        .update_inode_metadata(
            number,
            InodeMetadataUpdate {
                permissions: Some(FilePermissions::new(0o6755).unwrap()),
                atime: Some(fixed_atime),
                mtime: Some(fixed_mtime),
                ctime: Some(Ext4TimeSpec::Set(fixed_ctime)),
                ..Default::default()
            },
        )
        .unwrap();

    let input = alloc::vec![0x99; 4096];
    let prepared = mount
        .prepare_inode_write(number, 0, &input)
        .unwrap()
        .unwrap();
    let mut cancelled = prepared.cancel();
    let err = mount
        .finish_inode_write(&mut cancelled)
        .expect_err("cancelled write must fail finish");
    assert_eq!(err.kind(), Ext4ErrorKind::Busy);

    let after = mount.inode(number).unwrap();
    assert_eq!(after.mode & 0o7777, 0o6755);
    assert_eq!(after.atime, fixed_atime);
    assert_eq!(after.mtime, fixed_mtime);
    assert_eq!(after.ctime, fixed_ctime);
}
