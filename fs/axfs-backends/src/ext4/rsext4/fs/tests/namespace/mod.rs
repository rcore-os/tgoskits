//! Atomic namespace retries observed at the real detached flush boundary.

use core::cell::RefCell;

use axfs_ng_vfs::{
    DirMutOps, DirNodeOps, NodeOps, NodePermission, NodeType, RenameOptions, path::ValidatedName,
};

use super::*;

mod create_effect;
mod revalidation;
mod transaction;

pub(super) fn observe_create_device_write(block_id: u64, bytes: usize) -> BlockResult {
    create_effect::observe_device_write(block_id, bytes)
}

pub(super) fn observe_create_pin() -> rsext4::Ext4Result<()> {
    create_effect::observe_pin()
}

type FlushAction = Box<dyn FnOnce() -> BlockResult>;

std::thread_local! {
    static FLUSH_ACTION: RefCell<Option<FlushAction>> = const { RefCell::new(None) };
}

pub(super) struct FlushProbe;

#[test]
fn namespace_staging_releases_lookup_before_real_flush() {
    for kind in [
        CreateSpec::Regular,
        CreateSpec::Directory,
        CreateSpec::Fifo,
        CreateSpec::Socket,
        CreateSpec::CharacterDevice(axfs_ng_vfs::DeviceId::new(1, 3)),
        CreateSpec::BlockDevice(axfs_ng_vfs::DeviceId::new(7, 0)),
    ] {
        let (filesystem, root) = fixture();
        let probe = lookup_during_staging(&filesystem, &root);

        let created = root
            .create(
                ValidatedName::parse("created").unwrap(),
                kind,
                CreateAttr::new(NodePermission::default(), 0, 0),
            )
            .unwrap();

        probe.finish();
        assert_eq!(created.node_type(), kind.node_type());
        if let Some(device) = kind.device() {
            assert_eq!(created.metadata().unwrap().rdev, device);
        }
        assert_eq!(
            root.lookup(ValidatedName::parse("created").unwrap())
                .unwrap()
                .inode(),
            created.inode()
        );
        assert_admission_released(&filesystem);
    }
}

#[test]
fn real_checkpoint_pressure_retries_without_holding_namespace_rights() {
    let (filesystem, root) = fixture();
    let batch = filesystem
        .lock()
        .ext4
        .prepare_sync_for_checkpoint()
        .unwrap();
    let mut receipt = batch.execute();
    filesystem.lock().ext4.finish_sync(&mut receipt).unwrap();
    assert!(filesystem.lock().ext4.writeback_checkpoint_pending());
    let pressure = filesystem
        .lock()
        .ext4
        .create_regular_file(
            rsext4::MutationContext::new(0, 0, 0, 0),
            inode_number(&root),
            rsext4::FileName::new(b"pressure").unwrap(),
            rsext4::FilePermissions::new(0o644).unwrap(),
        )
        .unwrap_err();
    assert!(pressure.requires_journal_progress());
    assert_eq!(
        root.lookup(ValidatedName::parse("pressure").unwrap())
            .unwrap_err(),
        VfsError::NotFound
    );
    assert!(!filesystem.lock().staging);
    let lookup = root.clone();
    let probe = watch_flush(move || {
        lookup
            .lookup(ValidatedName::parse("witness").unwrap())
            .expect("checkpoint pressure retained namespace exclusion");
        Ok(())
    });

    let created = create_file(&root, "pressure");

    probe.finish();
    assert_eq!(
        root.lookup(ValidatedName::parse("pressure").unwrap())
            .unwrap()
            .inode(),
        created.inode()
    );
    assert!(!filesystem.lock().ext4.writeback_checkpoint_pending());
    assert_admission_released(&filesystem);
}

#[test]
fn symlink_and_hardlink_staging_release_namespace_rights() {
    let (filesystem, root) = fixture();
    let witness = root
        .lookup(ValidatedName::parse("witness").unwrap())
        .unwrap();
    let probe = lookup_during_staging(&filesystem, &root);
    let symlink = root
        .create(
            ValidatedName::parse("symbolic").unwrap(),
            CreateSpec::Symlink { target: "witness" },
            CreateAttr::new(NodePermission::default(), 0, 0),
        )
        .unwrap();
    probe.finish();
    assert_eq!(symlink.node_type(), NodeType::Symlink);

    let probe = lookup_during_staging(&filesystem, &root);
    let alias = root.link("alias", &witness).unwrap();
    probe.finish();
    assert_eq!(alias.inode(), witness.inode());
    assert_eq!(alias.metadata().unwrap().nlink, 2);
    assert_admission_released(&filesystem);
}

#[test]
fn unlink_and_rmdir_staging_release_both_namespace_scopes() {
    for kind in [CreateSpec::Regular, CreateSpec::Directory] {
        let (filesystem, root) = fixture();
        let victim = root
            .create(
                ValidatedName::parse("victim").unwrap(),
                kind,
                CreateAttr::new(NodePermission::default(), 0, 0),
            )
            .unwrap();
        let probe = lookup_during_staging(&filesystem, &root);

        root.unlink("victim", kind == CreateSpec::Directory)
            .unwrap();

        probe.finish();
        assert_eq!(
            root.lookup(ValidatedName::parse("victim").unwrap())
                .unwrap_err(),
            VfsError::NotFound
        );
        assert_eq!(victim.metadata().unwrap().nlink, 0);
        let number = InodeNumber::new(victim.inode().try_into().unwrap()).unwrap();
        assert!(filesystem.lock().lifetimes.zero_link.contains(&number));
        drop(victim);
        assert!(!filesystem.lock().lifetimes.zero_link.contains(&number));
        assert_admission_released(&filesystem);
    }
}

#[test]
fn rename_replace_and_exchange_retain_current_successful_inodes() {
    use axfs_ng_vfs::RenameCommit;

    for options in [RenameOptions::REPLACE, RenameOptions::EXCHANGE] {
        let (filesystem, root) = fixture();
        let source = create_file(&root, "source");
        let target = create_file(&root, "target");
        let directory = filesystem.root_dir();
        let probe = lookup_during_staging(&filesystem, &root);

        let mut effect = None;
        root.rename_with_effect(
            "source",
            directory.as_dir().unwrap(),
            "target",
            options,
            |commit| {
                assert!(effect.replace(commit).is_none());
            },
        )
        .unwrap();

        probe.finish();
        assert_eq!(
            root.lookup(ValidatedName::parse("target").unwrap())
                .unwrap()
                .inode(),
            source.inode()
        );
        if options.exchange() {
            assert_eq!(
                effect,
                Some(RenameCommit::Exchanged {
                    source: source.inode(),
                    target: target.inode()
                })
            );
            assert_eq!(
                root.lookup(ValidatedName::parse("source").unwrap())
                    .unwrap()
                    .inode(),
                target.inode()
            );
            assert_eq!(target.metadata().unwrap().nlink, 1);
        } else {
            assert_eq!(
                effect,
                Some(RenameCommit::Moved {
                    source: source.inode(),
                    replaced: Some(target.inode())
                })
            );
            assert_eq!(
                root.lookup(ValidatedName::parse("source").unwrap())
                    .unwrap_err(),
                VfsError::NotFound
            );
            assert_eq!(target.metadata().unwrap().nlink, 0);
        }
        assert_admission_released(&filesystem);
    }
}

#[test]
fn failed_pressure_flush_returns_io_without_publishing_a_child() {
    let (filesystem, root) = fixture();
    filesystem.lock().staging = true;
    let lookup = root.clone();
    let probe = watch_flush(move || {
        lookup
            .lookup(ValidatedName::parse("witness").unwrap())
            .unwrap();
        Err(BlockError::Io)
    });

    assert_eq!(create_result(&root, "failed").unwrap_err(), VfsError::Io);

    probe.finish();
    assert!(!filesystem.lock().staging);
    assert!(filesystem.lock().ext4.writeback_failure().is_some());
    assert!(filesystem.namespace.lookup(inode_number(&root)).is_ok());
    assert_admission_released(&filesystem);
}

#[test]
fn non_retryable_namespace_error_does_not_wait_for_journal_progress() {
    let (filesystem, root) = fixture();
    let probe = watch_flush(|| panic!("AlreadyExists must not force journal progress"));

    assert_eq!(
        create_result(&root, "witness").unwrap_err(),
        VfsError::AlreadyExists
    );

    assert!(FLUSH_ACTION.with_borrow(Option::is_some));
    drop(probe);
    assert!(filesystem.namespace.lookup(inode_number(&root)).is_ok());
    assert_admission_released(&filesystem);
}

#[test]
fn closed_mount_admission_rejects_namespace_mutation_without_a_guard_leak() {
    let (filesystem, root) = fixture();
    filesystem.admission.close_and_drain().unwrap();

    assert_eq!(
        create_result(&root, "closed").unwrap_err(),
        VfsError::ResourceBusy
    );

    assert!(filesystem.namespace.lookup(inode_number(&root)).is_ok());
    filesystem.admission.reopen();
    create_file(&root, "reopened");
}

fn fixture() -> (Arc<Ext4Filesystem>, Arc<Inode>) {
    let (filesystem, root, _) = super::sync_policy::background_mount();
    let root: Arc<Inode> = root.entry().downcast().unwrap();
    create_file(&root, "witness");
    (filesystem, root)
}

fn create_file(root: &Inode, name: &str) -> DirEntry {
    create_result(root, name).unwrap()
}

fn create_result(root: &Inode, name: &str) -> VfsResult<DirEntry> {
    root.create(
        ValidatedName::parse(name).unwrap(),
        CreateSpec::Regular,
        CreateAttr::new(NodePermission::default(), 0, 0),
    )
}

fn inode_number(inode: &Inode) -> InodeNumber {
    InodeNumber::new(inode.inode().try_into().unwrap()).unwrap()
}

fn lookup_during_staging(filesystem: &Arc<Ext4Filesystem>, root: &Arc<Inode>) -> FlushProbe {
    filesystem.lock().staging = true;
    let filesystem = filesystem.clone();
    let root = root.clone();
    watch_flush(move || {
        assert!(
            filesystem.inner.try_lock().is_some(),
            "flush retained mount state"
        );
        root.lookup(ValidatedName::parse("witness").unwrap())
            .expect("namespace lookup blocked while journal I/O progresses");
        Ok(())
    })
}

fn assert_admission_released(filesystem: &Ext4Filesystem) {
    // The fixture has no waiting runtime: a leaked admission fails this drain.
    filesystem.admission.close_and_drain().unwrap();
    filesystem.admission.reopen();
}

pub(super) fn watch_flush(action: impl FnOnce() -> BlockResult + 'static) -> FlushProbe {
    FLUSH_ACTION.with_borrow_mut(|slot| {
        assert!(slot.is_none());
        *slot = Some(Box::new(action));
    });
    FlushProbe
}

impl FlushProbe {
    pub(super) fn finish(self) {
        assert!(
            FLUSH_ACTION.with_borrow(Option::is_none),
            "no real device flush observed"
        );
    }
}

impl Drop for FlushProbe {
    fn drop(&mut self) {
        let action = FLUSH_ACTION.with_borrow_mut(Option::take);
        drop(action);
    }
}

pub(super) fn observe_device_flush() -> BlockResult {
    let action = FLUSH_ACTION.with_borrow_mut(Option::take);
    action.map_or(Ok(()), |action| action())
}
