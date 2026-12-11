//! Core evidence and allocation pins survive adapter completion failures.

use core::cell::Cell;

use rsext4::{CreateEffect, Ext4Error, Ext4Result, InodeFlags, InodeMetadataUpdate};

use super::*;
use crate::ext4::rsext4::RegularCreateOutcome;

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

fn create<'a>(root: &Inode, name: &'a str) -> RegularCreateOutcome<'a> {
    root.create_regular_with_effect(
        ValidatedName::parse(name).unwrap(),
        CreateAttr::new(NodePermission::from_bits_truncate(0o640), 123, 456),
    )
}

#[test]
fn exact_regular_create_retains_the_selected_inode_until_the_entry_is_dropped() {
    let (filesystem, root) = fixture();
    let outcome = create(&root, "retained");
    assert!(Arc::ptr_eq(&outcome.owner, &filesystem));
    assert_eq!(outcome.completion, Ok(()));
    let CreateEffect::Installed(identity) = outcome.effect else {
        panic!("create must return the actual installation");
    };
    assert_eq!(identity.parent, inode_number(&root));
    assert_eq!(identity.name.as_bytes(), b"retained");
    assert_eq!((identity.uid, identity.gid), (123, 456));
    let entry = outcome.entry.unwrap().unwrap();
    assert_eq!(entry.inode(), identity.inode.as_u64());
    assert_eq!(entry.metadata().unwrap().uid, 123);

    let duplicate = create(&root, "retained");
    assert_eq!(duplicate.effect, CreateEffect::NotInstalled);
    assert!(duplicate.entry.is_none());
    assert_eq!(duplicate.completion, Err(VfsError::AlreadyExists));

    root.unlink("retained", false).unwrap();
    assert_eq!(entry.metadata().unwrap().nlink, 0);
    assert!(
        filesystem
            .lock()
            .lifetimes
            .live_refs
            .contains_key(&identity.inode)
    );
    drop(entry);
    assert_eq!(
        filesystem
            .lock()
            .ext4
            .inode(identity.inode)
            .unwrap_err()
            .kind(),
        rsext4::Ext4ErrorKind::NotFound
    );
    assert_admission_released(&filesystem);
}

#[test]
fn exact_create_rechecks_absence_after_lock_external_pressure() {
    let (filesystem, root) = fixture();
    filesystem.lock().staging = true;
    let competing = root.clone();
    let probe = watch_flush(move || {
        create_file(&competing, "contested");
        Ok(())
    });

    let outcome = create(&root, "contested");

    probe.finish();
    assert_eq!(outcome.effect, CreateEffect::NotInstalled);
    assert!(outcome.entry.is_none());
    assert_eq!(outcome.completion, Err(VfsError::AlreadyExists));
    assert_admission_released(&filesystem);
}

#[test]
fn directory_finish_failure_keeps_installed_identity_and_pin() {
    let (filesystem, root) = fixture();
    filesystem
        .with_writeback_progress(|state| {
            state.ext4.update_inode_metadata(
                inode_number(&root),
                InodeMetadataUpdate {
                    flags: Some(InodeFlags::DIRECTORY_SYNC),
                    ..Default::default()
                },
            )
        })
        .unwrap();
    filesystem.sync_to_disk().unwrap();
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
    let CreateEffect::Installed(identity) = outcome.effect else {
        panic!("sync failure cannot erase observed installation");
    };
    assert_eq!(outcome.completion, Err(VfsError::Io));
    let entry = outcome.entry.unwrap().unwrap();
    assert_eq!(entry.inode(), identity.inode.as_u64());
    assert!(
        filesystem
            .lock()
            .lifetimes
            .live_refs
            .contains_key(&identity.inode)
    );
    drop(entry);
    assert_admission_released(&filesystem);
}

#[test]
fn pin_failure_is_not_reported_as_an_uninstalled_name() {
    let (filesystem, root) = fixture();
    let failure = FailureGuard::arm(true, None);
    let outcome = create(&root, "unpinned");
    drop(failure);

    let CreateEffect::Installed(identity) = outcome.effect else {
        panic!("pin failure must not overwrite the core installation");
    };
    assert!(matches!(outcome.entry, Some(Err(VfsError::NoMemory))));
    assert_eq!(outcome.completion, Ok(()));
    assert!(
        !filesystem
            .lock()
            .lifetimes
            .live_refs
            .contains_key(&identity.inode)
    );
    assert_eq!(
        root.lookup(ValidatedName::parse("unpinned").unwrap())
            .unwrap()
            .inode(),
        identity.inode.as_u64(),
    );
    assert_admission_released(&filesystem);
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
    let root: Arc<Inode> = vfs.root_dir().downcast().unwrap();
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
    let CreateEffect::Unknown(identity) = outcome.effect else {
        panic!("an unproven restoration must not become uncommitted or installed");
    };
    assert_eq!(identity.parent, inode_number(&root));
    assert_eq!(identity.name.as_bytes(), b"uncertain");
    assert_eq!((identity.uid, identity.gid), (123, 456));
    assert!(outcome.entry.is_none());
    assert_eq!(outcome.completion, Err(VfsError::Io));
    assert!(
        !filesystem
            .lock()
            .lifetimes
            .live_refs
            .contains_key(&identity.inode)
    );
    assert!(matches!(
        outcome.into_vfs_outcome(),
        axfs_ng_vfs::CreateOutcome::Indeterminate(VfsError::Io)
    ));
    assert_admission_released(&filesystem);
}

// Public terminal publication must consume the retained adapter result before
// dropping the allocation pin or losing the completion/effect distinction.
#[test]
fn vfs_create_publishes_exact_entry_on_completion_error_but_never_guesses_after_pin_failure() {
    use axfs_ng_vfs::{AllowAllPolicy, MountNamespace, TerminalSlotError};

    for pin_failure in [false, true] {
        let (filesystem, root, _) = super::super::sync_policy::background_mount();
        let ns = MountNamespace::from_location(&root);
        if !pin_failure {
            filesystem
                .with_writeback_progress(|state| {
                    state.ext4.update_inode_metadata(
                        InodeNumber::new(root.inode().try_into().unwrap()).unwrap(),
                        InodeMetadataUpdate {
                            flags: Some(InodeFlags::DIRECTORY_SYNC),
                            ..Default::default()
                        },
                    )
                })
                .unwrap();
            filesystem.sync_to_disk().unwrap();
        }
        let completion = (!pin_failure).then(|| watch_flush(|| Err(BlockError::Io)));
        let failure = FailureGuard::arm(pin_failure, None);
        let result = ns
            .terminal_observation(&root, "created", None)
            .unwrap()
            .create_missing(
                CreateAttr::new(NodePermission::default(), 0, 0),
                &AllowAllPolicy,
            );
        drop(failure);
        if let Some(completion) = completion {
            completion.finish();
        }
        let error = if pin_failure {
            VfsError::NoMemory
        } else {
            VfsError::Io
        };
        assert_eq!(result.unwrap_err(), TerminalSlotError::Committed(error));
        let cached = root.entry().as_dir().unwrap().lookup_cache("created");
        if pin_failure {
            assert!(
                cached.is_none(),
                "no exact entry can be published without a pin"
            );
        } else {
            let cached = cached.expect("installed result survives failed completion");
            assert!(
                root.lookup_no_follow("created")
                    .unwrap()
                    .entry()
                    .ptr_eq(&cached)
            );
        }
        assert_admission_released(&filesystem);
    }
}
