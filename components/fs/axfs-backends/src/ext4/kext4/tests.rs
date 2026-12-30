//! Real ext4 image with a nonzero partition offset and mixed sync/async users.

use core::{future::poll_fn, task::Poll, time::Duration};
use std::{fs::File, os::unix::fs::FileExt, path::PathBuf, process::Command};

use atomic_waker::AtomicWaker;
use ax_block::{BlockError, BlockResult};
use ax_fs_ng::{FsContext, file::OpenOptions};
use axfs_ng_vfs::{AllowAllPolicy, FileTime, MetadataUpdate, Mountpoint, NodePermission};

use super::*;

#[test]
fn journaled_mount_open_unlink_and_reopen() {
    ax_block::os::task::install_test_runtime_ops();
    ax_fs_ng::os::memory::test_support::with_test_page_provider(true, |_| {
        crate::ext4::test_register_ext4();
        let image = Image::new("extent,64bit,metadata_csum");
        let (fs, context) = image.mount();
        assert!(
            context
                .root_dir()
                .entry()
                .as_dir()
                .unwrap()
                .inner()
                .supports_async_namespace()
        );
        let stats = wait(fs.stat_async()).unwrap();
        assert!(stats.blocks_free <= stats.blocks);
        assert!(stats.blocks < (32 << 20) / u64::from(stats.block_size));
        wait(async {
            context
                .create_dir_async(
                    "/work",
                    NodePermission::from_bits_truncate(0o700),
                    0,
                    0,
                    &AllowAllPolicy,
                )
                .await?;
            fs.flush_async().await?;
            // mke2fs preallocates several directory blocks here. The last
            // cookie of the first block belongs to the next block.
            let lost = context.resolve_async("/lost+found").await?;
            let directory = lost.entry().downcast::<Inode>()?;
            let (page, _) = directory.identity.directory_page(0).await?;
            let boundary = page.entries.last().unwrap().1;
            assert_eq!(boundary, page.next);
            assert!(boundary < page.end);
            let (next, _) = directory.identity.directory_page(boundary).await?;
            assert!(next.next > boundary, "directory cursor did not advance");
            drop((lost, directory));
            let dir = context.resolve_async("/work").await?;
            let parent = dir.entry().downcast::<Inode>()?;
            check_file_fence(&parent).await?;
            image.check_sync_policy(&context, &parent).await?;
            let (before, _) = parent.identity.directory_page(0).await?;
            let cookie = before.entries[0].1;
            let (resumed, first) = parent.identity.directory_page(cookie).await?;
            assert!(Arc::ptr_eq(&before, &resumed));
            assert_eq!(resumed.entries[first].0.name, b"..");
            image.check_mapped_writeback(&fs, &context).await?;
            check_buffered_times(&context).await?;
            let (after, _) = parent.identity.directory_page(0).await?;
            let contains_runs = |entries: &[(::kext4::DirEntry, u64)]| {
                entries.iter().any(|(entry, _)| entry.name == b"runs")
            };
            assert!(!contains_runs(&before.entries));
            assert!(contains_runs(&after.entries));
            context.write_async("/work/value", b"old").await?;
            let open = OpenOptions::new()
                .read(true)
                .write(true)
                .open_async(&context, "/work/value")
                .await?
                .into_file()?;
            let source = context.resolve_async("/work/value").await?;
            context
                .link_async(&source, "/work/alias", &AllowAllPolicy)
                .await?;
            open.sync_async(false).await?;
            check_file_fence(&source.entry().downcast::<Inode>()?).await?;
            check_cancelled_backing(&source.entry().downcast::<Inode>()?).await?;
            drop(source);
            assert_eq!(open.append_async(b"-data").await?, (5, 8));
            assert_eq!(context.read_async("/work/alias").await?, b"old-data");
            context
                .remove_file_async("/work/alias", &AllowAllPolicy)
                .await?;
            let backing = {
                let entry = context.resolve_async("/work/value").await?;
                Arc::downgrade(entry.entry().as_file()?.inner())
            };
            context
                .rename_async("/work/value", "/work/kept", &AllowAllPolicy)
                .await?;
            assert_eq!(context.read_async("/work/kept").await?, b"old-data");
            context
                .remove_file_async("/work/kept", &AllowAllPolicy)
                .await?;
            open.set_len_async(3).await?;
            let mut output = [0; 4];
            assert_eq!(open.read_at_async(&mut output, 0).await?, 3);
            assert_eq!(&output[..3], b"old");
            drop(open);
            fs.flush_async().await?;
            assert!(backing.upgrade().is_none());
            context.write_async("/work/value", b"new").await?;
            Ok(())
        })
        .unwrap();
        assert_eq!(context.read("/work/value").unwrap(), b"new");
        image.cancel_publishing_unlink(&fs, &context);
        drop(context);
        fs.shutdown().unwrap();
        drop(fs);
        assert!(!image.1.released.wait_timeout(Duration::from_secs(10)));
        let (fs, context) = image.mount();
        let clock = context.resolve("/work/clock").unwrap().metadata().unwrap();
        assert_eq!((clock.atime, clock.mtime, clock.ctime), explicit_times());
        assert_eq!(context.read("/work/clock").unwrap(), b"yesterday");
        assert_eq!(context.read("/work/value").unwrap(), b"new");
        assert!(matches!(
            context.resolve("/work/kept"),
            Err(VfsError::NotFound)
        ));
        drop(context);
        fs.shutdown().unwrap();
        drop(fs);
        assert!(!image.1.released.wait_timeout(Duration::from_secs(10)));
        image.check_clean_mount();
        assert!(
            Command::new("e2fsck")
                .arg("-fn")
                .arg(&image.0)
                .status()
                .unwrap()
                .success()
        );
        drop(image);
        check_cancelled_access_update();
    });
}

// A later explicit timestamp wins over both physical writeback and the
// close of an older descriptor. All aliases must observe the logical write.
async fn check_buffered_times(context: &FsContext) -> VfsResult<()> {
    context.write_async("/work/clock", b"tomorrow!").await?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open_async(context, "/work/clock")
        .await?
        .into_file()?;
    let location = file.location();
    context
        .link_async(location, "/work/watch", &AllowAllPolicy)
        .await?;
    let alias = context.resolve_async("/work/watch").await?;
    file.sync_async(false).await?;
    let (atime, mtime, ctime) = explicit_times();
    let update = MetadataUpdate {
        atime: Some(atime),
        mtime: Some(mtime),
        ctime: Some(ctime),
        ..Default::default()
    };
    alias.update_metadata_async(update.clone()).await?;
    assert_eq!(file.write_at_async(b"", 0).await?, 0);
    assert_eq!(alias.metadata()?.mtime, mtime);
    assert_eq!(file.write_at_async(b"yest", 0).await?, 4);
    assert_ne!(alias.metadata()?.mtime, mtime);
    assert_eq!(file.write(b"yesterday".as_slice()).unwrap(), 9);
    let mut input = [0; 1];
    assert_eq!(file.read_for_io(&mut input[..], 0)?, 1);
    alias.update_metadata_async(update).await?;
    file.sync_async(false).await?;
    drop(file);
    let actual = alias.metadata()?;
    assert_eq!((actual.atime, actual.mtime, actual.ctime), explicit_times());
    Ok(())
}

fn explicit_times() -> (FileTime, FileTime, FileTime) {
    (
        FileTime::new(51, 101).unwrap(),
        FileTime::new(52, 102).unwrap(),
        FileTime::new(53, 103).unwrap(),
    )
}

// Without a journal, an inode write can remain in flight after the VFS
// waiter drops its metadata transaction. Old closes must already be fenced.
fn check_cancelled_access_update() {
    let image = Image::new("extent,64bit,metadata_csum,^has_journal");
    let (fs, context) = image.mount();
    wait(async {
        context.write_async("/clock", b"x").await?;
        let file = OpenOptions::new()
            .read(true)
            .open_async(&context, "/clock")
            .await?
            .into_file()?;
        let location = file.location();
        let inode = location.entry().downcast::<Inode>()?;
        let mut input = [0; 1];
        assert_eq!(file.read_for_io(&mut input[..], 0)?, 1);
        let read = inode.identity.times.access_epoch();
        let atime = explicit_times().0;
        let mut update = Box::pin(location.update_metadata_async(MetadataUpdate {
            atime: Some(atime),
            ..Default::default()
        }));
        image.1.armed.store(true, Ordering::Release);
        poll_fn(|cx| {
            image.1.ready.register(cx.waker());
            if image.1.blocked.load(Ordering::Acquire) {
                return Poll::Ready(());
            }
            assert!(update.as_mut().poll(cx).is_pending());
            Poll::Pending
        })
        .await;
        drop(update);
        // Sample the exact check made by the closing file. Waiting for the
        // worker first would hide the cancellation window.
        let during = inode.identity.times.access_epoch();
        image.1.resume.notify();
        fs.flush_async().await?;
        drop(file);
        assert_eq!(inode.identity.stat().await?.atime, atime);
        assert_ne!(
            during, read,
            "detached update still accepts an old deferred read"
        );
        Ok(())
    })
    .unwrap();
    drop(context);
    fs.shutdown().unwrap();
    drop(fs);
    assert!(!image.1.released.wait_timeout(Duration::from_secs(10)));
}

// Returning a token must fence the next use of its range, including when
// the caller drops it without publishing a single dirty page.
async fn check_cancelled_backing(inode: &Arc<Inode>) -> VfsResult<()> {
    use axfs_ng_vfs::RegularFileOps;
    let initial = inode.fs().run_async(Operation::Space).await?;
    let held = inode.reserve_cached_write_async(4096, 12288).await?;
    assert!(held.is_some());
    assert_ne!(inode.fs().run_async(Operation::Space).await?, initial);
    // A legacy zero-filled claim can already be mapped by a reader.
    // Queue the rollback synchronously and fence later readers until the
    // previous reader has finished and the blocks have been retired.
    let reader = inode.identity.writes.shared().await?;
    drop(held);
    let mut later = Box::pin(inode.identity.writes.shared());
    poll_fn(|cx| {
        assert!(later.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    drop(reader);
    drop(later.await?);
    let retry = inode.reserve_cached_write_async(4096, 12288).await?;
    assert!(retry.is_some());
    drop(retry);
    inode.identity.reservations.drain(false).await;
    assert_eq!(inode.fs().run_async(Operation::Space).await?, initial);
    Ok(())
}

// A clean file has no device work. It must wait for its own earlier write
// but can finish while unrelated mount admissions are still outstanding.
async fn check_file_fence(inode: &Arc<Inode>) -> VfsResult<()> {
    use axfs_ng_vfs::NodeOps;
    // A hot metadata snapshot still queues behind a layout writer. The
    // first release must not reopen sampling while a second writer waits.
    let expected = inode.metadata()?.inode;
    let first = inode.identity.writes.exclusive().await?;
    let second = inode.identity.writes.queue_exclusive()?;
    let mut stat = inode.metadata_async();
    poll_fn(|cx| {
        assert!(stat.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    drop(first);
    poll_fn(|cx| {
        assert!(stat.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    drop(second);
    assert_eq!(stat.await?.inode, expected);

    let _other = inode.fs().engine.admit()?;
    let writer = inode.identity.writes.enter()?;
    let mut sync = inode.sync_async(true);
    poll_fn(|cx| {
        assert!(sync.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    drop(writer);
    poll_fn(|cx| {
        assert!(matches!(sync.as_mut().poll(cx), Poll::Ready(Ok(()))));
        Poll::Ready(())
    })
    .await;
    Ok(())
}

struct Image(PathBuf, Arc<IoGate>);

struct IoGate {
    writes: AtomicU64,
    flushes: AtomicU64,
    fail_next: AtomicBool,
    armed: AtomicBool,
    read_lba: AtomicU64,
    blocked: AtomicBool,
    ready: AtomicWaker,
    resume: Arc<dyn ax_block::os::BlockNotification>,
    released: Arc<dyn ax_block::os::BlockNotification>,
}

impl IoGate {
    fn pause(&self) {
        self.blocked.store(true, Ordering::Release);
        self.ready.wake();
        assert!(!self.resume.wait_timeout(Duration::from_secs(10)));
    }
}

impl Image {
    fn new(features: &str) -> Self {
        let path = std::env::temp_dir().join(std::format!("axfs-kext4-{}.img", std::process::id()));
        let file = File::create_new(&path).unwrap();
        let gate = IoGate {
            writes: AtomicU64::new(0),
            flushes: AtomicU64::new(0),
            fail_next: AtomicBool::new(false),
            armed: AtomicBool::new(false),
            read_lba: AtomicU64::new(u64::MAX),
            blocked: AtomicBool::new(false),
            ready: AtomicWaker::new(),
            resume: ax_block::os::runtime_ops().unwrap().notification(),
            released: ax_block::os::runtime_ops().unwrap().notification(),
        };
        let image = Self(path, Arc::new(gate));
        file.set_len(32 << 20).unwrap();
        assert!(
            Command::new("mke2fs")
                .args(["-q", "-F", "-t", "ext4", "-b", "4096", "-O", features])
                .arg(&image.0)
                .status()
                .unwrap()
                .success()
        );
        image
    }

    async fn check_sync_policy(&self, context: &FsContext, parent: &Inode) -> VfsResult<()> {
        use ::kext4::disk::inode::{EXT4_DIRSYNC_FL, EXT4_SYNC_FL};
        use axfs_ng_vfs::{NodeOps, RegularFileOps};

        // Prepare a flagged directory before any VFS alias exists.
        let fs = parent.fs();
        let Output::Metadata(dir) = fs
            .run_async(Operation::Mkdir {
                parent: parent.number(),
                name: b"sync".to_vec(),
                uid: 0,
                gid: 0,
                mode: 0o700,
            })
            .await?
        else {
            panic!("mkdir returned no metadata")
        };
        fs.run_async(Operation::FileAttr {
            ino: dir.ino,
            flags: dir.flags | EXT4_SYNC_FL | EXT4_DIRSYNC_FL,
            project_id: dir.project_id,
        })
        .await?;
        let count = || self.1.flushes.load(Ordering::Acquire);
        let before = count();
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .open_async(context, "/work/sync/data")
            .await?
            .into_file()?;
        assert!(count() > before);
        let path = context.resolve_async("/work/sync/data").await?;
        let inode = path.entry().downcast::<Inode>()?;
        assert_eq!(inode.writeback_policy()?, WritebackPolicy::SYNCHRONOUS);
        assert_eq!(inode.metadata()?.size, 0);

        // Observe the backing file before close, bypassing the page cache.
        let mut page = [0; 4096];
        let before = count();
        assert_eq!(file.write_at_async(&[1; 4096], 0).await?, 4096);
        assert!(count() > before);
        assert_eq!(inode.metadata()?.size, 4096);
        assert_eq!(inode.read_at_async(&mut page, 0).await?, 4096);
        assert!(page.iter().all(|&b| b == 1));
        let before = count();
        assert_eq!(file.write_at(&[2; 4096][..], 0)?, 4096);
        assert!(count() > before);
        assert_eq!(inode.read_at(&mut page, 0)?, 4096);
        assert!(page.iter().all(|&b| b == 2));
        Ok(())
    }

    // Suspend a sparse overwrite after device submission. Cancelling the
    // waiter must not let a shrink recycle that block while I/O is in flight.
    async fn check_mapped_writeback(&self, fs: &Filesystem, context: &FsContext) -> VfsResult<()> {
        use axfs_ng_vfs::{FileRangeOperation, NodeOps, RegularFileOps};
        let path = "/work/runs";
        context.write_async(path, b"").await?;
        let entry = context.resolve_async(path).await?;
        let inode = entry.entry().downcast::<Inode>()?;
        let page = [0x23; 4096];
        // Dropping a plan before the publication point has no side effects.
        let baseline = inode.fs().run_async(Operation::Space).await?;
        let plan = inode.plan_cached_growth(0, 12288).unwrap();
        drop(plan);
        assert_eq!(inode.len_async().await?, 0);
        assert_eq!(inode.fs().run_async(Operation::Space).await?, baseline);

        // If the cache is cancelled after publication, the new EOF stays
        // visible. Only unpublished claims are reclaimed by the reaper.
        let plan = inode.plan_cached_growth(0, 12288).unwrap();
        let backing = plan
            .commit_async(axfs_ng_vfs::GrowthTarget::Caller)
            .await?
            .unwrap();
        assert_ne!(inode.fs().run_async(Operation::Space).await?, baseline);
        drop(backing);
        inode.identity.reservations.drain(false).await;
        assert_eq!(inode.settle_resize_async().await?, 12288);
        assert_eq!(inode.fs().run_async(Operation::Space).await?, baseline);
        inode.set_len_async(0).await?;

        let mut backing = inode.reserve_cached_write_async(0, 12288).await?.unwrap();
        backing.publish_through(12288);
        drop(backing);
        fs.flush_async().await?;
        // A failed transfer cannot expose an unwritten extent or change EOF.
        let mut extending = inode.begin_writeback().unwrap();
        self.1.fail_next.store(true, Ordering::Release);
        assert_eq!(
            extending.write_async(0, page.repeat(3)).await,
            Err(VfsError::Io)
        );
        assert_eq!(inode.len_async().await?, 0);
        extending.write_async(0, page.repeat(3)).await?;
        drop(extending);
        assert_eq!(inode.len_async().await?, 12288);
        fs.flush_async().await?;
        let mut out = [0; 4096];
        assert_eq!(inode.read_at_async(&mut out, 8192).await?, 4096);
        assert_eq!(out, page);
        assert!(
            inode
                .reserve_cached_write_async(8192, 12288)
                .await?
                .is_none()
        );
        let mut round = inode.begin_writeback().unwrap();
        // The first initialized run has the same completion and retry
        // contract as the other runs in a writeback round.
        self.1.fail_next.store(true, Ordering::Release);
        assert_eq!(
            round.write_async(0, alloc::vec![0x44; 4096]).await,
            Err(VfsError::Io)
        );
        assert_eq!(inode.read_at_async(&mut out, 0).await?, 4096);
        assert_eq!(out, page);
        round.write_async(0, alloc::vec![0x44; 4096]).await?;
        // Check before a read can repopulate the slot. The timestamp
        // publication and its commit must preserve the initialized run.
        assert!(inode.identity.can_dirty(0, 4096)?);
        inode.sync_async(false).await?;
        assert!(inode.identity.can_dirty(0, 4096)?);
        inode.read_at_async(&mut out, 0).await?;
        assert_eq!(out, [0x44; 4096]);

        self.1.armed.store(true, Ordering::Release);
        let mut write = round.write_async(8192, alloc::vec![0x55; 4096]);
        poll_fn(|cx| {
            self.1.ready.register(cx.waker());
            if self.1.blocked.load(Ordering::Acquire) {
                return Poll::Ready(());
            }
            assert!(write.as_mut().poll(cx).is_pending());
            Poll::Pending
        })
        .await;
        // Dirtying a known initialized page can finish while the old
        // snapshot is on the device. A queued truncate must fence it again.
        let mut dirty = inode.reserve_cached_write_async(0, 4096);
        let admitted = poll_fn(|cx| Poll::Ready(dirty.as_mut().poll(cx))).await;
        drop(dirty);
        drop(write);
        drop(round);
        let mut shrink = inode.set_len_async(8193);
        let mut later = inode.reserve_cached_write_async(0, 4096);
        let fenced = poll_fn(|cx| {
            let waiting = shrink.as_mut().poll(cx).is_pending();
            Poll::Ready(waiting && later.as_mut().poll(cx).is_pending())
        })
        .await;
        drop(later);
        self.1.resume.notify();
        assert!(matches!(admitted, Poll::Ready(Ok(None))));
        assert!(fenced);
        shrink.await?;
        self.1.blocked.store(false, Ordering::Release);
        inode.sync_async(true).await?;
        assert_eq!(inode.len_async().await?, 8193);
        assert_eq!(inode.read_at_async(&mut out, 8192).await?, 1);
        assert_eq!(out[0], 0x55);
        assert_eq!(inode.read_at_async(&mut out, 4096).await?, 4096);
        assert_eq!(out, page);
        inode.operate_range(4096, 4096, FileRangeOperation::PunchHole)?;
        // Try the pre-punch mapping before any read can replace it.
        let missing = inode.reserve_cached_write_async(4096, 8192).await?;
        assert!(missing.is_some());
        drop(missing);
        inode.identity.reservations.drain(false).await;
        assert_eq!(inode.read_at_async(&mut out, 4096).await?, 4096);
        assert_eq!(out, [0; 4096]);
        fs.flush_async().await?;
        self.check_fragmented_writeback(fs, &inode).await
    }

    async fn check_fragmented_writeback(&self, fs: &Filesystem, inode: &Inode) -> VfsResult<()> {
        use axfs_ng_vfs::RegularFileOps;
        inode.set_len_async(0).await?;
        for block in [0, 2, 1] {
            assert_eq!(inode.write_at_async(&[0; 4096], block * 4096).await?, 4096);
        }
        fs.flush_async().await?;
        let ino = inode.number();
        let Output::Mapping(run) = inode
            .fs()
            .run_async(Operation::Map {
                intent: ::kext4::MapIntent::Data,
                ino,
                logical: 0,
            })
            .await?
        else {
            panic!("expected an initialized mapping");
        };
        assert!(run.mapped_blocks(0, 3).unwrap().ranges().len() > 1);
        let mut data = alloc::vec![0x31; 3 * 4096];
        data[4096..8192].fill(0x42);
        data[8192..].fill(0x53);
        let mut round = inode.begin_writeback().unwrap();
        self.1.fail_next.store(true, Ordering::Release);
        assert_eq!(round.write_async(0, data.clone()).await, Err(VfsError::Io));
        round.write_async(0, data.clone()).await?;
        drop(round);
        fs.flush_async().await?;

        let lba = 8 + run.mapped_blocks(0, 1).unwrap().ranges()[0].start * 8;
        // A contiguous page, a fragmented mapping, and a transaction read.
        for len in [4096, data.len(), 1] {
            self.check_cancelled_read(inode, lba, len).await?;
        }

        // Read through an independent engine request as well as the cached
        // mapping. Mirrored mistakes in segment order must not pass.
        let mut bytes = alloc::vec![0; data.len()];
        assert_eq!(inode.read_at_async(&mut bytes, 0).await?, data.len());
        assert_eq!(bytes, data);
        let read = Operation::Read {
            ino,
            offset: 0,
            len: data.len(),
        };
        assert_eq!(inode.fs().run_async(read).await?, Output::Data(data));
        Ok(())
    }

    async fn check_cancelled_read(&self, inode: &Inode, lba: u64, len: usize) -> VfsResult<()> {
        use axfs_ng_vfs::RegularFileOps;

        self.1.blocked.store(false, Ordering::Release);
        self.1.read_lba.store(lba, Ordering::Release);
        let mut buf = alloc::vec![0; len];
        let mut read = inode.read_at_async(&mut buf, 0);
        poll_fn(|cx| {
            self.1.ready.register(cx.waker());
            if self.1.blocked.load(Ordering::Acquire) {
                return Poll::Ready(());
            }
            assert!(read.as_mut().poll(cx).is_pending());
            Poll::Pending
        })
        .await;
        drop(read);
        // Test the layout admission directly. A truncate could also block
        // behind the image worker even after releasing the block too soon.
        let mut exclusive = Box::pin(inode.identity.writes.exclusive());
        let fenced = poll_fn(|cx| Poll::Ready(exclusive.as_mut().poll(cx).is_pending())).await;
        self.1.resume.notify();
        assert!(fenced);
        drop(exclusive.await?);
        self.1.blocked.store(false, Ordering::Release);
        Ok(())
    }

    // Stop at the first write, when the caller can no longer roll back.
    // Dropping its Future must leave a live commit and a recoverable name.
    fn cancel_publishing_unlink(&self, fs: &Filesystem, context: &FsContext) {
        let path = "/work/cancelled";
        context.write(path, b"orphan").unwrap();
        wait(context.remove_file_async(path, &AllowAllPolicy)).unwrap();
        let mut sync = Box::pin(fs.flush_async());
        self.1.armed.store(true, Ordering::Release);
        wait(poll_fn(|cx| {
            self.1.ready.register(cx.waker());
            if self.1.blocked.load(Ordering::Acquire) {
                return Poll::Ready(Ok(()));
            }
            assert!(sync.as_mut().poll(cx).is_pending());
            Poll::Pending
        }))
        .unwrap();
        drop(sync);
        self.1.resume.notify();
        wait(fs.flush_async()).unwrap();
        assert!(matches!(
            wait(context.resolve_async(path)),
            Err(VfsError::NotFound)
        ));
    }

    fn check_clean_mount(&self) {
        let counts = || {
            (
                self.1.writes.load(Ordering::Acquire),
                self.1.flushes.load(Ordering::Acquire),
            )
        };
        let before = counts();
        let device = Partition(File::open(&self.0).unwrap(), self.1.clone());
        let region = BlockRegion::new(8, device.num_blocks() - 8);
        let volume = Arc::new(Volume::new(Box::new(device), region).unwrap());
        let ready = wait(ReadyVolume::open(volume, MountMode::CleanReadOnly)).unwrap();
        let fs = ready
            .publish(
                ax_fs_ng::filesystem_domain(),
                ax_fs_ng::block_filesystem::page_cache_host(),
                None,
            )
            .unwrap();
        assert!(fs.is_readonly());
        assert!(fs.root_dir().metadata().is_ok());
        fs.shutdown().unwrap();
        drop(fs);
        assert!(!self.1.released.wait_timeout(Duration::from_secs(10)));
        assert_eq!(counts(), before);
    }

    fn mount(&self) -> (Filesystem, FsContext) {
        let file = File::options()
            .read(true)
            .write(true)
            .open(&self.0)
            .unwrap();
        let device = Partition(file, self.1.clone());
        let region = BlockRegion::new(8, device.num_blocks() - 8);
        let fs = crate::ext4::mount_test_volume(Box::new(device), region, false, None).unwrap();
        let context = FsContext::new(Mountpoint::new_root(&fs).root_location()).unwrap();
        (fs, context)
    }
}

impl Drop for Image {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

struct Partition(File, Arc<IoGate>);

impl Drop for Partition {
    fn drop(&mut self) {
        self.1.released.notify();
    }
}

impl BlockDevice for Partition {
    fn name(&self) -> &str {
        "kext4-offset"
    }
    fn block_size(&self) -> usize {
        512
    }
    fn num_blocks(&self) -> u64 {
        8 + (32 << 20) / 512
    }
    fn read_block(&mut self, lba: u64, out: &mut [u8]) -> BlockResult {
        if self
            .1
            .read_lba
            .compare_exchange(lba, u64::MAX, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.1.pause();
        }
        self.0
            .read_exact_at(out, (lba - 8) * 512)
            .map_err(|_| BlockError::Io)
    }
    fn write_block(&mut self, lba: u64, data: &[u8]) -> BlockResult {
        self.1.writes.fetch_add(1, Ordering::Release);
        if self.1.fail_next.swap(false, Ordering::AcqRel) {
            return Err(BlockError::Io);
        }
        if self.1.armed.swap(false, Ordering::AcqRel) {
            self.1.pause();
        }
        self.0
            .write_all_at(data, (lba - 8) * 512)
            .map_err(|_| BlockError::Io)
    }
    fn flush(&mut self) -> BlockResult {
        self.0.sync_all().map_err(|_| BlockError::Io)?;
        self.1.flushes.fetch_add(1, Ordering::Release);
        Ok(())
    }
}

#[test]
fn device_runs_preserve_boundaries_and_completion_ids() {
    use ::kext4::io::{IoId, IoOperation::*, IoRequest};
    let batch = [
        Read {
            block: 3,
            bytes: 512,
        },
        Read {
            block: 4,
            bytes: 512,
        },
        Read {
            block: 6,
            bytes: 512,
        },
        Flush,
        Write {
            block: 7,
            data: alloc::vec![1; 512],
        },
        Write {
            block: 8,
            data: alloc::vec![2; 512],
        },
    ]
    .into_iter()
    .enumerate()
    .map(|(sequence, operation)| IoRequest {
        id: IoId {
            ticket: 2,
            sequence: sequence as u64,
        },
        operation,
    });
    let mut runs = device::coalesce(batch, 512).into_iter();
    let mut bytes = alloc::vec![0; 1024];
    bytes[512..].fill(1);
    let reads = runs.next().unwrap().complete(Ok(bytes));
    assert_eq!(reads.len(), 2);
    for (offset, done) in reads.into_iter().enumerate() {
        assert_eq!(done.id.sequence, offset as u64);
        assert_eq!(done.result.unwrap(), alloc::vec![offset as u8; 512]);
    }
    assert!(!runs.next().unwrap().is_flush());
    assert!(runs.next().unwrap().is_flush());
    let writes = runs.next().unwrap().complete(Err(VfsError::Io));
    assert_eq!(writes.len(), 2);
    assert!(
        writes
            .iter()
            .all(|done| matches!(done.result, Err(Error::Io)))
    );
    assert!(runs.next().is_none());
}

#[test]
fn shrink_fence_orders_aliases_and_cancelled_waiters_leave() {
    use core::task::{Context, Waker};
    let writes = lifecycle::Lifecycle::new();
    let mut cx = Context::from_waker(Waker::noop());
    let first = writes.enter().unwrap();
    assert!(writes.can_sample().unwrap());
    let mut shrink = Box::pin(writes.exclusive());
    assert!(shrink.as_mut().poll(&mut cx).is_pending());
    assert!(!writes.can_sample().unwrap());
    let mut alias = Box::pin(writes.shared());
    assert!(alias.as_mut().poll(&mut cx).is_pending());
    drop(first);
    let Poll::Ready(Ok(held)) = shrink.as_mut().poll(&mut cx) else {
        panic!("shrink blocked");
    };
    assert!(alias.as_mut().poll(&mut cx).is_pending());
    assert!(!writes.can_sample().unwrap());
    drop(held);
    assert!(writes.can_sample().unwrap());
    assert!(alias.as_mut().poll(&mut cx).is_ready());
    let reader = writes.enter().unwrap();
    let mut cancelled = Box::pin(writes.exclusive());
    assert!(cancelled.as_mut().poll(&mut cx).is_pending());
    drop(cancelled);
    assert!(Box::pin(writes.shared()).as_mut().poll(&mut cx).is_ready());
    assert!(writes.can_sample().unwrap());
    drop(reader);
    assert!(
        Box::pin(writes.drain(true))
            .as_mut()
            .poll(&mut cx)
            .is_ready()
    );
    assert_eq!(writes.can_sample(), Err(VfsError::BadState));
}

#[test]
fn drain_stops_at_its_snapshot_while_the_next_writer_keeps_priority() {
    use core::task::{Context, Waker};
    let writes = lifecycle::Lifecycle::new();
    let mut cx = Context::from_waker(Waker::noop());
    let first = writes.enter().unwrap();
    let mut cancelled = Box::pin(writes.exclusive());
    assert!(cancelled.as_mut().poll(&mut cx).is_pending());
    let mut drain = Box::pin(writes.drain(false));
    assert!(drain.as_mut().poll(&mut cx).is_pending());

    let mut next = Box::pin(writes.exclusive());
    assert!(next.as_mut().poll(&mut cx).is_pending());
    drop(cancelled);
    let mut reader = Box::pin(writes.shared());
    assert!(reader.as_mut().poll(&mut cx).is_pending());
    assert!(drain.as_mut().poll(&mut cx).is_pending());
    drop(first);
    assert!(drain.as_mut().poll(&mut cx).is_ready());
    let Poll::Ready(Ok(writer)) = next.as_mut().poll(&mut cx) else {
        panic!("later reader blocked the queued writer");
    };
    assert!(reader.as_mut().poll(&mut cx).is_pending());
    drop(writer);
    assert!(matches!(reader.as_mut().poll(&mut cx), Poll::Ready(Ok(_))));
}

#[test]
fn shutdown_excludes_new_cache_writes_before_the_last_flush() {
    use core::task::{Context, Waker};
    let mut cx = Context::from_waker(Waker::noop());
    let writes = lifecycle::CachedWrites::default();
    writes.acquire().unwrap();
    let mut drain = Box::pin(writes.close());
    assert!(drain.as_mut().poll(&mut cx).is_pending());
    assert!(writes.acquire().is_err());
    writes.release();
    assert!(matches!(drain.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
    assert!(writes.acquire().is_err());
}
