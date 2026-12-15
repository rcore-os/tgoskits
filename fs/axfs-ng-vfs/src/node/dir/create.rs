//! Effect-preserving regular-create publication and legacy conversions.

use alloc::borrow::ToOwned;

use super::{DirNode, InstalledEntry};
use crate::{CreateAttr, CreateSpec, DirEntry, VfsError, VfsResult, path::ValidatedName};

#[derive(Debug, PartialEq, Eq)]
pub(super) enum CreateError {
    Rejected(VfsError),
    Committed(VfsError),
    Indeterminate(VfsError),
}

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

    fn into_create_result(self) -> Result<InstalledEntry, CreateError> {
        match self {
            Self::Installed(installed) => Ok(installed),
            Self::NotInstalled(error) | Self::RolledBack(error) => {
                Err(CreateError::Rejected(error))
            }
            Self::InstalledWithoutEntry(error) => Err(CreateError::Committed(error)),
            Self::Indeterminate(error) => Err(CreateError::Indeterminate(error)),
        }
    }
}

impl DirNode {
    pub(super) fn create_classified(
        &self,
        name: ValidatedName<'_>,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
    ) -> Result<InstalledEntry, CreateError> {
        let names = self.lock_names();
        self.check_mutation_slot(name.as_str())
            .map_err(CreateError::Rejected)?;
        let (installed, retired) = self.create_committed(name, spec, attr);
        drop(names);
        drop(retired);
        installed
    }

    pub(super) fn create_error(error: CreateError) -> VfsError {
        match error {
            CreateError::Rejected(error)
            | CreateError::Committed(error)
            | CreateError::Indeterminate(error) => error,
        }
    }

    fn create_committed(
        &self,
        name: ValidatedName<'_>,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
    ) -> (Result<InstalledEntry, CreateError>, Option<DirEntry>) {
        let installed = self
            .ops
            .mut_ops()
            .map_err(CreateError::Rejected)
            .and_then(|ops| {
                if matches!(spec, CreateSpec::Regular) {
                    ops.create_regular_with_outcome(name, attr)
                        .into_create_result()
                } else {
                    ops.create_with_outcome(name, spec, attr)
                        .map_err(CreateError::Rejected)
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
    fn invalidate_create_error(&self, name: &str, error: &CreateError) -> Option<DirEntry> {
        if matches!(
            error,
            CreateError::Committed(_) | CreateError::Indeterminate(_)
        ) {
            self.remove_cache_after_mutation(name)
        } else {
            self.invalidate_missing_entries();
            None
        }
    }
}
