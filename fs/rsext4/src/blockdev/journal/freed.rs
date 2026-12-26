//! Blocks that stay out of allocation until their freeing commits.

use super::*;

/// Runs of blocks that one transaction frees.
///
/// The bitmap shows them free, so the transaction commits that state, but
/// file data is written to its home location before any commit. Handing one
/// of these blocks to another file would overwrite it while the durable
/// metadata still reaches it.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct FreedBlocks {
    runs: Vec<(u64, u64)>,
}

impl FreedBlocks {
    /// Adds one block, extending the newest run when the block touches it.
    /// Truncation frees a file from either end, so both sides count.
    fn insert(&mut self, block: u64) {
        if let Some((start, end)) = self.runs.last_mut() {
            if *end == block {
                *end += 1;
                return;
            }
            if block.checked_add(1) == Some(*start) {
                *start = block;
                return;
            }
        }
        self.runs.push((block, block.saturating_add(1)));
    }

    fn count(&self) -> u64 {
        self.runs.iter().map(|(start, end)| end - start).sum()
    }
}

impl<B: BlockIo> Jbd2Dev<B> {
    /// Keeps `block` out of allocation until the running transaction commits.
    ///
    /// Without a journal there is no commit to wait for: metadata reaches its
    /// home location in the order the handle writes it, nothing makes a
    /// multi-block change atomic, and the block is available at once.
    pub(crate) fn hold_freed_block(&mut self, block: AbsoluteBN) {
        if self.journal_use
            && let Some(system) = self.system.as_mut()
        {
            system.running_transaction.freed_blocks.insert(block.raw());
        }
    }

    /// What a failed handle restores, beside the queue and the revokes.
    pub(super) fn freed_blocks_snapshot(&self) -> FreedBlocks {
        self.system
            .as_ref()
            .map(|system| system.running_transaction.freed_blocks.clone())
            .unwrap_or_default()
    }

    /// Freed blocks whose transaction is still running or committing.
    fn held_freed_blocks(&self) -> impl Iterator<Item = &FreedBlocks> {
        let system = self.system.as_ref().filter(|_| self.journal_use);
        system.into_iter().flat_map(|system| {
            core::iter::once(&system.running_transaction.freed_blocks).chain(
                system
                    .committing_transaction
                    .iter()
                    .map(|transaction| &transaction.freed_blocks),
            )
        })
    }

    pub(crate) fn held_freed_block_count(&self) -> u64 {
        self.held_freed_blocks().map(FreedBlocks::count).sum()
    }

    /// The held runs that overlap `start..end`, clipped to it.
    pub(crate) fn held_freed_runs_in(
        &self,
        start: u64,
        end: u64,
    ) -> impl Iterator<Item = (u64, u64)> {
        self.held_freed_blocks()
            .flat_map(|freed| freed.runs.iter())
            .map(move |(from, to)| ((*from).max(start), (*to).min(end)))
            .filter(|(from, to)| from < to)
    }

    /// Commits the running transaction, making the blocks it freed
    /// allocatable. With background commits this requests one.
    ///
    /// No commit can run inside a handle or while a sealed transaction is
    /// unpublished. The operation then has the blocks that nothing holds, and
    /// [`Self::require_published_freeing`] answers if it runs out.
    pub(crate) fn commit_freed_blocks(&mut self) -> Ext4Result<()> {
        if self.active_handle.is_some() || self.commits.ensure_idle().is_err() {
            return Ok(());
        }
        self.commit_pending_transaction()?;
        Ok(())
    }

    /// Refuses when publishing a sealed transaction could free blocks.
    ///
    /// With background commits the error requests that progress; without them
    /// the owner of the sealed transaction must publish it.
    pub(crate) fn require_published_freeing(&mut self) -> Ext4Result<()> {
        if self.held_freed_block_count() == 0 {
            return Ok(());
        }
        self.commits.require_published_commit()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_extend_at_either_end_and_count_every_block() {
        let mut freed = FreedBlocks::default();
        for block in [10, 11, 9, 20, 19, 21, 12] {
            freed.insert(block);
        }
        assert_eq!(freed.runs, [(9, 12), (19, 22), (12, 13)]);
        assert_eq!(freed.count(), 7);
    }
}
