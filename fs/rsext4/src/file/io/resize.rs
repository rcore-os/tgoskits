//! Resize intent, orphan recovery and final inode mapping retirement.

use super::{
    legacy_removal::{
        build_legacy_mapping_transaction, commit_legacy_mapping_removal,
        legacy_mapping_restart_limit, remove_legacy_mapping_with_restarts,
    },
    removal::{
        commit_extent_mapping_removal, extent_removal_restart_limit,
        prepare_extent_mapping_removal, remove_every_extent_mapping_for_reap,
        remove_extent_mapping_with_restarts,
    },
    transaction::{
        MetadataTransactionStart, MetadataTransactionStep, finalize_restarted_inode_update,
    },
    zero::{
        ZeroedTail, restore_tail_on_error, zero_mapped_inode_tail, zero_mapped_inode_tail_with_undo,
    },
    *,
};

/// One resize intent retained across lock-external journal progress.
///
/// The embedding VFS must exclude other content/size mutations of this inode
/// until completion. Namespace unlink may still run: cleanup retains the
/// orphan entry of a zero-link inode for its eventual final reap.
#[derive(Debug)]
pub struct InodeResize {
    inode: InodeNumber,
    target_size: u64,
    original_size: Option<u64>,
    complete: bool,
}

impl InodeResize {
    pub(crate) const fn inode_number(&self) -> InodeNumber {
        self.inode
    }

    /// Starts a resize request without accessing filesystem state.
    pub const fn new(inode: InodeNumber, target_size: u64) -> Self {
        Self {
            inode,
            target_size,
            original_size: None,
            complete: false,
        }
    }

    pub(crate) fn resume<B: BlockIo>(
        &mut self,
        device: &mut Jbd2Dev<B>,
        fs: &mut Ext4FileSystem,
    ) -> Ext4Result<()> {
        device.ensure_mutation_admitted()?;
        if self.complete {
            return Ok(());
        }
        let inode = fs.get_inode_by_num(device, self.inode)?;
        let original_size = *self.original_size.get_or_insert(inode.size());
        if self.target_size < original_size && inode.size() == self.target_size {
            // Size publication starts a bounded shrink; it is not evidence
            // that all mappings have been detached. Do not infer intent from
            // the current link count, which can change while awaiting I/O.
            commit_published_shrink(device)?;
            truncate_inode_mapping(
                device,
                fs,
                self.inode,
                self.target_size,
                TruncatePurpose::OrphanRecovery,
            )?;
            if fs.orphan_contains(device, self.inode)? {
                finish_orphaned_truncate(device, fs, self.inode)?;
            }
        } else {
            truncate_inode(device, fs, self.inode, self.target_size)?;
        }
        self.complete = true;
        Ok(())
    }
}

pub fn truncate_inode<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    truncate_size: u64,
) -> Ext4Result<()> {
    // Size equality alone is not completion: finish an earlier shrink before
    // interpreting another resize.
    finish_pending_truncate(device, fs, inode_num)?;
    truncate_inode_mapping(
        device,
        fs,
        inode_num,
        truncate_size,
        TruncatePurpose::UserResize,
    )
}

/// Finishes a shrink that published its new size and orphan record but whose
/// zeroing or block removal has not completed.
///
/// A restarted shrink can stop there: the commit of its new size may fail,
/// it may yield for journal space, or zeroing its EOF tail or a later
/// removal step may fail. The file then has its new size but may still map
/// blocks past it, and its EOF block may still hold old bytes past it if the
/// zeroing never reached the device.
/// The inode stays in `pending_shrinks` until the shrink finishes, whether
/// it is still linked or only held open. Orphan recovery finishes it at the
/// next mount. On a mounted filesystem, truncate, writes that grow the file,
/// preallocation and hole punching call this first, so those bytes are zero
/// or unmapped before they can become part of the file, and a hole punch
/// never zeroes them in place before the new size is durable.
pub(crate) fn finish_pending_truncate<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
) -> Ext4Result<()> {
    if !fs.pending_shrinks.contains(&inode_num) {
        return Ok(());
    }
    commit_published_shrink(device)?;
    let size = fs.get_inode_by_num(device, inode_num)?.size();
    truncate_inode_mapping(device, fs, inode_num, size, TruncatePurpose::OrphanRecovery)?;
    finish_orphaned_truncate(device, fs, inode_num)
}

pub(crate) fn recover_linked_truncate_inode<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    truncate_size: u64,
) -> Ext4Result<()> {
    truncate_inode_mapping(
        device,
        fs,
        inode_num,
        truncate_size,
        TruncatePurpose::OrphanRecovery,
    )?;
    finish_orphaned_truncate(device, fs, inode_num)
}

/// Removes every mapping of a zero-link inode before its final reap.
///
/// An extent file loses its mappings one bounded step at a time, without a
/// plan of the whole tree, since the reap takes this path exactly when the
/// tree is too large for one plan or one transaction.
pub(crate) fn truncate_inode_for_reap<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
) -> Ext4Result<()> {
    let mut inode = fs.get_inode_by_num(device, inode_num)?;
    if !(fs.superblock.has_extents() && inode.uses_extents()) {
        return truncate_inode_mapping(device, fs, inode_num, 0, TruncatePurpose::FinalReap);
    }
    remove_every_extent_mapping_for_reap(
        device,
        fs,
        inode_num,
        &mut inode,
        u64::from(u32::MAX) + 1,
    )?;
    inode.i_size_lo = 0;
    inode.i_size_high = 0;
    finalize_restarted_inode_update(
        device,
        fs,
        inode_num,
        &mut inode,
        Ext4InodeMetadataUpdate::truncate_access(),
    )
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TruncatePurpose {
    UserResize,
    OrphanRecovery,
    FinalReap,
}

impl TruncatePurpose {
    const fn force_mapping_cleanup(self) -> bool {
        !matches!(self, Self::UserResize)
    }

    const fn accepts_non_file(self) -> bool {
        matches!(self, Self::FinalReap)
    }
}

fn truncate_inode_mapping<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    truncate_size: u64,
    purpose: TruncatePurpose,
) -> Ext4Result<()> {
    let mut inode = fs.get_inode_by_num(device, inode_num)?;

    if inode.is_symlink() && !purpose.accepts_non_file() {
        return Err(Ext4Error::unsupported());
    } else if !inode.is_file() && !purpose.accepts_non_file() {
        return Err(Ext4Error::invalid_input());
    }

    let old_size = inode.size();
    if truncate_size == old_size && !purpose.force_mapping_cleanup() {
        return Ok(());
    }

    let block_bytes = fs.block_size() as u64;
    let new_blocks = if truncate_size == 0 {
        0u64
    } else {
        truncate_size.div_ceil(block_bytes)
    };

    // ext4 logical block numbers are u32; reject sizes that need more blocks.
    if new_blocks > u32::MAX as u64 {
        return Err(Ext4Error::file_too_large());
    }

    if truncate_size > old_size {
        if !inode.uses_extents() {
            crate::indirect::validate_legacy_block_count(fs.block_size(), new_blocks)?;
        }
        // Linux clears the old partial EOF before publishing a larger size so
        // bytes hidden by an earlier shrink can never become visible again.
        zero_mapped_inode_tail(device, fs, inode_num, &mut inode, old_size)?;
        inode.i_size_lo = truncate_size as u32;
        inode.i_size_high = (truncate_size >> 32) as u32;
        fs.finalize_inode_update(
            device,
            inode_num,
            &mut inode,
            Ext4InodeMetadataUpdate::truncate_access(),
        )?;
        return Ok(());
    }

    // Extent-backed files handle extent-aware shrinking here.
    if fs.superblock.has_extents() && inode.uses_extents() {
        if truncate_size < old_size || purpose.force_mapping_cleanup() {
            // Validate and plan the complete initialized/unwritten removal
            // before changing the retained tail or any filesystem metadata.
            let removal = prepare_extent_mapping_removal(
                device,
                fs,
                inode_num,
                &inode,
                new_blocks,
                u64::from(u32::MAX) + 1,
            )?;
            let restart_limit = extent_removal_restart_limit(
                device,
                fs,
                inode_num,
                &inode,
                new_blocks,
                u64::from(u32::MAX) + 1,
                &removal,
            )?;
            if let Some(credit_limit) = restart_limit {
                // A restarted shrink commits in several transactions, so it
                // cannot roll the tail back with them. For a user truncate
                // the tail is zeroed only after the new size and the orphan
                // record have committed: before that, a failure or a crash
                // leaves the old size with its tail intact, and after it,
                // the old bytes past the new size must never come back: a
                // failed zeroing is not undone, orphan recovery zeroes the
                // tail after a crash, and on a mounted filesystem a later
                // truncate, growing write, preallocation or hole punch
                // finishes the shrink first, even after the inode loses its
                // last name.
                // Recovery and reap shrink an inode whose size is already
                // published.
                if purpose == TruncatePurpose::UserResize {
                    begin_restarted_truncate(device, fs, inode_num, &mut inode, truncate_size)?;
                }
                zero_mapped_inode_tail(device, fs, inode_num, &mut inode, truncate_size)?;
                remove_extent_mapping_with_restarts(
                    device,
                    fs,
                    inode_num,
                    &mut inode,
                    new_blocks,
                    u64::from(u32::MAX) + 1,
                    credit_limit,
                )?;
                return if purpose == TruncatePurpose::UserResize {
                    finish_orphaned_truncate(device, fs, inode_num)
                } else {
                    inode.i_size_lo = truncate_size as u32;
                    inode.i_size_high = (truncate_size >> 32) as u32;
                    finalize_restarted_inode_update(
                        device,
                        fs,
                        inode_num,
                        &mut inode,
                        Ext4InodeMetadataUpdate::truncate_access(),
                    )
                };
            } else {
                // One transaction carries the whole shrink and rolls back on
                // failure, so a user shrink puts the zeroed tail back with it.
                let zeroed_tail = zero_single_transaction_tail(
                    device,
                    fs,
                    inode_num,
                    &mut inode,
                    truncate_size,
                    purpose,
                )?;
                let result = commit_extent_mapping_removal(
                    device,
                    fs,
                    inode_num,
                    &mut inode,
                    Ext4InodeMetadataUpdate::truncate_access(),
                    Some(truncate_size),
                    MetadataTransactionStep {
                        start: MetadataTransactionStart::Join,
                        payload: removal,
                    },
                );
                return restore_tail_on_error(device, fs, zeroed_tail, result);
            }
        }

        inode.i_size_lo = (truncate_size & 0xffff_ffff) as u32;
        inode.i_size_high = (truncate_size >> 32) as u32;
        return fs.finalize_inode_update(
            device,
            inode_num,
            &mut inode,
            Ext4InodeMetadataUpdate::truncate_access(),
        );
    }

    let truncate_plan =
        crate::indirect::plan_legacy_inode_truncate(fs, device, inode_num, &inode, new_blocks)?;
    let transaction = build_legacy_mapping_transaction(fs, truncate_plan)?;
    let restart_limit = legacy_mapping_restart_limit(
        device,
        fs,
        inode_num,
        &inode,
        new_blocks,
        u64::from(u32::MAX) + 1,
        &transaction,
    )?;
    // Linux zeros the retained partial EOF block before detaching later
    // mappings. A corrupt hidden branch therefore still fails during the plan
    // preflight before any data or metadata is changed.
    if let Some(credit_limit) = restart_limit {
        // As for extents: a user truncate zeroes the tail only after the new
        // size and the orphan record have committed.
        if purpose == TruncatePurpose::UserResize {
            begin_restarted_truncate(device, fs, inode_num, &mut inode, truncate_size)?;
        }
        zero_mapped_inode_tail(device, fs, inode_num, &mut inode, truncate_size)?;
        remove_legacy_mapping_with_restarts(
            device,
            fs,
            inode_num,
            &mut inode,
            new_blocks,
            u64::from(u32::MAX) + 1,
            credit_limit,
        )?;
        if purpose == TruncatePurpose::UserResize {
            finish_orphaned_truncate(device, fs, inode_num)
        } else {
            inode.i_size_lo = truncate_size as u32;
            inode.i_size_high = (truncate_size >> 32) as u32;
            finalize_restarted_inode_update(
                device,
                fs,
                inode_num,
                &mut inode,
                Ext4InodeMetadataUpdate::truncate_access(),
            )
        }
    } else {
        let zeroed_tail = zero_single_transaction_tail(
            device,
            fs,
            inode_num,
            &mut inode,
            truncate_size,
            purpose,
        )?;
        let result = commit_legacy_mapping_removal(
            device,
            fs,
            inode_num,
            &mut inode,
            Ext4InodeMetadataUpdate::truncate_access(),
            Some(truncate_size),
            MetadataTransactionStep {
                start: MetadataTransactionStart::Join,
                payload: transaction,
            },
        );
        restore_tail_on_error(device, fs, zeroed_tail, result)
    }
}

pub fn truncate<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    path: &str,
    truncate_size: u64,
) -> Ext4Result<()> {
    let norm_path = normalize_path(path);

    // Resolve the target inode once, then delegate to the inode-based helper.
    let (inode_num, _inode) = match get_inode_with_num(fs, device, &norm_path)? {
        Some(v) => v,
        None => return Err(Ext4Error::not_found()),
    };

    truncate_inode(device, fs, inode_num, truncate_size)
}

/// Publishes the new size and the orphan record of a restarted shrink and
/// commits them.
///
/// The caller zeroes the retained EOF tail only after this returns. Without
/// the commit, these updates would stay in the running transaction for the
/// first removal step to join, and a failure or a crash before that
/// transaction committed would bring back the old size over a zeroed tail.
/// Once this succeeds, orphan recovery finishes the shrink and zeroes the
/// tail after a crash. The inode enters `pending_shrinks` before the commit,
/// with the new size, so a failed commit leaves it pending, and
/// `commit_published_shrink` commits the new size before anything finishes
/// the shrink.
fn begin_restarted_truncate<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    inode: &mut Ext4Inode,
    truncate_size: u64,
) -> Ext4Result<()> {
    let original_inode = *inode;
    let updated = fs.with_metadata_transaction(device, 2, |fs, device| {
        // A failure in this transaction restores the set with the rest of
        // the in-memory state, so the shrink is pending only once published.
        // A failed commit after it leaves the shrink pending, since the
        // new size stays visible in memory.
        fs.pending_shrinks.insert(inode_num);
        let mut updated = original_inode;
        updated.i_size_lo = truncate_size as u32;
        updated.i_size_high = (truncate_size >> 32) as u32;
        fs.finalize_inode_update(
            device,
            inode_num,
            &mut updated,
            Ext4InodeMetadataUpdate::truncate_access(),
        )?;
        fs.add_orphan(device, inode_num)?;
        updated = fs.get_inode_by_num(device, inode_num)?;
        fs.inodetable_cache.flush(device, inode_num)?;
        fs.sync_superblock(device)?;
        Ok(updated)
    })?;
    *inode = updated;
    device.commit()
}

/// Zeroes the retained EOF tail of a shrink that commits in one transaction,
/// and returns the bytes to put back if that transaction fails.
///
/// Only a user shrink can be rolled back to its old size. Orphan recovery
/// and the final reap shrink an inode whose new size is already on disk, so
/// a failure there must leave the tail zeroed rather than bring it back.
fn zero_single_transaction_tail<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    inode: &mut Ext4Inode,
    truncate_size: u64,
    purpose: TruncatePurpose,
) -> Ext4Result<Option<ZeroedTail>> {
    if purpose == TruncatePurpose::UserResize {
        return zero_mapped_inode_tail_with_undo(device, fs, inode_num, inode, truncate_size);
    }
    zero_mapped_inode_tail(device, fs, inode_num, inode, truncate_size)?;
    Ok(None)
}

/// Commits the running transaction before a pending shrink is finished.
///
/// A pending shrink has published its new size and orphan record, but the
/// commit that makes them durable may have failed without aborting the
/// journal, for example when the clock gives a time that no commit record
/// can hold. They then stay in the running transaction. Finishing the shrink
/// zeroes its EOF tail in place, outside any transaction, so doing that
/// before they are durable would let a crash bring back the old size over a
/// zeroed tail. Committing first keeps the order of the first attempt. A
/// failed commit leaves the tail as it is and the shrink pending; once the
/// new size is durable, the commit carries only whatever else is running.
fn commit_published_shrink<B: BlockIo>(device: &mut Jbd2Dev<B>) -> Ext4Result<()> {
    device.commit()
}

fn finish_orphaned_truncate<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
) -> Ext4Result<()> {
    // An unlinked inode still needs the on-disk orphan chain until its final
    // open reference is reaped, even when this resize freed every data block.
    // Its shrink is done, though, so a later write need not finish it again.
    if fs.get_inode_by_num(device, inode_num)?.i_links_count == 0 {
        fs.pending_shrinks.remove(&inode_num);
        return Ok(());
    }
    // Removing a non-head orphan can dirty the predecessor inode-table block,
    // the target inode-table block, and the superblock.
    fs.with_metadata_transaction(device, 3, |fs, device| {
        let predecessor = fs.remove_orphan(device, inode_num)?;
        fs.inodetable_cache.flush(device, inode_num)?;
        if let Some(predecessor) = predecessor {
            fs.inodetable_cache.flush(device, predecessor)?;
        }
        fs.sync_superblock(device)?;
        Ok(())
    })
}
