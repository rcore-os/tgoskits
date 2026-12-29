use super::*;

/// Builds block mappings and enables checksums for external extent nodes.
pub fn build_file_block_mapping_with_inode_num<B: BlockIo>(
    fs: &mut Ext4FileSystem,
    inode: &mut Ext4Inode,
    inode_num: InodeNumber,
    data_blocks: &[AbsoluteBN],
    block_dev: &mut Jbd2Dev<B>,
) -> Ext4Result<()> {
    if data_blocks.is_empty() {
        inode.i_blocks_lo = 0;
        inode.l_i_blocks_high = 0;
        inode.i_block = [0; 15];
        return Ok(());
    }

    if fs.superblock.has_extents() {
        // Finish encoding every run before replacing the inode's old mapping.
        let extents = initialized_extents(data_blocks)?;
        inode.i_flags |= Ext4Inode::EXT4_EXTENTS_FL;
        inode.i_block = [0; 15];
        inode.write_extend_header();

        let mut tree = ExtentTree::with_filesystem(inode, fs, inode_num);
        for extent in extents {
            tree.insert_extent(fs, extent, block_dev)?;
        }
    } else {
        if data_blocks.len() > 12 {
            return Err(Ext4Error::unsupported());
        }
        for (logical, physical) in data_blocks.iter().enumerate() {
            inode.i_block[logical] = physical.to_u32()?;
        }
    }
    Ok(())
}

fn initialized_extents(data_blocks: &[AbsoluteBN]) -> Ext4Result<Vec<Ext4Extent>> {
    let mut extents = Vec::new();
    let mut logical = 0u32;
    for run in data_blocks.chunk_by(|a, b| a.raw().checked_add(1) == Some(b.raw())) {
        // A longer raw length would change the record to unwritten.
        for chunk in run.chunks(usize::from(Ext4Extent::EXT_INIT_MAX_LEN)) {
            let len = chunk.len() as u32;
            let extent = Ext4Extent::try_new(logical, chunk[0].raw(), len, false)
                .ok_or_else(|| Ext4Error::corrupted().with_operation("extent:physical_overflow"))?;
            logical = logical
                .checked_add(len)
                .ok_or_else(Ext4Error::file_too_large)?;
            extents.push(extent);
        }
    }
    Ok(extents)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contiguous_initialized_runs_split_without_changing_state_or_wrapping() {
        let blocks: Vec<_> = (1..=32769).map(AbsoluteBN::new).collect();
        assert_eq!(
            initialized_extents(&blocks).unwrap(),
            [
                Ext4Extent::new(0, 1, 0x8000),
                Ext4Extent::new(32768, 32769, 1)
            ]
        );
        let invalid = [AbsoluteBN::new(8), AbsoluteBN::new((1u64 << 48) + 10)];
        assert_eq!(
            initialized_extents(&invalid),
            Err(Ext4Error::corrupted().with_operation("extent:physical_overflow"))
        );
    }
}
