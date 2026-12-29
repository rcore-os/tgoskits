use alloc::{format, string::String, vec::Vec};

use ax_block::{BlockDevice as FsBlockDevice, BlockResult, block::BlockRegion};
use axfs_ng_vfs::VfsError;
#[cfg(not(feature = "kext4"))]
use rsext4::{endian::DiskFormat, superblock::Ext4Superblock};

pub(super) fn matches_format(
    dev: &mut dyn FsBlockDevice,
    region: BlockRegion,
) -> BlockResult<bool> {
    const EXT4_SUPERBLOCK_OFFSET: usize = 1024;
    const EXT4_MAGIC_OFFSET: usize = 0x38;
    const EXT4_MAGIC: u16 = 0xEF53;
    region_has_magic_u16(
        dev,
        region,
        EXT4_SUPERBLOCK_OFFSET + EXT4_MAGIC_OFFSET,
        EXT4_MAGIC,
    )
}

fn region_has_magic_u16(
    dev: &mut dyn FsBlockDevice,
    region: BlockRegion,
    byte_offset: usize,
    magic: u16,
) -> BlockResult<bool> {
    let block_size = dev.block_size();
    if block_size == 0 {
        return Ok(false);
    }

    let start_lba = region.start_lba;
    let visible_blocks = region.num_blocks();
    let block_index = byte_offset / block_size;
    let within_block = byte_offset % block_size;
    if visible_blocks == 0 || within_block + 2 > block_size {
        return Ok(false);
    }

    let Some(block_index_u64) = u64::try_from(block_index).ok() else {
        return Ok(false);
    };
    let Some(end_lba) = start_lba.checked_add(visible_blocks) else {
        return Ok(false);
    };
    let block_id = match start_lba.checked_add(block_index_u64) {
        Some(block_id) if block_id < end_lba => block_id,
        _ => return Ok(false),
    };

    let mut buf = alloc::vec![0u8; block_size];
    dev.read_block(block_id, &mut buf)?;

    Ok(u16::from_le_bytes([buf[within_block], buf[within_block + 1]]) == magic)
}

pub(super) fn read_uuid(
    device: &mut dyn FsBlockDevice,
    region: BlockRegion,
) -> axfs_ng_vfs::VfsResult<Option<String>> {
    #[cfg(feature = "kext4")]
    let uuid = {
        let bytes = read_filesystem_bytes(device, region, 1024, 1024)?;
        let sb = kext4::Ext4DiskSuperblock::decode(&bytes).map_err(|_| VfsError::InvalidData)?;
        u128::from_be_bytes(sb.uuid())
    };
    #[cfg(not(feature = "kext4"))]
    let uuid = {
        let bytes = read_filesystem_bytes(device, region, 1024, rsext4::SUPERBLOCK_SIZE)?;
        let superblock = Ext4Superblock::from_disk_bytes(&bytes);
        if superblock.s_magic != rsext4::EXT4_SUPER_MAGIC {
            return Err(VfsError::InvalidData);
        }
        superblock
            .verify_superblock()
            .map_err(|_| VfsError::InvalidData)?;
        u128::from_be_bytes(superblock.s_uuid)
    };
    if uuid == 0 {
        return Ok(None);
    }
    Ok(Some(format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        (uuid >> 96) as u32,
        (uuid >> 80) as u16,
        (uuid >> 64) as u16,
        (uuid >> 48) as u16,
        uuid & 0xffff_ffff_ffff,
    )))
}

/// Reads `length` bytes at filesystem-relative `offset`, rounding the device
/// request to full logical sectors. All arithmetic and `region` bounds are
/// checked before I/O; the returned buffer contains exactly the requested bytes.
pub(crate) fn read_filesystem_bytes(
    device: &mut dyn FsBlockDevice,
    region: BlockRegion,
    offset: usize,
    length: usize,
) -> axfs_ng_vfs::VfsResult<Vec<u8>> {
    let block_size = device.block_size();
    if block_size < 512 || region.end_lba > device.num_blocks() {
        return Err(VfsError::InvalidInput);
    }
    let end = offset.checked_add(length).ok_or(VfsError::InvalidInput)?;
    let first = offset / block_size;
    let last = end.div_ceil(block_size);
    if last as u64 > region.num_blocks() {
        return Err(VfsError::InvalidInput);
    }
    let start = region
        .start_lba
        .checked_add(first as u64)
        .ok_or(VfsError::InvalidInput)?;
    let size = (last - first)
        .checked_mul(block_size)
        .ok_or(VfsError::InvalidInput)?;
    let mut bytes = alloc::vec![0; size];
    device
        .read_block(start, &mut bytes)
        .map_err(ax_fs_ng::block_error_to_vfs_error)?;
    let within = offset % block_size;
    bytes.copy_within(within..within + length, 0);
    bytes.truncate(length);
    Ok(bytes)
}
