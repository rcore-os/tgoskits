//! Atomic namespace retries observed at the real detached flush boundary.

use core::cell::RefCell;

use axfs_ng_vfs::{Location, NodePermission, NodeType, RenameOptions, SlotAfter};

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
fn namespace_staging_releases_native_guards_before_real_flush() {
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
                "created",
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
            root.lookup_no_follow("created").unwrap().inode(),
            created.inode()
        );
        assert_admission_released(&filesystem);
    }
}

#[test]
fn real_checkpoint_pressure_retries_with_only_the_domain_writer_held() {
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
        root.lookup_no_follow("pressure").unwrap_err(),
        VfsError::NotFound
    );
    assert!(!filesystem.lock().staging);
    let probe = observe_pressure_flush(&filesystem, &root, Ok(()));

    let created = create_file(&root, "pressure");

    probe.finish();
    assert_eq!(
        root.lookup_no_follow("pressure").unwrap().inode(),
        created.inode()
    );
    assert!(!filesystem.lock().ext4.writeback_checkpoint_pending());
    assert_admission_released(&filesystem);
}

#[test]
fn symlink_and_hardlink_staging_release_native_guards() {
    let (filesystem, root) = fixture();
    let witness = root.lookup_no_follow("witness").unwrap();
    let probe = lookup_during_staging(&filesystem, &root);
    let symlink = root
        .create(
            "symbolic",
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
fn unlink_and_rmdir_staging_release_native_topology_and_directory_guards() {
    for kind in [CreateSpec::Regular, CreateSpec::Directory] {
        let (filesystem, root) = fixture();
        let victim = root
            .create(
                "victim",
                kind,
                CreateAttr::new(NodePermission::default(), 0, 0),
            )
            .unwrap();
        let probe = lookup_during_staging(&filesystem, &root);

        root.unlink("victim", kind == CreateSpec::Directory)
            .unwrap();

        probe.finish();
        assert_eq!(
            root.lookup_no_follow("victim").unwrap_err(),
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
    for options in [RenameOptions::REPLACE, RenameOptions::EXCHANGE] {
        let (filesystem, root) = fixture();
        let source = create_file(&root, "source");
        let target = create_file(&root, "target");
        let probe = lookup_during_staging(&filesystem, &root);
        let mut writer = filesystem.domain().write_namespace();
        let outcome = root
            .rename_in(&mut writer, "source", &root, "target", options)
            .unwrap();
        assert_eq!(outcome.status, Ok(()));
        assert!(matches!(outcome.effect.target, SlotAfter::Source));
        drop(writer);

        probe.finish();
        assert!(root.lookup_no_follow("target").unwrap().ptr_eq(&source));
        if options.exchange() {
            assert!(matches!(outcome.effect.source, SlotAfter::Target));
            assert!(root.lookup_no_follow("source").unwrap().ptr_eq(&target));
            assert_eq!(target.metadata().unwrap().nlink, 1);
        } else {
            assert!(matches!(outcome.effect.source, SlotAfter::Absent));
            assert_eq!(
                root.lookup_no_follow("source").unwrap_err(),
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
    let probe = observe_pressure_flush(&filesystem, &root, Err(BlockError::Io));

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
    let witness = root.lookup_no_follow("witness").unwrap();
    filesystem.admission.close_and_drain().unwrap();

    assert_eq!(
        create_result(&root, "closed").unwrap_err(),
        VfsError::ResourceBusy
    );

    // A resident slot reaches the mutation even when a cold lookup cannot enter.
    assert_eq!(root.unlink("witness", false), Err(VfsError::ResourceBusy));
    assert!(matches!(
        root.open_directory_read_state(),
        Err(VfsError::ResourceBusy)
    ));
    assert!(matches!(
        root.directory_end_cursor(),
        Err(VfsError::ResourceBusy)
    ));
    assert_eq!(root.get_xattr(b"user.test"), Err(VfsError::ResourceBusy));
    assert_eq!(root.list_xattrs(), Err(VfsError::ResourceBusy));
    let directory = root.entry().as_dir().unwrap().inner();
    assert!(matches!(
        directory.map_extents(0, 4096, axfs_ng_vfs::FileExtentTarget::Data, 1),
        Err(VfsError::ResourceBusy)
    ));
    assert_eq!(
        root.update_metadata(axfs_ng_vfs::MetadataUpdate::default()),
        Err(VfsError::ResourceBusy)
    );
    assert!(filesystem.namespace.lookup(inode_number(&root)).is_ok());
    filesystem.admission.reopen();
    assert!(root.lookup_no_follow("witness").unwrap().ptr_eq(&witness));
    create_file(&root, "reopened");
}

fn fixture() -> (Arc<Ext4Filesystem>, Location) {
    let (filesystem, root, _) = super::sync_policy::background_mount();
    create_file(&root, "witness");
    (filesystem, root)
}

fn create_file(root: &Location, name: &str) -> Location {
    create_result(root, name).unwrap()
}

fn create_result(root: &Location, name: &str) -> VfsResult<Location> {
    root.create(
        name,
        CreateSpec::Regular,
        CreateAttr::new(NodePermission::default(), 0, 0),
    )
}

fn inode_number(location: &Location) -> InodeNumber {
    InodeNumber::new(location.inode().try_into().unwrap()).unwrap()
}

fn lookup_during_staging(filesystem: &Arc<Ext4Filesystem>, root: &Location) -> FlushProbe {
    filesystem.lock().staging = true;
    observe_pressure_flush(filesystem, root, Ok(()))
}

fn observe_pressure_flush(
    filesystem: &Arc<Ext4Filesystem>,
    root: &Location,
    result: BlockResult,
) -> FlushProbe {
    let filesystem = filesystem.clone();
    let parent = inode_number(root);
    watch_flush(move || {
        assert_eq!(
            filesystem.domain().namespace_epoch() % 2,
            1,
            "slot selection lost the domain writer"
        );
        assert!(
            filesystem.inner.try_lock().is_some(),
            "flush retained mount state"
        );
        let _namespace = filesystem
            .namespace
            .lookup(parent)
            .expect("flush retained native namespace exclusion");
        assert!(
            filesystem
                .lock()
                .ext4
                .lookup_child_number(parent, rsext4::FileName::new(b"witness").unwrap())
                .unwrap()
                .is_some()
        );
        result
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
