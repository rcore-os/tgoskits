//! Create completion must not erase the actual namespace publication evidence.

use core::cell::Cell;

use super::*;
use crate::file::{CreateEffect, CreatedEntry};

#[derive(Clone, Copy, Default)]
struct Fault {
    clock_calls_before_failure: Option<u32>,
    clock_failed: bool,
    fail_rollback: bool,
    rejected_writes: usize,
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

pub(super) fn observe_write() -> Ext4Result<()> {
    FAULT.with(|state| {
        let mut fault = state.get();
        if fault.clock_failed && fault.fail_rollback {
            fault.rejected_writes += 1;
            state.set(fault);
            return Err(Ext4Error::io());
        }
        Ok(())
    })
}

struct FaultGuard;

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
