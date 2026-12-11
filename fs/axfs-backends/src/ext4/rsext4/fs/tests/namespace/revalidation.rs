//! Detached origins may not publish new names in a later transaction.

use super::*;

#[test]
fn removed_retained_parent_rejects_create_and_rename_without_changing_source() {
    let (filesystem, root) = fixture();
    let parent = root
        .create(
            "parent",
            CreateSpec::Directory,
            CreateAttr::new(NodePermission::default(), 0, 0),
        )
        .unwrap();
    let source = create_file(&root, "source");
    root.unlink("parent", true).unwrap();

    // An old directory owner still grants inode access, not authority to
    // publish under its former path in a new writer.
    let mut writer = filesystem.domain().write_namespace();
    let rejected = parent.create_in(
        &mut writer,
        "unreachable",
        CreateSpec::Regular,
        CreateAttr::new(NodePermission::default(), 0, 0),
    );
    assert!(matches!(
        rejected.effect,
        axfs_ng_vfs::InstallEffect::Unchanged
    ));
    assert_eq!(rejected.status, Err(VfsError::NotFound));
    assert!(matches!(
        root.rename_in(
            &mut writer,
            "source",
            &parent,
            "target",
            RenameOptions::REPLACE
        ),
        Err(VfsError::NotFound)
    ));
    drop(writer);

    assert_eq!(parent.metadata().unwrap().nlink, 0);
    assert!(root.lookup_no_follow("source").unwrap().ptr_eq(&source));
    assert!(matches!(
        root.lookup_no_follow("parent"),
        Err(VfsError::NotFound)
    ));
    assert_admission_released(&filesystem);
}
