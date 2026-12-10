//! Single-parent name validation for an already resolved terminal component.

use alloc::{sync::Arc, vec::Vec};

use hashbrown::HashSet;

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
    /// The observed slot or mount relation no longer matches.
    /// No backend mutation was called.
    #[error("observed terminal slot or mount relation changed")]
    Reobserve,
    /// Authorization, scope, or an uncommitted operation failed. This is not
    /// an instruction to resolve the path again. Conflicting active slot or
    /// mount-relation reservations report `ResourceBusy`.
    #[error(transparent)]
    Rejected(VfsError),
    /// Backend creation published a name, but completion failed. Do not retry.
    #[error("terminal creation committed before completion failed: {0}")]
    Committed(VfsError),
}

/// One ordinary downward directory lookup, preserving the exact component
/// and the object returned by that lookup. This is evidence, not a pin.
pub struct TerminalAncestor<'a> {
    parent: Location,
    name: ValidatedName<'a>,
    child: Location,
}

impl<'a> TerminalAncestor<'a> {
    /// Looks up one component without following symlinks. Directory descent
    /// onto a covering mount is not supported by this observation.
    pub fn lookup(parent: &Location, name: &'a str) -> Result<Self, TerminalSlotError> {
        let (_, candidate) = Self::lookup_visible(parent, name)?;
        candidate.ok_or(TerminalSlotError::Unsupported)
    }

    /// Looks up one ordinary component without following symlinks, selecting
    /// the same visible object as [`Location::lookup_no_follow`]. Mount covers
    /// are followed, but are not evidence of a backing binding.
    ///
    /// Returns an edge only for an ordered backing directory linked at this
    /// name on the same mount. An absent edge does not invalidate the visible
    /// object or require another lookup. The edge is not a reservation;
    /// terminal admission still revalidates it. Invalid names and lookup
    /// errors are returned as [`TerminalSlotError::Rejected`].
    pub fn lookup_component(
        parent: &Location,
        name: &'a str,
    ) -> Result<(Location, Option<Self>), TerminalSlotError> {
        let (visible, candidate) = Self::lookup_visible(parent, name)?;
        let edge = candidate.filter(|edge| {
            visible
                .entry()
                .is_ordered_backing_at(parent.entry(), edge.name.as_str())
        });
        Ok((visible, edge))
    }

    fn lookup_visible(
        parent: &Location,
        name: &'a str,
    ) -> Result<(Location, Option<Self>), TerminalSlotError> {
        let name = ValidatedName::parse(name).map_err(TerminalSlotError::Rejected)?;
        let child = parent
            .lookup_no_follow(name.as_str())
            .map_err(TerminalSlotError::Rejected)?;
        let candidate = (child.is_dir() && Arc::ptr_eq(parent.mountpoint(), child.mountpoint()))
            .then(|| Self {
                parent: parent.clone(),
                name,
                child: child.clone(),
            });
        Ok((child, candidate))
    }

    /// Returns the object selected by this particular lookup.
    pub fn child(&self) -> &Location {
        &self.child
    }

    pub(super) fn slot(&self) -> (&Location, ValidatedName<'a>, &Location) {
        (&self.parent, self.name, &self.child)
    }
}

struct AncestorChain<'a> {
    start: &'a Location,
    edges: &'a [TerminalAncestor<'a>],
}

/// A caller's terminal observation from a read-only walk, not permission to
/// act. The namespace, parent, and expected object cannot be substituted
/// when consuming it. Only an ordered, cacheable backing slot is supported.
///
/// Admission protects the selected physical mount lineage. Use
/// [`Self::with_ancestors`] to also protect observed downward directory
/// bindings from a mount root. This does not certify process paths.
pub struct TerminalObservation<'a> {
    namespace: &'a MountNamespace,
    parent: &'a Location,
    name: ValidatedName<'a>,
    expected: Option<&'a Location>,
    ancestors: Option<AncestorChain<'a>>,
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
            ancestors: None,
        })
    }
}

impl<'a> TerminalObservation<'a> {
    /// Requires the supplied lookup chain to run from `start` (the selected
    /// mount's root) to this observation's exact parent. All bindings must
    /// revalidate on one mount and ordered filesystem before acting.
    ///
    /// This certifies current bindings, not uninterrupted reachability since
    /// lookup, ancestor search permission, or the caller's effective root.
    pub fn with_ancestors(
        mut self,
        start: &'a Location,
        edges: &'a [TerminalAncestor<'a>],
    ) -> Self {
        self.ancestors = Some(AncestorChain { start, edges });
        self
    }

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
        let _ancestors = self.reserve_ancestors()?;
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
        let _ancestors = self.reserve_ancestors()?;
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

    fn reserve_ancestors(&self) -> Result<Vec<SlotReservation<'_>>, TerminalSlotError> {
        let Some(chain) = &self.ancestors else {
            return Ok(Vec::new());
        };
        let mount = self.parent.mountpoint();
        if !Arc::ptr_eq(mount, chain.start.mountpoint()) || !chain.start.is_root_of_mount() {
            return Err(TerminalSlotError::Unsupported);
        }
        let filesystem = chain.start.entry().filesystem();
        let mut previous = chain.start;
        let mut seen = HashSet::new();
        seen.insert(previous.entry().id());
        for edge in chain.edges {
            let (parent, _, child) = edge.slot();
            if !Arc::ptr_eq(mount, child.mountpoint())
                || !core::ptr::addr_eq(filesystem, child.entry().filesystem())
            {
                return Err(TerminalSlotError::Unsupported);
            }
            if !parent.ptr_eq(previous) || !seen.insert(child.entry().id()) {
                return Err(TerminalSlotError::Reobserve);
            }
            previous = child;
        }
        if !previous.ptr_eq(self.parent) {
            return Err(TerminalSlotError::Reobserve);
        }
        self.parent
            .entry()
            .as_dir()
            .map_err(TerminalSlotError::Rejected)?
            .reserve_ancestor_slots(chain.edges.iter().map(|edge| {
                let (parent, name, child) = edge.slot();
                (parent.entry(), name, child.entry())
            }))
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
        let slot = self
            .parent
            .entry()
            .as_dir()
            .map_err(TerminalSlotError::Rejected)?
            .reserve_slot(
                self.parent.entry(),
                self.name,
                self.expected.map(Location::entry),
            )?;
        if self.ancestors.is_some()
            && self.expected.is_some_and(|expected| {
                !expected
                    .entry()
                    .is_linked_at(self.parent.entry(), self.name.as_str())
            })
        {
            return Err(TerminalSlotError::Reobserve);
        }
        Ok(slot)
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
            self.ancestors.as_ref().map_or(&[], |chain| chain.edges),
            &mut topology,
        )?;
        pin = PinnedLocation::new_locked(location.clone()).map_err(TerminalSlotError::Rejected)?;
        drop(topology);
        Ok((pin, relations))
    }
}
