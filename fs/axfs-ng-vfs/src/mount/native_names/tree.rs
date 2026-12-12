//! A retained missing-slot owner prepares a private tree and publishes it once.

use alloc::{boxed::Box, string::String, vec::Vec};
use core::time::Duration;

use super::*;
use crate::NodeType;

/// Directory attributes copied by the overlay's existing materialization rule.
/// Names are components, not a path to resolve. Inode, size and ctime are not copied.
pub struct NativeDirectoryCopy {
    pub name: String,
    pub attr: CreateAttr,
    pub atime: Duration,
    pub mtime: Duration,
    pub xattrs: Vec<(Vec<u8>, Vec<u8>)>,
}

/// A linear chain rooted at the reserved missing slot, ending in a regular file.
pub struct NativeTreeSpec {
    pub directories: Vec<NativeDirectoryCopy>,
    pub leaf_name: String,
    pub leaf_attr: CreateAttr,
}

/// Exact objects prepared by the owner. The first directory is the root.
/// Provider access is for validation and private claims, not public lookup.
pub struct NativeTreeEntries {
    pub directories: Vec<DirEntry>,
    pub leaf: DirEntry,
}

/// Installation and completion are separate. Errors after installation must
/// return this result with a failing status, never an uncommitted retry outcome.
pub struct NativeTreePublication {
    pub entries: NativeTreeEntries,
    pub status: VfsResult<()>,
}

/// Drop destroys only unlinked preparation. Publish revalidates the same owner
/// claim and performs one root-slot insertion; it must not find the leaf by name.
pub trait NativePreparedTreeOps: Send {
    fn entries(&self) -> &NativeTreeEntries;
    fn publish(&mut self) -> Result<NativeTreePublication, TerminalSlotError>;
}

/// Keeps the original name/mount/write admission alive while preparation is
/// private. Internal child slots are also reserved before the root is exposed.
pub struct NativePreparedTree<'a> {
    lease: &'a NativeNameLease,
    names: Vec<String>,
    leaf_name: String,
    directories: Vec<Location>,
    leaf: Location,
    protection: Vec<NativeNameLease>,
    backend: Box<dyn NativePreparedTreeOps>,
    _write: crate::mount::readonly::TerminalWriteReservation<'a>,
}

/// Exact installed handles and a completion status. Keep this result through
/// merged publication; private child claims retire only when it is dropped.
pub struct NativeTreeInstallation {
    pub root: Location,
    pub directories: Vec<Location>,
    pub leaf: Location,
    pub status: VfsResult<()>,
    _protection: Vec<NativeNameLease>,
}

impl NativeNameLease {
    pub fn prepare_tree(
        &self,
        spec: NativeTreeSpec,
    ) -> Result<NativePreparedTree<'_>, TerminalSlotError> {
        if self.expected.is_some()
            || spec.directories.is_empty()
            || spec.directories[0].name != self.name
        {
            return Err(TerminalSlotError::Rejected(VfsError::InvalidInput));
        }
        for directory in &spec.directories {
            ValidatedName::parse(&directory.name).map_err(TerminalSlotError::Rejected)?;
        }
        ValidatedName::parse(&spec.leaf_name).map_err(TerminalSlotError::Rejected)?;
        let names: Vec<String> = spec
            .directories
            .iter()
            .map(|directory| directory.name.clone())
            .collect();
        let leaf_name = spec.leaf_name.clone();
        let write = self
            .parent
            .mountpoint()
            .reserve_terminal_write()
            .map_err(TerminalSlotError::Rejected)?;
        // No topology, raw directory or cache gate crosses this provider call.
        let backend = self
            .backend
            .prepare_tree(spec)
            .map_err(|error| match error {
                TerminalSlotError::Unsupported | TerminalSlotError::Reobserve => {
                    TerminalSlotError::Rejected(VfsError::BadState)
                }
                error => error,
            })?;
        validate(&self.parent, &names, &leaf_name, backend.entries())
            .map_err(TerminalSlotError::Rejected)?;
        let entries = backend.entries();
        let directories = entries
            .directories
            .iter()
            .map(|entry| self.parent.wrap(entry.clone()))
            .collect();
        let leaf = self.parent.wrap(entries.leaf.clone());
        let mut claims = NativeNameLeases::new();
        let mut protection = Vec::new();
        for pair in entries.directories.windows(2) {
            let parent = self.parent.wrap(pair[0].clone());
            let child = self.parent.wrap(pair[1].clone());
            let name = child.entry().name();
            let observed = parent
                .observe_native_name(&name, Some(&child))
                .map_err(preparation_error)?
                .ok_or(TerminalSlotError::Rejected(VfsError::OperationNotSupported))?;
            protection.push(claims.reserve(&observed).map_err(preparation_error)?);
        }
        let parent = self.parent.wrap(
            entries
                .directories
                .last()
                .expect("validated nonempty tree")
                .clone(),
        );
        let observed = parent
            .observe_native_name(&leaf_name, Some(&leaf))
            .map_err(preparation_error)?
            .ok_or(TerminalSlotError::Rejected(VfsError::OperationNotSupported))?;
        protection.push(claims.reserve(&observed).map_err(preparation_error)?);
        Ok(NativePreparedTree {
            lease: self,
            names,
            leaf_name,
            directories,
            leaf,
            protection,
            backend,
            _write: write,
        })
    }
}

impl NativePreparedTree<'_> {
    pub fn publish(mut self) -> Result<NativeTreeInstallation, TerminalSlotError> {
        let publication = self.backend.publish().map_err(|error| match error {
            TerminalSlotError::Unsupported | TerminalSlotError::Reobserve => {
                TerminalSlotError::Committed(VfsError::BadState)
            }
            error => error,
        })?;
        validate(
            &self.lease.parent,
            &self.names,
            &self.leaf_name,
            &publication.entries,
        )
        .map_err(TerminalSlotError::Committed)?;
        // A provider must return the prepared objects themselves, not new
        // wrappers reconstructed from names after committing the tree.
        if publication
            .entries
            .directories
            .iter()
            .zip(&self.directories)
            .any(|(entry, prepared)| !entry.ptr_eq(prepared.entry()))
            || !publication.entries.leaf.ptr_eq(self.leaf.entry())
        {
            return Err(TerminalSlotError::Committed(VfsError::BadState));
        }
        let entries = publication.entries;
        let root = entries.directories[0].clone();
        let retired = self
            .lease
            .parent
            .entry()
            .as_dir()
            .map_err(TerminalSlotError::Committed)?
            .publish_native_entry(&self.lease.name, root.clone(), None);
        drop(retired);
        Ok(NativeTreeInstallation {
            root: self.lease.parent.wrap(root),
            directories: self.directories,
            leaf: self.leaf,
            status: publication.status,
            _protection: self.protection,
        })
    }
}

fn validate(
    parent: &Location,
    names: &[String],
    leaf_name: &str,
    entries: &NativeTreeEntries,
) -> VfsResult<()> {
    if entries.directories.len() != names.len() || names.is_empty() {
        return Err(VfsError::BadState);
    }
    let filesystem = parent.entry().filesystem();
    let mut previous = parent.entry();
    for (entry, name) in entries.directories.iter().zip(names) {
        if !entry.is_dir()
            || !entry.is_linked_at(previous, name)
            || !core::ptr::addr_eq(filesystem, entry.filesystem())
        {
            return Err(VfsError::BadState);
        }
        previous = entry;
    }
    if entries.leaf.node_type() != NodeType::RegularFile
        || !entries.leaf.is_linked_at(previous, leaf_name)
        || !core::ptr::addr_eq(filesystem, entries.leaf.filesystem())
    {
        return Err(VfsError::BadState);
    }
    Ok(())
}

fn preparation_error(error: TerminalSlotError) -> TerminalSlotError {
    match error {
        TerminalSlotError::Unsupported => {
            TerminalSlotError::Rejected(VfsError::OperationNotSupported)
        }
        TerminalSlotError::Reobserve => TerminalSlotError::Rejected(VfsError::WouldBlock),
        error => error,
    }
}
