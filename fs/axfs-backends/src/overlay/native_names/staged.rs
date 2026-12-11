//! Selected lower-directory contexts and the first missing upper slot.

use alloc::sync::Weak;

use axfs_ng_vfs::{NativeDirectoryCopy, NativeTreeInstallation, NativeTreeSpec};

use super::*;

#[derive(Clone)]
struct LowerDirectory {
    name: String,
    source: Location,
    selection: Weak<Selection>,
}

/// The names here are the actual selected components and role handles, not
/// self.path to replay during commit. Every strong use reserves these proofs.
#[derive(Clone)]
pub(super) struct UpperGap {
    parent: Location,
    directories: Vec<LowerDirectory>,
    first: NativeNameObservation,
}

impl UpperGap {
    pub(super) fn selected(
        directory: &OverlayDir,
        name: &str,
        upper_parent: Option<&Location>,
        lower: &Location,
        proofs: &[NativeNameObservation],
    ) -> Option<Arc<Self>> {
        let selected = LowerDirectory {
            name: name.to_owned(),
            source: lower.clone(),
            selection: Weak::new(),
        };
        if let Some(parent) = upper_parent {
            let first = proofs.first()?.clone();
            if !first.supports_tree() {
                return None;
            }
            Some(Arc::new(Self {
                parent: parent.clone(),
                directories: alloc::vec![selected],
                first,
            }))
        } else {
            let previous = directory.selection.as_ref()?.gap.as_ref()?;
            let mut directories = previous.directories.clone();
            directories.push(selected);
            Some(Arc::new(Self {
                parent: previous.parent.clone(),
                directories,
                first: previous.first.clone(),
            }))
        }
    }

    pub(super) fn bind(&self, selection: &Weak<Selection>) -> Arc<Self> {
        let mut bound = self.clone();
        bound
            .directories
            .last_mut()
            .expect("nonempty selected chain")
            .selection = selection.clone();
        Arc::new(bound)
    }

    /// Advance only through exact handles published for this actual chain.
    /// An independently looked-up same-name wrapper supplies no transfer.
    fn rebase(&self) -> Result<Arc<Self>, TerminalSlotError> {
        let mut parent = self.parent.clone();
        let mut prefix = 0;
        for directory in &self.directories {
            let Some(upper) = directory
                .selection
                .upgrade()
                .and_then(|selected| selected.upper())
            else {
                break;
            };
            parent = upper;
            prefix += 1;
        }
        if prefix == 0 {
            return Ok(Arc::new(self.clone()));
        }
        let remaining = &self.directories[prefix..];
        let Some(first_directory) = remaining.first() else {
            return Err(TerminalSlotError::Reobserve);
        };
        let first = parent
            .observe_native_missing(&first_directory.name)?
            .filter(NativeNameObservation::supports_tree)
            .ok_or(TerminalSlotError::Unsupported)?;
        Ok(Arc::new(Self {
            parent,
            directories: remaining.to_vec(),
            first,
        }))
    }

    fn publish_selections(&self, installed: &NativeTreeInstallation) -> VfsResult<()> {
        if self.directories.len() != installed.directories.len() {
            return Err(VfsError::BadState);
        }
        let mut parent = &self.parent;
        for (selected, upper) in self.directories.iter().zip(&installed.directories) {
            if let Some(selection) = selected.selection.upgrade() {
                selection.publish(parent, upper)?;
            }
            parent = upper;
        }
        Ok(())
    }

    /// Ordinary dynamic reading only. This is never a publication witness or
    /// restored scope evidence; strong operations still revalidate old proofs.
    pub(super) fn current_upper(&self) -> VfsResult<Option<Location>> {
        let Some(mut current) = lookup_optional(&self.parent, &self.directories[0].name)? else {
            return if is_opaque(&self.parent)? {
                Err(VfsError::NotFound)
            } else {
                Ok(None)
            };
        };
        if is_whiteout(&current)? {
            return Err(VfsError::NotFound);
        }
        current.check_is_dir()?;
        for directory in self.directories.iter().skip(1) {
            match lookup_optional(&current, &directory.name)? {
                Some(child) if is_whiteout(&child)? => return Err(VfsError::NotFound),
                Some(child) => {
                    child.check_is_dir()?;
                    current = child;
                }
                None => {
                    return if is_opaque(&current)? {
                        Err(VfsError::NotFound)
                    } else {
                        Ok(None)
                    };
                }
            }
        }
        Ok(Some(current))
    }

    fn copy_spec(&self, name: String, attr: CreateAttr) -> VfsResult<NativeTreeSpec> {
        let mut directories = Vec::new();
        for directory in &self.directories {
            let metadata = directory.source.metadata()?;
            let mut xattrs = Vec::new();
            let names = match directory.source.list_xattrs() {
                Ok(names) => names,
                Err(VfsError::OperationNotSupported | VfsError::Unsupported) => Vec::new(),
                Err(error) => return Err(error),
            };
            for name in names {
                let value = directory.source.get_xattr(&name)?;
                xattrs.push((name, value));
            }
            directories.push(NativeDirectoryCopy {
                name: directory.name.clone(),
                attr: CreateAttr::new(metadata.mode, metadata.uid, metadata.gid),
                atime: metadata.atime,
                mtime: metadata.mtime,
                xattrs,
            });
        }
        Ok(NativeTreeSpec {
            directories,
            leaf_name: name,
            leaf_attr: attr,
        })
    }
}

struct StagedObservation {
    directory: Arc<OverlayDir>,
    gap: Arc<UpperGap>,
    name: String,
    leaf: NativeNameObservation,
}

struct StagedLease {
    directory: Arc<OverlayDir>,
    gap: Arc<UpperGap>,
    name: String,
    first: NativeNameLease,
    _proofs: Vec<NativeNameLease>,
    // This retains internal native name/mount/cache claims through the outer
    // merged publication, including completion errors. No callback runs here.
    installed: Mutex<Option<NativeTreeInstallation>>,
}

impl NativeNameObservationOps for StagedObservation {
    fn reserve(
        &self,
        names: &mut NativeNameLeases,
    ) -> Result<Box<dyn NativeNameLeaseOps>, TerminalSlotError> {
        let mut proofs = Vec::new();
        if let Some(selection) = &self.directory.selection {
            proofs.extend(selection.reserve(names)?);
        }
        proofs.push(names.reserve(&self.leaf)?);
        let first = names.reserve(&self.gap.first)?;
        Ok(Box::new(StagedLease {
            directory: self.directory.clone(),
            gap: self.gap.clone(),
            name: self.name.clone(),
            first,
            _proofs: proofs,
            installed: Mutex::new(None),
        }))
    }
}

impl NativeNameLeaseOps for StagedLease {
    fn create_regular(&self, attr: CreateAttr) -> Result<InstalledEntry, TerminalSlotError> {
        // The lower directory metadata/xattr observations are already held.
        let spec = self
            .gap
            .copy_spec(self.name.clone(), attr)
            .map_err(TerminalSlotError::Rejected)?;
        let installed = self.first.prepare_tree(spec)?.publish()?;
        let parent = installed
            .directories
            .last()
            .ok_or(TerminalSlotError::Committed(VfsError::BadState))?
            .clone();
        let leaf = installed.leaf.clone();
        let status = installed.status;
        let publication = self.gap.publish_selections(&installed);
        let retired = self.installed.lock().replace(installed);
        drop(retired);
        publication.map_err(TerminalSlotError::Committed)?;
        self.directory.retire_root(&self.name);
        let entry = self
            .directory
            .build_entry(&self.name, Some((&parent, leaf)), None)
            .map_err(TerminalSlotError::Committed)?;
        Ok(InstalledEntry { entry, status })
    }
}

pub(super) fn observe(
    directory: &OverlayDir,
    name: &str,
) -> Result<Option<Box<dyn NativeNameObservationOps>>, TerminalSlotError> {
    let Some(gap) = directory
        .selection
        .as_ref()
        .and_then(|selection| selection.gap.clone())
    else {
        return Ok(None);
    };
    let gap = gap.rebase()?;
    let Some(lower) = directory.lower_dirs.first() else {
        return Ok(None);
    };
    let leaf = lookup_optional(lower, name).map_err(TerminalSlotError::Rejected)?;
    if let Some(leaf) = &leaf
        && !is_whiteout(leaf).map_err(TerminalSlotError::Rejected)?
    {
        return Err(TerminalSlotError::Reobserve);
    }
    let Some(leaf) = lower.observe_native_name(name, leaf.as_ref())? else {
        return Ok(None);
    };
    let directory = directory
        .this
        .as_ref()
        .and_then(WeakDirEntry::upgrade)
        .ok_or(TerminalSlotError::Reobserve)?
        .downcast::<OverlayDir>()
        .map_err(TerminalSlotError::Rejected)?;
    Ok(Some(Box::new(StagedObservation {
        directory,
        gap,
        name: name.to_owned(),
        leaf,
    })))
}
