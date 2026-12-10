//! Private layer roles for the flat, opaque tmpfs overlay.

use alloc::sync::Arc;

use axfs_ng_vfs::{
    CreateAttr, CreateSpec, Location, Mountpoint, NamespaceMutex, NodePermission, RenameCommit,
    RenameOptions, RenameSlotEffect, VfsError, VfsResult, path::ValidatedName,
};

use super::{OPAQUE_MARKER_NAME, mark_opaque, open_write};

/// The factory never loans out native mounts, directories, or file handles.
/// Retaining this owner keeps the original layer roles for the overlay's
/// lifetime. The borrowed path-based mount API cannot create this capability.
pub(super) struct LayerSet {
    pub(super) lower: Location,
    pub(super) upper: Location,
    pub(super) work: Location,
    pub(super) order: Arc<NamespaceMutex<()>>,
    #[cfg(all(test, feature = "host-test"))]
    pub(super) next_completion_error: NamespaceMutex<Option<VfsError>>,
}

impl LayerSet {
    pub(super) fn private_opaque_tmpfs(
        lower_files: &[(&str, &[u8])],
        upper_files: &[(&str, &[u8])],
    ) -> VfsResult<Self> {
        let lower_fs = crate::memory::tmpfs();
        let upper_fs = crate::memory::tmpfs();
        let lower = Mountpoint::new_root(&lower_fs).root_location();
        let upper_root = Mountpoint::new_root(&upper_fs).root_location();
        let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0);
        let upper = upper_root.create("upper", CreateSpec::Directory, attr)?;
        let work = upper_root.create("work", CreateSpec::Directory, attr)?;
        Self::populate(&lower, lower_files)?;
        Self::populate(&upper, upper_files)?;
        lower_fs.set_readonly(true)?;
        mark_opaque(&upper)?;
        Ok(Self {
            lower,
            upper,
            work,
            order: Arc::new(NamespaceMutex::new(())),
            #[cfg(all(test, feature = "host-test"))]
            next_completion_error: NamespaceMutex::new(None),
        })
    }

    fn populate(dir: &Location, files: &[(&str, &[u8])]) -> VfsResult<()> {
        let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o644), 0, 0);
        for &(name, mut bytes) in files {
            ValidatedName::parse(name)?;
            if name == OPAQUE_MARKER_NAME {
                return Err(VfsError::InvalidInput);
            }
            let file = open_write(dir.create(name, CreateSpec::Regular, attr)?)?;
            let mut offset = 0;
            while !bytes.is_empty() {
                let n = file.write_at(bytes, offset)?;
                if n == 0 {
                    return Err(VfsError::Io);
                }
                bytes = &bytes[n..];
                offset += n as u64;
            }
        }
        Ok(())
    }

    pub(super) fn rename(
        &self,
        from: &str,
        to: &str,
        options: RenameOptions,
        publish: &mut dyn FnMut(RenameCommit),
    ) -> VfsResult<()> {
        if from == OPAQUE_MARKER_NAME
            || to == OPAQUE_MARKER_NAME
            || options.whiteout()
            || options.exchange()
        {
            publish(RenameCommit::Unchanged);
            return Err(VfsError::OperationNotSupported);
        }
        let report = self
            .upper
            .rename_with_report(from, &self.upper, to, options)?;
        #[cfg(all(test, feature = "host-test"))]
        let report = {
            let mut report = report;
            if let Some(error) = self.next_completion_error.lock().take() {
                report.status = report.status.and(Err(error));
            }
            report
        };
        // The private, fixed opaque root excludes lower exposure at either
        // slot. Only an actual native transition can change the merged binding.
        match report.slots {
            [
                RenameSlotEffect::Vacated { previous },
                RenameSlotEffect::Rebound {
                    previous: replaced,
                    current,
                },
            ] if previous.ptr_eq(&current) => publish(RenameCommit::Moved {
                source: current.inode(),
                replaced: replaced.as_ref().map(Location::inode),
            }),
            [RenameSlotEffect::Unchanged, RenameSlotEffect::Unchanged] => {
                publish(RenameCommit::Unchanged);
            }
            _ => return report.status.and(Err(VfsError::BadState)),
        }
        report.status
    }
}
