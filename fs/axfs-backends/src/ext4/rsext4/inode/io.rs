//! Inode-number-based data I/O, restartable resize, and extent operations.

use alloc::{string::String, sync::Arc};

use axfs_ng_vfs::{
    FileExtentMap as VfsFileExtentMap, FileExtentTarget as VfsFileExtentTarget,
    FileRangeOperation as VfsRangeOperation, NodeOps, PreallocationMode as VfsPreallocationMode,
    RegularFileOps, SymlinkOps, VfsError, VfsResult,
};
use rsext4::{PreallocationOptions, RangeOperation, ZeroRangeOptions};

use super::{Inode, into_vfs_err};

impl SymlinkOps for Inode {
    fn has_immutable_target(&self) -> bool {
        // The mounted owner retains the inode across rename/unlink. Metadata
        // updates cannot edit its target; all adapter data mutations require
        // a regular inode, even when callers downcast this shared node.
        self.metadata()
            .is_ok_and(|metadata| metadata.node_type == axfs_ng_vfs::NodeType::Symlink)
    }

    fn read_link(&self) -> VfsResult<String> {
        let _inode = self.content_access().read()?;
        let len = usize::try_from(self.len()?).map_err(|_| VfsError::ValueOverflow)?;
        let mut target = alloc::vec![0; len];
        let read = self
            .fs()
            .read_inode_without_atime(self.number(), 0, &mut target)?;
        target.truncate(read);
        String::from_utf8(target).map_err(|_| VfsError::InvalidData)
    }
}

impl RegularFileOps for Inode {
    fn pin_data(self: Arc<Self>) -> VfsResult<axfs_ng_vfs::FileNode> {
        self.require_regular_data()?;
        // InodeLifetime owns this filesystem and inode number, including after
        // rename/unlink. All native data methods below use that held number.
        // The block stack's preparation remains the image/loop owner's duty.
        Ok(axfs_ng_vfs::FileNode::new(self))
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        let _inode = self.content_access().read()?;
        self.fs()
            .read_inode_without_atime(self.number(), offset, buf)
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
        let _inode = self.content_access().write()?;
        self.require_regular_data()?;
        // Use inode-number-based write so open-unlinked regular files remain
        // writable after their directory entry has been removed.
        self.write_locked(buf, offset).map_err(into_vfs_err)?;
        self.finish_metadata_change()?;
        Ok(buf.len())
    }

    fn append(&self, buf: &[u8]) -> VfsResult<(usize, u64)> {
        let _inode = self.content_access().write()?;
        self.require_regular_data()?;
        // The chosen append offset is stable across log-space waits. Every
        // independently opened handle for this inode shares content-write exclusion.
        let length = self
            .fs()
            .lock()
            .ext4
            .inode(self.number())
            .map_err(into_vfs_err)?
            .size;
        self.write_locked(buf, length).map_err(into_vfs_err)?;
        self.finish_metadata_change()?;
        let end = length
            .checked_add(buf.len() as u64)
            .ok_or_else(|| into_vfs_err(rsext4::Ext4Error::overflow()))?;
        Ok((buf.len(), end))
    }

    fn set_len(&self, len: u64) -> VfsResult<()> {
        let _inode = self.content_access().write()?;
        self.require_regular_data()?;
        // An open-unlinked regular file stays alive by inode number, not by a
        // directory entry.
        let mut resize = rsext4::InodeResize::new(self.number(), len).without_timestamps();
        self.mutate(|ext4| ext4.resize_inode(&mut resize))
            .map_err(into_vfs_err)?;
        self.finish_metadata_change()
    }

    fn validate_range_operation(
        &self,
        offset: u64,
        len: u64,
        operation: VfsRangeOperation,
    ) -> VfsResult<()> {
        self.require_regular_data()?;
        let end = offset.checked_add(len).ok_or(VfsError::FileTooLarge)?;
        let block_bytes = self.fs().block_size();
        let inode = self.lifetime.metadata().map_err(into_vfs_err)?;
        match operation {
            VfsRangeOperation::PunchHole => Ok(()),
            VfsRangeOperation::Allocate(_) | VfsRangeOperation::ZeroRange(_) => {
                if !inode.flags.contains(rsext4::InodeFlags::EXTENTS) {
                    return Err(VfsError::OperationNotSupported);
                }
                if end.div_ceil(block_bytes) > u64::from(u32::MAX) + 1 {
                    return Err(VfsError::FileTooLarge);
                }
                Ok(())
            }
            VfsRangeOperation::CollapseRange | VfsRangeOperation::InsertRange => {
                if !offset.is_multiple_of(block_bytes) || !len.is_multiple_of(block_bytes) {
                    return Err(VfsError::InvalidInput);
                }
                if !inode.flags.contains(rsext4::InodeFlags::EXTENTS) {
                    return Err(VfsError::OperationNotSupported);
                }
                if matches!(operation, VfsRangeOperation::InsertRange) {
                    let final_len = inode.size.checked_add(len).ok_or(VfsError::FileTooLarge)?;
                    if end.max(final_len).div_ceil(block_bytes) > u64::from(u32::MAX) + 1 {
                        return Err(VfsError::FileTooLarge);
                    }
                }
                Ok(())
            }
        }
    }

    fn operate_range(&self, offset: u64, len: u64, operation: VfsRangeOperation) -> VfsResult<()> {
        let operation = match operation {
            VfsRangeOperation::Allocate(mode) => RangeOperation::Allocate(match mode {
                VfsPreallocationMode::ExtendSize => PreallocationOptions::EXTEND_SIZE,
                VfsPreallocationMode::KeepSize => PreallocationOptions::KEEP_SIZE,
            }),
            VfsRangeOperation::PunchHole => RangeOperation::PunchHole,
            VfsRangeOperation::ZeroRange(mode) => RangeOperation::Zero(match mode {
                VfsPreallocationMode::ExtendSize => ZeroRangeOptions::EXTEND_SIZE,
                VfsPreallocationMode::KeepSize => ZeroRangeOptions::KEEP_SIZE,
            }),
            VfsRangeOperation::CollapseRange => RangeOperation::Collapse,
            VfsRangeOperation::InsertRange => RangeOperation::Insert,
        };
        let _inode = self.content_access().write()?;
        self.require_regular_data()?;
        self.mutate(|ext4| {
            ext4.operate_inode_range_without_timestamps(self.number(), offset, len, operation)
        })
        .map_err(into_vfs_err)?;
        self.finish_metadata_change()
    }

    fn map_extents(
        &self,
        offset: u64,
        len: u64,
        target: VfsFileExtentTarget,
        extent_limit: usize,
    ) -> VfsResult<VfsFileExtentMap> {
        self.inspect_extents(offset, len, target, extent_limit)
    }
}

impl Inode {
    fn require_regular_data(&self) -> VfsResult<()> {
        if self.metadata()?.node_type != axfs_ng_vfs::NodeType::RegularFile {
            return Err(VfsError::OperationNotSupported);
        }
        Ok(())
    }

    fn write_locked(&self, bytes: &[u8], offset: u64) -> rsext4::Ext4Result<()> {
        if self
            .fs()
            .lock()
            .ext4
            .inode_has_restartable_writes(self.number())?
        {
            self.fs().write_extent_inode(self.number(), offset, bytes)
        } else {
            self.fs().write_legacy_inode(self.number(), offset, bytes)
        }
    }
}
