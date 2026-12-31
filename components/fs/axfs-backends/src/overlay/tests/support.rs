use alloc::{boxed::Box, string::String, sync::Arc, vec::Vec};

use ax_sync::RawSpinLock;
use axfs_ng_vfs::{
    CreateAttr, CreateSpec, DirectoryCursor, Filesystem, FilesystemId, InodeId,
    InodeLifecycleObserver, Location, Mountpoint, NamespaceOutcome, NamespaceWrite, NodePermission,
    RenameEffect, RenameOptions, SlotAfter, VfsDomain, VfsError, VfsResult,
};

#[cfg(feature = "vfs")]
use super::super::WHITEOUT_DEVICE;
use super::super::{OPAQUE_MARKER_NAME, OverlayOptions, copy_up::open_write, new_overlayfs};

pub(super) const ATTR: CreateAttr =
    CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0);

pub(in crate::overlay) type RenameHook = Box<
    dyn FnOnce(
            &mut NamespaceWrite<'_>,
            &Location,
            &str,
            &Location,
            &str,
            RenameOptions,
        ) -> VfsResult<NamespaceOutcome<RenameEffect>>
        + Send,
>;

/// Non-sleeping lifecycle observer for host overlay tests.
///
/// Uses `RawSpinLock` so `on_inode_retired` never acquires a sleeping mutex
/// inside `VfsDomain` observer callbacks.
pub(super) struct RecordingObserver(RawSpinLock<Vec<(FilesystemId, InodeId)>>);

impl RecordingObserver {
    pub(super) fn register(domain: &Arc<VfsDomain>) -> Arc<Self> {
        let observer = Arc::new(Self(RawSpinLock::new_initialized(Vec::new())));
        let weak: alloc::sync::Weak<dyn InodeLifecycleObserver> =
            Arc::downgrade(&observer) as alloc::sync::Weak<dyn InodeLifecycleObserver>;
        domain.register_inode_lifecycle_observer(weak);
        observer
    }

    pub(super) fn take_for(&self, fs: FilesystemId) -> Vec<InodeId> {
        let mut events = self.0.lock_irqsave();
        let mut matched = Vec::new();
        events.retain(|&(event_fs, ino)| {
            if event_fs == fs {
                matched.push(ino);
                false
            } else {
                true
            }
        });
        matched
    }
}

impl InodeLifecycleObserver for RecordingObserver {
    fn on_inode_retired(&self, filesystem: FilesystemId, inode: InodeId) {
        self.0.lock_irqsave().push((filesystem, inode));
    }
}

pub(super) fn tmpfs_in(
    domain: &Arc<VfsDomain>,
    inodes: Option<core::num::NonZeroU64>,
) -> Filesystem {
    crate::memory::MemoryFs::create(
        domain,
        axfs_ramfs::MemoryKind::Tmpfs {
            bytes: None,
            inodes,
        },
        ax_fs_ng::file::resident_file,
    )
    .0
}

pub(super) fn isolated_root() -> Location {
    Mountpoint::new_root(&tmpfs_in(&VfsDomain::new(), None)).root_location()
}

pub(super) fn seeded_overlay(
    lower_files: &[(&str, &[u8])],
    upper_files: &[(&str, &[u8])],
    opaque: bool,
) -> VfsResult<Filesystem> {
    let root = isolated_root();
    let domain = root.mountpoint().domain();
    let lower = Mountpoint::new_root(&tmpfs_in(domain, None)).root_location();
    let upper = root.create("upper", CreateSpec::Directory, ATTR)?;
    let work = root.create("work", CreateSpec::Directory, ATTR)?;
    for (dir, files) in [(&lower, lower_files), (&upper, upper_files)] {
        for &(name, bytes) in files {
            let file = open_write(dir.create(name, CreateSpec::Regular, ATTR)?)?;
            assert_eq!(file.write_at(bytes, 0)?, bytes.len());
        }
    }
    lower.mountpoint().set_readonly(true)?;
    if opaque {
        mark_opaque(&upper)?;
    }
    new_overlayfs(
        domain,
        OverlayOptions {
            lower_dirs: alloc::vec![lower],
            upper_dir: Some(upper),
            work_dir: Some(work),
        },
    )
}

pub(super) fn fail_after_rename(
    txn: &mut NamespaceWrite<'_>,
    work: &Location,
    from: &str,
    upper: &Location,
    to: &str,
    options: RenameOptions,
) -> VfsResult<NamespaceOutcome<RenameEffect>> {
    let mut report = work.rename_in(txn, from, upper, to, options)?;
    assert!(matches!(report.effect.target, SlotAfter::Source));
    report.status.unwrap();
    report.status = Err(VfsError::Io);
    Ok(report)
}

#[cfg(feature = "vfs")]
pub(super) fn create_whiteout(dir: &Location, name: &str) -> VfsResult<Location> {
    dir.create(name, CreateSpec::CharacterDevice(WHITEOUT_DEVICE), ATTR)
}

pub(super) fn mark_opaque(dir: &Location) -> VfsResult<Location> {
    dir.create(OPAQUE_MARKER_NAME, CreateSpec::Regular, ATTR)
}

pub(super) fn list_work_backings(work: &Location) -> Vec<String> {
    let mut names = Vec::new();
    work.read_dir(DirectoryCursor::START, &mut |name: &[u8], _, _, _| {
        if let Ok(name) = core::str::from_utf8(name)
            && name.starts_with(".overlay-backing-")
        {
            names.push(String::from(name));
        }
        true
    })
    .unwrap();
    names
}

pub(super) fn make_lower_hardlink_overlay(
    root: &Location,
    tag: &str,
    content: &[u8],
) -> (Filesystem, Arc<Mountpoint>, Location, Location) {
    let domain = root.mountpoint().domain();
    let lower = Mountpoint::new_root(&tmpfs_in(domain, None)).root_location();
    let f = lower.create("a", CreateSpec::Regular, ATTR).unwrap();
    assert_eq!(
        open_write(f.clone()).unwrap().write_at(content, 0),
        Ok(content.len())
    );
    lower.link("b", &f).unwrap();
    lower.mountpoint().set_readonly(true).unwrap();

    let upper = root
        .create(&alloc::format!("{tag}_upper"), CreateSpec::Directory, ATTR)
        .unwrap();
    let work = root
        .create(&alloc::format!("{tag}_work"), CreateSpec::Directory, ATTR)
        .unwrap();
    let fs = new_overlayfs(
        domain,
        OverlayOptions {
            lower_dirs: alloc::vec![lower],
            upper_dir: Some(upper),
            work_dir: Some(work.clone()),
        },
    )
    .unwrap();
    let mount = Mountpoint::new_root(&fs);
    let merged = mount.root_location();
    (fs, mount, merged, work)
}
