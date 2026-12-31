//! Exclusive root-volume preparation. No VFS identity is published until
//! the new geometry has been committed and reloaded from the same lease.
use alloc::{boxed::Box, sync::Arc};

use ::kext4::{Operation, Output};
use ax_block::{BlockDevice, BlockRegion};
use ax_fs_ng::block_filesystem::PreparedBlockFilesystem;
use axfs_ng_vfs::{CacheHost, Filesystem, VfsDomain, VfsError, VfsResult};

use super::{MountMode, ReadyVolume, Volume, wait};

impl PreparedBlockFilesystem for ReadyVolume {
    fn into_filesystem(
        self: Box<Self>,
        domain: &Arc<VfsDomain>,
        cache: Arc<dyn CacheHost>,
    ) -> VfsResult<Filesystem> {
        self.publish(domain, cache, None)
    }
}

pub(in crate::ext4) fn prepare(
    device: Box<dyn BlockDevice>,
    region: BlockRegion,
) -> VfsResult<Box<dyn PreparedBlockFilesystem>> {
    if device.is_read_only() {
        return Err(VfsError::ReadOnlyFilesystem);
    }
    if !device.supports_flush() {
        return Err(VfsError::OperationNotSupported);
    }
    let volume = Arc::new(Volume::new(device, region)?);
    Ok(Box::new(wait(prepare_volume(volume))?))
}

async fn prepare_volume(volume: Arc<Volume>) -> VfsResult<ReadyVolume> {
    let mut ready = ReadyVolume::open(volume.clone(), MountMode::ReadWrite).await?;
    let current = ready.engine.core.superblock().blocks_count();
    let blocks = volume.bytes / ready.engine.core.block_size() as u64;
    if blocks > current {
        match ready.engine.execute(Some(Operation::Grow { blocks })).await {
            Ok(Output::Done) => {
                drop(ready);
                ready = ReadyVolume::open(volume, MountMode::ReadWrite).await?;
                let actual = ready.engine.core.superblock().blocks_count();
                if actual < current || actual > blocks {
                    log::error!(
                        "kext4: invalid size after growth: {current} -> {actual}, device limit \
                         {blocks} blocks"
                    );
                    return Err(VfsError::FilesystemCorrupted);
                }
                if actual != current {
                    log::info!("ext4 root grew from {current} to {actual} blocks");
                }
            }
            Err(VfsError::OperationNotSupported) => {
                log::warn!("ext4 root layout does not support automatic growth");
            }
            Ok(_) => return Err(VfsError::InvalidData),
            Err(error) => {
                log::error!("kext4: cannot grow root from {current} to {blocks} blocks: {error:?}");
                return Err(error);
            }
        }
    }
    Ok(ready)
}
