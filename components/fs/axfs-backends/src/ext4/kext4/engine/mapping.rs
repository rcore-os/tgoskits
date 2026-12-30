//! All aliases share the most recent stat, directory page and extent
//! lookup for this inode. The engine pins all metadata generations used by a query.
//! The inode layout admission separately protects the lifetime of data blocks.

use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::Ordering;

use ::kext4::{
    FileRun, Operation, Output, Request,
    access::{Observations, Reservation, RunSnapshot},
};
use ax_block::os::sync::RawSpinLock;
use axfs_ng_vfs::{FileTime, Metadata, NodePermission, NodeType, VfsError, VfsResult};

use super::{Engine, Identity};

pub(in super::super) struct Snapshots {
    stat: RawSpinLock<Option<Verified<Metadata>>>,
    directory: RawSpinLock<Option<Arc<DirectoryPage>>>,
    extent: RawSpinLock<Option<RunSnapshot>>,
}

pub(in super::super) struct DirectoryPage {
    observed: Observations,
    offset: u64,
    pub(in super::super) entries: Vec<(::kext4::DirEntry, u64)>,
    pub(in super::super) next: u64,
    pub(in super::super) end: u64,
}

struct Verified<T> {
    value: T,
    observed: Observations,
}

impl Snapshots {
    pub(in super::super) fn new() -> Self {
        Self {
            stat: RawSpinLock::new_initialized(None),
            directory: RawSpinLock::new_initialized(None),
            extent: RawSpinLock::new_initialized(None),
        }
    }
}

impl DirectoryPage {
    // Only cookies that the engine actually returned can resume a page.
    // A seek into a record must go through the native directory parser.
    fn resume(&self, offset: u64) -> Option<usize> {
        if offset == self.offset {
            return Some(0);
        }
        // The final cookie can name the next block. Retrying that offset
        // on this page would keep returning the same empty suffix forever.
        if offset >= self.next {
            return (offset == self.end && self.next == self.end).then_some(self.entries.len());
        }
        self.entries
            .binary_search_by_key(&offset, |(_, cookie)| *cookie)
            .ok()
            .map(|index| index + 1)
    }
}

impl Identity {
    pub(in super::super) fn stat_sync(&self) -> VfsResult<Metadata> {
        match self.try_stat()? {
            Some(value) => Ok(value),
            None => super::super::wait(self.load_stat()),
        }
    }

    pub(in super::super) async fn stat(&self) -> VfsResult<Metadata> {
        match self.try_stat()? {
            Some(value) => Ok(value),
            None => self.load_stat().await,
        }
    }

    fn try_stat(&self) -> VfsResult<Option<Metadata>> {
        let engine = &self.fs.engine;
        if !engine.lifecycle.can_sample()? || !self.writes.can_sample()? {
            return Ok(None);
        }
        let sampled = {
            // Never take a version shard or a journal lock under this lock.
            let cache = self.snapshots.stat.lock_irqsave();
            cache
                .as_ref()
                .filter(|saved| saved.observed.is_current())
                .map(|saved| saved.value.clone())
        };
        engine.check_live()?;
        if sampled.is_some() {
            return Ok(sampled);
        }

        // Adjacent inodes share a table. A changed generation may already
        // have a resident successor, including an uncheckpointed version.
        let result = engine.core.cached_stat(self.ino, [0; 3], |block, seen| {
            engine.observed_image(block, seen)
        });
        if !engine.lifecycle.can_sample()? || !self.writes.can_sample()? {
            return Ok(None);
        }
        engine.check_live()?;
        let Some((inode, observed)) = result.map_err(super::super::vfs_error)? else {
            return Ok(None);
        };
        let value = self.metadata_view(inode)?;
        self.remember_stat(&value, observed);
        Ok(Some(value))
    }

    async fn load_stat(&self) -> VfsResult<Metadata> {
        let engine = &self.fs.engine;
        let _mount = engine.admit()?;
        let _file = self.writes.shared().await?;
        engine.check_live()?;
        let (out, observed) = engine.query(&Operation::Stat { ino: self.ino }).await?;
        let Output::Metadata(value) = out else {
            return Err(VfsError::Io);
        };
        let value = self.metadata_view(value)?;
        self.size_hint.store(value.size, Ordering::Relaxed);
        self.remember_stat(&value, observed);
        Ok(value)
    }

    fn remember_stat(&self, value: &Metadata, observed: Observations) {
        let snapshot = Verified {
            value: value.clone(),
            observed,
        };
        let old = self.snapshots.stat.lock_irqsave().replace(snapshot);
        drop(old);
    }

    fn metadata_view(&self, inode: ::kext4::Metadata) -> VfsResult<Metadata> {
        Ok(Metadata {
            inode: inode.ino.into(),
            device: 0,
            nlink: inode.links.into(),
            mode: NodePermission::from_bits_truncate(inode.mode),
            node_type: NodeType::from((inode.mode >> 12) as u8),
            uid: inode.uid,
            gid: inode.gid,
            size: inode.size,
            block_size: self.fs.engine.core.superblock().block_size().into(),
            blocks: inode.blocks,
            rdev: axfs_ng_vfs::DeviceId(u64::from(inode.device)),
            atime: FileTime::new(inode.atime.0, inode.atime.1).ok_or(VfsError::Io)?,
            mtime: FileTime::new(inode.mtime.0, inode.mtime.1).ok_or(VfsError::Io)?,
            ctime: FileTime::new(inode.ctime.0, inode.ctime.1).ok_or(VfsError::Io)?,
        })
    }

    // Readers hold the immutable page across delivery to the sink. A
    // writer invalidates all its resume positions through the same pins.
    pub(in super::super) async fn directory_page(
        &self,
        offset: u64,
    ) -> VfsResult<(Arc<DirectoryPage>, usize)> {
        let engine = &self.fs.engine;
        let _mount = engine.admit()?;
        engine.check_live()?;
        let cache = &self.snapshots.directory;
        let saved = cache.lock_irqsave().clone();
        if let Some(page) = saved
            && let Some(index) = page.resume(offset)
            && page.observed.is_current()
        {
            return Ok((page, index));
        }
        let op = Operation::ReadDirPage {
            ino: self.ino,
            offset,
        };
        let (out, observed) = engine.query(&op).await?;
        let Output::DirectoryPage { entries, next, end } = out else {
            return Err(VfsError::Io);
        };
        let page = Arc::new(DirectoryPage {
            observed,
            offset,
            entries,
            next,
            end,
        });
        if !page.entries.is_empty() {
            let old = cache.lock_irqsave().replace(page.clone());
            drop(old);
        }
        Ok((page, 0))
    }

    pub(in super::super) async fn read(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        let engine = &self.fs.engine;
        let _mount = engine.admit()?;
        let _file = self.writes.shared().await?;
        engine.check_live()?;
        let size = engine.core.block_size();
        if !buf.is_empty() && offset.is_multiple_of(size as u64) && buf.len().is_multiple_of(size) {
            let first = offset / size as u64;
            let count = (buf.len() / size) as u64;
            let extent = self.extent(first).await?;
            if count <= extent.available(first) {
                match extent.physical_at(first) {
                    None => {
                        buf.fill(0);
                        return Ok(buf.len());
                    }
                    Some(block) if engine.can_read_home(block, count) => {
                        engine.volume.read_into(size, block, buf).await?;
                        return Ok(buf.len());
                    }
                    Some(_) => {}
                }
            }
            if count > extent.available(first)
                && let Some(plan) = extent.mapped_blocks(first, count)
                && plan
                    .ranges()
                    .iter()
                    .all(|range| engine.can_read_home(range.start, range.end - range.start))
            {
                let mut output = buf;
                for range in plan.ranges() {
                    let bytes = (range.end - range.start) as usize * size;
                    let (part, rest) = output.split_at_mut(bytes);
                    engine.volume.read_into(size, range.start, part).await?;
                    output = rest;
                }
                return Ok(count as usize * size);
            }
        }

        // Partial EOF, holes across extents and journal images use the engine's
        // byte-range reader, including its exact short-read semantics.
        let op = Operation::Read {
            ino: self.ino,
            offset,
            len: buf.len(),
        };
        let (Output::Data(data), _) = engine.query(&op).await? else {
            return Err(VfsError::Io);
        };
        buf.get_mut(..data.len())
            .ok_or(VfsError::Io)?
            .copy_from_slice(&data);
        Ok(data.len())
    }

    // The VFS owns the cache layout through dirty publication. Only answer
    // the allocation question here: reads and physical writes still queue
    // behind writeback. A pending claim (including rollback) also fences
    // the sample even if a reader has populated the mapping slot.
    pub(in super::super) fn can_dirty(&self, start: u64, end: u64) -> VfsResult<bool> {
        if self.fs.readonly {
            return Err(VfsError::ReadOnlyFilesystem);
        }
        let engine = &self.fs.engine;
        let Some(blocks) = self.whole_blocks(start, end) else {
            return Ok(false);
        };
        engine.check_live()?;
        let cache = self.snapshots.extent.lock_irqsave();
        Ok(engine.lifecycle.can_sample()?
            && self.reservations.can_sample()?
            && self.writes.can_dirty()?
            && cache
                .as_ref()
                .and_then(RunSnapshot::current)
                .and_then(FileRun::buffered_blocks)
                .is_some_and(|range| range.start <= blocks.start && blocks.end <= range.end))
    }

    fn whole_blocks(&self, start: u64, end: u64) -> Option<core::ops::Range<u64>> {
        let bs = self.fs.engine.core.block_size() as u64;
        (start < end && start.is_multiple_of(bs) && end.is_multiple_of(bs))
            .then(|| start / bs..end / bs)
    }

    // A page needs space and quota, but its neighbours need not share a
    // device run. The caller owns reservation and shared layout admissions.
    pub(in super::super) async fn has_backing(&self, start: u64, end: u64) -> VfsResult<bool> {
        if self.fs.readonly {
            return Err(VfsError::ReadOnlyFilesystem);
        }
        let engine = &self.fs.engine;
        engine.check_live()?;
        let Some(blocks) = self.whole_blocks(start, end) else {
            return Ok(false);
        };
        Ok(end <= self.size_hint.load(Ordering::Relaxed)
            && self
                .extent(blocks.start)
                .await?
                .buffered_blocks()
                .is_some_and(|range| range.start <= blocks.start && blocks.end <= range.end))
    }

    pub(super) fn follow_touch(
        &self,
        request: &Request<'_>,
        seen: &Observations,
        lease: &Reservation,
    ) {
        // The table stays reserved across this edit. Concurrent readers
        // cannot use the successor until the engine releases the grant.
        if let Some(run) = self.snapshots.extent.lock_irqsave().as_mut() {
            run.follow_touch(request, seen, lease);
        }
    }

    // Reuse only runs from the authenticated leaf and the same metadata
    // generation. The caller owns layout admission until I/O completes.
    pub(super) async fn extent(&self, first: u64) -> VfsResult<FileRun> {
        {
            let cache = self.snapshots.extent.lock_irqsave();
            if let Some(run) = cache.as_ref().and_then(RunSnapshot::current)
                && let Some(selected) = run.at(first)
            {
                return Ok(selected);
            }
        }
        self.load_run(first).await
    }

    async fn load_run(&self, first: u64) -> VfsResult<FileRun> {
        let cache = &self.snapshots.extent;
        let op = Operation::ReadRun {
            ino: self.ino,
            logical: u32::try_from(first).map_err(|_| VfsError::FileTooLarge)?,
        };
        let (out, observed) = self.fs.engine.query(&op).await?;
        let Output::ReadRun(value) = out else {
            return Err(VfsError::Io);
        };
        let range = value.logical_blocks();
        if !range.is_empty() {
            let bytes = range.end * self.fs.engine.core.block_size() as u64;
            self.size_hint.fetch_max(bytes, Ordering::Relaxed);
            let old = cache
                .lock_irqsave()
                .replace(RunSnapshot::new(value.clone(), observed));
            drop(old);
        }
        Ok(value)
    }
}

impl Engine {
    pub(super) fn check_live(&self) -> VfsResult<()> {
        if self.aborted.load(Ordering::Acquire) {
            return Err(VfsError::Io);
        }
        self.volume.check_lease()
    }

    fn can_read_home(&self, first: u64, count: u64) -> bool {
        let Some(end) = first.checked_add(count) else {
            return false;
        };
        if !self.journal.dirty.load(Ordering::Acquire) {
            return true;
        }
        let state = self.journal.state.lock();
        !(first..end).any(|block| state.wb.lookup(block).is_some())
    }
}
