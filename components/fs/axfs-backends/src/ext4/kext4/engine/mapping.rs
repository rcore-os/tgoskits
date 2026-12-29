//! One inode identity, shared by every alias, retains the last stat and
//! extent lookup. The engine pins all metadata generations used by a query.
//! The inode layout admission separately protects the lifetime of data blocks.

use core::sync::atomic::Ordering;

use ::kext4::{Metadata, Operation, Output, access::Observations};
use ax_block::os::sync::Mutex;
use axfs_ng_vfs::{VfsError, VfsResult};

use super::{Engine, Identity};

pub(in super::super) struct Snapshots {
    stat: Mutex<Option<Verified<Metadata>>>,
    extent: Mutex<Option<Verified<Extent>>>,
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
            stat: Mutex::new_initialized(None),
            extent: Mutex::new_initialized(None),
        }
    }
}

impl Identity {
    pub(in super::super) async fn stat(&self) -> VfsResult<Metadata> {
        let engine = &self.fs.engine;
        let _mount = engine.admit()?;
        let _file = self.writes.shared().await?;
        engine.check_live()?;
        if let Some(snapshot) = self.snapshots.stat.lock().as_ref()
            && snapshot.observed.is_current()
        {
            return Ok(snapshot.value.clone());
        }
        let (out, observed) = engine.query(&Operation::Stat { ino: self.ino }).await?;
        let Output::Metadata(value) = out else {
            return Err(VfsError::Io);
        };
        let old = self.snapshots.stat.lock().replace(Verified {
            value: value.clone(),
            observed,
        });
        drop(old);
        Ok(value)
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
        if let Some(stat) = self.snapshots.stat.lock().as_ref()
            && end > stat.value.size
            && stat.observed.is_current()
        {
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
        if let Some(snapshot) = cache.lock().as_ref()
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
        let value = Extent {
            start,
            end: start + u64::from(len),
            physical,
            overwrite,
        };
        if len != 0 {
            let old = cache.lock().replace(Verified { value, observed });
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
    fn check_live(&self) -> VfsResult<()> {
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
