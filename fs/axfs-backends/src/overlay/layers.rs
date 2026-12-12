//! Private layer roles for a flat tmpfs overlay.

use alloc::sync::Arc;

use axfs_ng_vfs::{
    CreateAttr, CreateSpec, Location, NamespaceMutex, NodePermission, RenameCommit, RenameOptions,
    RenameReport, RenameSlotEffect, UnlinkOutcome, VfsError, VfsResult,
};
#[cfg(feature = "memory")]
use axfs_ng_vfs::{Mountpoint, path::ValidatedName};

use super::{
    OPAQUE_MARKER_NAME, WHITEOUT_DEVICE, create_work_temporary, discard_copy_temporary,
    lookup_any_upper,
};
#[cfg(feature = "memory")]
use super::{mark_opaque, open_write};

/// The factory never loans out native mounts, directories, or file handles.
/// Retaining this owner keeps the original layer roles for the overlay's
/// lifetime. The borrowed path-based mount API cannot create this capability.
pub(super) struct LayerSet {
    pub(super) lower: Location,
    pub(super) upper: Location,
    pub(super) work: Location,
    pub(super) order: Arc<NamespaceMutex<()>>,
    pub(super) opaque: bool,
    #[cfg(all(test, feature = "host-test"))]
    pub(super) next_completion_error: NamespaceMutex<Option<VfsError>>,
}

impl LayerSet {
    #[cfg(feature = "memory")]
    pub(super) fn private_tmpfs(
        lower_files: &[(&str, &[u8])],
        upper_files: &[(&str, &[u8])],
        opaque: bool,
    ) -> VfsResult<Self> {
        let upper_fs = crate::memory::tmpfs();
        let upper_root = Mountpoint::new_root(&upper_fs).root_location();
        let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0);
        let lower_fs = opaque.then(crate::memory::tmpfs);
        let lower = match &lower_fs {
            Some(fs) => Mountpoint::new_root(fs).root_location(),
            // With both roles visible, give them one native inode number
            // space. No writable reference to this private lower escapes
            // the factory or participates in the overlay's upper mutations.
            None => upper_root.create("lower", CreateSpec::Directory, attr)?,
        };
        let upper = upper_root.create("upper", CreateSpec::Directory, attr)?;
        let work = upper_root.create("work", CreateSpec::Directory, attr)?;
        Self::populate(&lower, lower_files)?;
        Self::populate(&upper, upper_files)?;
        if let Some(fs) = lower_fs {
            fs.set_readonly(true)?;
        }
        if opaque {
            mark_opaque(&upper)?;
        }
        Ok(Self {
            lower,
            upper,
            work,
            order: Arc::new(NamespaceMutex::new(())),
            opaque,
            #[cfg(all(test, feature = "host-test"))]
            next_completion_error: NamespaceMutex::new(None),
        })
    }

    #[cfg(feature = "memory")]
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

    fn rename_upper(
        &self,
        source: &Location,
        from: &str,
        to: &str,
        options: RenameOptions,
    ) -> VfsResult<RenameReport<Location>> {
        let report = source.rename_with_report(from, &self.upper, to, options)?;
        #[cfg(all(test, feature = "host-test"))]
        let report = {
            let mut report = report;
            if let Some(error) = self.next_completion_error.lock().take() {
                report.status = report.status.and(Err(error));
            }
            report
        };
        Ok(report)
    }

    /// Hides a known visible lower/upper binding with one native replacement.
    /// The caller serializes the merged view and has not removed either slot.
    pub(super) fn hide_lower(
        &self,
        name: &str,
        expected_upper: Option<&Location>,
    ) -> UnlinkOutcome {
        let (work_name, whiteout) = match create_work_temporary(
            &self.work,
            CreateSpec::CharacterDevice(WHITEOUT_DEVICE),
            CreateAttr::new(NodePermission::empty(), 0, 0),
        ) {
            Ok(prepared) => prepared,
            Err(error) => return UnlinkOutcome::Unchanged(error),
        };
        let outcome = match self.rename_upper(&self.work, &work_name, name, RenameOptions::REPLACE)
        {
            Ok(report) => match report.slots {
                [
                    RenameSlotEffect::Vacated { previous },
                    RenameSlotEffect::Rebound {
                        previous: replaced,
                        current,
                    },
                ] if previous.ptr_eq(&whiteout)
                    && current.ptr_eq(&whiteout)
                    && match (replaced.as_ref(), expected_upper) {
                        (Some(actual), Some(expected)) => actual.ptr_eq(expected),
                        (None, None) => true,
                        _ => false,
                    } =>
                {
                    // No name in the merged view denotes the marker. The
                    // lower never becomes visible between removal and hide.
                    return UnlinkOutcome::Removed(report.status);
                }
                [RenameSlotEffect::Unchanged, RenameSlotEffect::Unchanged] => {
                    UnlinkOutcome::Unchanged(report.status.err().unwrap_or(VfsError::BadState))
                }
                _ => UnlinkOutcome::Unreported(report.status.err().unwrap_or(VfsError::BadState)),
            },
            Err(error) => UnlinkOutcome::Unchanged(error),
        };
        if let Err(error) = discard_copy_temporary(&self.work, &work_name, &whiteout) {
            log::warn!("cannot remove uninstalled private overlay whiteout: {error:?}");
        }
        outcome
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
        // Until a two-slot native operation can move and hide the source,
        // do not rename across a visible lower contribution in this mode.
        if !self.opaque
            && (lookup_any_upper(&self.lower, from)?.is_some()
                || lookup_any_upper(&self.lower, to)?.is_some())
        {
            publish(RenameCommit::Unchanged);
            return Err(VfsError::OperationNotSupported);
        }
        let report = self.rename_upper(&self.upper, from, to, options)?;
        // No lower can be exposed or replaced in the supported case. Only
        // an actual native transition can change the merged binding.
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
