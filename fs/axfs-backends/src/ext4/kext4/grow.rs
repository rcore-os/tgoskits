//! Exclusive root-volume preparation. No VFS identity is published until
//! the new geometry has been committed and reloaded from the same lease.
use alloc::{boxed::Box, sync::Arc};

use ::kext4::{Operation, Output};
use ax_block::{BlockDevice, BlockRegion};
use ax_fs_ng::block_filesystem::PreparedBlockFilesystem;
use axfs_ng_vfs::{CacheHost, Filesystem, NodeType, VfsDomain, VfsError, VfsResult};

use super::{Engine, Volume, publish, recover, wait};

struct Prepared {
    engine: Arc<Engine>,
}

impl PreparedBlockFilesystem for Prepared {
    fn into_filesystem(
        self: Box<Self>,
        domain: &Arc<VfsDomain>,
        cache: Arc<dyn CacheHost>,
    ) -> VfsResult<Filesystem> {
        publish(domain, self.engine, cache, false, None)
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
    let engine = wait(prepare_volume(volume))?;
    Ok(Box::new(Prepared { engine }))
}

async fn prepare_volume(volume: Arc<Volume>) -> VfsResult<Arc<Engine>> {
    let mut engine = recover(volume.clone(), false).await?;
    let Output::Metadata(root) = engine.execute(Some(Operation::Stat { ino: 2 })).await? else {
        return Err(VfsError::InvalidData);
    };
    if NodeType::from((root.mode >> 12) as u8) != NodeType::Directory {
        return Err(VfsError::FilesystemCorrupted);
    }
    let current = engine.core.superblock().blocks_count();
    let blocks = volume.bytes / engine.core.block_size() as u64;
    if blocks > current {
        match engine.execute(Some(Operation::Grow { blocks })).await {
            Ok(Output::Done) => {
                drop(engine);
                engine = recover(volume, false).await?;
                let actual = engine.core.superblock().blocks_count();
                if actual < current || actual > blocks {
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
            Err(error) => return Err(error),
        }
    }
    Ok(engine)
}
