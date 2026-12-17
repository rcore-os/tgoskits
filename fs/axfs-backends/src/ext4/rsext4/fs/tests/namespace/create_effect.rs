//! Core evidence and allocation pins survive adapter completion failures.

use core::cell::Cell;

use axfs_ng_vfs::{InstallEffect, NamespaceOutcome};
use rsext4::{Ext4Error, Ext4Result, InodeFlags, InodeMetadataUpdate};

use super::*;

#[derive(Clone, Copy, Default)]
struct Failure {
    pin: bool,
    rollback_leaf: Option<u64>,
    leaf_written: bool,
    rejected_completion: bool,
    rejected_rollback: bool,
}

std::thread_local! {
    static FAILURE: Cell<Failure> = Cell::new(Failure::default());
}

struct FailureGuard;

impl FailureGuard {
    fn arm(pin: bool, rollback_leaf: Option<u64>) -> Self {
        FAILURE.with(|state| {
            state.set(Failure {
                pin,
                rollback_leaf,
                ..Default::default()
            })
        });
        Self
    }
}

impl Drop for FailureGuard {
    fn drop(&mut self) {
        FAILURE.with(|state| state.set(Failure::default()));
    }
}

pub(super) fn observe_pin() -> Ext4Result<()> {
    if FAILURE.with(|state| state.get().pin) {
        Err(Ext4Error::no_memory())
    } else {
        Ok(())
    }
}

pub(super) fn observe_device_write(block_id: u64, bytes: usize) -> BlockResult {
    FAILURE.with(|state| {
        let mut failure = state.get();
        let Some(leaf) = failure.rollback_leaf else {
            return Ok(());
        };
        let start = block_id * TEST_SECTOR_BYTES as u64;
        let range = start..start + bytes as u64;
        if range.contains(&leaf) {
            if failure.rejected_completion {
                failure.rejected_rollback = true;
                state.set(failure);
                return Err(BlockError::Io);
            }
            failure.leaf_written = true;
        }
        if range.contains(&SUPERBLOCK_OFFSET) && !failure.rejected_completion {
            failure.rejected_completion = true;
            state.set(failure);
            return Err(BlockError::Io);
        }
        state.set(failure);
        Ok(())
    })
}

fn create(root: &Location, name: &str) -> NamespaceOutcome<InstallEffect> {
    let mut writer = root.mountpoint().domain().write_namespace();
    root.create_in(
        &mut writer,
        name,
        CreateSpec::Regular,
        CreateAttr::new(NodePermission::from_bits_truncate(0o640), 123, 456),
    )
}

#[test]
fn exact_regular_create_retains_the_selected_inode_until_the_entry_is_dropped() {
    let (filesystem, root) = fixture();
    let entry = create(&root, "retained").into_result().unwrap();
    let metadata = entry.metadata().unwrap();
    assert_eq!((metadata.uid, metadata.gid), (123, 456));
    assert_eq!(entry.name().as_ref(), "retained");
    assert!(
        root.lookup_no_follow("retained")
            .unwrap()
            .entry()
            .ptr_eq(&entry)
    );
    let number = InodeNumber::new(entry.inode().try_into().unwrap()).unwrap();

    let duplicate = create(&root, "retained");
    assert!(matches!(duplicate.effect, InstallEffect::Unchanged));
    assert_eq!(duplicate.status, Err(VfsError::AlreadyExists));
    root.unlink("retained", false).unwrap();
    assert_eq!(entry.metadata().unwrap().nlink, 0);
    assert!(filesystem.lock().lifetimes.live_refs.contains_key(&number));
    drop(entry);
    assert_eq!(
        filesystem.lock().ext4.inode(number).unwrap_err().kind(),
        rsext4::Ext4ErrorKind::NotFound
    );
    assert_admission_released(&filesystem);
}

#[test]
fn directory_finish_failure_keeps_installed_identity_and_pin() {
    let (filesystem, root) = fixture();
    set_directory_sync(&filesystem, &root);
    let during_flush = filesystem.clone();
    let parent = inode_number(&root);
    let before = filesystem.lock().lifetimes.live_refs.clone();
    let probe = watch_flush(move || {
        assert!(
            during_flush.inner.try_lock().is_some(),
            "finish held core state"
        );
        let _namespace = during_flush.namespace.lookup(parent).unwrap();
        let state = during_flush.lock();
        assert!(
            state
                .lifetimes
                .live_refs
                .iter()
                .any(|(inode, count)| { !before.contains_key(inode) && *count == 1 }),
            "create pin was lost before device completion"
        );
        Err(BlockError::Io)
    });
    let outcome = create(&root, "published");
    probe.finish();
    let InstallEffect::Installed(entry) = outcome.effect else {
        panic!("sync failure cannot erase the installed slot");
    };
    assert_eq!(outcome.status, Err(VfsError::Io));
    assert!(
        root.lookup_no_follow("published")
            .unwrap()
            .entry()
            .ptr_eq(&entry)
    );
    assert_admission_released(&filesystem);
}

#[test]
fn pin_failure_protects_an_installed_but_unpublishable_name() {
    let (filesystem, root) = fixture();
    let parent = inode_number(&root);
    let failure = FailureGuard::arm(true, None);
    let outcome = create(&root, "unpinned");
    drop(failure);

    assert!(matches!(outcome.effect, InstallEffect::Indeterminate));
    assert_eq!(outcome.status, Err(VfsError::Io));
    let mut state = filesystem.lock();
    let info = state
        .ext4
        .lookup_child(parent, rsext4::FileName::new(b"unpinned").unwrap())
        .unwrap()
        .unwrap();
    assert_eq!((info.uid, info.gid), (123, 456));
    assert!(!state.lifetimes.live_refs.contains_key(&info.number));
    drop(state);
    assert!(matches!(
        root.lookup_no_follow("unpinned"),
        Err(VfsError::Io)
    ));
    let retried = create(&root, "unpinned");
    assert!(matches!(retried.effect, InstallEffect::Unchanged));
    assert_eq!(retried.status, Err(VfsError::Io));
    assert_admission_released(&filesystem);
}

fn set_directory_sync(filesystem: &Ext4Filesystem, root: &Location) {
    filesystem
        .with_writeback_progress(|state| {
            state.ext4.update_inode_metadata(
                inode_number(root),
                InodeMetadataUpdate {
                    flags: Some(InodeFlags::DIRECTORY_SYNC),
                    ..Default::default()
                },
            )
        })
        .unwrap();
    filesystem.sync_to_disk().unwrap();
}

#[test]
fn failed_direct_restoration_is_unknown_without_lookup_or_replay() {
    let (storage, flushes) = formatted_test_storage();
    {
        // Mount an ordinary no-journal fixture through the normal core path.
        let mut bytes = storage.lock().unwrap();
        let offset = usize::try_from(SUPERBLOCK_OFFSET).unwrap();
        let raw = &mut bytes[offset..offset + SUPERBLOCK_SIZE];
        let mut superblock = Ext4Superblock::from_disk_bytes(raw);
        superblock.s_feature_compat &= !Ext4Superblock::EXT4_FEATURE_COMPAT_HAS_JOURNAL;
        superblock.s_feature_incompat &= !Ext4Superblock::EXT4_FEATURE_INCOMPAT_RECOVER;
        superblock.s_journal_inum = 0;
        superblock.update_checksum();
        superblock.to_disk_bytes(raw);
    }
    let (filesystem, _) = mount_test_storage(storage, flushes, false);
    let (filesystem, vfs) = publish_fixture(filesystem);
    let root = axfs_ng_vfs::Mountpoint::new_root(&vfs).root_location();
    let before = filesystem.lock().lifetimes.live_refs.clone();
    let leaf = filesystem
        .lock()
        .ext4
        .inode_extents(inode_number(&root), 0, 1, rsext4::FileExtentTarget::Data, 1)
        .unwrap()
        .extents[0]
        .physical_start;
    // Reject the final superblock publication, then the restore of the leaf
    // that actually changed. An unchanged superblock alone is verifiable.
    let fault = FailureGuard::arm(false, Some(leaf));
    let outcome = create(&root, "uncertain");
    let observed = FAILURE.with(Cell::get);
    drop(fault);
    assert!(observed.leaf_written);
    assert!(observed.rejected_completion && observed.rejected_rollback);
    assert!(matches!(outcome.effect, InstallEffect::Indeterminate));
    assert_eq!(outcome.status, Err(VfsError::Io));
    assert_eq!(filesystem.lock().lifetimes.live_refs, before);
    assert!(matches!(
        root.lookup_no_follow("uncertain"),
        Err(VfsError::Io)
    ));
    assert_admission_released(&filesystem);
}
