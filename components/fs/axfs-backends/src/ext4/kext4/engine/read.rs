//! A cancelled reader stops copying immediately. Its file layout stays pinned
//! until the device retires the last accepted request, including cache misses.

use alloc::{boxed::Box, sync::Arc};
use core::sync::atomic::{AtomicBool, Ordering};

use atomic_waker::AtomicWaker;
use ax_block::{IoHold, IoRetention};
use axfs_ng_vfs::VfsResult;

use super::{Admission, Identity};

pub(super) struct ReadFlight<'a> {
    file: &'a Arc<Identity>,
    admissions: Option<(Admission, Admission)>,
    signal: Arc<Signal>,
}

impl<'a> ReadFlight<'a> {
    pub(super) async fn begin(file: &'a Arc<Identity>) -> VfsResult<Self> {
        let engine = &file.fs.engine;
        let mount = engine.admit()?;
        let layout = file.writes.shared().await?;
        engine.check_live()?;
        Ok(Self {
            file,
            admissions: Some((layout, mount)),
            signal: Arc::new(Signal {
                aborted: engine.aborted.clone(),
                lost: AtomicBool::new(false),
                ready: AtomicWaker::new(),
            }),
        })
    }

    pub(super) fn hold(&self) -> IoHold {
        self.signal.clone()
    }
}

impl Drop for ReadFlight<'_> {
    fn drop(&mut self) {
        let engine = &self.file.fs.engine;
        if Arc::get_mut(&mut self.signal).is_some() {
            if engine.aborted.load(Ordering::Acquire) {
                engine.abort_journal();
            }
            return;
        }
        // Only cancellation with outstanding transfers needs a waiter. A
        // hardware worker must never release the last inode or mount itself.
        let (wake, ready) = engine.publisher.completion();
        self.signal.ready.register(&wake);
        if self.signal.lost.load(Ordering::Acquire) {
            engine.abort_journal();
            return;
        }
        // This lane never waits on inode admissions. The orphan and cleanup
        // lanes can already be waiting for exclusive access to this inode.
        let file = self.file.clone();
        let admissions = self.admissions.take();
        engine.publisher.enqueue(Box::new(move || {
            ready.wait();
            if file.fs.engine.aborted.load(Ordering::Acquire) {
                file.fs.engine.abort_journal();
            }
            drop(admissions);
            drop(file);
        }));
    }
}

struct Signal {
    aborted: Arc<AtomicBool>,
    lost: AtomicBool,
    ready: AtomicWaker,
}

impl IoRetention for Signal {
    fn quarantined(&self) {
        // A synthetic failure does not prove DMA has stopped. Freeze the
        // filesystem before any waiter can surrender its layout admission.
        self.aborted.store(true, Ordering::Release);
        self.lost.store(true, Ordering::Release);
        self.ready.wake();
    }
}

impl Drop for Signal {
    fn drop(&mut self) {
        self.ready.wake();
    }
}
