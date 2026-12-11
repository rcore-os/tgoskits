//! Proof ownership for an actual selected wrapper and its own materialization.

use super::*;

/// Captures one actual lookup and its selected dependency chain. A held
/// start reserves these owner proofs without inventing a walk descent.
pub(in crate::overlay) struct Selection {
    pub(super) parent: DirEntry,
    pub(super) name: String,
    pub(super) decisions: Vec<NativeNameObservation>,
    pub(super) gap: Option<Arc<staged::UpperGap>>,
    pub(super) ancestor: Option<Arc<Selection>>,
    pub(super) original_upper: Option<NativeNameObservation>,
    published: Mutex<Option<PublishedSelection>>,
}

#[derive(Clone)]
struct PublishedSelection {
    upper: Location,
    slot: NativeNameObservation,
}

impl Selection {
    pub(super) fn new(
        parent: DirEntry,
        name: String,
        decisions: Vec<NativeNameObservation>,
        gap: Option<Arc<staged::UpperGap>>,
        ancestor: Option<Arc<Selection>>,
        original_upper: Option<NativeNameObservation>,
    ) -> Arc<Self> {
        Arc::new_cyclic(|this| Self {
            parent,
            name,
            decisions,
            gap: gap.map(|gap| gap.bind(this)),
            ancestor,
            original_upper,
            published: Mutex::new(None),
        })
    }

    pub(super) fn upper(&self) -> Option<Location> {
        self.published
            .lock()
            .as_ref()
            .map(|published| published.upper.clone())
    }

    /// Called only with the exact objects returned by our retained tree owner.
    /// Capture the new expected-entry proof directly, never look up the name.
    pub(super) fn publish(&self, parent: &Location, upper: &Location) -> VfsResult<()> {
        let slot = parent
            .observe_native_name(&self.name, Some(upper))
            .map_err(rejected)?
            .ok_or(VfsError::OperationNotSupported)?;
        let retired = self.published.lock().replace(PublishedSelection {
            upper: upper.clone(),
            slot,
        });
        drop(retired);
        Ok(())
    }

    pub(super) fn reserve(
        &self,
        names: &mut NativeNameLeases,
    ) -> Result<Vec<NativeNameLease>, TerminalSlotError> {
        let mut chain = Vec::new();
        let mut current = Some(self);
        while let Some(selection) = current {
            chain.push(selection);
            current = selection.ancestor.as_deref();
        }
        let mut leases = Vec::new();
        for selection in chain.into_iter().rev() {
            let published = selection.published.lock().clone();
            if let Some(published) = &published {
                leases.push(names.reserve(&published.slot)?);
            } else if selection.original_upper.is_none()
                && let Some(parent) = selection
                    .ancestor
                    .as_ref()
                    .and_then(|parent| parent.upper())
            {
                // Transfer the original absent-upper dependency to the
                // exact parent we published. This also applies to immutable
                // links, not just directories with a staged gap.
                let missing = parent
                    .observe_native_missing(&selection.name)?
                    .ok_or(TerminalSlotError::Unsupported)?;
                leases.push(names.reserve(&missing)?);
            }
            let skip = usize::from(published.is_some() && selection.original_upper.is_some());
            for decision in selection.decisions.iter().skip(skip) {
                leases.push(names.reserve(decision)?);
            }
        }
        Ok(leases)
    }
}

pub(super) struct SelectedObservation(pub(super) Arc<Selection>);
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
