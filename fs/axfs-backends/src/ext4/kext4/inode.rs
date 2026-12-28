//! VFS callbacks share one canonical lifetime for every linked inode number.

use alloc::{boxed::Box, string::String, sync::Arc};
use core::any::Any;

use ::kext4::{Operation, Output};
use axfs_ng_vfs::{
    FileNode, FileTime, FilesystemOps, InodeLock, Metadata, MetadataUpdate, NodeFlags, NodeOps,
    NodePermission, NodeType, RawSpinLock, RegularFileOps, SymlinkOps, TypeMap, VfsError,
    VfsFuture, VfsResult,
};

use super::{Inode, wait};

// Bound retained user data and the transaction journal footprint. A short
// transfer is reported to the caller, including for a single atomic append.
const MAX_TRANSFER: usize = 128 * 1024;

impl NodeOps for Inode {
    fn inode(&self) -> u64 {
        self.number().into()
    }
    fn filesystem(&self) -> &dyn FilesystemOps {
        &**self.fs()
    }
    fn metadata(&self) -> VfsResult<Metadata> {
        wait(self.metadata_async())
    }
    fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()> {
        wait(self.update_metadata_async(update))
    }
    fn sync(&self, data_only: bool) -> VfsResult<()> {
        wait(self.sync_async(data_only))
    }
    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }
    fn flags(&self) -> NodeFlags {
        NodeFlags::BLOCKING | NodeFlags::NON_CACHEABLE
    }
    fn metadata_lock(&self) -> Option<&InodeLock> {
        Some(&self.identity.lock)
    }
    fn inode_user_data(&self) -> Option<&RawSpinLock<TypeMap>> {
        Some(&self.identity.extensions)
    }

    fn metadata_async(&self) -> VfsFuture<'_, Metadata> {
        Box::pin(async move {
            let Output::Metadata(inode) = self
                .fs()
                .run_async(Operation::Stat { ino: self.number() })
                .await?
            else {
                return Err(VfsError::Io);
            };
            Ok(Metadata {
                inode: inode.ino.into(),
                device: 0,
                nlink: inode.links.into(),
                mode: NodePermission::from_bits_truncate(inode.mode),
                node_type: NodeType::from((inode.mode >> 12) as u8),
                uid: inode.uid,
                gid: inode.gid,
                size: inode.size,
                block_size: self.fs().engine.core.superblock().block_size().into(),
                blocks: inode.blocks,
                rdev: Default::default(),
                atime: FileTime::from_secs(inode.atime.into()),
                mtime: FileTime::from_secs(inode.mtime.into()),
                ctime: FileTime::from_secs(inode.ctime.into()),
            })
        })
    }

    fn len_async(&self) -> VfsFuture<'_, u64> {
        Box::pin(async move { Ok(self.metadata_async().await?.size) })
    }

    fn update_metadata_async(&self, update: MetadataUpdate) -> VfsFuture<'_, ()> {
        Box::pin(async move {
            let timestamp =
                |time: FileTime| u32::try_from(time.sec()).map_err(|_| VfsError::ValueOverflow);
            let operation = Operation::SetAttr {
                ino: self.number(),
                mode: update.mode.map(|m| m.bits()),
                uid: update.owner.map(|owner| owner.0),
                gid: update.owner.map(|owner| owner.1),
                atime: update.atime.map(timestamp).transpose()?,
                mtime: update.mtime.map(timestamp).transpose()?,
                ctime: update.ctime.map(timestamp).transpose()?,
            };
            self.fs().run_async(operation).await.map(|_| ())
        })
    }

    fn sync_async(&self, _data_only: bool) -> VfsFuture<'_, ()> {
        self.fs().flush_async()
    }
}

impl RegularFileOps for Inode {
    fn pin_data(self: Arc<Self>) -> VfsResult<FileNode> {
        if self.metadata()?.node_type != NodeType::RegularFile {
            return Err(VfsError::InvalidInput);
        }
        Ok(FileNode::new(self))
    }
    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        wait(self.read_at_async(buf, offset))
    }
    fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
        wait(self.write_at_async(buf, offset))
    }
    fn append(&self, buf: &[u8]) -> VfsResult<(usize, u64)> {
        wait(self.append_async(buf))
    }
    fn set_len(&self, len: u64) -> VfsResult<()> {
        wait(self.set_len_async(len))
    }

    fn read_at_async<'a>(&'a self, buf: &'a mut [u8], offset: u64) -> VfsFuture<'a, usize> {
        Box::pin(async move {
            let operation = Operation::Read {
                ino: self.number(),
                offset,
                len: buf.len().min(MAX_TRANSFER),
            };
            let Output::Data(data) = self.fs().run_async(operation).await? else {
                return Err(VfsError::Io);
            };
            buf.get_mut(..data.len())
                .ok_or(VfsError::Io)?
                .copy_from_slice(&data);
            Ok(data.len())
        })
    }

    fn write_at_async<'a>(&'a self, buf: &'a [u8], offset: u64) -> VfsFuture<'a, usize> {
        Box::pin(async move {
            let operation = Operation::Write {
                ino: self.number(),
                offset,
                data: buf[..buf.len().min(MAX_TRANSFER)].to_vec(),
            };
            let Output::Written(len) = self.fs().run_async(operation).await? else {
                return Err(VfsError::Io);
            };
            Ok(len)
        })
    }

    fn append_async<'a>(&'a self, buf: &'a [u8]) -> VfsFuture<'a, (usize, u64)> {
        Box::pin(async move {
            let operation = Operation::Append {
                ino: self.number(),
                data: buf[..buf.len().min(MAX_TRANSFER)].to_vec(),
            };
            let Output::Appended { offset, written } = self.fs().run_async(operation).await? else {
                return Err(VfsError::Io);
            };
            Ok((
                written,
                offset
                    .checked_add(written as u64)
                    .ok_or(VfsError::ValueOverflow)?,
            ))
        })
    }

    fn set_len_async(&self, size: u64) -> VfsFuture<'_, ()> {
        Box::pin(async move {
            self.fs()
                .run_async(Operation::Truncate {
                    ino: self.number(),
                    size,
                })
                .await
                .map(|_| ())
        })
    }
}

impl SymlinkOps for Inode {
    fn has_immutable_target(&self) -> bool {
        true
    }
    fn read_link(&self) -> VfsResult<String> {
        wait(self.read_link_async())
    }
    fn read_link_async(&self) -> VfsFuture<'_, String> {
        Box::pin(async move {
            let Output::Data(bytes) = self
                .fs()
                .run_async(Operation::ReadLink { ino: self.number() })
                .await?
            else {
                return Err(VfsError::Io);
            };
            String::from_utf8(bytes).map_err(|_| VfsError::InvalidData)
        })
    }
}
