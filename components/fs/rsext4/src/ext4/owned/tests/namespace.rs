//! Namespace completion must not erase the actual publication evidence.

use core::cell::Cell;

use super::*;
use crate::{CreateEffect, CreatedEntry, RemoveEffect, RenameEffect, RenameMutationEffect};

#[derive(Clone, Copy, Default)]
struct Fault {
    clock_calls_before_failure: Option<u32>,
    clock_failed: bool,
    fail_rollback: bool,
    fail_after_write: bool,
    rejected_writes: usize,
    fail_flush: bool,
}

std::thread_local! {
    static FAULT: Cell<Fault> = Cell::new(Fault::default());
}

pub(super) fn observe_clock() -> Ext4Result<()> {
    FAULT.with(|state| {
        let mut fault = state.get();
        match fault.clock_calls_before_failure {
            Some(0) => {
                fault.clock_calls_before_failure = None;
                fault.clock_failed = true;
                state.set(fault);
                Err(Ext4Error::io())
            }
            Some(left) => {
                fault.clock_calls_before_failure = Some(left - 1);
                state.set(fault);
                Ok(())
            }
            None => Ok(()),
        }
    })
}

pub(super) fn observe_write(after_write: bool) -> Ext4Result<()> {
    FAULT.with(|state| {
        let mut fault = state.get();
        if fault.clock_failed && fault.fail_rollback && fault.fail_after_write == after_write {
            fault.rejected_writes += 1;
            state.set(fault);
            return Err(Ext4Error::io());
        }
        Ok(())
    })
}

pub(super) fn observe_flush() -> Ext4Result<()> {
    if FAULT.with(|state| state.get().fail_flush) {
        Err(Ext4Error::io())
    } else {
        Ok(())
    }
}

pub(super) struct FaultGuard;

impl FaultGuard {
    fn arm(clock_calls_before_failure: u32, fail_rollback: bool) -> Self {
        FAULT.with(|state| {
            state.set(Fault {
                clock_calls_before_failure: Some(clock_calls_before_failure),
                fail_rollback,
                ..Default::default()
            })
        });
        Self
    }

    fn arm_rollback_error_after_write() -> Self {
        FAULT.with(|state| {
            state.set(Fault {
                clock_calls_before_failure: Some(0),
                fail_rollback: true,
                fail_after_write: true,
                ..Default::default()
            });
        });
        Self
    }

    pub(super) fn arm_flush() -> Self {
        FAULT.with(|state| {
            state.set(Fault {
                fail_flush: true,
                ..Default::default()
            });
        });
        Self
    }
}

impl Drop for FaultGuard {
    fn drop(&mut self) {
        FAULT.with(|state| state.set(Fault::default()));
    }
}

fn create<'a>(mount: &mut TestMount, name: FileName<'a>) -> CreateOutcome<'a> {
    mount.create_regular_file_with_effect(
        MutationContext::new(123, 456, 0, 0o027),
        mount.root_inode(),
        name,
        FilePermissions::new(0o666).unwrap(),
    )
}

fn assert_identity(mount: &mut TestMount, entry: CreatedEntry<'_>, name: FileName<'_>) {
    assert_eq!(entry.parent, mount.root_inode());
    assert_eq!(entry.name, name);
    assert_eq!((entry.uid, entry.gid), (123, 456));
    let parent = mount
        .filesystem
        .get_inode_by_num(&mut mount.device, entry.parent)
        .unwrap();
    assert_eq!(entry.parent_generation, parent.i_generation);
}

#[test]
fn regular_create_reports_the_allocated_identity_in_linear_and_indexed_directories() {
    let mut mount = mounted_filesystem();
    let parent = mount.root_inode();
    // Keep long non-UTF-8 names legal and unique, including index zero.
    // Forty entries still exercise linear insertion, HTree conversion/splitting.
    let mut saw_linear = false;
    let mut saw_indexed = false;
    for index in 0..40 {
        let parent_inode = mount
            .filesystem
            .get_inode_by_num(&mut mount.device, parent)
            .unwrap();
        let indexed = parent_inode.i_flags & Ext4Inode::EXT4_INDEX_FL != 0;
        saw_linear |= !indexed;
        saw_indexed |= indexed;
        let mut raw = [b'x'; 255];
        raw[0] = 0xff;
        raw[1] = b"0123456789abcdef"[index >> 4];
        raw[2] = b"0123456789abcdef"[index & 0xf];
        let name = FileName::new(&raw).unwrap();
        let outcome = create(&mut mount, name);
        let info = outcome.completion.unwrap();
        let CreateEffect::Installed(entry) = outcome.effect else {
            panic!("completed create must report its actual installation");
        };
        assert_identity(&mut mount, entry, name);
        assert_eq!(entry.inode, info.number);
        assert_eq!(info.mode & 0o777, 0o640);
        let inode = mount
            .filesystem
            .get_inode_by_num(&mut mount.device, entry.inode)
            .unwrap();
        assert_eq!(entry.generation, inode.i_generation);
        assert_eq!(mount.lookup_child(parent, name).unwrap(), Some(info));

        let duplicate = create(&mut mount, name);
        assert_eq!(duplicate.effect, CreateEffect::NotInstalled);
        assert_eq!(
            duplicate.completion.unwrap_err().kind(),
            Ext4ErrorKind::AlreadyExists
        );
        assert_eq!(mount.lookup_child(parent, name).unwrap(), Some(info));
    }
    let parent_inode = mount
        .filesystem
        .get_inode_by_num(&mut mount.device, parent)
        .unwrap();
    assert_ne!(parent_inode.i_flags & Ext4Inode::EXT4_INDEX_FL, 0);
    assert!(
        saw_linear && saw_indexed,
        "create must run in both directory representations"
    );
}

#[test]
fn failed_create_distinguishes_prepublication_from_installed_then_restored() {
    for journal in [true, false] {
        let mut mount = mounted_filesystem();
        mount.sync().unwrap();
        mount.device.set_journal_use(journal).unwrap();
        let parent = mount.root_inode();
        let before = mount.inode(parent).unwrap();
        let free_inodes = mount.filesystem.superblock.s_free_inodes_count;
        let name = FileName::new(b"faulted").unwrap();

        for calls in [0, 1] {
            // Inode initialization reads the clock first; parent timestamp
            // maintenance reads it only after the existing leaf was changed.
            let fault = FaultGuard::arm(calls, false);
            let outcome = create(&mut mount, name);
            assert!(FAULT.with(|state| state.get().clock_failed));
            drop(fault);
            assert_eq!(outcome.completion.unwrap_err().kind(), Ext4ErrorKind::Io);
            if calls == 0 {
                assert_eq!(outcome.effect, CreateEffect::NotInstalled);
            } else {
                let CreateEffect::RolledBack(entry) = outcome.effect else {
                    panic!("later timestamp failure must retain the installation evidence");
                };
                assert_identity(&mut mount, entry, name);
                assert!(
                    !mount
                        .filesystem
                        .inode_is_allocated_checked(&mut mount.device, entry.inode)
                        .unwrap()
                );
            }
            assert!(mount.lookup_child(parent, name).unwrap().is_none());
            assert_eq!(mount.inode(parent).unwrap(), before);
            assert_eq!(mount.filesystem.superblock.s_free_inodes_count, free_inodes);
        }
        let retried = create(&mut mount, name);
        let info = retried.completion.unwrap();
        let CreateEffect::Installed(entry) = retried.effect else {
            panic!("a restored failed create must allow a fresh installation");
        };
        assert_eq!(entry.inode, info.number);
    }
}

#[test]
fn failed_direct_rollback_preserves_uncertainty_and_original_identity() {
    let mut mount = mounted_filesystem();
    mount.sync().unwrap();
    mount.device.set_journal_use(false).unwrap();
    let name = FileName::new(b"uncertain").unwrap();
    let fault = FaultGuard::arm(1, true);
    let outcome = create(&mut mount, name);
    let rejected_writes = FAULT.with(|state| state.get().rejected_writes);
    drop(fault);

    assert!(
        rejected_writes > 0,
        "the direct rollback must actually fail"
    );
    assert_eq!(outcome.completion.unwrap_err().kind(), Ext4ErrorKind::Io);
    let CreateEffect::Unknown(entry) = outcome.effect else {
        panic!("failed restoration must not claim absence or retained installation");
    };
    assert_identity(&mut mount, entry, name);
    assert!(mount.device.journal_abort_cause().is_some());
    // Do not lookup/unlink a same-named entry to manufacture stronger evidence.
}

#[test]
fn non_regular_installs_report_the_exact_entry_even_when_later_flush_fails() {
    for (raw, kind) in [
        (b"mkdir".as_slice(), DirectoryEntryType::Directory),
        (b"symlink".as_slice(), DirectoryEntryType::Symlink),
        (b"fifo".as_slice(), DirectoryEntryType::Fifo),
        (b"link".as_slice(), DirectoryEntryType::RegularFile),
    ] {
        let mut mount = mounted_filesystem();
        let parent = mount.root_inode();
        let context = MutationContext::new(123, 456, 0, 0o027);
        let permissions = FilePermissions::new(0o770).unwrap();
        let name = FileName::new(raw).unwrap();
        let linked = create(&mut mount, FileName::new(b"original").unwrap())
            .completion
            .unwrap();
        let installed = match kind {
            DirectoryEntryType::Directory => {
                mount.create_directory_with_effect(context, parent, name, permissions)
            }
            DirectoryEntryType::Symlink => {
                mount.create_symlink_with_effect(context, parent, name, b"original")
            }
            DirectoryEntryType::Fifo => mount.create_special_inode_with_effect(
                context,
                parent,
                name,
                permissions,
                SpecialInodeKind::Fifo,
            ),
            DirectoryEntryType::RegularFile => {
                mount.hard_link_with_effect(linked.number, parent, name)
            }
            _ => unreachable!(),
        };
        let later = installed.and_then_completion(|_, info| {
            assert_eq!(mount.lookup_child(parent, name).unwrap(), Some(info));
            let _fault = FaultGuard::arm_flush();
            mount.sync()
        });
        assert_eq!(later.completion.unwrap_err().kind(), Ext4ErrorKind::Io);
        let CreateEffect::Installed(entry) = later.effect else {
            panic!("sync failure must not erase the newly installed entry");
        };
        assert_identity(&mut mount, entry, name);
        if kind == DirectoryEntryType::RegularFile {
            assert_eq!(entry.inode, linked.number);
        } else {
            assert_ne!(entry.inode, linked.number);
        }
    }
}

#[test]
fn unlink_distinguishes_proven_rollback_from_an_uncertain_slot() {
    let cases: [(fn() -> FaultGuard, RemoveEffect); 3] = [
        (|| FaultGuard::arm(0, false), RemoveEffect::Unchanged),
        (
            FaultGuard::arm_rollback_error_after_write,
            RemoveEffect::Unchanged,
        ),
        (|| FaultGuard::arm(0, true), RemoveEffect::Indeterminate),
    ];
    for (arm, expected_effect) in cases {
        let mut mount = mounted_filesystem();
        mount.sync().unwrap();
        mount.device.set_journal_use(false).unwrap();
        let parent = mount.root_inode();
        let name = FileName::new(b"removed").unwrap();
        let prior = create(&mut mount, name).completion.unwrap();

        // The first clock read is the parent timestamp edit after the
        // directory leaf changed. Every outcome returns the same I/O error.
        let fault = arm();
        let result = mount.unlink_with_effect(parent, name);
        assert!(FAULT.with(|state| state.get().clock_failed));
        drop(fault);
        assert_eq!(result.completion.unwrap_err().kind(), Ext4ErrorKind::Io);
        assert_eq!(result.effect, expected_effect);
        if expected_effect == RemoveEffect::Unchanged {
            assert_eq!(mount.lookup_child(parent, name).unwrap(), Some(prior));
        }
    }
}

#[test]
fn committed_removals_keep_original_orphan_evidence_when_reap_fails() {
    for replace in [false, true] {
        let mut mount = mounted_filesystem();
        let parent = mount.root_inode();
        let name = FileName::new(b"destination").unwrap();
        let original = create(&mut mount, name).completion.unwrap();
        let source_name = FileName::new(b"source").unwrap();
        let source = create(&mut mount, source_name).completion.unwrap();

        let removed = if replace {
            let result =
                mount.rename_with_effect(parent, source_name, parent, name, RenameOptions::REPLACE);
            let result = result.and_then_completion(|effect, ()| {
                let RenameMutationEffect::Known(outcome) = effect else {
                    panic!("successful replacement must report the rename");
                };
                let target = outcome.replaced.expect("the original target was detached");
                let _fault = FaultGuard::arm(0, false);
                mount.reap_unlinked_inode(target.inode)
            });
            assert_eq!(result.completion.unwrap_err().kind(), Ext4ErrorKind::Io);
            let RenameMutationEffect::Known(outcome) = result.effect else {
                panic!("reap failure must preserve the committed move");
            };
            assert_eq!(
                outcome.effect,
                RenameEffect::Moved {
                    source: source.number
                }
            );
            assert!(mount.lookup_child(parent, source_name).unwrap().is_none());
            assert_eq!(
                mount.lookup_child(parent, name).unwrap().unwrap().number,
                source.number
            );
            outcome.replaced.unwrap()
        } else {
            let result = mount.unlink_with_effect(parent, name);
            let result = result.and_then_completion(|effect, ()| {
                let RemoveEffect::Removed(target) = effect else {
                    panic!("successful unlink must report the detached inode");
                };
                let _fault = FaultGuard::arm(0, false);
                mount.reap_unlinked_inode(target.inode)
            });
            assert_eq!(result.completion.unwrap_err().kind(), Ext4ErrorKind::Io);
            let RemoveEffect::Removed(target) = result.effect else {
                panic!("reap failure must preserve the removal");
            };
            assert!(mount.lookup_child(parent, name).unwrap().is_none());
            target
        };
        assert_eq!(removed.inode, original.number);
        assert!(removed.requires_reap());
        mount.reap_unlinked_inode(removed.inode).unwrap();
    }
}
