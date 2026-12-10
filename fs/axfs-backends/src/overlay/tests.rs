use axfs_ng_vfs::Mountpoint;

use super::*;

const ATTR: CreateAttr = CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0);

#[test]
fn copy_up_cleanup_only_unlinks_its_ordered_work_entry() {
    let root = Mountpoint::new_root(&crate::memory::tmpfs()).root_location();
    let work = root.create("work", CreateSpec::Directory, ATTR).unwrap();
    let upper = root.create("upper", CreateSpec::Directory, ATTR).unwrap();
    let temporary = work.create("copy", CreateSpec::Regular, ATTR).unwrap();
    let report = work
        .rename_with_report("copy", &upper, "published", RenameOptions::NO_REPLACE)
        .unwrap();
    report.status.unwrap();
    assert!(matches!(report.commit, Some(RenameCommit::Moved { .. })));
    let replacement = work.create("copy", CreateSpec::Regular, ATTR).unwrap();

    discard_copy_temporary(&work, "copy", &temporary).unwrap();
    assert!(work.lookup_no_follow("copy").unwrap().ptr_eq(&replacement));
    assert!(
        upper
            .lookup_no_follow("published")
            .unwrap()
            .ptr_eq(&temporary)
    );

    discard_copy_temporary(&work, "copy", &replacement).unwrap();
    assert!(matches!(
        work.lookup_no_follow("copy"),
        Err(VfsError::NotFound)
    ));
}

#[test]
fn merged_rename_and_unlink_preserve_lower_and_hide_whiteouts() {
    let root = Mountpoint::new_root(&crate::memory::tmpfs()).root_location();
    let lower = root.create("lower", CreateSpec::Directory, ATTR).unwrap();
    let upper = root.create("upper", CreateSpec::Directory, ATTR).unwrap();
    let work = root.create("work", CreateSpec::Directory, ATTR).unwrap();
    let source = lower.create("source", CreateSpec::Regular, ATTR).unwrap();
    assert_eq!(
        open_write(source.clone())
            .unwrap()
            .write_at(b"lower", 0)
            .unwrap(),
        5
    );
    lower.create("shadowed", CreateSpec::Regular, ATTR).unwrap();
    upper.create("shadowed", CreateSpec::Regular, ATTR).unwrap();
    let lower_dir = lower.create("opaque", CreateSpec::Directory, ATTR).unwrap();
    lower_dir
        .create("hidden", CreateSpec::Regular, ATTR)
        .unwrap();
    let upper_dir = upper.create("opaque", CreateSpec::Directory, ATTR).unwrap();
    mark_opaque(&upper_dir).unwrap();

    let filesystem = new_overlayfs(
        root.mountpoint().domain(),
        OverlayOptions {
            lower_dirs: alloc::vec![lower.clone()],
            upper_dir: Some(upper.clone()),
            work_dir: Some(work.clone()),
        },
    )
    .unwrap();
    let merged = Mountpoint::new_root(&filesystem).root_location();
    let report = merged
        .rename_with_report("source", &merged, "moved", RenameOptions::REPLACE)
        .unwrap();
    report.status.unwrap();
    assert!(report.commit.is_none());
    let mut copied = [0; 5];
    let moved = open_read(merged.lookup_no_follow("moved").unwrap()).unwrap();
    assert_eq!(moved.read_at(&mut copied, 0).unwrap(), 5);
    assert_eq!(&copied, b"lower");
    drop(moved);
    assert!(!work.entry().as_dir().unwrap().has_children().unwrap());

    merged.unlink("shadowed", false).unwrap();
    for name in ["source", "shadowed"] {
        assert!(matches!(
            merged.lookup_no_follow(name),
            Err(VfsError::NotFound)
        ));
        assert!(is_whiteout(&upper.lookup_no_follow(name).unwrap()).unwrap());
        assert!(lower.lookup_no_follow(name).is_ok());
    }
    let mut names = Vec::new();
    merged
        .read_dir(DirectoryCursor::START, &mut |name: &[u8], _, _, _| {
            names.push(name.to_vec());
            true
        })
        .unwrap();
    assert_eq!(names, [b"moved".to_vec(), b"opaque".to_vec()]);
    let opaque = merged.lookup_no_follow("opaque").unwrap();
    assert!(matches!(
        opaque.lookup_no_follow("hidden"),
        Err(VfsError::NotFound)
    ));
    assert!(!opaque.entry().as_dir().unwrap().has_children().unwrap());
    assert!(lower.lookup_no_follow("source").unwrap().ptr_eq(&source));
}
