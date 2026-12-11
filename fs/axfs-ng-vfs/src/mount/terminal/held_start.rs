//! Actual held-object binding evidence, captured outside topology.

use super::{Location, PinnedLocation, TerminalSlotError, TerminalStartCover};
use crate::{DentryPosition, NativeNameObservation};

#[derive(Clone)]
pub(super) struct HeldStartBinding {
    native: Option<NativeNameObservation>,
}

impl HeldStartBinding {
    pub(super) fn capture(start: &PinnedLocation) -> Result<Self, TerminalSlotError> {
        let position = start.entry().position();
        match TerminalStartCover::from_position(start, &position) {
            Ok(_) => return Ok(Self { native: None }),
            Err(TerminalSlotError::Unsupported) => {}
            Err(error) => return Err(error),
        }
        let DentryPosition::Linked { parent, name } = &position else {
            return Err(TerminalSlotError::Reobserve);
        };
        let parent = start.wrap(parent.clone());
        // This is the actual enclosing object/slot, not a new lookup. Provider
        // observations and their eventual owner reservations run outside topology.
        let native = parent
            .observe_native_name(name, Some(start))?
            .ok_or(TerminalSlotError::Unsupported)?;
        native.held_cover(start, &position)?;
        Ok(Self {
            native: Some(native),
        })
    }

    pub(super) fn cover(&self, start: &Location) -> Result<TerminalStartCover, TerminalSlotError> {
        let position = start.entry().position();
        self.cover_at(start, &position)
    }

    pub(super) fn cover_at(
        &self,
        start: &Location,
        position: &DentryPosition,
    ) -> Result<TerminalStartCover, TerminalSlotError> {
        match &self.native {
            Some(native) => native.held_cover(start, position),
            None => TerminalStartCover::from_position(start, position),
        }
    }

    pub(super) fn native(&self) -> Option<&NativeNameObservation> {
        self.native.as_ref()
    }
}
