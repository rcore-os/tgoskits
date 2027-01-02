//! Translating physical layer effects into the merged slot effects.

use alloc::sync::Arc;

use axfs_ng_vfs::{
    CanonicalSlot, CreateAttr, CreateSpec, DirEntry, InstallEffect, Location, NamespaceAccess,
    NamespaceDirMutOps, NamespaceOutcome, NamespaceWrite, NodePermission, RemoveEffect,
    RenameEffect, RenameOptions, SlotAfter, VfsError, VfsResult,
};

use super::{
    OPAQUE_MARKER_NAME, OverlayFs, WHITEOUT_DEVICE,
    backing::OverlayFile,
    copy_up::Temporary,
    directory::{OverlayDir, is_opaque, is_whiteout, lookup_native},
    owner::PreparedBindingRemoval,
};

pub(super) fn rename_native(
    txn: &mut NamespaceWrite<'_>,
    fs: &OverlayFs,
    source: &Location,
    from: &str,
    target: &Location,
    to: &str,
    options: RenameOptions,
) -> VfsResult<NamespaceOutcome<RenameEffect>> {
    #[cfg(not(all(test, feature = "host-test")))]
    let _ = fs;
    #[cfg(all(test, feature = "host-test"))]
    if let Some(hook) = fs.take_rename_fault() {
        return hook(txn, source, from, target, to, options);
    }
    source.rename_in(txn, from, target, to, options)
}

fn work_whiteout(txn: &mut NamespaceWrite<'_>, fs: &OverlayFs) -> VfsResult<Temporary> {
    let work = fs.work_dir.as_ref().ok_or(VfsError::ReadOnlyFilesystem)?;
    require_marker_storage(work)?;
    Temporary::new(txn, fs, |txn, work, name| {
        work.create_in(
            txn,
            name,
            CreateSpec::CharacterDevice(WHITEOUT_DEVICE),
            marker_attr(),
        )
    })
}

fn marker_attr() -> CreateAttr {
    CreateAttr::new(NodePermission::empty(), 0, 0)
}

fn require_marker_storage(dir: &Location) -> VfsResult<()> {
    if dir.entry().downcast::<OverlayDir>().is_ok() {
        // A lower overlay hides its private markers, so it cannot serve as
        // storage for another view's marker namespace.
        return Err(VfsError::OperationNotSupported);
    }
    Ok(())
}

fn create_whiteout(
    txn: &mut NamespaceWrite<'_>,
    upper: &Location,
    name: &str,
) -> NamespaceOutcome<InstallEffect> {
    if let Err(error) = require_marker_storage(upper) {
        return NamespaceOutcome::rejected(InstallEffect::Unchanged, error);
    }
    upper.create_in(
        txn,
        name,
        CreateSpec::CharacterDevice(WHITEOUT_DEVICE),
        marker_attr(),
    )
}

pub(super) fn mark_opaque(txn: &mut NamespaceWrite<'_>, dir: &Location) -> VfsResult<()> {
    require_marker_storage(dir)?;
    if !is_opaque(txn.access(), dir)? {
        dir.create_in(txn, OPAQUE_MARKER_NAME, CreateSpec::Regular, marker_attr())
            .into_result()?;
    }
    Ok(())
}

fn from_visible(
    access: NamespaceAccess<'_>,
    dir: &OverlayDir,
    name: &str,
) -> VfsResult<Option<DirEntry>> {
    dir.select(access, name)?
        .map(|binding| dir.build(access, name, binding))
        .transpose()
}

fn unchanged_rename(target: &CanonicalSlot<'_>) -> RenameEffect {
    RenameEffect {
        source: SlotAfter::Source,
        target: target
            .entry()
            .map_or(SlotAfter::Absent, |_| SlotAfter::Target),
    }
}

impl OverlayDir {
    fn publish_install(
        &self,
        access: NamespaceAccess<'_>,
        upper: &Location,
        name: &str,
        result: NamespaceOutcome<InstallEffect>,
    ) -> NamespaceOutcome<InstallEffect> {
        let effect = match result.effect {
            InstallEffect::Installed(entry) => {
                let location = Location::new(upper.mountpoint().clone(), entry);
                match self.new_upper_entry(access, name, location) {
                    Ok(merged) => InstallEffect::Installed(merged),
                    Err(_) => {
                        return NamespaceOutcome::rejected(
                            InstallEffect::Indeterminate,
                            VfsError::Io,
                        );
                    }
                }
            }
            effect => effect,
        };
        NamespaceOutcome {
            effect,
            status: result.status,
        }
    }

    fn rescan_install(
        &self,
        access: NamespaceAccess<'_>,
        name: &str,
        status: VfsResult<()>,
    ) -> NamespaceOutcome<InstallEffect> {
        let effect = match from_visible(access, self, name) {
            Ok(Some(new)) => InstallEffect::Installed(new),
            Ok(None) => InstallEffect::Unchanged,
            Err(_) => InstallEffect::Indeterminate,
        };
        NamespaceOutcome { effect, status }
    }

    fn create_merged(
        &self,
        txn: &mut NamespaceWrite<'_>,
        name: &str,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
    ) -> VfsResult<NamespaceOutcome<InstallEffect>> {
        if name == OPAQUE_MARKER_NAME {
            return Err(VfsError::OperationNotSupported);
        }
        let upper = self.ensure_upper_in(txn)?;
        let Some(marker) = lookup_native(txn.access(), &upper, name)? else {
            let result = upper.create_in(txn, name, spec, attr);
            return Ok(self.publish_install(txn.access(), &upper, name, result));
        };
        if !is_whiteout(&marker)? {
            return Err(VfsError::AlreadyExists);
        }
        let temporary = Temporary::new(txn, &self.fs, |txn, work, temporary| {
            work.create_in(txn, temporary, spec, attr)
        })?;

        if temporary.location.is_dir() {
            // Type-changing native rename cannot directly replace a marker
            // with a directory. Prepare opacity first to hide the old tree.
            if let Err(error) = mark_opaque(txn, &temporary.location) {
                temporary.discard(txn);
                return Err(error);
            }
            let removed = upper.unlink_in(txn, name, false);
            if !matches!(removed.effect, RemoveEffect::Removed) || removed.status.is_err() {
                discard_directory_temporary(txn, &temporary);
                return Ok(match removed.effect {
                    RemoveEffect::Removed | RemoveEffect::Revealed(_) => {
                        self.rescan_install(txn.access(), name, removed.status)
                    }
                    RemoveEffect::Indeterminate => {
                        NamespaceOutcome::rejected(InstallEffect::Indeterminate, VfsError::Io)
                    }
                    RemoveEffect::Unchanged => NamespaceOutcome {
                        effect: InstallEffect::Unchanged,
                        status: removed.status,
                    },
                });
            }
        }

        let effect = temporary.publish(txn, &self.fs, &upper, name, RenameOptions::REPLACE);
        if matches!(effect.effect, InstallEffect::Unchanged) {
            if temporary.location.is_dir() {
                discard_directory_temporary(txn, &temporary);
            }
            return Ok(self.rescan_install(txn.access(), name, effect.status));
        }
        Ok(self.publish_install(txn.access(), &upper, name, effect))
    }

    fn link_merged(
        &self,
        txn: &mut NamespaceWrite<'_>,
        name: &str,
        source: &DirEntry,
    ) -> VfsResult<NamespaceOutcome<InstallEffect>> {
        if name == OPAQUE_MARKER_NAME {
            return Err(VfsError::OperationNotSupported);
        }
        let overlay_source = source.downcast::<OverlayFile>()?;
        let source = overlay_source.ensure_upper_in(txn, false)?;
        let upper = self.ensure_upper_in(txn)?;
        let result = match lookup_native(txn.access(), &upper, name)? {
            Some(marker) if is_whiteout(&marker)? => {
                let temporary = Temporary::new(txn, &self.fs, |txn, work, name| {
                    work.link_in(txn, name, &source)
                })?;
                temporary.publish(txn, &self.fs, &upper, name, RenameOptions::REPLACE)
            }
            Some(_) => return Err(VfsError::AlreadyExists),
            None => upper.link_in(txn, name, &source),
        };
        if matches!(result.effect, InstallEffect::Unchanged) {
            return Ok(self.rescan_install(txn.access(), name, result.status));
        }
        if let InstallEffect::Installed(entry) = &result.effect {
            let installed = Location::new(upper.mountpoint().clone(), entry.clone());
            overlay_source
                .owner
                .record_upper_link_created(txn.access(), &self.fs, &installed);
        }
        Ok(self.publish_install(txn.access(), &upper, name, result))
    }

    fn unlink_merged(
        &self,
        txn: &mut NamespaceWrite<'_>,
        name: &str,
        entry: &DirEntry,
    ) -> VfsResult<NamespaceOutcome<RemoveEffect>> {
        if entry.is_dir() && entry.as_dir()?.has_children_in(txn.access())? {
            return Err(VfsError::DirectoryNotEmpty);
        }
        let has_lower = self.lower_at(txn.access(), name)?.is_some();
        let upper = self.ensure_upper_in(txn)?;
        let physical = lookup_native(txn.access(), &upper, name)?;

        let result = if let Some(physical) = physical {
            if !has_lower {
                let removed = upper.unlink_in(txn, name, entry.is_dir());
                return if matches!(removed.effect, RemoveEffect::Revealed(_)) {
                    Ok(self.removal_after_unlink(txn.access(), name, removed.status))
                } else {
                    Ok(removed)
                };
            }
            require_marker_storage(&upper)?;
            if !entry.is_dir() {
                // Replacing the upper file with a work whiteout is atomic
                // even if native completion later reports an error.
                let marker = work_whiteout(txn, &self.fs)?;
                let result = marker.publish(txn, &self.fs, &upper, name, RenameOptions::REPLACE);
                return Ok(whiteout_removal(result));
            }
            let removed = upper.unlink_in(txn, name, physical.is_dir());
            match removed.effect {
                RemoveEffect::Removed if removed.status.is_ok() => {}
                RemoveEffect::Removed | RemoveEffect::Revealed(_) => {
                    return Ok(self.removal_after_unlink(txn.access(), name, removed.status));
                }
                _ => return Ok(removed),
            }
            create_whiteout(txn, &upper, name)
        } else {
            if !has_lower {
                return Err(VfsError::NotFound);
            }
            require_marker_storage(&upper)?;
            let marker = work_whiteout(txn, &self.fs)?;
            return Ok(whiteout_removal(marker.publish(
                txn,
                &self.fs,
                &upper,
                name,
                RenameOptions::NO_REPLACE,
            )));
        };

        if matches!(result.effect, InstallEffect::Unchanged) {
            return Ok(self.removal_after_unlink(txn.access(), name, result.status));
        }
        Ok(whiteout_removal(result))
    }

    fn removal_after_unlink(
        &self,
        access: NamespaceAccess<'_>,
        name: &str,
        status: VfsResult<()>,
    ) -> NamespaceOutcome<RemoveEffect> {
        let effect = match from_visible(access, self, name) {
            Ok(Some(exposed)) => RemoveEffect::Revealed(exposed),
            Ok(None) => RemoveEffect::Removed,
            Err(_) => RemoveEffect::Indeterminate,
        };
        NamespaceOutcome { effect, status }
    }

    fn rename_merged(
        &self,
        txn: &mut NamespaceWrite<'_>,
        source: &CanonicalSlot<'_>,
        target: &CanonicalSlot<'_>,
        options: RenameOptions,
    ) -> VfsResult<(
        NamespaceOutcome<RenameEffect>,
        Option<PreparedOverlayRemoval>,
    )> {
        if options.exchange() || options.whiteout() || target.key().as_str() == OPAQUE_MARKER_NAME {
            return Err(VfsError::OperationNotSupported);
        }
        let dst = target.directory().downcast::<Self>()?;
        let from = source.key().as_str();
        let to = target.key().as_str();
        let src_entry = source.entry().ok_or(VfsError::NotFound)?;
        let source_has_lower = self.lower_at(txn.access(), from)?.is_some();
        let physical_source = if src_entry.is_dir() {
            let directory = src_entry.downcast::<Self>()?;
            let upper = directory.upper().ok_or(VfsError::CrossesDevices)?;
            if !directory.visible_lowers(txn.access())?.is_empty() {
                return Err(VfsError::CrossesDevices);
            }
            upper
        } else {
            src_entry
                .downcast::<OverlayFile>()?
                .ensure_upper_in(txn, true)?
        };
        let upper = self.ensure_upper_in(txn)?;
        let dst_upper = dst.ensure_upper_in(txn)?;
        if source_has_lower {
            require_marker_storage(&upper)?;
        }
        if src_entry.is_dir() && dst.lower_at(txn.access(), to)?.is_some() {
            // Prevent a physically moved directory from acquiring unrelated
            // lower children at the target.
            mark_opaque(txn, &physical_source)?;
        }

        // Prepare overwrite-target accounting after any required source
        // copy-up and before any destructive mutation on `dst_upper/to`,
        // skipping same-inode and non-replacing cases.
        let target_removal = if !options.no_replace()
            && let Some(target_entry) = target.entry()
            && !src_entry.ptr_eq(target_entry)
            && src_entry.inode() != target_entry.inode()
        {
            PreparedOverlayRemoval::prepare(txn.access(), target_entry)?
        } else {
            None
        };

        let mut marker_removed = false;
        let mut native_options = options;
        if let Some(marker) = lookup_native(txn.access(), &dst_upper, to)?
            && is_whiteout(&marker)?
        {
            if src_entry.is_dir() {
                let removed = dst_upper.unlink_in(txn, to, false);
                match removed.effect {
                    RemoveEffect::Removed if removed.status.is_ok() => marker_removed = true,
                    RemoveEffect::Removed | RemoveEffect::Revealed(_) => {
                        return Ok((
                            NamespaceOutcome {
                                effect: RenameEffect {
                                    source: SlotAfter::Source,
                                    target: dst.new_after(txn.access(), to),
                                },
                                status: removed.status,
                            },
                            target_removal,
                        ));
                    }
                    RemoveEffect::Indeterminate => {
                        return Ok((
                            NamespaceOutcome::rejected(
                                RenameEffect {
                                    source: SlotAfter::Source,
                                    target: SlotAfter::Indeterminate,
                                },
                                VfsError::Io,
                            ),
                            target_removal,
                        ));
                    }
                    RemoveEffect::Unchanged => return removed.status.and(Err(VfsError::Io)),
                }
            } else {
                // The merged NO_REPLACE check already ran. The physical
                // destination is an invisible marker, not a merged object.
                native_options = RenameOptions::REPLACE;
            }
        }

        let report = rename_native(txn, &self.fs, &upper, from, &dst_upper, to, native_options);
        let report = match report {
            Ok(report) => report,
            Err(error) if marker_removed => {
                return Ok((
                    NamespaceOutcome::rejected(
                        RenameEffect {
                            source: SlotAfter::Source,
                            target: dst.new_after(txn.access(), to),
                        },
                        error,
                    ),
                    target_removal,
                ));
            }
            Err(error) => return Err(error),
        };
        let mut status = report.status;
        let moved = matches!(report.effect.target, SlotAfter::Source)
            && matches!(report.effect.source, SlotAfter::Absent);

        let after_source = match report.effect.source {
            SlotAfter::Source => SlotAfter::Source,
            SlotAfter::Absent if moved && source_has_lower => {
                let marker = create_whiteout(txn, &upper, from);
                status = status.and(marker.status);
                match marker.effect {
                    InstallEffect::Installed(entry) => {
                        txn.access().defer_drop(entry);
                        SlotAfter::Absent
                    }
                    InstallEffect::Unchanged => self.new_after(txn.access(), from),
                    InstallEffect::Indeterminate => SlotAfter::Indeterminate,
                }
            }
            SlotAfter::Absent | SlotAfter::New(_) => self.new_after(txn.access(), from),
            _ => SlotAfter::Indeterminate,
        };

        let after_target = match report.effect.target {
            SlotAfter::Source => SlotAfter::Source,
            SlotAfter::Target if !marker_removed => unchanged_rename(target).target,
            SlotAfter::Target | SlotAfter::Absent | SlotAfter::New(_) => {
                // A lower-only target can survive a rejected move without a
                // native target slot. Preserve it if the same binding remains.
                let (after, status_unchanged) =
                    dst.after_previous(txn.access(), to, target.entry());
                if status_unchanged && matches!(after_source, SlotAfter::Source) {
                    unchanged_rename(target).target
                } else {
                    after
                }
            }
            _ => SlotAfter::Indeterminate,
        };
        Ok((
            NamespaceOutcome {
                effect: RenameEffect {
                    source: after_source,
                    target: after_target,
                },
                status,
            },
            target_removal,
        ))
    }

    fn after_previous(
        &self,
        access: NamespaceAccess<'_>,
        name: &str,
        expected: Option<&DirEntry>,
    ) -> (SlotAfter, bool) {
        if let Some(expected) = expected {
            let key = match axfs_ng_vfs::path::ValidatedName::parse(name) {
                Ok(name) => axfs_ng_vfs::NameKey::exact(name),
                Err(_) => return (SlotAfter::Indeterminate, false),
            };
            use axfs_ng_vfs::DirNodeOps;
            match self.revalidate_child_in(access, &key, expected) {
                Ok(true) => return (SlotAfter::Target, true),
                Ok(false) => {}
                Err(_) => return (SlotAfter::Indeterminate, false),
            }
        }
        (self.new_after(access, name), false)
    }

    fn new_after(&self, access: NamespaceAccess<'_>, name: &str) -> SlotAfter {
        match from_visible(access, self, name) {
            Ok(Some(new)) => SlotAfter::New(new),
            Ok(None) => SlotAfter::Absent,
            Err(_) => SlotAfter::Indeterminate,
        }
    }
}

fn discard_directory_temporary(txn: &mut NamespaceWrite<'_>, temporary: &Temporary) {
    if matches!(
        lookup_native(txn.access(), &temporary.dir, &temporary.name),
        Ok(Some(ref current)) if current.ptr_eq(&temporary.location)
    ) {
        let result = temporary.location.unlink_in(txn, OPAQUE_MARKER_NAME, false);
        if let Err(error) = result.status
            && error != VfsError::NotFound
        {
            log::warn!("cannot remove overlay work opacity marker: {error:?}");
        }
    }
    temporary.discard(txn);
}

enum PreparedOverlayRemoval {
    Dir(Arc<OverlayDir>),
    File(PreparedBindingRemoval),
}

impl PreparedOverlayRemoval {
    fn prepare(access: NamespaceAccess<'_>, entry: &DirEntry) -> VfsResult<Option<Self>> {
        if entry.is_dir() {
            Ok(entry.downcast::<OverlayDir>().ok().map(Self::Dir))
        } else if let Ok(file) = entry.downcast::<OverlayFile>() {
            let binding = file.binding.lock().clone();
            let prepared = file
                .owner
                .prepare_binding_removal(access, &file.fs, &binding)?;
            Ok(Some(Self::File(prepared)))
        } else {
            Ok(None)
        }
    }

    fn commit(self, txn: &mut NamespaceWrite<'_>) {
        match self {
            Self::Dir(dir) => dir.mark_removed(),
            Self::File(removal) => removal.commit(txn),
        }
    }
}

fn whiteout_removal(result: NamespaceOutcome<InstallEffect>) -> NamespaceOutcome<RemoveEffect> {
    let effect = match result.effect {
        InstallEffect::Installed(_) => RemoveEffect::Removed,
        InstallEffect::Unchanged => RemoveEffect::Unchanged,
        InstallEffect::Indeterminate => RemoveEffect::Indeterminate,
    };
    NamespaceOutcome {
        effect,
        status: result.status,
    }
}

impl NamespaceDirMutOps for OverlayDir {
    fn create_in(
        &self,
        txn: &mut NamespaceWrite<'_>,
        slot: &CanonicalSlot<'_>,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
    ) -> NamespaceOutcome<InstallEffect> {
        self.create_merged(txn, slot.key().as_str(), spec, attr)
            .unwrap_or_else(|error| NamespaceOutcome::rejected(InstallEffect::Unchanged, error))
    }

    fn link_in(
        &self,
        txn: &mut NamespaceWrite<'_>,
        slot: &CanonicalSlot<'_>,
        source: &DirEntry,
    ) -> NamespaceOutcome<InstallEffect> {
        self.link_merged(txn, slot.key().as_str(), source)
            .unwrap_or_else(|error| NamespaceOutcome::rejected(InstallEffect::Unchanged, error))
    }

    fn unlink_in(
        &self,
        txn: &mut NamespaceWrite<'_>,
        slot: &CanonicalSlot<'_>,
    ) -> NamespaceOutcome<RemoveEffect> {
        let Some(entry) = slot.entry() else {
            return NamespaceOutcome::rejected(RemoveEffect::Unchanged, VfsError::NotFound);
        };
        let prepared = match PreparedOverlayRemoval::prepare(txn.access(), entry) {
            Ok(prepared) => prepared,
            Err(error) => return NamespaceOutcome::rejected(RemoveEffect::Unchanged, error),
        };
        let outcome = self
            .unlink_merged(txn, slot.key().as_str(), entry)
            .unwrap_or_else(|error| NamespaceOutcome::rejected(RemoveEffect::Unchanged, error));
        if matches!(outcome.effect, RemoveEffect::Removed) {
            if let Some(prepared) = prepared {
                prepared.commit(txn);
            }
        } else if let Some(prepared) = prepared {
            txn.access().defer_drop(prepared);
        }
        outcome
    }

    fn rename_in(
        &self,
        txn: &mut NamespaceWrite<'_>,
        source: &CanonicalSlot<'_>,
        target: &CanonicalSlot<'_>,
        options: RenameOptions,
    ) -> NamespaceOutcome<RenameEffect> {
        match self.rename_merged(txn, source, target, options) {
            Ok((outcome, target_removal)) => {
                if !options.exchange() && matches!(outcome.effect.target, SlotAfter::Source) {
                    if let Some(prepared) = target_removal {
                        prepared.commit(txn);
                    }
                } else if let Some(prepared) = target_removal {
                    txn.access().defer_drop(prepared);
                }
                outcome
            }
            Err(error) => NamespaceOutcome::rejected(unchanged_rename(target), error),
        }
    }
}
