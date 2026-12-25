//! Namespace operation results before any adapter cleanup or persistence.

use crate::{Ext4Result, Jbd2Dev, io::BlockIo};

/// The mounted namespace effect and the operation's independent completion.
///
/// A completion error is not proof that the operation had no effect. A later
/// sync or orphan-reap failure must not overwrite the effect. An effect does
/// not promise durability or pin any inode or directory entry.
#[derive(Debug)]
#[must_use]
pub struct NamespaceOutcome<E, T = ()> {
    /// Observed namespace effect, independent of `completion`.
    pub effect: E,
    /// Completion result after any follow-up work; failure does not imply the
    /// effect is unchanged.
    pub completion: Ext4Result<T>,
}

impl<E, T> NamespaceOutcome<E, T> {
    /// Runs a follow-up only after successful completion, retaining the effect
    /// even if the follow-up (for example, sync or orphan reap) fails.
    pub fn and_then_completion<U>(
        self,
        follow_up: impl FnOnce(&E, T) -> Ext4Result<U>,
    ) -> NamespaceOutcome<E, U> {
        let Self { effect, completion } = self;
        let completion = completion.and_then(|value| follow_up(&effect, value));
        NamespaceOutcome { effect, completion }
    }
}

impl<E> NamespaceOutcome<E> {
    /// Captures the effect of one atomic namespace attempt. Errors after the
    /// first possible edit are only indeterminate if rollback was not proven.
    pub(super) fn from_atomic_attempt<B: BlockIo>(
        device: &mut Jbd2Dev<B>,
        unchanged: E,
        indeterminate: E,
        operation: impl FnOnce(&mut Jbd2Dev<B>, &mut bool) -> Ext4Result<E>,
    ) -> Self {
        let mut editing = false;
        match operation(device, &mut editing) {
            Ok(effect) => Self {
                effect,
                completion: Ok(()),
            },
            Err(error) => Self {
                effect: if editing && device.journal_abort_cause().is_some() {
                    indeterminate
                } else {
                    unchanged
                },
                completion: Err(error),
            },
        }
    }
}
