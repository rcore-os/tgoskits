//! File-write orchestration and shared input ranges.

use super::*;

mod data;
mod detached;
mod legacy;
mod path;
mod unwritten;

use data::{existing_full_block_run, write_full_block_run, write_inode_block_data};
pub(crate) use detached::{CompletedFileWrite, PreparedFileWrite};
use legacy::write_legacy_inode_data;
pub use path::write_file;
use unwritten::{extent_write_needs_preparation, write_inode_data_through_unwritten};

struct WriteSlice<'a> {
    offset: u64,
    end: u64,
    data: &'a [u8],
}

/// Inode and logical range validated before allocation or data submission.
struct WriteTarget {
    number: InodeNumber,
    logical: core::ops::RangeInclusive<u32>,
}

/// Controls whether a block-data or range operation mutates logical inode
/// timestamps and set-id privilege bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WriteTimestampPolicy {
    UpdateWriteAccess,
    Preserve,
}

impl WriteTimestampPolicy {
    pub(crate) fn into_metadata_update(self) -> Ext4InodeMetadataUpdate {
        match self {
            Self::UpdateWriteAccess => Ext4InodeMetadataUpdate::write_access(),
            Self::Preserve => Ext4InodeMetadataUpdate::preserve_timestamps(),
        }
    }

    pub(crate) fn into_truncate_update(self) -> Ext4InodeMetadataUpdate {
        match self {
            Self::UpdateWriteAccess => Ext4InodeMetadataUpdate::truncate_access(),
            Self::Preserve => Ext4InodeMetadataUpdate::preserve_timestamps(),
        }
    }
}

/// Writes `data` into inode `inode_num` starting at byte `offset`.
///
/// Empty input is a no-op. Non-empty writes allocate mappings and grow the
/// inode when necessary, zero any uninitialized gap, and record the updated
/// size and timestamps through the journal. Returns overflow, file-too-large,
/// mapping, allocation, and I/O errors.
pub fn write_inode_data<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    offset: u64,
    data: &[u8],
) -> Ext4Result<()> {
    write_inode_data_with_policy(
        device,
        fs,
        inode_num,
        offset,
        data,
        WriteTimestampPolicy::UpdateWriteAccess,
    )
}

pub(crate) fn write_inode_data_with_policy<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    offset: u64,
    data: &[u8],
    timestamps: WriteTimestampPolicy,
) -> Ext4Result<()> {
    if data.is_empty() {
        return Ok(());
    }

    let data_len = u64::try_from(data.len()).map_err(|_| Ext4Error::overflow())?;
    let end = offset
        .checked_add(data_len)
        .ok_or_else(Ext4Error::file_too_large)?;

    let mut inode = fs.get_inode_by_num(device, inode_num)?;
    if end > inode.size() {
        // Growing the file exposes the bytes between the old size and this
        // write, so an unfinished shrink must zero or unmap them first.
        finish_pending_truncate(device, fs, inode_num)?;
        inode = fs.get_inode_by_num(device, inode_num)?;
    }

    let old_size = inode.size();
    let block_bytes = fs.block_size() as u64;

    let start_lbn = offset / block_bytes;
    let end_lbn = (end - 1) / block_bytes;
    if end_lbn > u32::MAX as u64 {
        return Err(Ext4Error::file_too_large());
    }

    let write = WriteSlice { offset, end, data };
    if !inode.uses_extents() {
        return write_legacy_inode_data(device, fs, inode_num, inode, write, timestamps);
    }

    if extent_write_needs_preparation(
        device,
        fs,
        inode_num,
        &mut inode,
        start_lbn as u32,
        end_lbn as u32,
    )? {
        return write_inode_data_through_unwritten(
            device,
            fs,
            WriteTarget {
                number: inode_num,
                logical: start_lbn as u32..=end_lbn as u32,
            },
            &write,
            timestamps,
        );
    }

    let use_existing_run_map = end <= old_size
        && offset.is_multiple_of(block_bytes)
        && end.is_multiple_of(block_bytes)
        && start_lbn < end_lbn;
    let existing_runs = if use_existing_run_map {
        let mut tree = ExtentTree::with_filesystem(&mut inode, fs, inode_num);
        Some(tree.initialized_runs_in_range(device, start_lbn as u32, end_lbn as u32)?)
    } else {
        None
    };

    let mut lbn = start_lbn;
    while lbn <= end_lbn {
        if let Some(runs) = existing_runs.as_ref()
            && let Some((start_phys, run_len)) =
                existing_full_block_run(runs, lbn, offset, end, block_bytes)
            && run_len > 1
        {
            write_full_block_run(device, fs, start_phys, lbn, offset, data, run_len)?;
            lbn += u64::from(run_len);
            continue;
        }

        let mapping =
            ExtentTree::with_filesystem(&mut inode, fs, inode_num).map_block(device, lbn as u32)?;
        let phys = match mapping {
            ExtentBlockMapping::Initialized(block) => block,
            ExtentBlockMapping::Hole | ExtentBlockMapping::Unwritten(_) => {
                return Err(Ext4Error::corrupted().with_operation("write:unprepared_mapping"));
            }
        };

        write_inode_block_data(device, fs, phys, lbn, &write, false)?;
        lbn += 1;
    }

    let size_grew = end > old_size;
    if size_grew {
        inode.i_size_lo = (end & 0xffff_ffff) as u32;
        inode.i_size_high = (end >> 32) as u32;
    }

    if size_grew || timestamps != WriteTimestampPolicy::Preserve {
        fs.finalize_inode_update(
            device,
            inode_num,
            &mut inode,
            timestamps.into_metadata_update(),
        )?;
    }

    Ok(())
}
