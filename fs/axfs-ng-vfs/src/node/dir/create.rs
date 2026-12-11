//! Effect-preserving regular-create publication and legacy conversions.

use alloc::borrow::ToOwned;

use super::{DirNode, InstalledEntry};
use crate::{
    CreateAttr, CreateSpec, DirEntry, TerminalSlotError, VfsError, VfsResult, path::ValidatedName,
};

/// Namespace evidence for one regular create, separate from completion.
/// Only the owner may report absence or successful restoration. Unknown
/// effects must never be retried or used to publish an inferred entry.
#[derive(Debug)]
#[must_use]
pub enum CreateOutcome {
    NotInstalled(VfsError),
    RolledBack(VfsError),
    Installed(InstalledEntry),
    InstalledWithoutEntry(VfsError),
    Indeterminate(VfsError),
}

impl CreateOutcome {
    /// Compatibility conversion only. Consumers must publish/invalidate their
    /// exact-name cache before discarding the effect through this boundary.
    pub fn into_legacy_result(self) -> VfsResult<InstalledEntry> {
        match self {
            Self::Installed(installed) => Ok(installed),
            Self::NotInstalled(error)
            | Self::RolledBack(error)
            | Self::InstalledWithoutEntry(error)
            | Self::Indeterminate(error) => Err(error),
        }
    }

    pub(crate) fn into_terminal_result(self) -> Result<InstalledEntry, TerminalSlotError> {
        match self {
            Self::Installed(installed) => Ok(installed),
            Self::NotInstalled(error) | Self::RolledBack(error) => {
                Err(TerminalSlotError::Rejected(error))
            }
            Self::InstalledWithoutEntry(error) => Err(TerminalSlotError::Committed(error)),
            Self::Indeterminate(error) => Err(TerminalSlotError::Indeterminate(error)),
        }
    }
}

impl DirNode {
    pub(super) fn create_classified(
        &self,
        name: ValidatedName<'_>,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
    ) -> Result<InstalledEntry, TerminalSlotError> {
        let names = self.lock_names();
        self.check_mutation_slot(name.as_str())
            .map_err(TerminalSlotError::Rejected)?;
        let (installed, retired) = self.create_committed(name, spec, attr);
        drop(names);
        drop(retired);
        installed
    }

    pub(super) fn create_error(error: TerminalSlotError) -> VfsError {
        match error {
            TerminalSlotError::Rejected(error)
            | TerminalSlotError::Committed(error)
            | TerminalSlotError::Indeterminate(error) => error,
            TerminalSlotError::Unsupported => VfsError::OperationNotSupported,
            TerminalSlotError::Reobserve => VfsError::WouldBlock,
        }
    }

    pub(super) fn create_committed(
        &self,
        name: ValidatedName<'_>,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
    ) -> (Result<InstalledEntry, TerminalSlotError>, Option<DirEntry>) {
        let installed = self
            .ops
            .mut_ops()
            .map_err(TerminalSlotError::Rejected)
            .and_then(|ops| {
                if matches!(spec, CreateSpec::Regular) {
                    ops.create_regular_with_outcome(name, attr)
                        .into_terminal_result()
                } else {
                    ops.create_with_outcome(name, spec, attr)
                        .map_err(TerminalSlotError::Rejected)
                }
            });
        let retired = match &installed {
            Ok(installed) => {
                self.install_committed(name.as_str().to_owned(), installed.entry.clone())
            }
            Err(error) => self.invalidate_create_error(name.as_str(), error),
        };
        (installed, retired)
    }

    /// Retire only cache knowledge, never disconnect an object whose removal
    /// was not proved. Return owners for destruction outside namespace gates.
    pub(crate) fn invalidate_create_error(
        &self,
        name: &str,
        error: &TerminalSlotError,
    ) -> Option<DirEntry> {
        if matches!(
            error,
            TerminalSlotError::Committed(_) | TerminalSlotError::Indeterminate(_)
        ) {
            self.remove_cache_after_mutation(name)
        } else {
            self.invalidate_missing_entries();
            None
        }
    }
}
