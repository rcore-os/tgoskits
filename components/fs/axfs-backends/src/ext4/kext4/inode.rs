//! VFS callbacks share one canonical lifetime for every linked inode number.

use alloc::{boxed::Box, string::String, sync::Arc};
use core::any::Any;

use ::kext4::{Operation, Output, RangeMode};
use axfs_ng_vfs::{
    FileCacheLayout, FileNode, FileRangeOperation, FileRangePlan, FileTime, FilesystemOps,
    InodeLock, Metadata, MetadataUpdate, NodeFlags, NodeOps, RawSpinLock, RegularFileOps,
    SymlinkOps, TypeMap, VfsError, VfsFuture, VfsResult,
};

use super::{Inode, wait};

// Bound retained user data and the transaction journal footprint. A short
// transfer is reported to the caller, including for a single atomic append.
pub(super) const MAX_TRANSFER: usize = 128 * 1024;

impl NodeOps for Inode {
    fn inode(&self) -> u64 {
        self.number().into()
    }
    fn filesystem(&self) -> &dyn FilesystemOps {
        &**self.fs()
    }
    fn metadata(&self) -> VfsResult<Metadata> {
        self.identity.stat_sync()
    }
    fn writeback_policy(&self) -> VfsResult<axfs_ng_vfs::WritebackPolicy> {
        Ok(super::writeback_policy(self.disk_flags))
    }
    fn len(&self) -> VfsResult<u64> {
        Ok(self.identity.stat_sync()?.size)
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
        NodeFlags::BLOCKING
    }
    fn xattr_ops(&self) -> Option<&dyn axfs_ng_vfs::XattrOps> {
        Some(self)
    }
    fn metadata_lock(&self) -> Option<&InodeLock> {
        Some(&self.identity.lock)
    }
    fn inode_user_data(&self) -> Option<&RawSpinLock<TypeMap>> {
        Some(&self.identity.extensions)
    }

    fn metadata_async(&self) -> VfsFuture<'_, Metadata> {
        Box::pin(self.identity.stat())
    }

    fn len_async(&self) -> VfsFuture<'_, u64> {
        Box::pin(async move { Ok(self.identity.stat().await?.size) })
    }

    fn update_metadata_async(&self, update: MetadataUpdate) -> VfsFuture<'_, ()> {
        Box::pin(async move {
            let timestamp = |time: FileTime| (time.sec(), time.nsec());
            let operation = Operation::SetAttr {
                ino: self.number(),
                mode: update.mode.map(|m| m.bits()),
                uid: update.owner.map(|owner| owner.0),
                gid: update.owner.map(|owner| owner.1),
                atime: update.atime.map(timestamp),
                mtime: update.mtime.map(timestamp),
                ctime: update.ctime.map(timestamp),
            };
            self.access_file(operation).await.map(|_| ())
        })
    }

    fn sync_async(&self, data_only: bool) -> VfsFuture<'_, ()> {
        Box::pin(async move {
            // Directory entries are metadata even for a data-only sync.
            let data_only = data_only && self.this.is_none();
            self.fs()
                .engine
                .execute_file(Operation::Sync, self.identity.clone(), data_only)
                .await
                .map(|_| ())
        })
    }
}

impl RegularFileOps for Inode {
    fn cache_layout(&self) -> VfsResult<FileCacheLayout> {
        wait(self.cache_layout_async())
    }

    fn cache_layout_async(&self) -> VfsFuture<'_, FileCacheLayout> {
        Box::pin(async move {
            Ok(FileCacheLayout {
                size: self.identity.stat().await?.size,
                max_size: self
                    .fs()
                    .engine
                    .core
                    .superblock()
                    .max_inode_size(self.disk_flags),
            })
        })
    }

    fn pin_data(self: Arc<Self>) -> VfsResult<FileNode> {
        // Only regular files receive a FileNode at lookup. Pinning their
        // existing identity must not issue blocking I/O during async open.
        Ok(FileNode::new(self))
    }
    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        let len = buf.len().min(MAX_TRANSFER);
        wait(self.identity.read(&mut buf[..len], offset))
    }
    fn buffered_times(&self) -> Option<&axfs_ng_vfs::BufferedFileTimes> {
        Some(&self.identity.times)
    }

    fn begin_writeback(&self) -> Option<Box<dyn axfs_ng_vfs::FileWriteback + '_>> {
        Some(Box::new(super::engine::Writeback::new(
            self.identity.clone(),
        )))
    }
    fn needs_cached_write_reservation(&self) -> bool {
        true
    }
    fn plan_cached_growth(
        &self,
        old_size: u64,
        size: u64,
    ) -> Option<Box<dyn axfs_ng_vfs::CachedWriteGrowth>> {
        super::reservation::growth(&self.identity, old_size, size)
    }
    fn reserve_cached_write(
        &self,
        start: u64,
        end: u64,
    ) -> VfsResult<axfs_ng_vfs::CachedWriteBacking> {
        if self.identity.can_dirty(start, end)? {
            return Ok(None);
        }
        wait(super::reservation::reserve(
            self.identity.clone(),
            start,
            end,
        ))
    }
    fn reserve_cached_write_async(
        &self,
        start: u64,
        end: u64,
    ) -> VfsFuture<'_, axfs_ng_vfs::CachedWriteBacking> {
        Box::pin(async move {
            if self.identity.can_dirty(start, end)? {
                return Ok(None);
            }
            super::reservation::reserve(self.identity.clone(), start, end).await
        })
    }
    fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
        wait(self.write_at_async(buf, offset))
    }
    fn append(&self, buf: &[u8]) -> VfsResult<(usize, u64)> {
        wait(self.append_async(buf))
    }
    fn settle_layout(&self) -> VfsResult<u64> {
        wait(self.settle_layout_async())
    }
    fn settle_layout_async(&self) -> VfsFuture<'_, u64> {
        Box::pin(async move {
            self.identity.writes.enter()?.drain_earlier().await;
            Ok(self.identity.stat().await?.size)
        })
    }
    fn plan_range(
        &self,
        size: u64,
        bytes: core::ops::Range<u64>,
        operation: FileRangeOperation,
    ) -> VfsResult<FileRangePlan> {
        let plan = range_mode(operation)
            .plan(
                self.fs().engine.core.superblock(),
                size,
                self.disk_flags,
                bytes,
            )
            .map_err(super::vfs_error)?;
        Ok(FileRangePlan {
            size: plan.size(),
            affected: plan.affected(),
        })
    }

    fn operate_range(&self, offset: u64, len: u64, op: FileRangeOperation) -> VfsResult<()> {
        wait(self.operate_range_async(offset, len, op))
    }

    fn operate_range_async(
        &self,
        offset: u64,
        len: u64,
        op: FileRangeOperation,
    ) -> VfsFuture<'_, ()> {
        Box::pin(async move {
            let end = offset.checked_add(len).ok_or(VfsError::FileTooLarge)?;
            // No cancelled write may reclaim a new allocation as its own.
            let reservation = self.identity.reservations.queue_exclusive()?;
            reservation.drain_earlier().await;
            self.access_file(Operation::EditRange {
                ino: self.number(),
                bytes: offset..end,
                mode: range_mode(op),
            })
            .await?;
            Ok(())
        })
    }

    fn map_extents(
        &self,
        offset: u64,
        len: u64,
        target: axfs_ng_vfs::FileExtentTarget,
        limit: usize,
    ) -> VfsResult<axfs_ng_vfs::FileExtentMap> {
        self.extents(offset, len, target, limit)
    }
    fn resize_zeroes_tail(&self) -> bool {
        true
    }

    fn set_len(&self, len: u64) -> VfsResult<()> {
        wait(self.set_len_async(len))
    }

    fn read_at_async<'a>(&'a self, buf: &'a mut [u8], offset: u64) -> VfsFuture<'a, usize> {
        let len = buf.len().min(MAX_TRANSFER);
        Box::pin(self.identity.read(&mut buf[..len], offset))
    }

    fn write_at_async<'a>(&'a self, buf: &'a [u8], offset: u64) -> VfsFuture<'a, usize> {
        Box::pin(async move {
            let operation = Operation::Write {
                ino: self.number(),
                offset,
                data: buf[..buf.len().min(MAX_TRANSFER)].to_vec(),
            };
            let Output::Written(len) = self.access_file(operation).await? else {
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
            let Output::Appended { offset, written } = self.access_file(operation).await? else {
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
            self.access_file(Operation::truncate(self.number(), size))
                .await?;
            self.identity
                .size_hint
                .store(size, core::sync::atomic::Ordering::Relaxed);
            Ok(())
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

fn range_mode(operation: FileRangeOperation) -> RangeMode {
    use axfs_ng_vfs::PreallocationMode::KeepSize;

    match operation {
        FileRangeOperation::Allocate(mode) => RangeMode::Allocate {
            keep_size: mode == KeepSize,
        },
        FileRangeOperation::ZeroRange(mode) => RangeMode::Zero {
            keep_size: mode == KeepSize,
        },
        FileRangeOperation::PunchHole => RangeMode::PunchHole,
        FileRangeOperation::CollapseRange => RangeMode::Collapse,
        FileRangeOperation::InsertRange => RangeMode::Insert,
    }
}

impl Inode {
    fn extents(
        &self,
        offset: u64,
        len: u64,
        target: axfs_ng_vfs::FileExtentTarget,
        limit: usize,
    ) -> VfsResult<axfs_ng_vfs::FileExtentMap> {
        use axfs_ng_vfs::{FileExtent, FileExtentMap, FileExtentState, FileExtentTarget};
        if target != FileExtentTarget::Data {
            return Err(VfsError::OperationNotSupported);
        }
        let bs = self.fs().engine.core.block_size() as u64;
        let mut start = offset / bs;
        let end = offset.saturating_add(len).div_ceil(bs).min(u32::MAX as u64);
        let mut result = FileExtentMap {
            extents: alloc::vec::Vec::new(),
            mapped_extents: 0,
            complete: true,
        };
        while start < end {
            let Output::Mapped {
                physical,
                len,
                unwritten,
            } = wait(self.access_file(Operation::Map {
                ino: self.number(),
                logical: start as u32,
                intent: ::kext4::MapIntent::Report {
                    blocks: (end - start) as u32,
                },
            }))?
            else {
                return Err(VfsError::Io);
            };
            if len == 0 {
                return Err(VfsError::FilesystemCorrupted);
            }
            if let Some(block) = physical {
                if limit != 0 {
                    if result.extents.len() >= limit {
                        result.complete = false;
                        break;
                    }
                    result.extents.push(FileExtent {
                        logical_start: start * bs,
                        physical_start: block * bs,
                        length: u64::from(len) * bs,
                        state: if unwritten {
                            FileExtentState::Unwritten
                        } else {
                            FileExtentState::Initialized
                        },
                        merged: false,
                    });
                }
                result.mapped_extents += 1;
            }
            start += u64::from(len);
        }
        Ok(result)
    }
}
