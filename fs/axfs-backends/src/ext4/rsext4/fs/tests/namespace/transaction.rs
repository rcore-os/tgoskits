//! Native outcomes published through a writer on an explicitly enabled mount.

use axfs_ng_vfs::{InstallEffect, RemoveEffect, SlotAfter};

use super::*;

fn transactional_fixture() -> (Arc<VfsDomain>, Arc<Ext4Filesystem>, DirEntry) {
    let domain = VfsDomain::new();
    let (mut filesystem, _) = test_filesystem(false);
    filesystem.ordered_names = None;
    filesystem.namespace_domain = Some(domain.clone());
    let (filesystem, vfs) = publish_fixture_in(filesystem, &domain);
    let root = vfs.root_dir();
    (domain, filesystem, root)
}

fn attr() -> CreateAttr {
    CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0)
}

#[derive(Clone, Copy)]
enum Mutation {
    Create,
    Link,
    Unlink,
    Replace,
}

#[test]
fn writer_publishes_the_committed_effect_even_when_sync_fails() {
    for mutation in [
        Mutation::Create,
        Mutation::Link,
        Mutation::Unlink,
        Mutation::Replace,
    ] {
        let (domain, filesystem, root) = transactional_fixture();
        let directory = root.as_dir().unwrap();
        let source = directory
            .create("source", CreateSpec::Regular, attr())
            .unwrap();
        let replaced = match mutation {
            Mutation::Replace => Some(
                directory
                    .create("dest", CreateSpec::Regular, attr())
                    .unwrap(),
            ),
            _ => None,
        };
        let probe = watch_flush(|| Err(BlockError::Io));
        let mut writer = domain.write_namespace();
        match mutation {
            Mutation::Create => {
                let outcome = directory.create_in(&mut writer, "dest", CreateSpec::Fifo, attr());
                assert_eq!(outcome.status, Err(VfsError::Io));
                let InstallEffect::Installed(entry) = outcome.effect else {
                    panic!("the FIFO was installed before the flush failed");
                };
                assert_eq!(entry.node_type(), NodeType::Fifo);
                assert!(
                    directory
                        .lookup_in(writer.access(), "dest")
                        .unwrap()
                        .ptr_eq(&entry)
                );
            }
            Mutation::Link => {
                let outcome = directory.link_in(&mut writer, "dest", &source);
                assert_eq!(outcome.status, Err(VfsError::Io));
                let InstallEffect::Installed(entry) = outcome.effect else {
                    panic!("the hard link was installed before the flush failed");
                };
                assert_eq!(entry.inode(), source.inode());
                assert!(!entry.ptr_eq(&source));
                assert!(
                    directory
                        .lookup_in(writer.access(), "dest")
                        .unwrap()
                        .ptr_eq(&entry)
                );
            }
            Mutation::Unlink => {
                let outcome = directory.unlink_in(&mut writer, "source", false);
                assert_eq!(outcome.status, Err(VfsError::Io));
                assert!(matches!(outcome.effect, RemoveEffect::Removed));
                assert!(matches!(
                    directory.lookup_in(writer.access(), "source"),
                    Err(VfsError::NotFound)
                ));
                assert!(!source.is_linked());
                assert_eq!(source.metadata().unwrap().nlink, 0);
            }
            Mutation::Replace => {
                let outcome = directory
                    .rename_in(
                        &mut writer,
                        "source",
                        directory,
                        "dest",
                        RenameOptions::REPLACE,
                    )
                    .unwrap();
                assert_eq!(outcome.status, Err(VfsError::Io));
                assert!(matches!(outcome.effect.source, SlotAfter::Absent));
                assert!(matches!(outcome.effect.target, SlotAfter::Source));
                assert!(matches!(
                    directory.lookup_in(writer.access(), "source"),
                    Err(VfsError::NotFound)
                ));
                assert!(
                    directory
                        .lookup_in(writer.access(), "dest")
                        .unwrap()
                        .ptr_eq(&source)
                );
                let replaced = replaced.unwrap();
                assert!(!replaced.is_linked());
                assert_eq!(replaced.metadata().unwrap().nlink, 0);
            }
        }
        drop(writer);
        probe.finish();
        assert_admission_released(&filesystem);
    }
}

#[test]
fn writer_keeps_both_slot_identities_and_reaps_only_after_the_last_owner_drops() {
    let (domain, filesystem, root) = transactional_fixture();
    let directory = root.as_dir().unwrap();
    let left = directory
        .create("left", CreateSpec::Directory, attr())
        .unwrap();
    let right = directory
        .create("right", CreateSpec::Directory, attr())
        .unwrap();
    let first = left
        .as_dir()
        .unwrap()
        .create("one", CreateSpec::Regular, attr())
        .unwrap();
    let second = right
        .as_dir()
        .unwrap()
        .create("two", CreateSpec::Regular, attr())
        .unwrap();
    let second_number = InodeNumber::new(second.inode().try_into().unwrap()).unwrap();

    let mut writer = domain.write_namespace();
    let left_dir = left.as_dir().unwrap();
    let right_dir = right.as_dir().unwrap();
    let exchange = left_dir
        .rename_in(
            &mut writer,
            "one",
            right_dir,
            "two",
            RenameOptions::EXCHANGE,
        )
        .unwrap();
    assert_eq!(exchange.status, Ok(()));
    assert!(
        left_dir
            .lookup_in(writer.access(), "one")
            .unwrap()
            .ptr_eq(&second)
    );
    assert!(
        right_dir
            .lookup_in(writer.access(), "two")
            .unwrap()
            .ptr_eq(&first)
    );
    let alias = right_dir
        .link_in(&mut writer, "alias", &first)
        .into_result()
        .unwrap();
    let no_op = right_dir
        .rename_in(
            &mut writer,
            "two",
            right_dir,
            "alias",
            RenameOptions::REPLACE,
        )
        .unwrap();
    assert_eq!(no_op.status, Ok(()));
    assert!(
        right_dir
            .lookup_in(writer.access(), "two")
            .unwrap()
            .ptr_eq(&first)
    );
    assert!(
        right_dir
            .lookup_in(writer.access(), "alias")
            .unwrap()
            .ptr_eq(&alias)
    );

    let removal = left_dir.unlink_in(&mut writer, "one", false);
    assert_eq!(removal.status, Ok(()));
    assert!(matches!(removal.effect, RemoveEffect::Removed));
    assert_eq!(second.metadata().unwrap().nlink, 0);
    let rmdir = directory.unlink_in(&mut writer, "left", true);
    assert_eq!(rmdir.status, Ok(()));
    assert!(matches!(rmdir.effect, RemoveEffect::Removed));
    assert!(!left.is_linked());
    drop(writer);
    assert!(filesystem.lock().ext4.inode(second_number).is_ok());
    drop(second);
    assert_eq!(
        filesystem
            .lock()
            .ext4
            .inode(second_number)
            .unwrap_err()
            .kind(),
        rsext4::Ext4ErrorKind::NotFound,
    );
    assert_admission_released(&filesystem);
}
