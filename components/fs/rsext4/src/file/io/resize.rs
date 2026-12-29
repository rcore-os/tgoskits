//! Resize intent, orphan recovery and final inode mapping retirement.

use super::{
    legacy_removal::{
        build_legacy_mapping_transaction, commit_legacy_mapping_removal,
        legacy_mapping_restart_limit, remove_legacy_mapping_with_restarts,
    },
    removal::{
        commit_extent_mapping_removal, extent_removal_restart_limit,
        prepare_extent_mapping_removal, remove_extent_mapping_with_restarts,
    },
    transaction::{
        MetadataTransactionStart, MetadataTransactionStep, finalize_restarted_inode_update,
    },
    zero::zero_mapped_inode_tail,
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

/// Resizes inode `inode_num` to exactly `truncate_size` bytes.
///
/// Completes any interrupted shrink before interpreting the new request, then
/// clears the previous EOF tail when growing or releases unreachable mappings
/// when shrinking. Device, geometry, journal, and corruption failures are
/// returned.
///
/// A truncate to the current size keeps the contents and frees every block
/// the file maps past its end, such as blocks preallocated there without
/// extending it. Like any other truncate, one that frees a block updates the
/// modification and change times and clears the set-user-ID and set-group-ID
/// bits. One that finds no block past the end changes nothing on disk, those
/// included, and starts no transaction.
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
/// A shrink can stop there: the commit of its new size may fail, it may
/// yield for journal space, or zeroing its EOF tail or a later removal step
/// may fail. The file then has its new size but may still map blocks past
/// it, and its EOF block may still hold old bytes past it if the zeroing
/// never reached the device.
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

pub(crate) fn truncate_inode_for_reap<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
) -> Ext4Result<()> {
    truncate_inode_mapping(device, fs, inode_num, 0, TruncatePurpose::FinalReap)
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
        return remove_blocks_past_end(device, fs, inode_num, &mut inode);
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
                MAPPING_END,
            )?;
            let restart_limit = extent_removal_restart_limit(
                device,
                fs,
                inode_num,
                &inode,
                new_blocks,
                MAPPING_END,
                &removal,
            )?;
            let published = publish_truncate_before_zeroing(
                device,
                fs,
                inode_num,
                &mut inode,
                truncate_size,
                purpose,
                restart_limit.is_some(),
            )?;
            zero_mapped_inode_tail(device, fs, inode_num, &mut inode, truncate_size)?;
            if let Some(credit_limit) = restart_limit {
                remove_extent_mapping_with_restarts(
                    device,
                    fs,
                    inode_num,
                    &mut inode,
                    new_blocks,
                    MAPPING_END,
                    credit_limit,
                )?;
                if !published {
                    inode.i_size_lo = truncate_size as u32;
                    inode.i_size_high = (truncate_size >> 32) as u32;
                    return finalize_restarted_inode_update(
                        device,
                        fs,
                        inode_num,
                        &mut inode,
                        Ext4InodeMetadataUpdate::truncate_access(),
                    );
                }
            } else {
                commit_extent_mapping_removal(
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
                )?;
                if !published {
                    return Ok(());
                }
            }
            return finish_orphaned_truncate(device, fs, inode_num);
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
        MAPPING_END,
        &transaction,
    )?;
    // Linux zeros the retained partial EOF block before detaching later
    // mappings. A corrupt hidden branch therefore still fails during the plan
    // preflight before any data or metadata is changed.
    let published = publish_truncate_before_zeroing(
        device,
        fs,
        inode_num,
        &mut inode,
        truncate_size,
        purpose,
        restart_limit.is_some(),
    )?;
    zero_mapped_inode_tail(device, fs, inode_num, &mut inode, truncate_size)?;
    if let Some(credit_limit) = restart_limit {
        remove_legacy_mapping_with_restarts(
            device,
            fs,
            inode_num,
            &mut inode,
            new_blocks,
            MAPPING_END,
            credit_limit,
        )?;
        if !published {
            inode.i_size_lo = truncate_size as u32;
            inode.i_size_high = (truncate_size >> 32) as u32;
            return finalize_restarted_inode_update(
                device,
                fs,
                inode_num,
                &mut inode,
                Ext4InodeMetadataUpdate::truncate_access(),
            );
        }
    } else {
        commit_legacy_mapping_removal(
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
        )?;
        if !published {
            return Ok(());
        }
    }
    finish_orphaned_truncate(device, fs, inode_num)
}

/// One past the last logical block number, so a removal up to it reaches
/// every block a file can map.
const MAPPING_END: u64 = 0x1_0000_0000;

/// Frees the blocks a file maps past its end, keeping its size and contents.
///
/// Nothing is zeroed or published first: no byte of the file changes, and the
/// last block that stays mapped keeps the tail it had. When the removal takes
/// several transactions, a power loss or a failure between them leaves the
/// remaining blocks mapped, and the file as it was.
fn remove_blocks_past_end<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    inode: &mut Ext4Inode,
) -> Ext4Result<()> {
    let first_past_end = inode.size().div_ceil(fs.block_size() as u64);
    // No mapping can lie past the last logical block number.
    let Ok(first_logical) = u32::try_from(first_past_end) else {
        return Ok(());
    };
    if fs.superblock.has_extents() && inode.uses_extents() {
        remove_extents_past_end(device, fs, inode_num, inode, first_logical)
    } else {
        remove_legacy_blocks_past_end(device, fs, inode_num, inode, first_past_end)
    }
}

fn remove_extents_past_end<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    inode: &mut Ext4Inode,
    first_logical: u32,
) -> Ext4Result<()> {
    // One path of the tree answers the usual case.
    if ExtentTree::with_filesystem(inode, fs, inode_num)
        .find_extent_at_or_after(device, first_logical)?
        .is_none()
    {
        return Ok(());
    }
    let start = u64::from(first_logical);
    let removal = prepare_extent_mapping_removal(device, fs, inode_num, inode, start, MAPPING_END)?;
    let restart_limit =
        extent_removal_restart_limit(device, fs, inode_num, inode, start, MAPPING_END, &removal)?;
    if let Some(limit) = restart_limit {
        remove_extent_mapping_with_restarts(
            device,
            fs,
            inode_num,
            inode,
            start,
            MAPPING_END,
            limit,
        )?;
        return finalize_restarted_inode_update(
            device,
            fs,
            inode_num,
            inode,
            Ext4InodeMetadataUpdate::truncate_access(),
        );
    }
    commit_extent_mapping_removal(
        device,
        fs,
        inode_num,
        inode,
        Ext4InodeMetadataUpdate::truncate_access(),
        None,
        MetadataTransactionStep {
            start: MetadataTransactionStart::Join,
            payload: removal,
        },
    )
}

fn remove_legacy_blocks_past_end<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    inode: &mut Ext4Inode,
    start: u64,
) -> Ext4Result<()> {
    if !crate::indirect::legacy_inode_maps_past(fs, device, inode_num, inode, start)? {
        return Ok(());
    }
    let plan = crate::indirect::plan_legacy_inode_truncate(fs, device, inode_num, inode, start)?;
    let removal = build_legacy_mapping_transaction(fs, plan)?;
    let restart_limit =
        legacy_mapping_restart_limit(device, fs, inode_num, inode, start, MAPPING_END, &removal)?;
    if let Some(limit) = restart_limit {
        remove_legacy_mapping_with_restarts(
            device,
            fs,
            inode_num,
            inode,
            start,
            MAPPING_END,
            limit,
        )?;
        return finalize_restarted_inode_update(
            device,
            fs,
            inode_num,
            inode,
            Ext4InodeMetadataUpdate::truncate_access(),
        );
    }
    commit_legacy_mapping_removal(
        device,
        fs,
        inode_num,
        inode,
        Ext4InodeMetadataUpdate::truncate_access(),
        None,
        MetadataTransactionStep {
            start: MetadataTransactionStart::Join,
            payload: removal,
        },
    )
}

/// Resizes the file resolved from `path` to exactly `truncate_size` bytes.
///
/// Returns `NotFound` when the path cannot be resolved; all mapping and
/// durability errors from [`truncate_inode`] propagate unchanged.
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

/// Publishes and commits the new size and an orphan record before a user
/// shrink zeroes its EOF tail or detaches its mappings in more than one
/// transaction, and returns whether it did.
///
/// The tail is zeroed in place, outside any transaction, so a rollback or a
/// journal recovery cannot bring it back. Committing first orders it: before
/// this commit, a failure or a crash leaves the old size over an intact tail.
/// The inode enters `pending_shrinks` with the new size, before this commit,
/// and stays there until the shrink finishes: a failed commit leaves the
/// new size in the running transaction, and `commit_published_shrink`
/// commits it before anything finishes the shrink; a failed zeroing is not
/// undone, orphan recovery finishes the shrink after a crash, and on a
/// mounted filesystem a later truncate, growing write, preallocation or hole
/// punch finishes it first, even after the inode loses its last name. Without
/// the commit, these updates would stay in the running transaction, and a
/// failed or interrupted commit of that transaction would bring back the old
/// size over a zeroed tail. A shrink to a block boundary that fits in one
/// transaction zeroes nothing and needs neither. Orphan recovery and the final
/// reap shrink an inode whose size is already on disk.
fn publish_truncate_before_zeroing<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    inode: &mut Ext4Inode,
    truncate_size: u64,
    purpose: TruncatePurpose,
    restarts: bool,
) -> Ext4Result<bool> {
    let zeroes_tail = !truncate_size.is_multiple_of(fs.block_size() as u64);
    if purpose != TruncatePurpose::UserResize || !(restarts || zeroes_tail) {
        return Ok(false);
    }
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
    device.commit()?;
    Ok(true)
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

#[cfg(test)]
mod tests;
