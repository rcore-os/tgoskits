//! Owner-bound name admission and operation-local dependency composition.

use alloc::{boxed::Box, string::String, sync::Arc, vec::Vec};

use super::{
    Location, MountNamespace, PinnedLocation, TerminalSlotError, TopologyUpdate,
    admission::TerminalRelations, terminal::TerminalPathTrace,
};
use crate::{CreateAttr, DirEntry, InstalledEntry, VfsError, VfsResult, path::ValidatedName};

mod tree;
pub use tree::{
    NativeDirectoryCopy, NativePreparedTree, NativePreparedTreeOps, NativeTreeEntries,
    NativeTreeInstallation, NativeTreePublication, NativeTreeSpec,
};

/// An opaque canonical directory identity used only for lease deduplication.
/// It is not namespace evidence and grants no reservation or mutation access.
#[derive(Clone, Default)]
pub struct NativeDirectoryIdentity(Arc<()>);

impl NativeDirectoryIdentity {
    pub fn new() -> Self {
        Self::default()
    }

    fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// A pure observation of an exact expected entry, or of a missing name.
/// Reserve must revalidate through the actual owner, including native writers.
pub trait NativeNameObservationOps: Send + Sync {
    /// Pure eligibility only; reserve and publication still revalidate.
    fn supports_tree(&self) -> bool {
        false
    }

    /// Return the same identity only for the same canonical native directory
    /// and exact spelling rules. Composite projections normally return None.
    fn owner(&self) -> Option<NativeDirectoryIdentity> {
        None
    }

    fn reserve(
        &self,
        dependencies: &mut NativeNameLeases,
    ) -> Result<Box<dyn NativeNameLeaseOps>, TerminalSlotError>;
}

/// A logical claim, never a lock guard. Rejected promises no installation;
/// Committed is terminal. Expected-entry claims cannot be used as Missing.
pub trait NativeNameLeaseOps: Send + Sync {
    /// Prepares only unreachable objects; errors cannot publish a root.
    fn prepare_tree(
        &self,
        _spec: NativeTreeSpec,
    ) -> Result<Box<dyn NativePreparedTreeOps>, TerminalSlotError> {
        Err(TerminalSlotError::Rejected(VfsError::OperationNotSupported))
    }

    fn create_regular(&self, _attr: CreateAttr) -> Result<InstalledEntry, TerminalSlotError> {
        Err(TerminalSlotError::Rejected(VfsError::InvalidInput))
    }

    /// Effect-preserving extension; legacy Rejected still promises absence.
    fn create_regular_with_outcome(
        &self,
        attr: CreateAttr,
    ) -> Result<crate::CreateOutcome, TerminalSlotError> {
        self.create_regular(attr)
            .map(crate::CreateOutcome::Installed)
    }

    /// Atomically replaces the exact expected whiteout, if supported.
    fn replace_whiteout(&self, _attr: CreateAttr) -> Result<InstalledEntry, TerminalSlotError> {
        Err(TerminalSlotError::Rejected(VfsError::OperationNotSupported))
    }
}

/// A retained selection bound to the actual parent, spelling and expected
/// dentry. It authorizes nothing until the owner and mount relations reserve.
#[derive(Clone)]
pub struct NativeNameObservation {
    parent: Location,
    name: String,
    expected: Option<Location>,
    namespace: Arc<MountNamespace>,
    backend: Arc<dyn NativeNameObservationOps>,
}

/// Operation-local shared ownership. Repeated roles retain their own mount
/// relations, but reuse the actual owner's name claim and cache registration.
/// No key is reconstructed from an inode number or a historical path.
/// A reserve error aborts admission; discard this set before another request.
#[derive(Default)]
pub struct NativeNameLeases {
    names: Vec<HeldName>,
    caches: Vec<Arc<CacheClaim>>,
}

struct HeldName {
    owner: NativeDirectoryIdentity,
    name: String,
    expected: Option<DirEntry>,
    backend: Arc<dyn NativeNameLeaseOps>,
}

struct CacheClaim {
    parent: DirEntry,
    name: String,
}

impl Drop for CacheClaim {
    fn drop(&mut self) {
        self.parent
            .as_dir()
            .expect("native directory claim")
            .release_native_missing_cache(&self.name);
    }
}

/// Retains the owner's canonical claim, exact selection, physical relations
/// and applicable private cache claim through publication. No locks escape.
pub struct NativeNameLease {
    parent: Location,
    name: String,
    expected: Option<Location>,
    _relations: Arc<TerminalRelations>,
    _pin: PinnedLocation,
    backend: Arc<dyn NativeNameLeaseOps>,
    _cache: Option<Arc<CacheClaim>>,
}

impl NativeNameLeases {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reserve(
        &mut self,
        observation: &NativeNameObservation,
    ) -> Result<NativeNameLease, TerminalSlotError> {
        self.reserve_with_relations(observation, None)
    }

    pub(super) fn reserve_terminal(
        &mut self,
        observation: &NativeNameObservation,
        relations: &Arc<TerminalRelations>,
    ) -> Result<NativeNameLease, TerminalSlotError> {
        if !relations.protects_name(
            &observation.parent,
            &observation.name,
            observation.expected.as_ref(),
        ) {
            return Err(TerminalSlotError::Unsupported);
        }
        self.reserve_with_relations(observation, Some(relations))
    }

    fn reserve_with_relations(
        &mut self,
        observation: &NativeNameObservation,
        protected: Option<&Arc<TerminalRelations>>,
    ) -> Result<NativeNameLease, TerminalSlotError> {
        let owner = observation.backend.owner();
        let held = owner.as_ref().and_then(|owner| {
            self.names
                .iter()
                .find(|held| held.owner.ptr_eq(owner) && held.name == observation.name)
        });
        let backend = if let Some(held) = held {
            let matches = match (&held.expected, &observation.expected) {
                (None, None) => true,
                (Some(a), Some(b)) => a.ptr_eq(b.entry()),
                _ => false,
            };
            if !matches {
                return Err(TerminalSlotError::Reobserve);
            }
            held.backend.clone()
        } else {
            let backend: Arc<dyn NativeNameLeaseOps> =
                Arc::from(observation.backend.reserve(self)?);
            if let Some(owner) = owner {
                self.names.push(HeldName {
                    owner,
                    name: observation.name.clone(),
                    expected: observation
                        .expected
                        .as_ref()
                        .map(|entry| entry.entry().clone()),
                    backend: backend.clone(),
                });
            }
            backend
        };
        let relations;
        let pin;
        let mut topology = TopologyUpdate::new(observation.parent.mountpoint().domain());
        relations = if let Some(protected) = protected {
            protected.clone()
        } else {
            Arc::new(TerminalRelations::acquire_locked(
                &observation.namespace,
                &observation.parent,
                &observation.name,
                observation.expected.as_ref(),
                &TerminalPathTrace::default(),
                None,
                &mut topology,
            )?)
        };
        pin = PinnedLocation::new_locked(observation.parent.clone())
            .map_err(TerminalSlotError::Rejected)?;
        drop(topology);
        let cached = self.caches.iter().find(|claim| {
            claim.parent.ptr_eq(observation.parent.entry()) && claim.name == observation.name
        });
        let cache = if let Some(cached) = cached {
            Some(cached.clone())
        } else if observation
            .parent
            .entry()
            .as_dir()
            .map_err(TerminalSlotError::Rejected)?
            .reserve_native_missing_cache(&observation.name)?
        {
            let cache = Arc::new(CacheClaim {
                parent: observation.parent.entry().clone(),
                name: observation.name.clone(),
            });
            self.caches.push(cache.clone());
            Some(cache)
        } else {
            None
        };
        if !observation.parent.entry().is_linked()
            || observation.expected.as_ref().is_some_and(|entry| {
                !entry
                    .entry()
                    .is_linked_at(observation.parent.entry(), &observation.name)
            })
        {
            return Err(TerminalSlotError::Reobserve);
        }
        Ok(NativeNameLease {
            parent: observation.parent.clone(),
            name: observation.name.clone(),
            expected: observation.expected.clone(),
            _relations: relations,
            _pin: pin,
            backend,
            _cache: cache,
        })
    }
}

impl Location {
    /// Observes the supplied selection, without another path or name lookup.
    /// None is capability absence; it does not authorize a legacy mutation.
    pub fn observe_native_name(
        &self,
        name: &str,
        expected: Option<&Location>,
    ) -> Result<Option<NativeNameObservation>, TerminalSlotError> {
        let name = ValidatedName::parse(name).map_err(TerminalSlotError::Rejected)?;
        if expected.is_some_and(|entry| !Arc::ptr_eq(entry.mountpoint(), self.mountpoint())) {
            return Err(TerminalSlotError::Unsupported);
        }
        let backend = self
            .entry()
            .as_dir()
            .map_err(TerminalSlotError::Rejected)?
            .inner()
            .observe_native_name(name, expected.map(Location::entry))?;
        if backend.is_some()
            && expected
                .is_some_and(|entry| !entry.entry().is_linked_at(self.entry(), name.as_str()))
        {
            return Err(TerminalSlotError::Reobserve);
        }
        Ok(backend.map(|backend| NativeNameObservation {
            parent: self.clone(),
            name: name.as_str().into(),
            expected: expected.cloned(),
            namespace: MountNamespace::from_location(self),
            backend: Arc::from(backend),
        }))
    }

    pub fn observe_native_missing(
        &self,
        name: &str,
    ) -> Result<Option<NativeNameObservation>, TerminalSlotError> {
        self.observe_native_name(name, None)
    }

    pub(crate) fn has_admissible_binding(&self, parent: &Location, name: &str) -> VfsResult<bool> {
        if self.entry().is_ordered_backing_at(parent.entry(), name) {
            return Ok(true);
        }
        match parent.observe_native_name(name, Some(self)) {
            Ok(observation) => Ok(observation.is_some()),
            Err(TerminalSlotError::Unsupported) => Ok(false),
            Err(TerminalSlotError::Reobserve) => Err(VfsError::WouldBlock),
            Err(
                TerminalSlotError::Rejected(error)
                | TerminalSlotError::Committed(error)
                | TerminalSlotError::Indeterminate(error),
            ) => Err(error),
        }
    }
}

impl NativeNameObservation {
    /// Pure identity check usable under topology. No provider call or lookup.
    pub(super) fn held_cover(
        &self,
        start: &Location,
        position: &crate::DentryPosition,
    ) -> Result<super::admission::TerminalStartCover, TerminalSlotError> {
        let crate::DentryPosition::Linked { parent, name } = position else {
            return Err(TerminalSlotError::Reobserve);
        };
        if !start.is_dir()
            || !self
                .expected
                .as_ref()
                .is_some_and(|expected| expected.ptr_eq(start))
            || !self.parent.entry().ptr_eq(parent)
            || self.name != name.as_ref()
        {
            return Err(TerminalSlotError::Reobserve);
        }
        // Derive the actual mount key from this same retained position and
        // the entry's immutable binding kind. A borrowed projection is not
        // an ordered dentry merely because its native owner can reserve it.
        let key = if start.entry().has_ordered_backing_binding() {
            super::ReferenceKey::Entry(start.entry().id())
        } else {
            super::ReferenceKey::LegacySlot(Some(parent.id()), name.clone())
        };
        Ok(super::admission::TerminalStartCover::Native {
            entry: start.entry().id(),
            directory: parent.id(),
            name: name.clone(),
            key,
        })
    }

    pub fn supports_tree(&self) -> bool {
        self.backend.supports_tree()
    }

    pub fn reserve(&self) -> Result<NativeNameLease, TerminalSlotError> {
        NativeNameLeases::new().reserve(self)
    }
}

impl NativeNameLease {
    pub fn create_regular(
        &self,
        attr: CreateAttr,
    ) -> Result<(Location, VfsResult<()>), TerminalSlotError> {
        if self.expected.is_some() {
            return Err(TerminalSlotError::Rejected(VfsError::InvalidInput));
        }
        self.install(attr, false)
    }

    pub fn replace_whiteout(
        &self,
        attr: CreateAttr,
    ) -> Result<(Location, VfsResult<()>), TerminalSlotError> {
        if self.expected.is_none() {
            return Err(TerminalSlotError::Rejected(VfsError::InvalidInput));
        }
        self.install(attr, true)
    }

    fn install(
        &self,
        attr: CreateAttr,
        replace: bool,
    ) -> Result<(Location, VfsResult<()>), TerminalSlotError> {
        let change = self
            .expected
            .as_ref()
            .map(|entry| entry.entry().begin_name_change())
            .transpose()
            .map_err(TerminalSlotError::Rejected)?;
        let write = self
            .parent
            .mountpoint()
            .reserve_terminal_write()
            .map_err(TerminalSlotError::Rejected)?;
        let installed = if replace {
            self.backend
                .replace_whiteout(attr)
                .map(crate::CreateOutcome::Installed)
        } else {
            self.backend.create_regular_with_outcome(attr)
        }
        .map_err(|error| match error {
            TerminalSlotError::Unsupported | TerminalSlotError::Reobserve => {
                TerminalSlotError::Indeterminate(VfsError::BadState)
            }
            error => error,
        })
        .and_then(crate::CreateOutcome::into_terminal_result);
        let installed = match installed {
            Ok(installed) => installed,
            Err(error) => {
                let retired = self
                    .parent
                    .entry()
                    .as_dir()
                    .map_err(TerminalSlotError::Rejected)?
                    .invalidate_create_error(&self.name, &error);
                drop(write);
                drop(change);
                drop(retired);
                return Err(error);
            }
        };
        if !installed
            .entry
            .is_linked_at(self.parent.entry(), &self.name)
            || installed.entry.node_type() != crate::NodeType::RegularFile
            || !core::ptr::addr_eq(
                installed.entry.filesystem(),
                self.parent.entry().filesystem(),
            )
        {
            let error = TerminalSlotError::Committed(VfsError::BadState);
            let retired = self
                .parent
                .entry()
                .as_dir()
                .map_err(TerminalSlotError::Committed)?
                .invalidate_create_error(&self.name, &error);
            drop(write);
            drop(change);
            drop(retired);
            return Err(error);
        }
        let retired = self
            .parent
            .entry()
            .as_dir()
            .map_err(TerminalSlotError::Committed)?
            .publish_native_entry(
                &self.name,
                installed.entry.clone(),
                self.expected.as_ref().map(Location::entry),
            );
        drop(write);
        drop(change);
        drop(retired);
        Ok((self.parent.wrap(installed.entry), installed.status))
    }
}
