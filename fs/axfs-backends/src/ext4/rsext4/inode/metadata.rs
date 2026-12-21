//! Inode attributes and persistence policy decoded from the canonical cache.

use alloc::sync::Arc;
use core::any::Any;

use axfs_ng_vfs::{
    DeviceId, FileTime, FilesystemOps, InodeLock, Metadata, MetadataUpdate, NodeFlags, NodeOps,
    NodePermission, VfsResult, WritebackPolicy, XattrOps,
};
use rsext4::{Ext4TimeSpec, Ext4Timestamp, FilePermissions, InodeFlags, InodeMetadataUpdate};

use super::{super::util::directory_entry_type_to_vfs, Inode, into_vfs_err};

impl NodeOps for Inode {
    fn inode(&self) -> u64 {
        self.number().as_u64()
    }

    fn metadata(&self) -> VfsResult<Metadata> {
        let inode = self.lifetime.metadata().map_err(into_vfs_err)?;
        let node_type = directory_entry_type_to_vfs(inode.file_type());
        let block_size = self.fs().block_size();
        Ok(Metadata {
            inode: self.number().as_u64(),
            device: 0,
            nlink: inode.links as _,
            mode: NodePermission::from_bits_truncate(inode.mode),
            node_type,
            uid: inode.uid,
            gid: inode.gid,
            size: inode.size,
            block_size,
            blocks: inode.blocks,
            rdev: inode
                .device_number
                .map(|device| DeviceId::new(device.major(), device.minor()))
                .unwrap_or_default(),
            atime: Self::file_time(inode.atime),
            mtime: Self::file_time(inode.mtime),
            ctime: Self::file_time(inode.ctime),
        })
    }

    fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()> {
        let _inode = self.content_access().write()?;
        if update.mode.is_none()
            && update.owner.is_none()
            && update.mtime.is_none()
            && update.ctime.is_none()
        {
            let Some(atime) = update.atime else {
                return Ok(());
            };
            let atime = Self::timestamp(atime);
            self.mutate(|ext4| ext4.update_inode_atime(self.number(), atime))
                .map_err(into_vfs_err)?;
            return self.finish_metadata_change();
        }
        let ctime = match update.ctime {
            Some(ctime) => Ext4TimeSpec::Set(Self::timestamp(ctime)),
            None if update.mode.is_some() || update.owner.is_some() => Ext4TimeSpec::Now,
            None => Ext4TimeSpec::Omit,
        };
        let metadata = InodeMetadataUpdate {
            permissions: update
                .mode
                .map(|mode| FilePermissions::new(mode.bits()))
                .transpose()
                .map_err(into_vfs_err)?,
            owner: update.owner,
            atime: update.atime.map(Self::timestamp),
            mtime: update.mtime.map(Self::timestamp),
            ctime: Some(ctime),
            ..Default::default()
        };
        self.mutate(|ext4| ext4.update_inode_metadata(self.number(), metadata))
            .map_err(into_vfs_err)?;
        self.finish_metadata_change()
    }

    fn len(&self) -> VfsResult<u64> {
        self.lifetime
            .metadata()
            .map(|inode| inode.size)
            .map_err(into_vfs_err)
    }

    fn filesystem(&self) -> &dyn FilesystemOps {
        &**self.fs()
    }

    fn sync(&self, _data_only: bool) -> VfsResult<()> {
        self.fs().sync_to_disk()
    }

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }

    fn flags(&self) -> NodeFlags {
        NodeFlags::BLOCKING
    }

    fn writeback_policy(&self) -> VfsResult<WritebackPolicy> {
        let flags = self.lifetime.metadata().map_err(into_vfs_err)?.flags;
        let mut policy = WritebackPolicy::empty();
        policy.set(
            WritebackPolicy::SYNCHRONOUS,
            flags.contains(InodeFlags::SYNC),
        );
        policy.set(
            WritebackPolicy::DIRECTORY_SYNC,
            flags.contains(InodeFlags::DIRECTORY_SYNC),
        );
        Ok(policy)
    }

    fn xattr_ops(&self) -> Option<&dyn XattrOps> {
        Some(self)
    }

    fn shared_inode_lock(&self) -> Option<InodeLock> {
        Some(self.lifetime.mutation_lock().clone())
    }
}

impl Inode {
    fn timestamp(value: FileTime) -> Ext4Timestamp {
        Ext4Timestamp::new(value.sec(), value.nsec())
    }

    const fn file_time(value: Ext4Timestamp) -> FileTime {
        match FileTime::new(value.sec, value.nsec) {
            Some(time) => time,
            None => FileTime::from_secs(value.sec),
        }
    }
}
