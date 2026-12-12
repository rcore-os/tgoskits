//! Freezing an owned mount clean between writes.

use super::*;

/// What [`Ext4::freeze`] left on the medium.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FreezeOutcome {
    /// Every transaction is checkpointed and the superblock is clean, with
    /// `RECOVER` clear: a check or a later mount finds nothing to replay.
    Clean,
    /// Every transaction is committed, and the volume is left as a sync
    /// leaves it. A volume with no journal, or with a live orphan, is only
    /// committed, since a clean superblock over an orphan list would not have
    /// the orphan reaped at the next mount.
    Committed,
}

impl<D, E, O, W> Ext4<D, MountedServices<E, O, W>>
where
    D: BlockIo,
    E: crate::runtime::EntropySource,
    O: Observer,
    W: crate::runtime::Delay,
{
    /// Leaves the volume clean on the medium while it stays mounted, as an
    /// unmount would, so that losing power next needs no journal replay.
    ///
    /// It commits every transaction, checkpoints it home and writes a
    /// superblock with `RECOVER` clear and the valid flag set, as an unmount
    /// leaves it, so that `e2fsck -p` finds the volume clean instead of
    /// forcing a full check. Linux leaves the valid flag clear on a frozen
    /// mounted volume.
    ///
    /// The mount stays writable: the next change writes `RECOVER` back to the
    /// superblock, with a Force Unit Access write or, on a device without
    /// one, a write followed by a flush, before anything reaches the journal.
    /// Reads after a freeze leave access times as they are, so only a change
    /// undoes it.
    ///
    /// # Errors
    /// Refuses a read-only mount, a mount with data writes in flight and a
    /// mount whose journal progress belongs to background writeback while
    /// that progress is pending. Returns the sync, checkpoint or write error
    /// otherwise; after a failed superblock write the next change still
    /// writes `RECOVER` first, and the next freeze writes the clean
    /// superblock again.
    pub fn freeze(&mut self) -> Ext4Result<FreezeOutcome> {
        self.writes.ensure_drained()?;
        self.ensure_writable("freeze")?;
        if self.filesystem.freeze(&mut self.device)? {
            Ok(FreezeOutcome::Clean)
        } else {
            Ok(FreezeOutcome::Committed)
        }
    }

    /// Whether the volume is frozen: the last freeze wrote a clean
    /// superblock without error, and nothing has tried to write `RECOVER`
    /// back since. After a failed freeze or a failed change it is `false`,
    /// and changes still write `RECOVER` first; [`Ext4::freeze`] then writes
    /// the clean superblock again.
    pub fn is_frozen(&self) -> bool {
        self.device.clean_superblock_written()
    }

    /// Admits a change, writing `RECOVER` back first after a freeze.
    pub(super) fn admit_change(&mut self, operation: &'static str) -> Ext4Result<()> {
        self.ensure_writable(operation)?;
        self.filesystem.thaw(&mut self.device)
    }
}
