//! Single-parent name validation for an already resolved terminal component.

use alloc::{borrow::Cow, sync::Arc, vec::Vec};

use hashbrown::HashSet;

use super::{
    Location, MountNamespace, PinnedLocation, TopologyUpdate,
    admission::{ObservedStartCover, TerminalRelations, TerminalStartCover, TerminalStartRelation},
};
use crate::{
    AccessPolicy, CreateAttr, NodePermission, VfsError, VfsResult, node::SlotReservation,
    path::ValidatedName,
};

mod held_start;
use held_start::HeldStartBinding;

mod path_steps;
pub use path_steps::{
    TerminalAscent, TerminalComponent, TerminalDirectoryCheck, TerminalInRootSymlink,
    TerminalMountAscent, TerminalMountCrossing, TerminalPathScope, TerminalPathStep,
    TerminalRootClamp, TerminalSymlink,
};

/// Result classes for an operation on an observed terminal slot.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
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
    /// Backend creation ran but its namespace effect could not be proved.
    /// Terminal: no retry, capability fallback, or inferred publication.
    #[error("terminal creation effect is indeterminate: {0}")]
    Indeterminate(VfsError),
}

/// One ordinary downward directory lookup, preserving the exact component
/// and the object returned by that lookup. This is evidence, not a pin.
pub struct TerminalAncestor<'a> {
    parent: Location,
    name: Cow<'a, str>,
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
        let edge = match candidate {
            Some(edge)
                if visible
                    .has_admissible_binding(parent, edge.name.as_ref())
                    .map_err(TerminalSlotError::Rejected)? =>
            {
                Some(edge)
            }
            _ => None,
        };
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
                name: Cow::Borrowed(name.as_str()),
                child: child.clone(),
            });
        Ok((child, candidate))
    }

    /// Returns the object selected by this particular lookup.
    pub fn child(&self) -> &Location {
        &self.child
    }

    fn slot(&self) -> TerminalBinding<'_> {
        let name = ValidatedName::parse(&self.name).expect("previously validated name");
        (&self.parent, name, &self.child)
    }
}

pub(super) type TerminalBinding<'a> = (&'a Location, ValidatedName<'a>, &'a Location);

pub(super) struct TerminalPathBinding<'a> {
    pub(super) slot: TerminalBinding<'a>,
    pub(super) crossing: Option<&'a TerminalMountCrossing>,
    pub(super) ascent: Option<&'a TerminalMountAscent>,
}

impl<'a> TerminalPathBinding<'a> {
    fn plain(slot: TerminalBinding<'a>) -> Self {
        Self {
            slot,
            crossing: None,
            ascent: None,
        }
    }
}

#[derive(Default)]
pub(super) struct TerminalPathTrace<'a> {
    pub(super) bindings: Vec<TerminalPathBinding<'a>>,
    pub(super) ascents: Vec<&'a TerminalMountAscent>,
}

/// A caller-selected and pinned directory whose direct cover slot was empty.
/// This observation does not reserve the slot or authorize access.
#[derive(Clone)]
pub struct TerminalStart<'a> {
    namespace: &'a MountNamespace,
    pinned: &'a PinnedLocation,
    binding: HeldStartBinding,
}

/// One ordered backing directory explicitly selected by the caller even
/// though an attached directory mount covers it. This is an observation of
/// the occupied slot, not a request to resolve the cover or grant access.
#[derive(Clone)]
pub struct TerminalCoveredStart<'a> {
    namespace: &'a MountNamespace,
    pinned: &'a PinnedLocation,
    cover: ObservedStartCover,
    binding: HeldStartBinding,
}

impl TerminalCoveredStart<'_> {
    /// Returns the original caller-selected backing directory.
    pub fn location(&self) -> &Location {
        self.pinned.location()
    }
}

#[derive(Clone)]
enum AncestorStart<'a> {
    MountRoot(&'a Location),
    NamespaceRoot(&'a Location),
    Selected(TerminalStart<'a>),
    Covered(&'a TerminalCoveredStart<'a>),
}

impl<'a> AncestorStart<'a> {
    fn location(&self) -> &'a Location {
        match self {
            Self::MountRoot(location) | Self::NamespaceRoot(location) => location,
            Self::Selected(start) => start.pinned.location(),
            Self::Covered(start) => start.pinned.location(),
        }
    }
}

struct AncestorChain<'a> {
    start: AncestorStart<'a>,
    evidence: AncestorEvidence<'a>,
}

enum AncestorEvidence<'a> {
    Direct(&'a [TerminalAncestor<'a>]),
    Relative {
        scope: &'a TerminalPathScope<'a>,
        steps: &'a [TerminalPathStep<'a>],
    },
}

struct ReservedTerminal<'a> {
    _relations: Arc<TerminalRelations>,
    pin: PinnedLocation,
    slot: SlotReservation<'a>,
    _ancestors: Vec<SlotReservation<'a>>,
    _start: Option<super::NativeNameLease>,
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
    /// Observes a held directory and its visible mount lineage without
    /// resolving a covering mount. A non-root directory also needs an
    /// ordered or native backing evidence; a mount root is identified by its mount.
    ///
    /// An already covered start is unsupported by this entry point. Use
    /// [`Self::observe_terminal_covered_start`] to record an explicitly
    /// selected backing directory and its occupied slot instead.
    pub fn observe_terminal_start<'a>(
        &'a self,
        start: &'a PinnedLocation,
    ) -> Result<TerminalStart<'a>, TerminalSlotError> {
        let mount = start.mountpoint();
        if !Arc::ptr_eq(mount.domain(), self.root_mount().domain()) {
            return Err(TerminalSlotError::Unsupported);
        }
        let binding = HeldStartBinding::capture(start)?;
        let position = start.entry().position();
        let cover = binding.cover_at(start, &position)?;
        // Capture provider evidence and retain position owners before topology.
        let mut topology = TopologyUpdate::new(mount.domain());
        if start.is_root_of_mount() {
            if start.is_mountpoint() {
                return Err(TerminalSlotError::Unsupported);
            }
        } else {
            if let crate::DentryPosition::Linked { parent, name } = &position
                && !start.entry().is_linked_at(parent, name)
            {
                return Err(TerminalSlotError::Reobserve);
            }
            if cover.is_covered_locked(mount) {
                return Err(TerminalSlotError::Unsupported);
            }
        }
        let root = self.root_mount();
        topology.keep_mount(&root);
        // A pre-existing hidden or foreign lineage cannot supply start
        // evidence. A change after a successful observation is revalidated
        // as Reobserve at admission instead.
        if TerminalRelations::visible_lineage(&root, mount, &mut topology, |_| {}).is_err() {
            return Err(TerminalSlotError::Unsupported);
        }
        Ok(TerminalStart {
            namespace: self,
            pinned: start,
            binding,
        })
    }

    /// Records the attached directory cover chain of an explicitly held,
    /// ordered backing directory, including a mount root. The pin stays on
    /// that directory. A legacy alias or absent cover is unsupported.
    pub fn observe_terminal_covered_start<'a>(
        &'a self,
        start: &'a PinnedLocation,
    ) -> Result<TerminalCoveredStart<'a>, TerminalSlotError> {
        let mount = start.mountpoint();
        if !Arc::ptr_eq(mount.domain(), self.root_mount().domain()) {
            return Err(TerminalSlotError::Unsupported);
        }
        let binding = HeldStartBinding::capture(start)?;
        let position = start.entry().position();
        let slot = binding.cover_at(start, &position)?;
        let mut topology = TopologyUpdate::new(mount.domain());
        if let crate::DentryPosition::Linked { parent, name } = &position
            && !start.entry().is_linked_at(parent, name)
        {
            return Err(TerminalSlotError::Reobserve);
        }
        let root = self.root_mount();
        topology.keep_mount(&root);
        let cover = ObservedStartCover::capture_locked(start, slot, &mut topology)?;
        if cover.lineage_locked(&root, start, &mut topology).is_err() {
            return Err(TerminalSlotError::Unsupported);
        }
        Ok(TerminalCoveredStart {
            namespace: self,
            pinned: start,
            cover,
            binding,
        })
    }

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
        self.ancestors = Some(AncestorChain {
            start: AncestorStart::MountRoot(start),
            evidence: AncestorEvidence::Direct(edges),
        });
        self
    }

    /// Like [`Self::with_ancestors`], but `start` is the mount root that the
    /// caller observed as this namespace's root during its walk. Admission
    /// requires the same mount to still be the namespace root, even if a
    /// former root remains reachable after a pivot. A change requires
    /// [`TerminalSlotError::Reobserve`] before authorization or publication.
    pub fn with_namespace_root_ancestors(
        mut self,
        start: &'a Location,
        edges: &'a [TerminalAncestor<'a>],
    ) -> Self {
        self.ancestors = Some(AncestorChain {
            start: AncestorStart::NamespaceRoot(start),
            evidence: AncestorEvidence::Direct(edges),
        });
        self
    }

    /// Requires a downward chain from an observed selected directory.
    /// For an empty chain the selected directory must be the terminal parent.
    /// The first reserved name belongs to the selected directory, keeping its
    /// own backing binding live through policy checks and backend completion.
    ///
    /// This protects the bindings and cover slots, not the caller's logical
    /// root or ancestor search permissions. It does not replace the walker's
    /// checks or the caller's permission boundary.
    pub fn with_observed_start(
        mut self,
        start: TerminalStart<'a>,
        edges: &'a [TerminalAncestor<'a>],
    ) -> Self {
        self.ancestors = Some(AncestorChain {
            start: AncestorStart::Selected(start),
            evidence: AncestorEvidence::Direct(edges),
        });
        self
    }

    /// Uses an empty or ordinary downward chain from the covered backing
    /// directory, entirely on its original mount. Admission protects the
    /// recorded cover against move or detach, but never selects its root.
    /// This does not replace boundary or outer search checks in the walker.
    pub fn with_observed_covered_start(
        mut self,
        start: &'a TerminalCoveredStart<'a>,
        edges: &'a [TerminalAncestor<'a>],
    ) -> Self {
        self.ancestors = Some(AncestorChain {
            start: AncestorStart::Covered(start),
            evidence: AncestorEvidence::Direct(edges),
        });
        self
    }

    /// Binds the terminal to one request from its selected start. The VFS
    /// checks links, logical-root steps, and both directions of observed
    /// descents in order. An ascent either reverses a recorded crossing or
    /// retains its actual native anchor binding from an allowed held start.
    /// Traversed edges stay reserved even when the terminal is on another
    /// mount. This does not replace the walker's boundary, mount, search, or
    /// resolver checks.
    pub fn with_path_steps(
        mut self,
        scope: &'a TerminalPathScope<'a>,
        steps: &'a [TerminalPathStep<'a>],
    ) -> Self {
        self.ancestors = Some(AncestorChain {
            start: scope.start.clone(),
            evidence: AncestorEvidence::Relative { scope, steps },
        });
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
        let reserved = self.reserve_and_pin(expected)?;
        policy
            .check_access(self.parent, NodePermission::from_bits_truncate(0o1))
            .map_err(TerminalSlotError::Rejected)?;
        Ok(reserved.pin)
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
        let reserved = self.reserve_and_pin(self.parent)?;
        policy
            .check_access(self.parent, NodePermission::from_bits_truncate(0o3))
            .map_err(TerminalSlotError::Rejected)?;
        let installed = reserved.slot.create_regular(self.parent, attr)?;
        installed.status.map_err(TerminalSlotError::Committed)?;
        Ok(PinnedLocation {
            location: self.parent.wrap(installed.entry),
            _mount_use: reserved.pin._mount_use,
        })
    }

    fn reserve_and_pin(
        &self,
        location: &Location,
    ) -> Result<ReservedTerminal<'_>, TerminalSlotError> {
        let chain = self.ancestors.as_ref();
        let trace = match chain {
            Some(chain) => self.check_ancestor_chain(chain)?,
            None => TerminalPathTrace::default(),
        };
        let bindings = &trace.bindings;
        let crosses_mount =
            !trace.ascents.is_empty() || bindings.iter().any(|binding| binding.crossing.is_some());
        let is_terminal = |parent: &Location, name: ValidatedName<'_>| {
            parent.entry().ptr_eq(self.parent.entry()) && name.as_str() == self.name.as_str()
        };
        // A repeated terminal binding is checked in order like every other
        // step, but is reserved only once, by the terminal reservation.
        for binding in bindings {
            let (parent, name, child) = binding.slot;
            if is_terminal(parent, name)
                && !self
                    .expected
                    .is_some_and(|expected| expected.entry().ptr_eq(child.entry()))
            {
                return Err(TerminalSlotError::Reobserve);
            }
        }
        let selected_start = match chain.map(|chain| &chain.start) {
            Some(AncestorStart::Selected(start)) if !start.pinned.is_root_of_mount() => {
                Some((start.pinned, &start.binding))
            }
            Some(AncestorStart::Covered(start)) => Some((start.pinned, &start.binding)),
            _ => None,
        };
        let selected_cover = match selected_start {
            Some((start, binding)) if crosses_mount || binding.native().is_some() => {
                Some((start, binding, binding.cover(start)?))
            }
            _ => None,
        };
        if !Arc::ptr_eq(location.mountpoint(), self.parent.mountpoint()) {
            return Err(TerminalSlotError::Unsupported);
        }
        // Retain the actual walk's relations before any backend registration.
        // Covered starts/crossings are not reinterpreted as uncovered roles.
        let (pin, relations) = self.pin_visible(
            location,
            &trace,
            selected_cover.as_ref().map(|(_, _, cover)| cover),
        )?;
        let relations = Arc::new(relations);
        let mut native_names = super::NativeNameLeases::new();
        let native_start = match selected_start.and_then(|(_, binding)| binding.native()) {
            Some(observed) => Some(native_names.reserve_terminal(observed, &relations)?),
            None => None,
        };
        let mut ancestors = Vec::new();
        let mut legacy = Vec::new();
        for binding in bindings {
            let (parent, name, child) = binding.slot;
            if is_terminal(parent, name) {
                continue;
            }
            if let Some(observed) = parent.observe_native_name(name.as_str(), Some(child))? {
                let native = native_names.reserve_terminal(&observed, &relations)?;
                ancestors.push(
                    parent
                        .entry()
                        .as_dir()
                        .map_err(TerminalSlotError::Rejected)?
                        .reserve_native_slot(name, native)?,
                );
            } else {
                legacy.push((parent.entry(), name, child.entry()));
            }
        }
        ancestors.extend(crate::DirNode::reserve_path_slots(legacy.into_iter())?);
        let slot = self.reserve(&mut native_names, &relations)?;
        if let Some((start, binding, cover)) = selected_cover
            && binding.cover(start)? != cover
        {
            return Err(TerminalSlotError::Reobserve);
        }
        Ok(ReservedTerminal {
            _relations: relations,
            pin,
            slot,
            _ancestors: ancestors,
            _start: native_start,
        })
    }

    fn check_ancestor_chain<'b>(
        &self,
        chain: &'b AncestorChain<'_>,
    ) -> Result<TerminalPathTrace<'b>, TerminalSlotError> {
        let mount = self.parent.mountpoint();
        let start = chain.start.location();
        let eligible = match &chain.start {
            AncestorStart::MountRoot(start) | AncestorStart::NamespaceRoot(start) => {
                start.is_root_of_mount()
            }
            AncestorStart::Selected(start) => core::ptr::eq(self.namespace, start.namespace),
            AncestorStart::Covered(start) => core::ptr::eq(self.namespace, start.namespace),
        };
        if !eligible || !Arc::ptr_eq(mount.domain(), start.mountpoint().domain()) {
            return Err(TerminalSlotError::Unsupported);
        }
        match chain.evidence {
            AncestorEvidence::Direct(edges) => {
                if !Arc::ptr_eq(mount, start.mountpoint()) {
                    return Err(TerminalSlotError::Unsupported);
                }
                Ok(TerminalPathTrace {
                    bindings: self.check_direct_chain(start, edges)?,
                    ascents: Vec::new(),
                })
            }
            AncestorEvidence::Relative { scope, steps } => {
                if !core::ptr::eq(self.namespace, scope.namespace) {
                    return Err(TerminalSlotError::Unsupported);
                }
                scope.check_steps(steps, self.parent, self.name)
            }
        }
    }

    fn check_direct_chain<'b>(
        &self,
        start: &Location,
        edges: &'b [TerminalAncestor<'_>],
    ) -> Result<Vec<TerminalPathBinding<'b>>, TerminalSlotError> {
        let mount = self.parent.mountpoint();
        let filesystem = start.entry().filesystem();
        let mut previous = start;
        let mut seen = HashSet::new();
        let mut bindings = Vec::with_capacity(edges.len());
        seen.insert(start.entry().id());
        for edge in edges {
            let (parent, name, child) = edge.slot();
            if !Arc::ptr_eq(mount, child.mountpoint())
                || !core::ptr::addr_eq(filesystem, child.entry().filesystem())
            {
                return Err(TerminalSlotError::Unsupported);
            }
            if !parent.ptr_eq(previous) || !seen.insert(child.entry().id()) {
                return Err(TerminalSlotError::Reobserve);
            }
            previous = child;
            bindings.push(TerminalPathBinding::plain((parent, name, child)));
        }
        if !previous.ptr_eq(self.parent) {
            return Err(TerminalSlotError::Reobserve);
        }
        Ok(bindings)
    }

    fn reserve(
        &self,
        native_names: &mut super::NativeNameLeases,
        relations: &Arc<TerminalRelations>,
    ) -> Result<SlotReservation<'_>, TerminalSlotError> {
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
        if let Some(observed) = self
            .parent
            .observe_native_name(self.name.as_str(), self.expected)?
        {
            return self
                .parent
                .entry()
                .as_dir()
                .map_err(TerminalSlotError::Rejected)?
                .reserve_native_slot(
                    self.name,
                    native_names.reserve_terminal(&observed, relations)?,
                );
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
        trace: &TerminalPathTrace<'_>,
        selected_cover: Option<&TerminalStartCover>,
    ) -> Result<(PinnedLocation, TerminalRelations), TerminalSlotError> {
        let mount = location.mountpoint();
        let start = match self.ancestors.as_ref().map(|chain| &chain.start) {
            Some(AncestorStart::NamespaceRoot(start)) => {
                Some(TerminalStartRelation::NamespaceRoot(start.mountpoint()))
            }
            Some(AncestorStart::Selected(start)) if start.pinned.is_root_of_mount() => Some(
                TerminalStartRelation::SelectedMountRoot(start.pinned.mountpoint()),
            ),
            Some(AncestorStart::Selected(start)) => {
                // A reserved child slot holds the binding now. Use the
                // selected object's current alias, not its spelling at walk
                // start; the primary cover key is the same dentry identity.
                Some(TerminalStartRelation::Uncovered(
                    start.pinned.mountpoint(),
                    match selected_cover {
                        Some(cover) => cover.clone(),
                        None => start.binding.cover(start.pinned)?,
                    },
                ))
            }
            Some(AncestorStart::Covered(start)) => {
                // In a cross-mount walk the alias is sampled before the
                // topology reservation and checked again after name gates.
                // Otherwise the terminal name reservation already holds it.
                let slot = match selected_cover {
                    Some(cover) => cover.clone(),
                    None => start.binding.cover(start.pinned)?,
                };
                if !start.cover.matches_slot(&slot) {
                    return Err(TerminalSlotError::Reobserve);
                }
                Some(TerminalStartRelation::Covered(
                    start.pinned.location(),
                    &start.cover,
                ))
            }
            _ => None,
        };
        let relations;
        let pin;
        let mut topology = TopologyUpdate::new(mount.domain());
        relations = TerminalRelations::acquire_locked(
            self.namespace,
            self.parent,
            self.name.as_str(),
            self.expected,
            trace,
            start,
            &mut topology,
        )?;
        pin = PinnedLocation::new_locked(location.clone()).map_err(TerminalSlotError::Rejected)?;
        drop(topology);
        Ok((pin, relations))
    }
}
