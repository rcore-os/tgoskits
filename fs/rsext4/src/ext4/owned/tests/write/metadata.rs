//! Completion must preserve metadata changed while file data owns its mapping.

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

#[test]
fn detached_write_without_timestamps_preserves_times_and_setid() {
    let (mut mount, number) = shared_file();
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

    let input = alloc::vec![0x42; 8192];
    let prepared = mount
        .prepare_inode_write_without_timestamps(number, 0, &input)
        .unwrap()
        .unwrap();
    let mut completed = prepared.execute();
    mount.finish_inode_write(&mut completed).unwrap();

    let after = mount.inode(number).unwrap();
    assert_eq!(after.size, input.len() as u64);
    assert_eq!(after.mode & 0o7777, 0o6755);
    assert_eq!(after.atime, fixed_atime);
    assert_eq!(after.mtime, fixed_mtime);
    assert_eq!(after.ctime, fixed_ctime);
    let mut read_back = alloc::vec![0u8; input.len()];
    assert_eq!(
        mount
            .read_inode_without_atime(number, 0, &mut read_back)
            .unwrap(),
        input.len()
    );
    assert_eq!(read_back, input);

    // Overwriting already-initialized blocks (`unwritten == None`) also preserves
    // timestamps and set-id bits.
    let overwrite = alloc::vec![0x77; 4096];
    let prepared = mount
        .prepare_inode_write_without_timestamps(number, 0, &overwrite)
        .unwrap()
        .unwrap();
    let mut completed = prepared.execute();
    mount.finish_inode_write(&mut completed).unwrap();

    let after_overwrite = mount.inode(number).unwrap();
    assert_eq!(after_overwrite.size, input.len() as u64);
    assert_eq!(after_overwrite.mode & 0o7777, 0o6755);
    assert_eq!(after_overwrite.atime, fixed_atime);
    assert_eq!(after_overwrite.mtime, fixed_mtime);
    assert_eq!(after_overwrite.ctime, fixed_ctime);
    let mut expected = input;
    expected[..4096].copy_from_slice(&overwrite);
    assert_contents(&mut mount, number, &expected);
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
