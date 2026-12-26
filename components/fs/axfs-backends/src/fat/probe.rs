use alloc::{format, string::String};

use ax_block::{BlockDevice, BlockResult, block::BlockRegion};
use axfs_ng_vfs::{VfsError, VfsResult};

pub(super) fn matches_format(dev: &mut dyn BlockDevice, region: BlockRegion) -> BlockResult<bool> {
    const FAT16_MAGIC: &[u8; 5] = b"FAT16";
    const FAT32_MAGIC: &[u8; 5] = b"FAT32";
    let start_lba = region.start_lba;
    let visible_blocks = region.num_blocks();
    if visible_blocks == 0 {
        return Ok(false);
    }

    let block_size = dev.block_size();
    if block_size < 512 {
        return Ok(false);
    }

    let mut buf = alloc::vec![0u8; block_size];
    dev.read_block(start_lba, &mut buf)?;

    Ok(buf.get(510..512) == Some([0x55, 0xAA].as_slice())
        && (buf.get(54..59) == Some(FAT16_MAGIC.as_slice())
            || buf.get(82..87) == Some(FAT32_MAGIC.as_slice())))
}

pub(super) fn read_uuid(
    device: &mut dyn BlockDevice,
    region: BlockRegion,
) -> VfsResult<Option<String>> {
    let block_size = device.block_size();
    if block_size < 512 || region.end_lba > device.num_blocks() || region.num_blocks() == 0 {
        return Err(VfsError::InvalidInput);
    }
    let mut boot = alloc::vec![0; block_size];
    device
        .read_block(region.start_lba, &mut boot)
        .map_err(ax_fs_ng::block_error_to_vfs_error)?;
    if boot[510..512] != [0x55, 0xaa] {
        return Err(VfsError::InvalidData);
    }
    let offset = if &boot[82..87] == b"FAT32" {
        67
    } else if &boot[54..59] == b"FAT16" {
        if !matches!(boot[38], 0x28 | 0x29) {
            return Ok(None);
        }
        39
    } else {
        return Err(VfsError::InvalidData);
    };
    let serial = u32::from_le_bytes(
        boot[offset..offset + 4]
            .try_into()
            .map_err(|_| VfsError::InvalidData)?,
    );
    Ok((serial != 0).then(|| format!("{:04X}-{:04X}", serial >> 16, serial & 0xffff)))
}
