//! Single-parent name validation for an already resolved terminal component.

use alloc::sync::Arc;

use super::{Location, MountNamespace, PinnedLocation, TopologyUpdate};
use crate::{
    AccessPolicy, CreateAttr, NodePermission, VfsError, VfsResult, node::SlotReservation,
    path::ValidatedName,
};

/// Result classes for an operation on an observed terminal slot.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum TerminalSlotError {
    /// The observation could not be admitted. No backend mutation was called.
    #[error("terminal slot changed or is reserved")]
    Reobserve,
    /// Authorization, scope, or an uncommitted operation failed. This is not
    /// an instruction to resolve the path again.
    #[error(transparent)]
    Rejected(#[from] VfsError),
    /// Backend creation published a name, but completion failed. Do not retry.
    #[error("terminal creation committed before completion failed: {0}")]
    Committed(VfsError),
}

/// A caller's terminal observation from a read-only walk, not permission to
/// act. The namespace, parent, and expected object cannot be substituted
/// when consuming it. Only an ordered, cacheable backing slot is supported.
///
/// This is not scoped path admission: it does not certify earlier ancestors,
/// mount crossings, or process paths. An existing observation on a different
/// mount than its parent is not supported.
pub struct TerminalObservation<'a> {
    namespace: &'a MountNamespace,
    parent: &'a Location,
    name: ValidatedName<'a>,
    expected: Option<&'a Location>,
}

impl MountNamespace {
    /// Records an observation supplied by a trusted path walker. `None`
    /// denotes an observed missing name, not a request to perform lookup.
    pub fn terminal_observation<'a>(
        &'a self,
        parent: &'a Location,
        name: &'a str,
        expected: Option<&'a Location>,
    ) -> VfsResult<TerminalObservation<'a>> {
        Ok(TerminalObservation {
            namespace: self,
            parent,
            name: ValidatedName::parse(name)?,
            expected,
        })
    }
}

impl TerminalObservation<'_> {
    /// Revalidates and pins the exact observed object. Later unlink or rename
    /// does not select a different object for the pin.
    ///
    /// Rechecks parent search; file access must still be authorized by the
    /// consumer.
    pub fn pin_existing(
        self,
        policy: &dyn AccessPolicy,
    ) -> Result<PinnedLocation, TerminalSlotError> {
        let expected = self.expected.ok_or(VfsError::InvalidInput)?;
        let _slot = self.reserve()?;
        policy.check_access(self.parent, NodePermission::from_bits_truncate(0o1))?;
        self.pin_visible(expected)
    }

    /// Creates a regular file only if the observed missing slot is still
    /// missing. Checks parent search/write access while the slot is reserved,
    /// outside raw, topology, and ordered-directory locks.
    ///
    /// Checks mount visibility and reserves VFS write access to the mount
    /// and its superblock through backend completion and name publication.
    /// This does not exclude subsequent mount topology changes. The returned
    /// object is pinned without a post-create lookup.
    pub fn create_missing(
        self,
        attr: CreateAttr,
        policy: &dyn AccessPolicy,
    ) -> Result<PinnedLocation, TerminalSlotError> {
        if self.expected.is_some() {
            return Err(VfsError::InvalidInput.into());
        }
        let slot = self.reserve()?;
        policy.check_access(self.parent, NodePermission::from_bits_truncate(0o3))?;
        let parent_pin = self.pin_visible(self.parent)?;
        let installed = slot.create_regular(self.parent, attr)?;
        installed.status.map_err(TerminalSlotError::Committed)?;
        Ok(PinnedLocation {
            location: self.parent.wrap(installed.entry),
            _mount_use: parent_pin._mount_use,
        })
    }

    fn reserve(&self) -> Result<SlotReservation<'_>, TerminalSlotError> {
        if !Arc::ptr_eq(
            self.parent.mountpoint().domain(),
            self.namespace.root_mount().domain(),
        ) || !core::ptr::addr_eq(
            self.parent.entry().filesystem(),
            self.parent.mountpoint().root.filesystem(),
        ) || self
            .expected
            .is_some_and(|entry| !Arc::ptr_eq(entry.mountpoint(), self.parent.mountpoint()))
        {
            return Err(VfsError::OperationNotSupported.into());
        }
        self.parent
            .entry()
            .as_dir()?
            .reserve_slot(
                self.parent.entry(),
                self.name,
                self.expected.map(Location::entry),
            )?
            .ok_or(TerminalSlotError::Reobserve)
    }

    fn pin_visible(&self, location: &Location) -> Result<PinnedLocation, TerminalSlotError> {
        let mount = location.mountpoint();
        let (visible_parent, visible);
        let mut topology = TopologyUpdate::new(mount.domain());
        let root = topology.pin_lineage(mount).unwrap_or_else(|| mount.clone());
        // The transaction retains lineage owners until the lock is released.
        let namespace_root = self.namespace.root_mount();
        topology.keep_mount(&namespace_root);
        if !Arc::ptr_eq(&root, &namespace_root) {
            return Err(TerminalSlotError::Reobserve);
        }
        visible_parent = self.parent.clone().resolve_mountpoint();
        if !visible_parent.ptr_eq(self.parent) {
            return Err(TerminalSlotError::Reobserve);
        }
        visible = location.clone().resolve_mountpoint();
        if !visible.ptr_eq(location) {
            return Err(TerminalSlotError::Reobserve);
        }
        let pin = PinnedLocation::new_locked(location.clone())?;
        drop(topology);
        Ok(pin)
    }
}
