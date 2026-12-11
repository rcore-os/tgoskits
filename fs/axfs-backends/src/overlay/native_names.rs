//! Retained selection evidence and native publication for borrowed overlays.

use alloc::borrow::ToOwned;

use axfs_ng_vfs::{
    InstalledEntry, NativeNameLease, NativeNameLeaseOps, NativeNameLeases, NativeNameObservation,
    NativeNameObservationOps, TerminalSlotError,
};

use super::*;
mod staged;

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

/// Captures the real decisions of one lookup. The walk reserves every
/// selected ancestor separately; a historical path is never replayed here.
pub(super) struct Selection {
    parent: DirEntry,
    name: String,
    decisions: Vec<NativeNameObservation>,
    gap: Option<Arc<staged::UpperGap>>,
}

impl Selection {
    fn reserve(
        &self,
        names: &mut NativeNameLeases,
    ) -> Result<Vec<NativeNameLease>, TerminalSlotError> {
        let mut leases = Vec::new();
        for decision in &self.decisions {
            leases.push(names.reserve(decision)?);
        }
        Ok(leases)
    }
}

struct SelectedObservation(Arc<Selection>);
struct SelectedLease {
    _decisions: Vec<NativeNameLease>,
}
impl NativeNameLeaseOps for SelectedLease {}

impl NativeNameObservationOps for SelectedObservation {
    fn reserve(
        &self,
        names: &mut NativeNameLeases,
    ) -> Result<Box<dyn NativeNameLeaseOps>, TerminalSlotError> {
        Ok(Box::new(SelectedLease {
            _decisions: self.0.reserve(names)?,
        }))
    }
}

struct BorrowedObservation {
    directory: Arc<OverlayDir>,
    name: String,
    upper: NativeNameObservation,
    upper_parent: Location,
    replace: bool,
    decisions: Vec<NativeNameObservation>,
}

struct BorrowedLease {
    directory: Arc<OverlayDir>,
    name: String,
    _claim: Option<RootClaim>,
    upper: NativeNameLease,
    upper_parent: Location,
    replace: bool,
    _decisions: Vec<NativeNameLease>,
}

impl NativeNameObservationOps for BorrowedObservation {
    fn reserve(
        &self,
        names: &mut NativeNameLeases,
    ) -> Result<Box<dyn NativeNameLeaseOps>, TerminalSlotError> {
        let claim = if self.directory.root_name(&self.name).is_some() {
            Some(
                RootClaim::acquire(self.directory.fs.clone(), self.name.clone())
                    .map_err(TerminalSlotError::Rejected)?,
            )
        } else {
            None
        };
        let mut decisions = match &self.directory.selection {
            Some(selection) => selection.reserve(names)?,
            None => Vec::new(),
        };
        let upper = names.reserve(&self.upper)?;
        for decision in &self.decisions {
            decisions.push(names.reserve(decision)?);
        }
        Ok(Box::new(BorrowedLease {
            directory: self.directory.clone(),
            name: self.name.clone(),
            _claim: claim,
            upper,
            upper_parent: self.upper_parent.clone(),
            replace: self.replace,
            _decisions: decisions,
        }))
    }
}

impl NativeNameLeaseOps for BorrowedLease {
    fn create_regular(&self, attr: CreateAttr) -> Result<InstalledEntry, TerminalSlotError> {
        let (installed, status) = if self.replace {
            self.upper.replace_whiteout(attr)?
        } else {
            self.upper.create_regular(attr)?
        };
        self.directory.retire_root(&self.name);
        let upper = &self.upper_parent;
        let entry = self
            .directory
            .build_entry(&self.name, Some((upper, installed)), None)
            .map_err(TerminalSlotError::Committed)?;
        Ok(InstalledEntry { entry, status })
    }
}

fn rejected(error: TerminalSlotError) -> VfsError {
    match error {
        TerminalSlotError::Unsupported => VfsError::OperationNotSupported,
        TerminalSlotError::Reobserve => VfsError::WouldBlock,
        TerminalSlotError::Rejected(error)
        | TerminalSlotError::Committed(error)
        | TerminalSlotError::Indeterminate(error) => error,
    }
}

fn lookup_optional(parent: &Location, name: &str) -> VfsResult<Option<Location>> {
    match parent.lookup_no_follow(name) {
        Ok(entry) => Ok(Some(entry)),
        Err(VfsError::NotFound) => Ok(None),
        Err(error) => Err(error),
    }
}

fn decision(
    decisions: &mut Option<Vec<NativeNameObservation>>,
    parent: &Location,
    name: &str,
    expected: Option<&Location>,
) -> VfsResult<()> {
    if decisions.is_none() {
        return Ok(());
    }
    match parent.observe_native_name(name, expected) {
        Ok(Some(observation)) => decisions
            .as_mut()
            .expect("present decisions")
            .push(observation),
        Ok(None) | Err(TerminalSlotError::Unsupported) => *decisions = None,
        Err(error) => return Err(rejected(error)),
    }
    Ok(())
}

impl OverlayDir {
    pub(super) fn observed_upper_dir(&self) -> VfsResult<Option<Location>> {
        if let Some(upper) = self.existing_upper_dir() {
            return Ok(Some(upper));
        }
        match self
            .selection
            .as_ref()
            .and_then(|selection| selection.gap.as_ref())
        {
            Some(gap) => gap.current_upper(),
            None => Ok(None),
        }
    }

    /// The normal lookup result is built once from the objects selected here.
    /// Lack of proof keeps that same dynamic result; it never repeats lookup.
    pub(super) fn lookup_selected(&self, name: &str) -> VfsResult<DirEntry> {
        if name == OPAQUE_MARKER_NAME {
            return Err(VfsError::NotFound);
        }
        let mut decisions = Some(Vec::new());
        if !self.path.is_empty() && self.selection.is_none() {
            decisions = None;
        }
        let upper_parent = self.observed_upper_dir()?;
        let upper = match &upper_parent {
            Some(parent) => {
                let upper = lookup_optional(parent, name)?;
                decision(&mut decisions, parent, name, upper.as_ref())?;
                upper
            }
            None => None,
        };
        if let Some(upper) = &upper
            && is_whiteout(upper)?
        {
            return Err(VfsError::NotFound);
        }
        // An upper non-directory wins independently of every lower decision.
        if upper.as_ref().is_some_and(|entry| !entry.is_dir()) {
            let proof = self.selection_from(name, decisions, None);
            return self.build_entry_selected(
                name,
                upper_parent.as_ref().zip(upper),
                None,
                Some(Vec::new()),
                proof,
            );
        }
        let opaque = match &upper_parent {
            Some(parent) => {
                match lookup_optional(parent, OPAQUE_MARKER_NAME) {
                    Ok(marker) => {
                        decision(&mut decisions, parent, OPAQUE_MARKER_NAME, marker.as_ref())?;
                        marker.is_some()
                    }
                    Err(_) if upper.is_some() => {
                        // Preserve the legacy upper-directory result, without
                        // claiming evidence for the uncertain lower decision.
                        decisions = None;
                        false
                    }
                    Err(error) => return Err(error),
                }
            }
            None => false,
        };
        let lower = if opaque {
            None
        } else if let Some(parent) = self.lower_dirs.first() {
            match lookup_optional(parent, name) {
                Ok(lower) => {
                    decision(&mut decisions, parent, name, lower.as_ref())?;
                    lower
                }
                Err(_) if upper.is_some() => {
                    decisions = None;
                    None
                }
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        let lower = match lower {
            Some(entry) if !is_whiteout(&entry)? => Some(entry),
            _ => None,
        };
        if upper.is_none() && lower.is_none() {
            return Err(VfsError::NotFound);
        }
        let lower_dirs = lower
            .as_ref()
            .filter(|entry| entry.is_dir())
            .cloned()
            .into_iter()
            .collect();
        let gap = if upper.is_none() {
            lower
                .as_ref()
                .filter(|entry| entry.is_dir())
                .and_then(|lower| {
                    staged::UpperGap::selected(
                        self,
                        name,
                        upper_parent.as_ref(),
                        lower,
                        decisions.as_deref()?,
                    )
                })
        } else {
            None
        };
        let proof = self.selection_from(name, decisions, gap);
        self.build_entry_selected(
            name,
            upper_parent.as_ref().zip(upper),
            lower,
            Some(lower_dirs),
            proof,
        )
    }

    fn selection_from(
        &self,
        name: &str,
        decisions: Option<Vec<NativeNameObservation>>,
        gap: Option<Arc<staged::UpperGap>>,
    ) -> Option<Arc<Selection>> {
        Some(Arc::new(Selection {
            parent: self.this.as_ref()?.upgrade()?,
            name: name.to_owned(),
            decisions: decisions?,
            gap,
        }))
    }

    pub(super) fn observe_borrowed_name(
        &self,
        name: &str,
        expected: Option<&DirEntry>,
    ) -> Result<Option<Box<dyn NativeNameObservationOps>>, TerminalSlotError> {
        if self.fs.private.is_some() || self.fs.lower_dirs.len() != 1 || name == OPAQUE_MARKER_NAME
        {
            return Ok(None);
        }
        if let Some(expected) = expected {
            let selection = if expected.is_dir() {
                expected
                    .downcast::<OverlayDir>()
                    .map_err(TerminalSlotError::Rejected)?
                    .selection
                    .clone()
            } else {
                let file = expected
                    .downcast::<OverlayFile>()
                    .map_err(TerminalSlotError::Rejected)?;
                // A lower-only regular wrapper can still promote/reselect an
                // upper after a pin. Do not grant strong truncate through it.
                if !matches!(&file.upper, Some(ObservedUpper::Stable(_)))
                    && file.selected_link.is_none()
                {
                    return Ok(None);
                }
                file.selection.clone()
            };
            let Some(selection) = selection else {
                return Ok(None);
            };
            let parent = self
                .this
                .as_ref()
                .and_then(WeakDirEntry::upgrade)
                .ok_or(TerminalSlotError::Reobserve)?;
            if selection.name != name || !selection.parent.ptr_eq(&parent) {
                return Err(TerminalSlotError::Reobserve);
            }
            return Ok(Some(Box::new(SelectedObservation(selection))));
        }
        if !self.path.is_empty() && self.selection.is_none() {
            return Ok(None);
        }
        let Some(upper) = self
            .observed_upper_dir()
            .map_err(TerminalSlotError::Rejected)?
        else {
            return staged::observe(self, name);
        };
        let target = lookup_optional(&upper, name).map_err(TerminalSlotError::Rejected)?;
        let replace = match &target {
            Some(target) if is_whiteout(target).map_err(TerminalSlotError::Rejected)? => true,
            Some(_) => return Err(TerminalSlotError::Reobserve),
            None => false,
        };
        let Some(upper_observation) = upper.observe_native_name(name, target.as_ref())? else {
            return Ok(None);
        };
        let mut decisions = Some(Vec::new());
        if !replace {
            let marker =
                lookup_optional(&upper, OPAQUE_MARKER_NAME).map_err(TerminalSlotError::Rejected)?;
            decision(&mut decisions, &upper, OPAQUE_MARKER_NAME, marker.as_ref())
                .map_err(TerminalSlotError::Rejected)?;
            if marker.is_none()
                && let Some(lower) = self.lower_dirs.first()
            {
                let target = lookup_optional(lower, name).map_err(TerminalSlotError::Rejected)?;
                if let Some(target) = &target
                    && !is_whiteout(target).map_err(TerminalSlotError::Rejected)?
                {
                    return Err(TerminalSlotError::Reobserve);
                }
                decision(&mut decisions, lower, name, target.as_ref())
                    .map_err(TerminalSlotError::Rejected)?;
            }
        }
        let Some(decisions) = decisions else {
            return Ok(None);
        };
        let directory = self
            .this
            .as_ref()
            .and_then(WeakDirEntry::upgrade)
            .ok_or(TerminalSlotError::Reobserve)?
            .downcast::<OverlayDir>()
            .map_err(TerminalSlotError::Rejected)?;
        Ok(Some(Box::new(BorrowedObservation {
            directory,
            name: name.to_owned(),
            upper: upper_observation,
            upper_parent: upper,
            replace,
            decisions,
        })))
    }
}
