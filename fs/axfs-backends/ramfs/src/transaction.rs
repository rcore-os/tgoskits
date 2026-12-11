//! Native memory directory operations under the VFS domain writer.

use axfs_ng_vfs::{
    CanonicalSlot, InstallEffect, NamespaceDirMutOps, NamespaceOutcome, NamespaceWrite,
    RemoveEffect, RenameEffect, SlotAfter,
};

use super::{CreateAttr, CreateSpec, DirEntry, FileName, MemoryNode, RenameOptions, VfsError};

impl NamespaceDirMutOps for MemoryNode {
    fn create_in(
        &self,
        _txn: &mut NamespaceWrite<'_>,
        slot: &CanonicalSlot<'_>,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
    ) -> NamespaceOutcome<InstallEffect> {
        let install = || {
            let dir = self.inode.as_dir()?;
            let name = slot.key().as_str();
            let key: FileName = name.into();
            let (entry, native) = self.prepare_link(name, spec, attr)?;
            let retired = dir.entries.lock_irqsave().insert(key, native);
            debug_assert!(retired.is_none());
            Ok(entry)
        };
        match install() {
            Ok(entry) => NamespaceOutcome::committed(InstallEffect::Installed(entry)),
            Err(err) => NamespaceOutcome::rejected(InstallEffect::Unchanged, err),
        }
    }

    fn link_in(
        &self,
        _txn: &mut NamespaceWrite<'_>,
        slot: &CanonicalSlot<'_>,
        source: &DirEntry,
    ) -> NamespaceOutcome<InstallEffect> {
        match self.install_link(slot.key().as_str(), source) {
            Ok(entry) => NamespaceOutcome::committed(InstallEffect::Installed(entry)),
            Err(err) => NamespaceOutcome::rejected(InstallEffect::Unchanged, err),
        }
    }

    fn unlink_in(
        &self,
        _txn: &mut NamespaceWrite<'_>,
        slot: &CanonicalSlot<'_>,
    ) -> NamespaceOutcome<RemoveEffect> {
        let Some(entry) = slot.entry() else {
            return NamespaceOutcome::rejected(RemoveEffect::Unchanged, VfsError::NotFound);
        };
        match self.remove_link(slot.key().as_str(), entry.is_dir()) {
            Ok(()) => NamespaceOutcome::committed(RemoveEffect::Removed),
            Err(err) => NamespaceOutcome::rejected(RemoveEffect::Unchanged, err),
        }
    }

    fn rename_in(
        &self,
        _txn: &mut NamespaceWrite<'_>,
        source: &CanonicalSlot<'_>,
        target: &CanonicalSlot<'_>,
        options: RenameOptions,
    ) -> NamespaceOutcome<RenameEffect> {
        let rename = || {
            if options.exchange() || options.whiteout() {
                return Err(VfsError::OperationNotSupported);
            }
            let destination = target.directory().downcast::<Self>()?;
            self.move_link(source.key().as_str(), &destination, target.key().as_str())?;
            Ok(())
        };
        match rename() {
            Ok(()) => NamespaceOutcome::committed(RenameEffect {
                source: SlotAfter::Absent,
                target: SlotAfter::Source,
            }),
            Err(err) => NamespaceOutcome::rejected(
                RenameEffect {
                    source: SlotAfter::Source,
                    target: if target.entry().is_some() {
                        SlotAfter::Target
                    } else {
                        SlotAfter::Absent
                    },
                },
                err,
            ),
        }
    }
}
