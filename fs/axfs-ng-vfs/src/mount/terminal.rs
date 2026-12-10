//! Single-parent name validation for an already resolved terminal component.

use alloc::sync::Arc;

use super::{
    Location, MountNamespace, PinnedLocation, TopologyUpdate, admission::TerminalRelations,
};
use crate::{
    AccessPolicy, CreateAttr, NodePermission, VfsError, VfsResult, node::SlotReservation,
    path::ValidatedName,
};

/// Result classes for an operation on an observed terminal slot.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum TerminalSlotError {
    /// The VFS cannot certify this kind of terminal slot. Neither authorization
    /// nor backend mutation has started. This is the only capability outcome.
    #[error("terminal slot admission is not supported")]
    Unsupported,
    /// The observation could not be admitted. No backend mutation was called.
    #[error("terminal slot changed or is reserved")]
    Reobserve,
    /// Authorization, scope, or an uncommitted operation failed. This is not
    /// an instruction to resolve the path again.
    #[error(transparent)]
    Rejected(VfsError),
    /// Backend creation published a name, but completion failed. Do not retry.
    #[error("terminal creation committed before completion failed: {0}")]
    Committed(VfsError),
}

/// A caller's terminal observation from a read-only walk, not permission to
/// act. The namespace, parent, and expected object cannot be substituted
/// when consuming it. Only an ordered, cacheable backing slot is supported.
///
/// Admission protects the selected physical mount lineage, not a prior walk,
/// dentry ancestors, or process paths. An existing observation on a different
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
        let expected = self
            .expected
            .ok_or(TerminalSlotError::Rejected(VfsError::InvalidInput))?;
        let _slot = self.reserve()?;
        let (pin, _relations) = self.pin_visible(expected)?;
        policy
            .check_access(self.parent, NodePermission::from_bits_truncate(0o1))
            .map_err(TerminalSlotError::Rejected)?;
        Ok(pin)
    }

    /// Creates a regular file only if the observed missing slot is still
    /// missing. Checks parent search/write access while the slot is reserved,
    /// outside raw, topology, and ordered-directory locks.
    ///
    /// Checks mount visibility and reserves VFS write access to the mount
    /// and its superblock through backend completion and name publication.
    /// Protects the selected mount lineage and endpoint cover slots through
    /// publication. The returned object is pinned without a post-create lookup.
    pub fn create_missing(
        self,
        attr: CreateAttr,
        policy: &dyn AccessPolicy,
    ) -> Result<PinnedLocation, TerminalSlotError> {
        if self.expected.is_some() {
            return Err(TerminalSlotError::Rejected(VfsError::InvalidInput));
        }
        let slot = self.reserve()?;
        let (parent_pin, _relations) = self.pin_visible(self.parent)?;
        policy
            .check_access(self.parent, NodePermission::from_bits_truncate(0o3))
            .map_err(TerminalSlotError::Rejected)?;
        let installed = slot
            .create_regular(self.parent, attr)
            .map_err(TerminalSlotError::Rejected)?;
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
            return Err(TerminalSlotError::Unsupported);
        }
        self.parent
            .entry()
            .as_dir()
            .map_err(TerminalSlotError::Rejected)?
            .reserve_slot(
                self.parent.entry(),
                self.name,
                self.expected.map(Location::entry),
            )
    }

    fn pin_visible(
        &self,
        location: &Location,
    ) -> Result<(PinnedLocation, TerminalRelations), TerminalSlotError> {
        let mount = location.mountpoint();
        let relations;
        let pin;
        let mut topology = TopologyUpdate::new(mount.domain());
        relations = TerminalRelations::acquire_locked(
            self.namespace,
            self.parent,
            self.name.as_str(),
            self.expected,
            &mut topology,
        )?;
        pin = PinnedLocation::new_locked(location.clone()).map_err(TerminalSlotError::Rejected)?;
        drop(topology);
        Ok((pin, relations))
    }
}
