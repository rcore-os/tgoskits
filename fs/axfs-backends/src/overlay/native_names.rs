//! Borrowed root creation using actual native owner claims.
//!
//! This first slice changes one absent upper name. It does not remove a
//! whiteout, materialize parents, or assume exclusive ownership of a layer.

use axfs_ng_vfs::{
    InstalledEntry, NativeMissingLease, NativeMissingLeaseOps, NativeMissingObservation,
    NativeMissingObservationOps, TerminalSlotError,
};

use super::*;

struct RootClaim {
    fs: Arc<OverlayFs>,
    name: String,
}

impl RootClaim {
    fn acquire(fs: Arc<OverlayFs>, name: String) -> VfsResult<Self> {
        let registered_name = name.clone();
        {
            let mut bindings = fs.root_bindings.lock();
            if bindings.claimed.contains(&name) {
                return Err(VfsError::ResourceBusy);
            }
            bindings.claimed.insert(registered_name);
        }
        Ok(Self { fs, name })
    }
}

impl Drop for RootClaim {
    fn drop(&mut self) {
        let retired = self.fs.root_bindings.lock().claimed.take(&self.name);
        drop(retired);
    }
}

struct BorrowedObservation {
    directory: Arc<OverlayDir>,
    name: String,
    upper: NativeMissingObservation,
    lower: Option<NativeMissingObservation>,
    opaque: NativeMissingObservation,
}

struct BorrowedLease {
    directory: Arc<OverlayDir>,
    name: String,
    _claim: RootClaim,
    upper: NativeMissingLease,
    _lower: Option<NativeMissingLease>,
    _opaque: NativeMissingLease,
}

impl NativeMissingObservationOps for BorrowedObservation {
    fn reserve(self: Box<Self>) -> Result<Box<dyn NativeMissingLeaseOps>, TerminalSlotError> {
        let claim = RootClaim::acquire(self.directory.fs.clone(), self.name.clone())
            .map_err(TerminalSlotError::Rejected)?;
        let upper = self.upper.reserve()?;
        let lower = self
            .lower
            .map(NativeMissingObservation::reserve)
            .transpose()?;
        let opaque = self.opaque.reserve()?;
        Ok(Box::new(BorrowedLease {
            directory: self.directory,
            name: self.name,
            _claim: claim,
            upper,
            _lower: lower,
            _opaque: opaque,
        }))
    }
}

impl NativeMissingLeaseOps for BorrowedLease {
    fn create_regular(&self, attr: CreateAttr) -> Result<InstalledEntry, TerminalSlotError> {
        let (installed, status) = self.upper.create_regular(attr)?;
        self.directory.retire_root(&self.name);

        let upper = self
            .directory
            .existing_upper_dir()
            .ok_or(TerminalSlotError::Committed(VfsError::BadState))?;
        // The exact native object is the only publication witness. Neither
        // completion failure nor a later lookup can select a replacement.
        let entry = self
            .directory
            .build_entry(&self.name, Some((&upper, installed)), None)
            .map_err(TerminalSlotError::Committed)?;
        Ok(InstalledEntry { entry, status })
    }
}

impl OverlayDir {
    pub(super) fn observe_borrowed_missing(
        &self,
        name: &str,
    ) -> Result<Option<Box<dyn NativeMissingObservationOps>>, TerminalSlotError> {
        if self.fs.private.is_some()
            || !self.path.is_empty()
            || !self.fs.share_root
            || self.lower_dirs.len() != 1
            || name == OPAQUE_MARKER_NAME
        {
            return Ok(None);
        }
        let Some(upper) = self.existing_upper_dir() else {
            return Ok(None);
        };
        // These shapes need a replacement/staged-tree protocol, not a bare
        // create. Leave their existing capability boundary unchanged.
        if is_opaque(&upper).map_err(TerminalSlotError::Rejected)?
            || lookup_any_upper(&upper, name)
                .map_err(TerminalSlotError::Rejected)?
                .is_some()
        {
            return Ok(None);
        }
        let Some(upper_observation) = upper.observe_native_missing(name)? else {
            return Ok(None);
        };
        let lower = &self.lower_dirs[0];
        let lower_observation = if lower.ptr_eq(&upper) {
            None
        } else {
            let Some(observed) = lower.observe_native_missing(name)? else {
                return Ok(None);
            };
            Some(observed)
        };
        let Some(opaque) = upper.observe_native_missing(OPAQUE_MARKER_NAME)? else {
            return Ok(None);
        };
        // Work is part of mount configuration, but this absent-name insertion
        // neither prepares nor publishes anything there. Do not freeze it or
        // infer an I/O guarantee from its layer kind.
        let directory = self
            .this
            .as_ref()
            .and_then(WeakDirEntry::upgrade)
            .ok_or(TerminalSlotError::Reobserve)?
            .downcast::<OverlayDir>()
            .map_err(TerminalSlotError::Rejected)?;
        Ok(Some(Box::new(BorrowedObservation {
            directory,
            name: name.into(),
            upper: upper_observation,
            lower: lower_observation,
            opaque,
        })))
    }
}
