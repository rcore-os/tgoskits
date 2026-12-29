//! All aliases share the most recent stat, directory page and extent
//! lookup for this inode. The engine pins all metadata generations used by a query.
//! The inode layout admission separately protects the lifetime of data blocks.

use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::Ordering;

use ::kext4::{Metadata, Operation, Output, access::Observations};
use ax_block::os::sync::RawSpinLock;
use axfs_ng_vfs::{VfsError, VfsResult};

use super::{Engine, Identity};

pub(in super::super) struct Snapshots {
    stat: RawSpinLock<Option<Arc<Verified<Metadata>>>>,
    directory: RawSpinLock<Option<Arc<DirectoryPage>>>,
    extent: RawSpinLock<Option<Verified<Extent>>>,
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

#[derive(Clone, Copy)]
struct Extent {
    start: u64,
    end: u64,
    physical: Option<u64>,
    overwrite: bool,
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
    pub(in super::super) async fn stat(&self) -> VfsResult<Metadata> {
        let engine = &self.fs.engine;
        let _mount = engine.admit()?;
        let _file = self.writes.shared().await?;
        engine.check_live()?;
        if let Some(snapshot) = self.snapshots.stat.lock_irqsave().as_ref()
            && snapshot.observed.is_current()
        {
            return Ok(snapshot.value.clone());
        }
        let (out, observed) = engine.query(&Operation::Stat { ino: self.ino }).await?;
        let Output::Metadata(value) = out else {
            return Err(VfsError::Io);
        };
        self.size_hint.store(value.size, Ordering::Relaxed);
        let snapshot = Arc::new(Verified {
            value: value.clone(),
            observed,
        });
        let old = self.snapshots.stat.lock_irqsave().replace(snapshot);
        drop(old);
        Ok(value)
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
            if count <= extent.end - first {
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
        }

        // Partial EOF, mixed extents and journal images use the engine's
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

    // The caller owns a layout admission. An initialized extent needs no
    // allocation or new quota claim. Home I/O additionally requires exclusive
    // writeback and a fresh journal check, even on a cache hit.
    pub(in super::super) async fn initialized_blocks(
        &self,
        start: u64,
        end: u64,
    ) -> VfsResult<Option<u64>> {
        if self.fs.readonly {
            return Err(VfsError::ReadOnlyFilesystem);
        }
        let engine = &self.fs.engine;
        engine.check_live()?;
        let bs = engine.core.block_size() as u64;
        if end <= start || !start.is_multiple_of(bs) || !end.is_multiple_of(bs) {
            return Ok(None);
        }
        if end > self.size_hint.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let first = start / bs;
        let extent = self.extent(first).await?;
        if extent.overwrite && end / bs <= extent.end {
            return Ok(extent.physical_at(first));
        }
        Ok(None)
    }

    async fn extent(&self, first: u64) -> VfsResult<Extent> {
        let cache = &self.snapshots.extent;
        if let Some(snapshot) = cache.lock_irqsave().as_ref()
            && (snapshot.value.start..snapshot.value.end).contains(&first)
            && snapshot.observed.is_current()
        {
            return Ok(snapshot.value);
        }
        let op = Operation::ReadRun {
            ino: self.ino,
            logical: u32::try_from(first).map_err(|_| VfsError::FileTooLarge)?,
        };
        let (out, observed) = self.fs.engine.query(&op).await?;
        let Output::ReadRun {
            logical,
            physical,
            len,
            overwrite,
        } = out
        else {
            return Err(VfsError::Io);
        };
        let start = u64::from(logical);
        if len > 0 {
            let bytes = (start + u64::from(len)) * self.fs.engine.core.block_size() as u64;
            self.size_hint.fetch_max(bytes, Ordering::Relaxed);
        }
        let value = Extent {
            start,
            end: start + u64::from(len),
            physical,
            overwrite,
        };
        if len != 0 {
            let old = cache.lock_irqsave().replace(Verified { value, observed });
            drop(old);
        }
        Ok(value)
    }
}

impl Extent {
    fn physical_at(self, logical: u64) -> Option<u64> {
        self.physical.map(|first| first + (logical - self.start))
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
