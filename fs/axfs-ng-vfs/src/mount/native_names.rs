//! Owner-bound missing-name admission, independent of a VFS cache lock.

use alloc::{boxed::Box, string::String, sync::Arc};

use super::{
    Location, MountNamespace, PinnedLocation, TerminalSlotError, TopologyUpdate,
    admission::TerminalRelations, terminal::TerminalPathTrace,
};
use crate::{CreateAttr, InstalledEntry, VfsError, path::ValidatedName};

/// A backend observation of one missing name in its actual native owner.
/// Implementations retain the owner and revalidate absence when reserving.
/// No authorization or mutation may run while producing this observation.
pub trait NativeMissingObservationOps: Send {
    fn reserve(self: Box<Self>) -> Result<Box<dyn NativeMissingLeaseOps>, TerminalSlotError>;
}

/// A logical native claim, not a lock guard. Every native namespace writer,
/// including aliases, must arbitrate the claimed slot through the same owner.
/// Readers observe committed state. Drop only unregisters the claim.
/// Rejected means no installation; Committed is terminal even on completion
/// failure. Implementations must never return Unsupported after mutation.
pub trait NativeMissingLeaseOps: Send + Sync {
    fn create_regular(&self, attr: CreateAttr) -> Result<InstalledEntry, TerminalSlotError>;
}

/// An observation bound to the exact selected location and spelling.
pub struct NativeMissingObservation {
    parent: Location,
    name: String,
    namespace: Arc<MountNamespace>,
    backend: Box<dyn NativeMissingObservationOps>,
}

/// Keeps the actual mount relations and the native owner's logical claim.
/// It exposes neither a directory lock nor an arbitrary cache reservation.
pub struct NativeMissingLease {
    parent: Location,
    name: String,
    _relations: TerminalRelations,
    _pin: PinnedLocation,
    backend: Box<dyn NativeMissingLeaseOps>,
    cache_claimed: bool,
}

impl Location {
    /// Observes a missing native slot without resolving another path. None
    /// means the backend has no owner protocol; no policy or mutation ran.
    pub fn observe_native_missing(
        &self,
        name: &str,
    ) -> Result<Option<NativeMissingObservation>, TerminalSlotError> {
        let name = ValidatedName::parse(name).map_err(TerminalSlotError::Rejected)?;
        let backend = self
            .entry()
            .as_dir()
            .map_err(TerminalSlotError::Rejected)?
            .inner()
            .observe_native_missing(name)?;
        Ok(backend.map(|backend| NativeMissingObservation {
            parent: self.clone(),
            name: name.as_str().into(),
            namespace: MountNamespace::from_location(self),
            backend,
        }))
    }
}

impl NativeMissingObservation {
    /// Revalidates with the owner, then reserves actual physical relations.
    /// Backend registration and all I/O happen outside the topology lock.
    pub fn reserve(self) -> Result<NativeMissingLease, TerminalSlotError> {
        if !self.parent.entry().is_linked() {
            return Err(TerminalSlotError::Reobserve);
        }
        let backend = self.backend.reserve()?;
        let relations;
        let pin;
        let mut topology = TopologyUpdate::new(self.parent.mountpoint().domain());
        relations = TerminalRelations::acquire_locked(
            &self.namespace,
            &self.parent,
            &self.name,
            None,
            &TerminalPathTrace::default(),
            None,
            &mut topology,
        )?;
        pin =
            PinnedLocation::new_locked(self.parent.clone()).map_err(TerminalSlotError::Rejected)?;
        drop(topology);
        let mut lease = NativeMissingLease {
            parent: self.parent,
            name: self.name,
            _relations: relations,
            _pin: pin,
            backend,
            cache_claimed: false,
        };
        // Cache-only mount recovery is also a namespace writer. Register in
        // its existing arbitration protocol after releasing topology, without
        // performing another backend lookup or holding a gate across I/O.
        lease.cache_claimed = lease
            .parent
            .entry()
            .as_dir()
            .map_err(TerminalSlotError::Rejected)?
            .reserve_native_missing_cache(&lease.name)?;
        Ok(lease)
    }
}

impl Drop for NativeMissingLease {
    fn drop(&mut self) {
        if self.cache_claimed {
            self.parent
                .entry()
                .as_dir()
                .expect("reserved native directory")
                .release_native_missing_cache(&self.name);
        }
    }
}

impl NativeMissingLease {
    /// Installs exactly the owner's prepared regular entry. The owner keeps
    /// conflicting writers out through VFS publication; completion errors
    /// preserve the installed identity and must not trigger another create.
    /// The caller remains responsible for its access policy.
    pub fn create_regular(
        &self,
        attr: CreateAttr,
    ) -> Result<(Location, crate::VfsResult<()>), TerminalSlotError> {
        let write = self
            .parent
            .mountpoint()
            .reserve_terminal_write()
            .map_err(TerminalSlotError::Rejected)?;
        let installed = self
            .backend
            .create_regular(attr)
            .map_err(|error| match error {
                TerminalSlotError::Unsupported | TerminalSlotError::Reobserve => {
                    TerminalSlotError::Committed(VfsError::BadState)
                }
                error => error,
            })?;
        if !installed
            .entry
            .is_linked_at(self.parent.entry(), &self.name)
            || installed.entry.node_type() != crate::NodeType::RegularFile
            || !core::ptr::addr_eq(
                installed.entry.filesystem(),
                self.parent.entry().filesystem(),
            )
        {
            return Err(TerminalSlotError::Committed(VfsError::BadState));
        }
        let retired = self
            .parent
            .entry()
            .as_dir()
            .map_err(TerminalSlotError::Committed)?
            .publish_native_entry(&self.name, installed.entry.clone());
        drop(write);
        drop(retired);
        Ok((self.parent.wrap(installed.entry), installed.status))
    }
}
