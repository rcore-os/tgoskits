//! Typed hole-punching, zeroing, and allocation entry points.

use super::{
    legacy_removal::punch_legacy_blocks,
    removal::{
        commit_extent_mapping_removal, extent_removal_restart_limit,
        prepare_extent_mapping_removal, remove_extent_mapping_with_restarts,
    },
    transaction::{
        MetadataTransactionStart, MetadataTransactionStep, finalize_restarted_inode_update,
    },
    zero::zero_partial_mapped_blocks,
    *,
};

/// Options for converting a byte range to unwritten extents.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ZeroRangeOptions {
    /// Preserve the current visible file size while zeroing the range.
    pub keep_size: bool,
}

impl ZeroRangeOptions {
    /// Extends the visible file size when the zeroed range lies past it.
    pub const EXTEND_SIZE: Self = Self { keep_size: false };
    /// Preserves the visible file size while zeroing the range.
    pub const KEEP_SIZE: Self = Self { keep_size: true };
}

/// One Linux-compatible allocation or mapping operation on a file range.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RangeOperation {
    /// Reserves unwritten extents for the range.
    Allocate(PreallocationOptions),
    /// Releases complete blocks inside the range without changing file size.
    PunchHole,
    /// Zeroes the range using unwritten extents for complete blocks and
    /// explicit zeroing for partial boundary blocks.
    Zero(ZeroRangeOptions),
    /// Removes a cluster-aligned byte range and shifts following data left.
    Collapse,
    /// Inserts zero-filled space at a cluster-aligned offset and shifts
    /// following data right.
    Insert,
}

/// Applies a typed byte-range operation to an already resolved inode.
pub fn operate_inode_range<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    offset: u64,
    len: u64,
    operation: RangeOperation,
) -> Ext4Result<()> {
    operate_inode_range_with_policy(
        device,
        fs,
        inode_num,
        offset,
        len,
        operation,
        crate::file::WriteTimestampPolicy::UpdateWriteAccess,
    )
}

/// Applies a typed byte-range operation under an explicit timestamp/privilege policy.
pub(crate) fn operate_inode_range_with_policy<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    offset: u64,
    len: u64,
    operation: RangeOperation,
    timestamps: crate::file::WriteTimestampPolicy,
) -> Ext4Result<()> {
    match operation {
        RangeOperation::Allocate(options) => {
            preallocate_inode_with_policy(device, fs, inode_num, offset, len, options, timestamps)
        }
        RangeOperation::PunchHole => {
            punch_hole_inode_with_policy(device, fs, inode_num, offset, len, timestamps)
        }
        RangeOperation::Zero(options) => {
            zero_range_inode_with_policy(device, fs, inode_num, offset, len, options, timestamps)
        }
        RangeOperation::Collapse => {
            shift::collapse_range_inode_with_policy(device, fs, inode_num, offset, len, timestamps)
        }
        RangeOperation::Insert => {
            shift::insert_range_inode_with_policy(device, fs, inode_num, offset, len, timestamps)
        }
    }
}

/// Releases complete blocks inside a byte range while preserving file size.
pub fn punch_hole_inode<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    offset: u64,
    len: u64,
) -> Ext4Result<()> {
    punch_hole_inode_with_policy(
        device,
        fs,
        inode_num,
        offset,
        len,
        crate::file::WriteTimestampPolicy::UpdateWriteAccess,
    )
}

fn punch_hole_inode_with_policy<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    offset: u64,
    len: u64,
    timestamps: crate::file::WriteTimestampPolicy,
) -> Ext4Result<()> {
    let requested_end = checked_range_end(offset, len, "fallocate:punch_zero_length")?;
    let inode = fs.get_inode_by_num(device, inode_num)?;
    if !inode.is_file() {
        return Err(Ext4Error::invalid_input().with_operation("fallocate:not_regular"));
    }
    // A punch that reaches the size zeroes its EOF block up to the block's
    // end, in place. An unfinished shrink may not have committed its new
    // size yet, and the old size on disk still holds those bytes, so the
    // shrink must commit and finish first.
    finish_pending_truncate(device, fs, inode_num)?;
    let mut inode = fs.get_inode_by_num(device, inode_num)?;
    if offset >= inode.size() {
        return Ok(());
    }

    let block_bytes = fs.block_size() as u64;
    let rounded_size = inode
        .size()
        .checked_next_multiple_of(block_bytes)
        .ok_or_else(Ext4Error::file_too_large)?;
    let end = if requested_end >= inode.size() {
        rounded_size
    } else {
        requested_end
    };
    let full_start = offset.div_ceil(block_bytes);
    let full_end = end / block_bytes;
    let metadata_update = timestamps.into_metadata_update();
    if !inode.uses_extents() {
        return punch_legacy_blocks(device, fs, inode_num, inode, offset, end, metadata_update);
    }
    let removal = if full_start < full_end {
        Some(prepare_extent_mapping_removal(
            device, fs, inode_num, &inode, full_start, full_end,
        )?)
    } else {
        None
    };
    let restart_limit = match &removal {
        Some(plan) => {
            extent_removal_restart_limit(device, fs, inode_num, &inode, full_start, full_end, plan)?
        }
        None => None,
    };
    zero_partial_mapped_blocks(device, fs, inode_num, &mut inode, offset, end)?;
    match (removal, restart_limit) {
        (None, _) => {
            if timestamps == crate::file::WriteTimestampPolicy::Preserve {
                Ok(())
            } else {
                fs.finalize_inode_update(device, inode_num, &mut inode, metadata_update)
            }
        }
        (Some(plan), restart_limit) => {
            if let Some(credit_limit) = restart_limit {
                remove_extent_mapping_with_restarts(
                    device,
                    fs,
                    inode_num,
                    &mut inode,
                    full_start,
                    full_end,
                    credit_limit,
                )?;
                finalize_restarted_inode_update(device, fs, inode_num, &mut inode, metadata_update)
            } else {
                commit_extent_mapping_removal(
                    device,
                    fs,
                    inode_num,
                    &mut inode,
                    metadata_update,
                    None,
                    MetadataTransactionStep {
                        start: MetadataTransactionStart::Join,
                        payload: plan,
                    },
                )
            }
        }
    }
}

/// Converts complete blocks inside a byte range to unwritten extents.
pub fn zero_range_inode<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    offset: u64,
    len: u64,
    options: ZeroRangeOptions,
) -> Ext4Result<()> {
    zero_range_inode_with_policy(
        device,
        fs,
        inode_num,
        offset,
        len,
        options,
        crate::file::WriteTimestampPolicy::UpdateWriteAccess,
    )
}

fn zero_range_inode_with_policy<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    offset: u64,
    len: u64,
    options: ZeroRangeOptions,
    timestamps: crate::file::WriteTimestampPolicy,
) -> Ext4Result<()> {
    let end = checked_range_end(offset, len, "fallocate:zero_zero_length")?;
    let inode = fs.get_inode_by_num(device, inode_num)?;
    if !inode.is_file() {
        return Err(Ext4Error::invalid_input().with_operation("fallocate:not_regular"));
    }
    if !inode.uses_extents() {
        return Err(Ext4Error::unsupported().with_operation("fallocate:zero_legacy_indirect"));
    }

    preallocate_inode_with_policy(
        device,
        fs,
        inode_num,
        offset,
        len,
        PreallocationOptions {
            keep_size: options.keep_size,
        },
        crate::file::WriteTimestampPolicy::Preserve,
    )?;
    let block_bytes = fs.block_size() as u64;
    let full_start = offset.div_ceil(block_bytes);
    let full_end = end / block_bytes;
    let mut inode = fs.get_inode_by_num(device, inode_num)?;
    convert_initialized_range_to_unwritten(
        device, fs, inode_num, &mut inode, full_start, full_end,
    )?;
    zero_partial_mapped_blocks(device, fs, inode_num, &mut inode, offset, end)?;
    if timestamps == crate::file::WriteTimestampPolicy::Preserve {
        Ok(())
    } else {
        fs.finalize_inode_update(
            device,
            inode_num,
            &mut inode,
            timestamps.into_metadata_update(),
        )
    }
}

pub(super) fn checked_range_end(
    offset: u64,
    len: u64,
    zero_length_operation: &'static str,
) -> Ext4Result<u64> {
    if len == 0 {
        return Err(Ext4Error::invalid_input().with_operation(zero_length_operation));
    }
    offset
        .checked_add(len)
        .ok_or_else(Ext4Error::file_too_large)
}

fn convert_initialized_range_to_unwritten<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    inode: &mut Ext4Inode,
    full_start: u64,
    full_end: u64,
) -> Ext4Result<()> {
    let mut logical = full_start;
    while logical < full_end {
        let logical_u32 = u32::try_from(logical).map_err(|_| Ext4Error::file_too_large())?;
        let Some(extent) = ExtentTree::with_filesystem(inode, fs, inode_num)
            .find_extent_at_or_after(device, logical_u32)?
        else {
            break;
        };
        let extent_start = u64::from(extent.ee_block);
        if extent_start >= full_end {
            break;
        }
        let extent_end = extent_start
            .checked_add(u64::from(extent.len()))
            .ok_or_else(|| Ext4Error::corrupted().with_operation("extent:logical_overflow"))?;
        let segment_start = core::cmp::max(logical, extent_start);
        let segment_end = core::cmp::min(extent_end, full_end).min(
            segment_start
                .checked_add(u64::from(Ext4Extent::EXT_UNINIT_MAX_LEN))
                .ok_or_else(Ext4Error::file_too_large)?,
        );
        let segment_len =
            u32::try_from(segment_end - segment_start).map_err(|_| Ext4Error::overflow())?;
        if extent.is_initialized() {
            let physical_start = AbsoluteBN::new(extent.start_block()).checked_add(
                u32::try_from(segment_start - extent_start).map_err(|_| Ext4Error::overflow())?,
            )?;
            let depth = ExtentTree::with_filesystem(inode, fs, inode_num)
                .load_root_from_inode()?
                .header()
                .eh_depth;
            let credits = usize::from(depth)
                .checked_mul(2)
                .and_then(|value| value.checked_add(8))
                .ok_or_else(Ext4Error::overflow)?;
            device.with_transaction_handle(credits, |device| {
                ExtentTree::with_filesystem(inode, fs, inode_num).prepare_initialized_zero(
                    fs,
                    device,
                    u32::try_from(segment_start).map_err(|_| Ext4Error::file_too_large())?,
                    segment_len,
                )?;
                fs.modify_inode(device, inode_num, |on_disk| *on_disk = *inode)
            })?;
            for offset in 0..segment_len {
                fs.datablock_cache
                    .invalidate(physical_start.checked_add(offset)?);
            }
        }
        logical = segment_end;
    }
    Ok(())
}
