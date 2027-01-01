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
        let _operation = self.fs().admit_operation()?;
        let ctime = match update.ctime {
            Some(ctime) => Ext4TimeSpec::Set(Self::timestamp(ctime)),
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

    fn record_read_access(&self, atime: core::time::Duration) -> VfsResult<()> {
        let _inode = self.content_access().write()?;
        let _operation = self.fs().admit_operation()?;
        let atime = Self::timestamp(axfs_ng_vfs::FileTime::from_duration_saturating(atime));
        self.mutate(|ext4| ext4.record_inode_read_access(self.number(), atime))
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
        let inode = self.lifetime.metadata().map_err(into_vfs_err)?;
        Ok(Self::policy(inode.flags))
    }

    fn xattr_ops(&self) -> Option<&dyn XattrOps> {
        Some(self)
    }

    fn metadata_lock(&self) -> Option<&InodeLock> {
        Some(self.lifetime.mutation_lock())
    }
}

impl Inode {
    pub(super) fn admitted_policy(&self) -> VfsResult<WritebackPolicy> {
        let inode = self
            .fs()
            .read_admitted_live_inode_info(self.number())
            .map_err(into_vfs_err)?;
        Ok(Self::policy(inode.flags))
    }

    fn policy(flags: InodeFlags) -> WritebackPolicy {
        let mut policy = WritebackPolicy::empty();
        policy.set(
            WritebackPolicy::SYNCHRONOUS,
            flags.contains(InodeFlags::SYNC),
        );
        policy.set(
            WritebackPolicy::DIRECTORY_SYNC,
            flags.contains(InodeFlags::DIRECTORY_SYNC),
        );
        policy
    }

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
