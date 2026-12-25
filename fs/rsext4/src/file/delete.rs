use alloc::collections::BTreeSet;
use core::ops::ControlFlow;

use super::{
    xattr::{external_store_revoke_records, read_external_store, release_external_store},
    *,
};
use crate::{
    entries::{decode_directory_record_length, encode_directory_record_length},
    extents_tree::ExtentTreeItem,
    hashtree::Ext4InodeHashTreeExt,
};

// Linux uses EXT4_DATA_TRANS_BLOCKS for both unlink and rmdir. Extent
// filesystems without writable quota support reserve 20 + 6 - 2 blocks.
const UNLINK_TRANSACTION_CREDITS: usize = 24;

// ext4_evict_inode starts with ext4_blocks_for_truncate() plus six final
// cleanup credits, subtracting the three bitmap/group/inode credits already
// counted by truncate. Quota is not implemented yet, so the base is 24 + 3.
const REAP_BASE_TRANSACTION_CREDITS: usize = 27;
const REAP_MAX_TRANSACTION_DATA: u64 = 64;
// Once a restarted truncate has removed every mapping, final reap can touch
// at most the target and predecessor inode-table blocks, the inode bitmap,
// one group-descriptor block, and the superblock.
const EMPTY_REAP_TRANSACTION_CREDITS: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DentryReplacement {
    pub inode: InodeNumber,
    pub file_type: u8,
}

/// Result of removing one non-directory name from a parent directory.
///
/// A zero `remaining_links` value means the inode is still allocated on the
/// ext4 orphan chain and must be reaped only after the VFS has released its
/// final live inode reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub struct UnlinkOutcome {
    /// Inode whose directory entry was removed.
    pub inode: InodeNumber,
    /// Hard-link count remaining after removal; zero means the inode must be
    /// reaped once its final live reference is dropped.
    pub remaining_links: u16,
}

impl UnlinkOutcome {
    /// Returns whether the removed inode has no remaining links and requires
    /// deferred reaping.
    pub const fn requires_reap(self) -> bool {
        self.remaining_links == 0
    }
}

fn ensure_inode_free_is_supported(fs: &Ext4FileSystem, inode: &Ext4Inode) -> Ext4Result<()> {
    if crate::indirect::has_legacy_indirect_mapping(fs, inode) {
        return Err(Ext4Error::unsupported().with_operation("indirect:free"));
    }
    Ok(())
}

pub(crate) fn preflight_inode_free<B: BlockIo>(
    fs: &Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    inode_num: InodeNumber,
    inode: &Ext4Inode,
) -> Ext4Result<()> {
    if !inode.uses_extents() {
        crate::indirect::collect_legacy_inode_ownership(fs, block_dev, inode_num, inode)?;
    }
    Ok(())
}

fn truncate_legacy_indirect_mapping_before_free<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    inode_num: InodeNumber,
    inode: &mut Ext4Inode,
) -> Ext4Result<()> {
    if crate::indirect::has_legacy_indirect_mapping(fs, inode) {
        crate::file::truncate_inode_for_reap(block_dev, fs, inode_num)?;
        *inode = fs.get_inode_by_num(block_dev, inode_num)?;
    }
    Ok(())
}

/// A run of `len` blocks from `start`, one extent or one tree node.
///
/// A reap keeps runs rather than single blocks: a keep-size preallocation of
/// a terabyte is a few thousand extents but some 2^28 blocks of 4 KiB.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct BlockRun {
    start: u64,
    len: u32,
}

impl BlockRun {
    /// A run whose blocks all have block numbers, or none for an empty one.
    fn new(start: AbsoluteBN, len: u32) -> Ext4Result<Option<Self>> {
        if len == 0 {
            return Ok(None);
        }
        start
            .raw()
            .checked_add(u64::from(len))
            .ok_or_else(Ext4Error::overflow)?;
        Ok(Some(Self {
            start: start.raw(),
            len,
        }))
    }

    /// One past the last block; `new` checked that it fits.
    fn end(self) -> u64 {
        self.start + u64::from(self.len)
    }

    fn last(self) -> AbsoluteBN {
        AbsoluteBN::new(self.end() - 1)
    }

    fn blocks(self) -> impl Iterator<Item = AbsoluteBN> {
        (self.start..self.end()).map(AbsoluteBN::new)
    }
}

fn single_block_runs(blocks: Vec<AbsoluteBN>) -> Ext4Result<Vec<BlockRun>> {
    let mut runs = Vec::with_capacity(blocks.len());
    for block in blocks {
        runs.extend(BlockRun::new(block, 1)?);
    }
    Ok(runs)
}

/// Whether a run of `first` shares a block with a run of `second`, both
/// sorted by start. Runs within one list may overlap each other.
fn runs_overlap(first: &[BlockRun], second: &[BlockRun]) -> bool {
    let (mut i, mut j) = (0, 0);
    while let (Some(a), Some(b)) = (first.get(i), second.get(j)) {
        if a.end() <= b.start {
            i += 1;
        } else if b.end() <= a.start {
            j += 1;
        } else {
            return true;
        }
    }
    false
}

struct InodeOwnedBlocks {
    data: Vec<BlockRun>,
    metadata: Vec<BlockRun>,
}

impl InodeOwnedBlocks {
    fn revoke_records(&self) -> Ext4Result<usize> {
        self.metadata.iter().try_fold(0usize, |total, run| {
            usize::try_from(run.len)
                .ok()
                .and_then(|len| total.checked_add(len))
                .ok_or_else(Ext4Error::overflow)
        })
    }

    /// The number of block groups the blocks lie in.
    fn group_count(&self, fs: &Ext4FileSystem) -> Ext4Result<usize> {
        let mut groups = BTreeSet::new();
        for run in self.data.iter().chain(&self.metadata) {
            let first = fs
                .block_allocator
                .global_to_group(AbsoluteBN::new(run.start))?
                .0
                .raw();
            let last = fs.block_allocator.global_to_group(run.last())?.0.raw();
            groups.extend(first..=last);
        }
        Ok(groups.len())
    }
}

/// The most runs a reap gathers to plan its transaction, at 16 bytes each.
///
/// A regular file with more loses its mappings first, one bounded transaction
/// at a time, as one too large for a single transaction does. A keep-size
/// preallocation of a terabyte on 4 KiB blocks is some 8192 extents, so a
/// plan of every run would grow with the reservation.
const REAP_RUN_LIMIT: usize = 1024;

/// The blocks an inode owns, as runs, or none for a regular extent file whose
/// runs pass [`REAP_RUN_LIMIT`]. The walk stops there, so a reap never holds
/// more of the tree than the limit and one node per level.
///
/// The runs of every extent count, written or unwritten: an unwritten extent
/// maps no data yet and may lie past the file size, but the inode still owns
/// it. A directory or symbolic link has no limit: neither can be
/// preallocated, so its size bounds its runs, and its blocks are metadata the
/// reap revokes in one transaction, which no batched removal does.
fn inode_owned_blocks<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    inode_num: InodeNumber,
    inode: &mut Ext4Inode,
) -> Ext4Result<Option<InodeOwnedBlocks>> {
    ensure_inode_free_is_supported(fs, inode)?;
    let (mut mapped_runs, mut metadata) = if inode.uses_extents() {
        let limit = if inode.is_file() {
            REAP_RUN_LIMIT
        } else {
            usize::MAX
        };
        let mut mapped = Vec::new();
        let mut nodes = Vec::new();
        let walk = ExtentTree::with_filesystem(inode, fs, inode_num).walk(block_dev, |item| {
            match item {
                ExtentTreeItem::Node(block) => nodes.extend(BlockRun::new(block, 1)?),
                ExtentTreeItem::Extent(extent) => mapped.extend(BlockRun::new(
                    AbsoluteBN::new(extent.start_block()),
                    extent.len(),
                )?),
            }
            Ok(if mapped.len().saturating_add(nodes.len()) > limit {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            })
        })?;
        if walk.is_break() {
            return Ok(None);
        }
        (mapped, nodes)
    } else {
        (
            single_block_runs(
                crate::indirect::collect_legacy_inode_ownership(fs, block_dev, inode_num, inode)?
                    .into_data_blocks(),
            )?,
            Vec::new(),
        )
    };

    // Linux applies EXT4_FREE_BLOCKS_METADATA | EXT4_FREE_BLOCKS_FORGET to
    // directory and non-inline symlink mappings. Their payload blocks carry
    // filesystem structure and must be revoked just like external extent
    // nodes before allocator reuse.
    let mut data = if inode.is_dir() || inode.is_symlink() {
        metadata.append(&mut mapped_runs);
        Vec::new()
    } else {
        mapped_runs
    };
    data.sort_unstable();
    data.dedup();
    metadata.sort_unstable();
    metadata.dedup();
    if runs_overlap(&data, &metadata) {
        return Err(Ext4Error::corrupted().with_operation("inode:owned_block_kind_overlap"));
    }
    Ok(Some(InodeOwnedBlocks { data, metadata }))
}

fn release_inode_owned_blocks<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    owned: InodeOwnedBlocks,
) -> Ext4Result<()> {
    for block in owned.data.into_iter().flat_map(BlockRun::blocks) {
        fs.datablock_cache.invalidate(block);
        fs.free_block(block_dev, block)?;
    }
    for block in owned.metadata.into_iter().flat_map(BlockRun::blocks) {
        block_dev.forget_detached_metadata(block)?;
        fs.datablock_cache.invalidate(block);
        fs.free_block(block_dev, block)?;
    }
    Ok(())
}

fn reap_transaction_credits(
    fs: &Ext4FileSystem,
    inode: &Ext4Inode,
    has_external_xattr: bool,
    revoke_records: usize,
    group_count: usize,
) -> Ext4Result<TransactionCredits> {
    let block_size = u32::try_from(fs.superblock.block_size())
        .map_err(|_| Ext4Error::corrupted().with_operation("orphan:reap_block_size"))?;
    let sectors_per_block = u64::from(block_size / 512);
    if sectors_per_block == 0 {
        return Err(Ext4Error::corrupted().with_operation("orphan:reap_block_size"));
    }
    let huge_file = fs
        .superblock
        .has_feature_ro_compat(Ext4Superblock::EXT4_FEATURE_RO_COMPAT_HUGE_FILE);
    let owned_blocks = inode.blocks_count(block_size, huge_file);
    if has_external_xattr && owned_blocks < sectors_per_block {
        return Err(Ext4Error::corrupted().with_operation("xattr:i_blocks"));
    }
    if owned_blocks == 0 {
        return Ok(TransactionCredits::metadata_with_revokes(
            EMPTY_REAP_TRANSACTION_CREDITS,
            revoke_records,
        ));
    }
    let data_credits = owned_blocks
        .div_ceil(sectors_per_block)
        .clamp(2, REAP_MAX_TRANSACTION_DATA);
    // Each group's block bitmap and descriptor change in this transaction.
    // Loading the bitmaps may also write out ones that were dirty before, as
    // far as the cache has no room. `group_count` leaves out the group of an
    // external xattr block: the base has room for its bitmap and descriptor,
    // and for the dirty bitmaps that loading it and the inode bitmap can
    // write out.
    let cache = fs.bitmap_cache.stats();
    let evicted = (cache.total_entries.saturating_add(group_count))
        .saturating_sub(cache.max_entries)
        .min(cache.dirty_entries);
    let group_credits = group_count
        .checked_mul(2)
        .and_then(|credits| credits.checked_add(evicted))
        .ok_or_else(Ext4Error::overflow)?;
    let metadata_credits = REAP_BASE_TRANSACTION_CREDITS
        .checked_add(
            usize::try_from(data_credits)
                .map_err(|_| Ext4Error::overflow())?
                .max(group_credits),
        )
        .ok_or_else(Ext4Error::overflow)?;
    Ok(TransactionCredits::metadata_with_revokes(
        metadata_credits,
        revoke_records,
    ))
}

fn owned_reap_credits(
    fs: &Ext4FileSystem,
    inode: &Ext4Inode,
    has_external_xattr: bool,
    xattr_revoke_records: usize,
    owned_blocks: &InodeOwnedBlocks,
) -> Ext4Result<TransactionCredits> {
    let revoke_records = xattr_revoke_records
        .checked_add(owned_blocks.revoke_records()?)
        .ok_or_else(Ext4Error::overflow)?;
    let group_count = owned_blocks.group_count(fs)?;
    reap_transaction_credits(fs, inode, has_external_xattr, revoke_records, group_count)
}

fn flush_reap_metadata<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    counters_before: &[GroupCounters],
    orphan_predecessor: Option<InodeNumber>,
) -> Ext4Result<()> {
    fs.flush_changed_group_metadata(block_dev, counters_before)?;
    if let Some(predecessor) = orphan_predecessor {
        fs.inodetable_cache.flush(block_dev, predecessor)?;
    }
    fs.sync_superblock(block_dev)
}

fn free_inode<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    inode_num: InodeNumber,
    inode: &mut Ext4Inode,
) -> Ext4Result<()> {
    truncate_legacy_indirect_mapping_before_free(fs, block_dev, inode_num, inode)?;
    // Only `delete_dir` frees an inode here, and only a directory, whose
    // walk has no run limit, so the plan is always whole.
    let owned_blocks = inode_owned_blocks(fs, block_dev, inode_num, inode)?
        .ok_or_else(|| Ext4Error::corrupted().with_operation("inode:free_unplanned"))?;

    let updated_inode = fs.apply_inode_dtime(block_dev, inode_num, Ext4DtimeUpdate::SetNow)?;

    release_inode_owned_blocks(fs, block_dev, owned_blocks)?;

    *inode = updated_inode;
    inode.i_links_count = 0;
    inode.i_block = [0; 15];
    // A cleared i_block is not an extent tree, even in a freed inode.
    // Offline fsck also inspects free inode records for table corruption.
    inode.i_flags &= !Ext4Inode::EXT4_EXTENTS_FL;
    inode.i_blocks_lo = 0;
    inode.l_i_blocks_high = 0;
    inode.i_size_lo = 0;
    inode.i_size_high = 0;
    fs.finalize_inode_update(
        block_dev,
        inode_num,
        inode,
        Ext4InodeMetadataUpdate::link_count_change(),
    )?;

    fs.free_inode(block_dev, inode_num)
}

/// The runs a reap frees and the credits its transaction needs, or none when
/// the runs pass [`REAP_RUN_LIMIT`]. `xattr` says whether an external
/// attribute block goes too, and how many revoke records it needs.
fn reap_plan<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    inode_num: InodeNumber,
    inode: &mut Ext4Inode,
    (has_xattr, xattr_revokes): (bool, usize),
) -> Ext4Result<Option<(InodeOwnedBlocks, TransactionCredits)>> {
    let Some(owned) = inode_owned_blocks(fs, block_dev, inode_num, inode)? else {
        return Ok(None);
    };
    let credits = owned_reap_credits(fs, inode, has_xattr, xattr_revokes, &owned)?;
    Ok(Some((owned, credits)))
}

/// Reclaims a zero-link inode after the VFS has dropped its final reference.
pub fn reap_unlinked_inode<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    inode_num: InodeNumber,
) -> Ext4Result<()> {
    if !fs.inode_is_allocated_checked(block_dev, inode_num)? {
        return Err(Ext4Error::not_found().with_operation("orphan:reap_unallocated"));
    }
    let mut inode = fs.get_inode_by_num(block_dev, inode_num)?;
    let was_directory = inode.is_dir();
    if inode.i_links_count != 0 {
        return Err(Ext4Error::invalid_input().with_operation("orphan:reap_linked"));
    }
    if !fs.orphan_contains(block_dev, inode_num)? {
        return Err(Ext4Error::not_found().with_operation("orphan:reap_not_listed"));
    }
    preflight_inode_free(fs, block_dev, inode_num, &inode)?;
    // Legacy indirect trees may require their own bounded transaction. The
    // zero-link inode remains durably orphaned across this boundary, so a
    // crash after mapping removal simply resumes the final reap on mount.
    truncate_legacy_indirect_mapping_before_free(fs, block_dev, inode_num, &mut inode)?;
    let external_xattr = read_external_store(block_dev, fs, &inode)?;
    let xattr_revokes = external_store_revoke_records(external_xattr.as_ref());
    let has_xattr = external_xattr.is_some();
    let reap = (has_xattr, xattr_revokes);
    let mut plan = reap_plan(fs, block_dev, inode_num, &mut inode, reap)?;
    // A file with more runs than a plan holds, or in more groups than one
    // transaction can hold, loses its mappings first, in as many
    // transactions as that takes. It stays orphaned, as a legacy inode does
    // above, so a power loss between two of them resumes the reap at mount.
    let fits = match (&plan, block_dev.transaction_credit_limit()?) {
        (None, _) => false,
        (Some(_), None) => true,
        (Some((_, credits)), Some(limit)) => block_dev.transaction_credit_cost(*credits)? <= limit,
    };
    if !fits && inode.is_file() && inode.uses_extents() {
        crate::file::truncate_inode_for_reap(block_dev, fs, inode_num)?;
        inode = fs.get_inode_by_num(block_dev, inode_num)?;
        plan = reap_plan(fs, block_dev, inode_num, &mut inode, reap)?;
    }
    let (owned_blocks, credits) =
        plan.ok_or_else(|| Ext4Error::corrupted().with_operation("orphan:reap_mapping_remains"))?;
    let counters_before = fs.group_counter_snapshot();

    fs.with_metadata_transaction(block_dev, credits, |fs, block_dev| {
        if let Some(external_xattr) = external_xattr {
            release_external_store(block_dev, fs, external_xattr)?;
            inode.set_file_acl(0)?;
        }
        release_inode_owned_blocks(fs, block_dev, owned_blocks)?;

        // Keep i_dtime intact while the inode is on the orphan chain: it is
        // the next-inode pointer, not a wall-clock deletion time.
        inode.i_block = [0; 15];
        inode.i_flags &= !Ext4Inode::EXT4_EXTENTS_FL;
        inode.i_blocks_lo = 0;
        inode.l_i_blocks_high = 0;
        inode.i_size_lo = 0;
        inode.i_size_high = 0;
        fs.finalize_inode_update(
            block_dev,
            inode_num,
            &mut inode,
            Ext4InodeMetadataUpdate::link_count_change(),
        )?;

        let orphan_predecessor = fs.remove_orphan(block_dev, inode_num)?;
        fs.apply_inode_dtime(block_dev, inode_num, Ext4DtimeUpdate::SetNow)?;
        fs.free_inode(block_dev, inode_num)?;
        if was_directory {
            let (group, _) = fs.inode_allocator.global_to_group(inode_num)?;
            let descriptor = fs
                .get_group_desc_mut(group)
                .ok_or_else(Ext4Error::corrupted)?;
            let used = descriptor.used_dirs_count().saturating_sub(1);
            descriptor.bg_used_dirs_count_lo = (used & 0xffff) as u16;
            descriptor.bg_used_dirs_count_hi = (used >> 16) as u16;
        }
        flush_reap_metadata(fs, block_dev, &counters_before, orphan_predecessor)
    })
}

/// Effect on the named slot, independent from later orphan cleanup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoveEffect {
    /// No directory entry was removed from the slot.
    Unchanged,
    /// The selected name was removed; the outcome records the inode and its
    /// remaining link count.
    Removed(UnlinkOutcome),
    /// Editing began, but a journal abort makes rollback unprovable, so the
    /// slot state is unknown.
    Indeterminate,
}

impl NamespaceOutcome<RemoveEffect> {
    pub(crate) fn into_unlink_result(self) -> Ext4Result<UnlinkOutcome> {
        self.completion?;
        match self.effect {
            RemoveEffect::Removed(outcome) => Ok(outcome),
            _ => Err(Ext4Error::corrupted().with_operation("unlink:missing_effect")),
        }
    }
}

pub(crate) fn unlink_inode_at_with_effect<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    device: &mut Jbd2Dev<B>,
    parent: InodeNumber,
    name: FileName<'_>,
) -> NamespaceOutcome<RemoveEffect> {
    NamespaceOutcome::from_atomic_attempt(
        device,
        RemoveEffect::Unchanged,
        RemoveEffect::Indeterminate,
        |device, editing| {
            unlink_inode_at(fs, device, parent, name, editing).map(RemoveEffect::Removed)
        },
    )
}

pub(crate) fn unlink_empty_directory_at_with_effect<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    device: &mut Jbd2Dev<B>,
    parent: InodeNumber,
    name: FileName<'_>,
) -> NamespaceOutcome<RemoveEffect> {
    NamespaceOutcome::from_atomic_attempt(
        device,
        RemoveEffect::Unchanged,
        RemoveEffect::Indeterminate,
        |device, editing| {
            unlink_empty_directory_at(fs, device, parent, name, editing).map(RemoveEffect::Removed)
        },
    )
}

/// Removes one raw name below an already resolved parent directory.
fn unlink_inode_at<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    parent: InodeNumber,
    name: FileName<'_>,
    editing: &mut bool,
) -> Ext4Result<UnlinkOutcome> {
    if name.is_reserved() {
        return Err(Ext4Error::invalid_input().with_operation("unlink:reserved_name"));
    }
    let parent_inode = fs.get_inode_by_num(block_dev, parent)?;
    let entry = find_named_entry_in_parent(fs, block_dev, parent, &parent_inode, name.as_bytes())?;
    let target_inode = fs.get_inode_by_num(block_dev, entry.ino)?;
    if target_inode.is_dir() {
        return Err(Ext4Error::is_dir());
    }

    let new_links = target_inode.decremented_links_count()?;
    if new_links == 0 {
        preflight_inode_free(fs, block_dev, entry.ino, &target_inode)?;
    }
    fs.with_metadata_transaction(block_dev, UNLINK_TRANSACTION_CREDITS, |fs, block_dev| {
        *editing = true;
        remove_named_entry_at(fs, block_dev, parent, &parent_inode, entry, name.as_bytes())?;
        fs.touch_parent_dir_for_entry_change(block_dev, parent)?;
        fs.set_inode_links_count(block_dev, entry.ino, new_links)?;
        if new_links == 0 {
            fs.add_orphan(block_dev, entry.ino)?;
        }
        fs.inodetable_cache.flush(block_dev, parent)?;
        fs.inodetable_cache.flush(block_dev, entry.ino)?;
        if new_links == 0 {
            fs.sync_superblock(block_dev)?;
        }
        Ok(())
    })?;
    Ok(UnlinkOutcome {
        inode: entry.ino,
        remaining_links: new_links,
    })
}

/// Removes an empty directory name while retaining its zero-link inode on the
/// orphan chain until the embedding VFS releases its final live reference.
fn unlink_empty_directory_at<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    parent: InodeNumber,
    name: FileName<'_>,
    editing: &mut bool,
) -> Ext4Result<UnlinkOutcome> {
    if name.is_reserved() {
        return Err(Ext4Error::invalid_input().with_operation("rmdir:reserved_name"));
    }
    let parent_inode = fs.get_inode_by_num(block_dev, parent)?;
    if !parent_inode.is_dir() {
        return Err(Ext4Error::not_dir());
    }
    let entry = find_named_entry_in_parent(fs, block_dev, parent, &parent_inode, name.as_bytes())?;
    let target_inode = fs.get_inode_by_num(block_dev, entry.ino)?;
    if !target_inode.is_dir() {
        return Err(Ext4Error::not_dir().with_operation("rmdir:target"));
    }
    let mut target_for_scan = target_inode;
    if !is_dir_empty(fs, block_dev, entry.ino, &mut target_for_scan)? {
        return Err(Ext4Error::not_empty());
    }
    preflight_inode_free(fs, block_dev, entry.ino, &target_inode)?;
    let parent_new_links = parent_inode.links_count_after_removing_directories(1)?;

    fs.with_metadata_transaction(block_dev, UNLINK_TRANSACTION_CREDITS, |fs, block_dev| {
        *editing = true;
        remove_named_entry_at(fs, block_dev, parent, &parent_inode, entry, name.as_bytes())?;
        let mut unlinked_target = target_inode;
        unlinked_target.i_links_count = 0;
        unlinked_target.i_size_lo = 0;
        unlinked_target.i_size_high = 0;
        fs.finalize_inode_update(
            block_dev,
            entry.ino,
            &mut unlinked_target,
            Ext4InodeMetadataUpdate::link_count_change(),
        )?;
        fs.add_orphan(block_dev, entry.ino)?;
        fs.set_inode_links_count(block_dev, parent, parent_new_links)?;
        fs.touch_parent_dir_for_entry_change(block_dev, parent)?;
        fs.inodetable_cache.flush(block_dev, entry.ino)?;
        fs.inodetable_cache.flush(block_dev, parent)?;
        fs.sync_superblock(block_dev)?;
        Ok(())
    })?;
    Ok(UnlinkOutcome {
        inode: entry.ino,
        remaining_links: 0,
    })
}

/// Remove a non-directory link from its parent directory.
pub fn unlink<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    link_path: &str,
) -> Ext4Result<UnlinkOutcome> {
    // Resolve the parent directory and target entry before mutating link
    // counts or directory contents.
    let norm_path = normalize_path(link_path);
    let (parent_path, child_name) = if let Some(pos) = norm_path.rfind('/') {
        let parent = if pos == 0 {
            "/".to_string()
        } else {
            norm_path[..pos].to_string()
        };
        let child = norm_path[pos + 1..].to_string();
        (parent, child)
    } else {
        ("/".to_string(), norm_path)
    };

    let (parent_ino, _) = match get_inode_with_num(fs, block_dev, &parent_path)? {
        Some(v) => v,
        None => return Err(Ext4Error::not_found()),
    };
    unlink_inode_at_with_effect(
        fs,
        block_dev,
        parent_ino,
        FileName::new(child_name.as_bytes())?,
    )
    .into_unlink_result()
}

fn remove_dentry_in_dir_block(
    superblock: &Ext4Superblock,
    parent_ino_num: InodeNumber,
    parent_inode: &Ext4Inode,
    data: &mut [u8],
    entry: ParentDirEntry,
    name_bytes: &[u8],
) -> Ext4Result<bool> {
    let block_bytes = data.len();
    let entries_end = if crate::crc32c::ext4_superblock_has_metadata_csum(superblock) {
        block_bytes
            .checked_sub(usize::from(Ext4DirEntryTail::TAIL_LEN))
            .ok_or_else(|| Ext4Error::corrupted().with_operation("directory:delete_block_size"))?
    } else {
        block_bytes
    };
    let mut offset = 0usize;
    let mut previous = None;

    while offset < entries_end {
        let header = data
            .get(offset..offset + 8)
            .ok_or_else(|| Ext4Error::corrupted().with_operation("directory:delete_header"))?;
        let inode = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
        let record_len =
            decode_directory_record_length(u16::from_le_bytes([header[4], header[5]]), block_bytes);
        let name_len = usize::from(header[6]);
        let record_end = offset.checked_add(record_len).ok_or_else(|| {
            Ext4Error::corrupted().with_operation("directory:delete_record_overflow")
        })?;
        let name_end = offset
            .checked_add(8)
            .and_then(|start| start.checked_add(name_len))
            .ok_or_else(Ext4Error::overflow)?;
        if record_len < 8
            || !record_len.is_multiple_of(4)
            || record_end > entries_end
            || name_end > record_end
        {
            return Err(Ext4Error::corrupted().with_operation("directory:delete_record"));
        }

        if offset == entry.offset {
            if inode != entry.ino.raw() || &data[offset + 8..name_end] != name_bytes {
                return Ok(false);
            }
            if let Some(previous_offset) = previous {
                let previous_raw_len =
                    u16::from_le_bytes([data[previous_offset + 4], data[previous_offset + 5]]);
                let previous_len = decode_directory_record_length(previous_raw_len, block_bytes);
                let merged_len = previous_len
                    .checked_add(record_len)
                    .ok_or_else(Ext4Error::overflow)?;
                let encoded =
                    encode_directory_record_length(merged_len, block_bytes).ok_or_else(|| {
                        Ext4Error::corrupted().with_operation("directory:delete_merged_rec_len")
                    })?;
                data[previous_offset + 4..previous_offset + 6]
                    .copy_from_slice(&encoded.to_le_bytes());
                data[offset..record_end].fill(0);
            } else {
                data[offset..offset + 4].fill(0);
                data[offset + 6..record_end].fill(0);
            }
            update_ext4_dirblock_csum32(
                superblock,
                parent_ino_num.raw(),
                parent_inode.i_generation,
                data,
            );
            return Ok(true);
        }
        if offset > entry.offset {
            return Ok(false);
        }
        previous = Some(offset);
        offset = record_end;
    }

    if offset != entries_end {
        return Err(Ext4Error::corrupted().with_operation("directory:delete_coverage"));
    }
    Ok(false)
}

fn try_remove_dentry_in_block<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    parent_ino_num: InodeNumber,
    parent_inode: &Ext4Inode,
    entry: ParentDirEntry,
    name_bytes: &[u8],
) -> Ext4Result<bool> {
    let superblock = &fs.superblock;
    let mut remove_result = Ok(false);
    fs.datablock_cache
        .modify_metadata(block_dev, entry.phys, |data| {
            remove_result = remove_dentry_in_dir_block(
                superblock,
                parent_ino_num,
                parent_inode,
                data,
                entry,
                name_bytes,
            );
        })?;
    let removed = remove_result?;
    if removed {
        fs.datablock_cache.flush_metadata(block_dev, entry.phys)?;
    }
    Ok(removed)
}

/// Finds a child name in `parent_inode` with one directory scan (htree or linear).
pub(crate) fn find_named_entry_in_parent<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    parent_ino: InodeNumber,
    parent_inode: &Ext4Inode,
    name_bytes: &[u8],
) -> Ext4Result<ParentDirEntry> {
    let mut reader = MountedDirectoryRead::new(fs, block_dev, parent_ino, *parent_inode);
    find_named_entry(&mut reader, name_bytes)
}

/// Removes a dentry on a block returned by [`find_named_entry_in_parent`].
pub(crate) fn remove_named_entry_at<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    parent_ino: InodeNumber,
    parent_inode: &Ext4Inode,
    entry: ParentDirEntry,
    name_bytes: &[u8],
) -> Ext4Result<()> {
    if try_remove_dentry_in_block(fs, block_dev, parent_ino, parent_inode, entry, name_bytes)? {
        Ok(())
    } else {
        Err(Ext4Error::not_found())
    }
}

/// Replaces the inode and file type of an existing, precisely located dentry.
pub(crate) fn replace_named_entry_at<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    parent_ino: InodeNumber,
    parent_inode: &Ext4Inode,
    entry: ParentDirEntry,
    name_bytes: &[u8],
    replacement: DentryReplacement,
) -> Ext4Result<()> {
    let superblock = &fs.superblock;
    let mut replaced = false;
    fs.datablock_cache
        .modify_metadata(block_dev, entry.phys, |data| {
            let offset = entry.offset;
            let Some(header) = data.get(offset..offset + 8) else {
                return;
            };
            let inode = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
            let record_len = decode_directory_record_length(
                u16::from_le_bytes([header[4], header[5]]),
                data.len(),
            );
            let name_len = usize::from(header[6]);
            let Some(record_end) = offset.checked_add(record_len) else {
                return;
            };
            let Some(name_end) = offset.checked_add(8 + name_len) else {
                return;
            };
            if record_len < 8
                || record_end > data.len()
                || name_end > record_end
                || inode != entry.ino.raw()
                || &data[offset + 8..name_end] != name_bytes
            {
                return;
            }

            data[offset..offset + 4].copy_from_slice(&replacement.inode.raw().to_le_bytes());
            data[offset + 7] = replacement.file_type;
            if parent_inode.is_htree_indexed() && (name_bytes == b"." || name_bytes == b"..") {
                // Dot entries live in the index root, whose checksum is not
                // the ordinary leaf dirent-tail checksum.
                if !crate::checksum::update_ext4_dx_checksum(
                    superblock,
                    parent_ino.raw(),
                    parent_inode.i_generation,
                    data,
                ) {
                    data[offset..offset + 4].copy_from_slice(&entry.ino.raw().to_le_bytes());
                    data[offset + 7] = entry.file_type;
                    return;
                }
            } else {
                update_ext4_dirblock_csum32(
                    superblock,
                    parent_ino.raw(),
                    parent_inode.i_generation,
                    data,
                );
            }
            replaced = true;
        })?;
    if replaced {
        fs.datablock_cache.flush_metadata(block_dev, entry.phys)?;
        Ok(())
    } else {
        Err(Ext4Error::corrupted().with_operation("directory:stale_entry_location"))
    }
}

fn remove_inodeentry_from_parentdir<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    parent_path: &str,
    child_name: &str,
) -> Ext4Result<()> {
    let parent_info = match get_inode_with_num(fs, block_dev, parent_path)? {
        Some(v) => v,
        None => return Err(Ext4Error::not_found()),
    };
    let (parent_ino_num, parent_inode) = parent_info;

    let entry = find_named_entry_in_parent(
        fs,
        block_dev,
        parent_ino_num,
        &parent_inode,
        child_name.as_bytes(),
    )?;
    remove_named_entry_at(
        fs,
        block_dev,
        parent_ino_num,
        &parent_inode,
        entry,
        child_name.as_bytes(),
    )?;
    fs.touch_parent_dir_for_entry_change(block_dev, parent_ino_num)?;
    Ok(())
}

/// Remove a directory tree.
pub fn delete_dir<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    path: &str,
) -> Ext4Result<()> {
    #[derive(Clone)]
    struct DirFrame {
        path: alloc::string::String,
        ino_num: InodeNumber,
        inode: Ext4Inode,
        parent_path: Option<alloc::string::String>,
        name_in_parent: Option<alloc::string::String>,
        stage: u8, // 0=scan, 1=cleanup
    }

    let norm_path = normalize_path(path);
    if norm_path == "/" {
        return Err(Ext4Error::busy());
    }
    let (root_ino_num, root_inode) = match get_file_inode(fs, block_dev, &norm_path) {
        Ok(Some(v)) => v,
        Ok(None) => return Err(Ext4Error::not_found()),
        Err(e) => return Err(e),
    };
    if !root_inode.is_dir() {
        return Err(Ext4Error::not_dir());
    }

    let (parent_path, child_name) = if norm_path == "/" {
        (None, None)
    } else if let Some(pos) = norm_path.rfind('/') {
        let parent = if pos == 0 {
            "/".to_string()
        } else {
            norm_path[..pos].to_string()
        };
        let child = norm_path[pos + 1..].to_string();
        (Some(parent), Some(child))
    } else {
        (Some("/".to_string()), Some(norm_path.clone()))
    };

    let mut stack: Vec<DirFrame> = Vec::new();
    stack.push(DirFrame {
        path: norm_path,
        ino_num: root_ino_num,
        inode: root_inode,
        parent_path,
        name_in_parent: child_name,
        stage: 0,
    });

    // Walk the directory tree with an explicit stack so deep trees do not rely
    // on recursion.
    while let Some(mut frame) = stack.pop() {
        // Stage 0 scans children and pushes subdirectories for a depth-first
        // traversal.
        if frame.stage == 0 {
            let dir_blocks = resolve_inode_blocks(fs, block_dev, frame.ino_num, &mut frame.inode)?;

            let mut to_descend: Vec<(
                alloc::string::String,
                InodeNumber,
                Ext4Inode,
                alloc::string::String,
            )> = Vec::new();
            let mut removed_child_dirs: u32 = 0;

            for &phys in dir_blocks.values() {
                // Collect child entries first to avoid nested mutable borrows of
                // `fs` while the data-block cache entry is live.
                let mut child_entries: Vec<(InodeNumber, alloc::string::String)> = Vec::new();
                {
                    let cached = fs.datablock_cache.get_or_load(block_dev, phys)?;
                    let data = &cached.data;
                    let iter = DirEntryIterator::new(data);
                    for (entry, _) in iter {
                        if entry.is_dot() || entry.is_dotdot() {
                            continue;
                        }
                        let child_name_bytes = entry.name.to_vec();
                        let child_name_str = match core::str::from_utf8(&child_name_bytes) {
                            Ok(s) => s,
                            Err(_) => {
                                continue;
                            }
                        };
                        let child_ino =
                            InodeNumber::new(entry.inode).map_err(|_| Ext4Error::corrupted())?;
                        child_entries.push((child_ino, child_name_str.to_string()));
                    }
                }

                for (child_ino, child_name) in child_entries {
                    let child_path = if frame.path == "/" {
                        alloc::format!("/{child_name}")
                    } else {
                        alloc::format!("{}/{}", frame.path, child_name)
                    };

                    let child_inode = fs.get_inode_by_num(block_dev, child_ino)?;

                    // Delete non-directory children immediately. Directories are
                    // deferred to the DFS stack.
                    if !child_inode.is_dir() {
                        delete_file(fs, block_dev, &child_path)?;
                        continue;
                    }

                    removed_child_dirs = removed_child_dirs
                        .checked_add(1)
                        .ok_or_else(Ext4Error::overflow)?;
                    to_descend.push((child_path, child_ino, child_inode, child_name));
                }
            }

            if removed_child_dirs != 0 {
                let current_inode = fs.get_inode_by_num(block_dev, frame.ino_num)?;
                let new_links =
                    current_inode.links_count_after_removing_directories(removed_child_dirs)?;
                fs.set_inode_links_count(block_dev, frame.ino_num, new_links)?;
            }

            // Push children in reverse so traversal order remains stable.
            let parent_path_for_children = frame.path.clone();

            frame.stage = 1;
            stack.push(frame);

            for (child_path, child_ino, child_inode, child_name) in to_descend.into_iter().rev() {
                stack.push(DirFrame {
                    path: child_path,
                    ino_num: child_ino,
                    inode: child_inode,
                    parent_path: Some(parent_path_for_children.clone()),
                    name_in_parent: Some(child_name),
                    stage: 0,
                });
            }
            continue;
        }

        // Stage 1 runs after all children are removed, so the directory should
        // now contain only `.` and `..`.
        let mut cur_inode = fs.get_inode_by_num(block_dev, frame.ino_num)?;

        // Remove the entry from the parent directory and then fix the parent's
        // directory link count.
        if let (Some(pp), Some(name)) = (&frame.parent_path, &frame.name_in_parent) {
            remove_inodeentry_from_parentdir(fs, block_dev, pp, name)?;

            let (pino, parent_inode) =
                get_inode_with_num(fs, block_dev, pp)?.ok_or(Ext4Error::corrupted())?;
            let parent_new_links = parent_inode.decremented_links_count()?;
            fs.set_inode_links_count(block_dev, pino, parent_new_links)?;
        }

        free_inode(fs, block_dev, frame.ino_num, &mut cur_inode)?;

        // Keep the group-descriptor directory count in sync with the removal.
        let (group_idx, _idx_in_group) = fs.inode_allocator.global_to_group(frame.ino_num)?;
        if let Some(desc) = fs.get_group_desc_mut(group_idx) {
            let before = desc.used_dirs_count();
            let new_count = before.saturating_sub(1);
            desc.bg_used_dirs_count_lo = (new_count & 0xFFFF) as u16;
            desc.bg_used_dirs_count_hi = (new_count >> 16) as u16;
        }
    }

    Ok(())
}

/// Check whether a directory inode is empty (contains only `.` and `..`).
///
/// Returns `Ok(true)` if the directory has no real children, `Ok(false)` otherwise.
fn checked_directory_record(
    data: &[u8],
    offset: usize,
    inode_count: u32,
) -> Ext4Result<(u32, &[u8], usize)> {
    const HEADER_LEN: usize = 8;
    const MIN_RECORD_LEN: usize = 12;

    let header = data
        .get(offset..offset + HEADER_LEN)
        .ok_or_else(|| Ext4Error::corrupted().with_operation("directory:record_header"))?;
    let inode = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    let record_len =
        decode_directory_record_length(u16::from_le_bytes([header[4], header[5]]), data.len());
    let name_len = usize::from(header[6]);
    let minimum_len = HEADER_LEN
        .checked_add(name_len)
        .and_then(|length| length.checked_add(3))
        .map(|length| length & !3)
        .ok_or_else(Ext4Error::overflow)?;
    let record_end = offset
        .checked_add(record_len)
        .ok_or_else(Ext4Error::overflow)?;
    let name_end = offset
        .checked_add(HEADER_LEN)
        .and_then(|start| start.checked_add(name_len))
        .ok_or_else(Ext4Error::overflow)?;
    let last_valid_start = data.len().saturating_sub(MIN_RECORD_LEN);
    if record_len < HEADER_LEN
        || !record_len.is_multiple_of(4)
        || record_len < minimum_len
        || record_end > data.len()
        || (record_end > last_valid_start && record_end != data.len())
        || name_end > record_end
        || inode > inode_count
    {
        return Err(Ext4Error::corrupted().with_operation("directory:record"));
    }
    Ok((inode, &data[offset + HEADER_LEN..name_end], record_end))
}

/// Returns whether a directory contains only `.` and `..` entries.
///
/// Validates directory-block checksums and the leading `.` and `..`
/// records. Returns false on the first other live entry, and errors when
/// `inode_num` is not a directory or its metadata is corrupted.
pub fn is_dir_empty<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    inode_num: InodeNumber,
    inode: &mut Ext4Inode,
) -> Ext4Result<bool> {
    const DOT_RECORD_LEN: u64 = 12;
    const DOTDOT_RECORD_LEN: u64 = 12;

    if !inode.is_dir() {
        return Err(Ext4Error::not_dir());
    }
    let directory_size = fs.inode_size(inode);
    if directory_size < DOT_RECORD_LEN + DOTDOT_RECORD_LEN {
        return Err(Ext4Error::corrupted().with_operation("directory:empty_size"));
    }

    let block_size = fs.block_size();
    let total_blocks = directory_size.div_ceil(block_size as u64);
    let dir_blocks = resolve_inode_blocks(fs, block_dev, inode_num, inode)?;
    if !dir_blocks.contains_key(&0) {
        return Err(Ext4Error::corrupted().with_operation("directory:first_block_hole"));
    }
    let superblock = fs.superblock;
    let inode_count = superblock.s_inodes_count;
    let generation = inode.i_generation;
    let indexed = inode.is_htree_indexed();
    let mut first_block_entries = 0usize;

    for logical in 0..total_blocks {
        let logical = u32::try_from(logical).map_err(|_| Ext4Error::file_too_large())?;
        let Some(&phys) = dir_blocks.get(&logical) else {
            continue;
        };
        let cached = fs.datablock_cache.get_or_load(block_dev, phys)?;
        let data = &cached.data;
        let dx_checksum = if indexed {
            crate::checksum::verify_ext4_dx_checksum(&superblock, inode_num.raw(), generation, data)
        } else {
            None
        };
        let checksum_ok = dx_checksum.unwrap_or_else(|| {
            let has_required_tail = !crate::crc32c::ext4_superblock_has_metadata_csum(&superblock)
                || data.get(data.len().saturating_sub(5)) == Some(&Ext4DirEntryTail::RESERVED_FT);
            has_required_tail
                && crate::checksum::verify_ext4_dirblock_checksum(
                    &superblock,
                    inode_num.raw(),
                    generation,
                    data,
                )
        });
        if !checksum_ok {
            return Err(Ext4Error::checksum().with_operation("directory:block"));
        };

        let mut offset = 0usize;
        while offset < data.len() {
            let (entry_inode, name, next_offset) =
                checked_directory_record(data, offset, inode_count)?;
            if logical == 0 && first_block_entries == 0 {
                if entry_inode != inode_num.raw() || name != b"." {
                    return Err(Ext4Error::corrupted().with_operation("directory:dot"));
                }
                first_block_entries += 1;
            } else if logical == 0 && first_block_entries == 1 {
                if entry_inode == 0 || name != b".." {
                    return Err(Ext4Error::corrupted().with_operation("directory:dotdot"));
                }
                first_block_entries += 1;
            } else if entry_inode != 0 {
                return Ok(false);
            }
            offset = next_offset;
        }
    }
    if first_block_entries != 2 {
        return Err(Ext4Error::corrupted().with_operation("directory:dot_entries"));
    }
    Ok(true)
}

/// Remove a non-directory inode from its parent directory.
pub fn delete_file<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    block_dev: &mut Jbd2Dev<B>,
    path: &str,
) -> Ext4Result<()> {
    let outcome = unlink(fs, block_dev, path)?;
    if outcome.requires_reap() {
        reap_unlinked_inode(fs, block_dev, outcome.inode)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "USE_MULTILEVEL_CACHE")]
    mod xattr_group;

    use super::*;
    use crate::entries::{Ext4DirEntry2, decode_directory_record_length};

    fn write_directory_record(
        block: &mut [u8],
        offset: usize,
        inode: u32,
        record_len: u16,
        file_type: u8,
        name: &[u8],
    ) {
        block[offset..offset + 4].copy_from_slice(&inode.to_le_bytes());
        block[offset + 4..offset + 6].copy_from_slice(&record_len.to_le_bytes());
        block[offset + 6] = name.len() as u8;
        block[offset + 7] = file_type;
        block[offset + 8..offset + 8 + name.len()].copy_from_slice(name);
    }

    #[test]
    fn delete_merges_the_previous_record_and_wipes_the_removed_record() {
        let mut block = alloc::vec![0xa5; 4096];
        write_directory_record(
            &mut block,
            0,
            11,
            16,
            Ext4DirEntry2::EXT4_FT_REG_FILE,
            b"before",
        );
        write_directory_record(
            &mut block,
            16,
            12,
            16,
            Ext4DirEntry2::EXT4_FT_REG_FILE,
            b"target",
        );
        write_directory_record(
            &mut block,
            32,
            13,
            4064,
            Ext4DirEntry2::EXT4_FT_REG_FILE,
            b"after",
        );
        let superblock = Ext4Superblock {
            s_feature_ro_compat: 0,
            ..Default::default()
        };
        let parent_ino = InodeNumber::new(2).expect("valid parent inode");
        let parent_inode = Ext4Inode {
            i_generation: 7,
            ..Default::default()
        };
        let entry = ParentDirEntry {
            ino: InodeNumber::new(12).expect("valid target inode"),
            phys: AbsoluteBN::new(1),
            offset: 16,
            file_type: Ext4DirEntry2::EXT4_FT_REG_FILE,
        };

        assert!(
            remove_dentry_in_dir_block(
                &superblock,
                parent_ino,
                &parent_inode,
                &mut block,
                entry,
                b"target",
            )
            .expect("delete target record")
        );
        assert_eq!(
            decode_directory_record_length(u16::from_le_bytes([block[4], block[5]]), block.len()),
            32
        );
        assert_eq!(&block[16..32], &[0; 16]);
        assert_eq!(u32::from_le_bytes(block[32..36].try_into().unwrap()), 13);
    }

    #[test]
    fn delete_first_record_preserves_compact_record_length() {
        let mut block = alloc::vec![0xa5; 65_536];
        write_directory_record(
            &mut block,
            0,
            12,
            0,
            Ext4DirEntry2::EXT4_FT_REG_FILE,
            b"target",
        );
        let superblock = Ext4Superblock {
            s_feature_ro_compat: 0,
            ..Default::default()
        };
        let parent_ino = InodeNumber::new(2).expect("valid parent inode");
        let parent_inode = Ext4Inode::default();
        let entry = ParentDirEntry {
            ino: InodeNumber::new(12).expect("valid target inode"),
            phys: AbsoluteBN::new(1),
            offset: 0,
            file_type: Ext4DirEntry2::EXT4_FT_REG_FILE,
        };

        assert!(
            remove_dentry_in_dir_block(
                &superblock,
                parent_ino,
                &parent_inode,
                &mut block,
                entry,
                b"target",
            )
            .expect("delete first target record")
        );
        assert_eq!(u32::from_le_bytes(block[..4].try_into().unwrap()), 0);
        assert_eq!(u16::from_le_bytes(block[4..6].try_into().unwrap()), 0);
        assert!(block[6..].iter().all(|byte| *byte == 0));
    }

    // ---- block runs ----

    fn run(start: u64, len: u32) -> BlockRun {
        BlockRun::new(AbsoluteBN::new(start), len).unwrap().unwrap()
    }

    #[test]
    fn runs_overlap_when_they_share_a_block() {
        assert!(!runs_overlap(&[run(10, 5)], &[run(15, 1)]));
        assert!(!runs_overlap(&[run(15, 1)], &[run(10, 5)]));
        assert!(runs_overlap(&[run(10, 5)], &[run(14, 1)]));
        assert!(runs_overlap(&[run(14, 1)], &[run(10, 5)]));
        // A run is passed over only once no later run of the other list can
        // reach it, even when runs within a list overlap.
        assert!(runs_overlap(
            &[run(1, 2), run(2, 100)],
            &[run(5, 1), run(50, 1)]
        ));
        assert!(!runs_overlap(
            &[run(1, 2), run(2, 10)],
            &[run(0, 1), run(12, 1)]
        ));
        assert!(!runs_overlap(&[], &[run(0, 1)]));
    }

    #[test]
    fn a_run_is_empty_or_ends_at_a_block_number() {
        assert_eq!(BlockRun::new(AbsoluteBN::new(7), 0).unwrap(), None);
        assert_eq!(
            BlockRun::new(AbsoluteBN::new(u64::MAX - 2), 3)
                .unwrap_err()
                .kind(),
            Ext4ErrorKind::Overflow
        );
        let blocks: Vec<u64> = run(7, 3).blocks().map(AbsoluteBN::raw).collect();
        assert_eq!(blocks, [7, 8, 9]);
        assert_eq!(run(7, 3).last(), AbsoluteBN::new(9));
    }

    mod mounted {
        use alloc::{vec, vec::Vec};

        use super::{super::*, run};
        use crate::{
            BLOCK_SIZE, DeviceCapabilities, DeviceGeometry, PreallocationOptions, SectorId,
            dir::get_inode_with_num, file::preallocate_inode, mkfile, mkfs, runtime::Clock,
        };

        struct MemoryDevice {
            bytes: Vec<u8>,
        }

        impl BlockIo for MemoryDevice {
            fn write(&mut self, buffer: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
                let start = sector.as_usize()? * BLOCK_SIZE;
                let end = start + buffer.len();
                self.bytes
                    .get_mut(start..end)
                    .ok_or_else(Ext4Error::io)?
                    .copy_from_slice(buffer);
                Ok(())
            }

            fn read(&mut self, buffer: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
                let start = sector.as_usize()? * BLOCK_SIZE;
                let end = start + buffer.len();
                buffer.copy_from_slice(self.bytes.get(start..end).ok_or_else(Ext4Error::io)?);
                Ok(())
            }

            fn geometry(&self) -> DeviceGeometry {
                DeviceGeometry::new(BLOCK_SIZE as u32, (self.bytes.len() / BLOCK_SIZE) as u64)
            }

            fn capabilities(&self) -> DeviceCapabilities {
                DeviceCapabilities {
                    flush: true,
                    ..DeviceCapabilities::default()
                }
            }

            fn flush(&mut self) -> Ext4Result<()> {
                Ok(())
            }
        }

        impl Clock for MemoryDevice {
            fn now(&self) -> Ext4Result<Ext4Timestamp> {
                Ok(Ext4Timestamp::new(1_700_000_000, 0))
            }
        }

        fn mounted() -> (Jbd2Dev<MemoryDevice>, Ext4FileSystem) {
            let device = MemoryDevice {
                bytes: vec![0; 16 * 1024 * BLOCK_SIZE],
            };
            let mut journal = Jbd2Dev::initial_jbd2dev(0, device, true);
            mkfs(&mut journal).expect("mkfs");
            let filesystem = Ext4FileSystem::mount(&mut journal).expect("mount");
            (journal, filesystem)
        }

        fn lookup(
            fs: &mut Ext4FileSystem,
            dev: &mut Jbd2Dev<MemoryDevice>,
            path: &str,
        ) -> (InodeNumber, Ext4Inode) {
            get_inode_with_num(fs, dev, path)
                .expect("lookup")
                .expect("present")
        }

        fn blocks(runs: &[BlockRun]) -> usize {
            runs.iter().map(|run| run.len as usize).sum()
        }

        /// A reap holds one run per extent, so its memory does not grow with
        /// the blocks a preallocation reserves.
        #[test]
        fn owned_blocks_of_a_preallocated_file_are_one_run_per_extent() {
            let (mut dev, mut fs) = mounted();
            mkfile(&mut dev, &mut fs, "/f", None, None).unwrap();
            let (number, _) = lookup(&mut fs, &mut dev, "/f");
            let len = 4096 * BLOCK_SIZE as u64;
            preallocate_inode(
                &mut dev,
                &mut fs,
                number,
                0,
                len,
                PreallocationOptions::KEEP_SIZE,
            )
            .unwrap();
            let (_, mut inode) = lookup(&mut fs, &mut dev, "/f");
            let extents = ExtentTree::with_filesystem(&mut inode, &fs, number)
                .all_extents(&mut dev)
                .unwrap();
            let owned = inode_owned_blocks(&mut fs, &mut dev, number, &mut inode)
                .unwrap()
                .unwrap();
            assert_eq!(blocks(&owned.data), 4096);
            assert_eq!(owned.revoke_records().unwrap(), blocks(&owned.metadata));
            assert_eq!(owned.data.len(), extents.len());
            assert!(owned.data.len() < 8, "{} runs", owned.data.len());
        }

        /// A regular file whose runs pass the limit has no plan, so a reap
        /// holds at most the limit's worth of runs, however many extents the
        /// file has.
        /// A file with exactly the limit's worth is still planned.
        #[test]
        fn owned_blocks_of_a_file_past_the_run_limit_are_not_planned() {
            let (mut dev, mut fs) = mounted();
            mkfile(&mut dev, &mut fs, "/f", None, None).unwrap();
            let (number, _) = lookup(&mut fs, &mut dev, "/f");
            let owned = |dev: &mut Jbd2Dev<MemoryDevice>, fs: &mut Ext4FileSystem| {
                let (_, mut inode) = lookup(fs, dev, "/f");
                inode_owned_blocks(fs, dev, number, &mut inode).unwrap()
            };
            // Every other block, so that each preallocation is its own extent.
            let mut extents = 0;
            let mut planned_at_the_limit = false;
            while extents <= REAP_RUN_LIMIT {
                preallocate_inode(
                    &mut dev,
                    &mut fs,
                    number,
                    2 * extents as u64 * BLOCK_SIZE as u64,
                    BLOCK_SIZE as u64,
                    PreallocationOptions::KEEP_SIZE,
                )
                .unwrap();
                extents += 1;
                if extents == REAP_RUN_LIMIT / 2 {
                    let plan = owned(&mut dev, &mut fs).unwrap();
                    assert_eq!(blocks(&plan.data), extents);
                }
                // The tree's nodes are runs too, so the limit falls a few
                // extents before the extent count reaches it.
                if extents + 8 >= REAP_RUN_LIMIT
                    && let Some(plan) = owned(&mut dev, &mut fs)
                {
                    let runs = plan.data.len() + plan.metadata.len();
                    assert!(runs <= REAP_RUN_LIMIT, "{runs} runs");
                    planned_at_the_limit |= runs == REAP_RUN_LIMIT;
                }
            }
            assert!(planned_at_the_limit);
            assert!(owned(&mut dev, &mut fs).is_none());
        }

        #[test]
        fn a_run_counts_every_group_it_crosses() {
            let (_device, fs) = mounted();
            let per_group = u64::from(fs.superblock.s_blocks_per_group);
            let first = u64::from(fs.superblock.s_first_data_block);
            let owned = InodeOwnedBlocks {
                data: vec![run(first + per_group - 1, 2)],
                metadata: Vec::new(),
            };
            assert_eq!(owned.group_count(&fs).unwrap(), 2);
            let owned = InodeOwnedBlocks {
                data: vec![run(first, 1)],
                metadata: vec![run(first + 1, 1)],
            };
            assert_eq!(owned.group_count(&fs).unwrap(), 1);
        }

        /// Extents of a corrupt image may share blocks. Each shared block is
        /// freed once: the second free finds its bit clear and changes
        /// nothing, so the free counts rise by the blocks the runs cover
        /// together.
        #[test]
        fn partly_overlapping_runs_free_each_block_once() {
            let (mut dev, mut fs) = mounted();
            let blocks = fs.alloc_blocks(&mut dev, 4).unwrap();
            let start = blocks[0].raw();
            assert_eq!(
                blocks.iter().map(|block| block.raw()).collect::<Vec<_>>(),
                [start, start + 1, start + 2, start + 3]
            );
            let (group, _) = fs.block_allocator.global_to_group(blocks[0]).unwrap();
            let group_free =
                |fs: &Ext4FileSystem| fs.get_group_desc(group).unwrap().free_blocks_count();
            let (filesystem_before, group_before) =
                (fs.superblock.free_blocks_count(), group_free(&fs));
            let owned = InodeOwnedBlocks {
                data: vec![run(start, 3), run(start + 1, 3)],
                metadata: Vec::new(),
            };
            release_inode_owned_blocks(&mut fs, &mut dev, owned).unwrap();
            assert_eq!(fs.superblock.free_blocks_count(), filesystem_before + 4);
            assert_eq!(group_free(&fs), group_before + 4);
        }
    }
}
