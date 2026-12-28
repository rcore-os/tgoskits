//! Real ext4 image with a nonzero partition offset and mixed sync/async users.

use core::{future::poll_fn, task::Poll, time::Duration};
use std::{fs::File, os::unix::fs::FileExt, path::PathBuf, process::Command};

use atomic_waker::AtomicWaker;
use ax_block::{BlockError, BlockResult};
use ax_fs_ng::{FsContext, file::OpenOptions};
use axfs_ng_vfs::{AllowAllPolicy, Mountpoint, NodePermission};

use super::*;

#[test]
fn journaled_mount_open_unlink_and_reopen() {
    ax_block::os::task::install_test_runtime_ops();
    ax_fs_ng::os::memory::test_support::with_test_page_provider(true, |_| {
        crate::ext4::test_register_ext4();
        let image = Image::new();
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
            context.write_async("/work/value", b"old").await?;
            let open = OpenOptions::new()
                .read(true)
                .write(true)
                .open_async(&context, "/work/value")
                .await?
                .into_file()?;
            assert_eq!(open.append_async(b"-data").await?, (5, 8));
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
            context.write_async("/work/value", b"new").await?;
            Ok(())
        })
        .unwrap();
        assert_eq!(context.read("/work/value").unwrap(), b"new");
        image.cancel_publishing_unlink(&context);
        drop(context);
        fs.shutdown().unwrap();
        drop(fs);
        let (fs, context) = image.mount();
        assert_eq!(context.read("/work/value").unwrap(), b"new");
        assert!(matches!(
            context.resolve("/work/kept"),
            Err(VfsError::NotFound)
        ));
        drop(context);
        fs.shutdown().unwrap();
        drop(fs);
        assert!(
            Command::new("e2fsck")
                .arg("-fn")
                .arg(&image.0)
                .status()
                .unwrap()
                .success()
        );
    });
}

struct Image(PathBuf, Arc<WriteGate>);

struct WriteGate {
    armed: AtomicBool,
    blocked: AtomicBool,
    ready: AtomicWaker,
    resume: Arc<dyn ax_block::os::BlockNotification>,
}

impl WriteGate {
    fn before_write(&self) {
        if self.armed.swap(false, Ordering::AcqRel) {
            self.blocked.store(true, Ordering::Release);
            self.ready.wake();
            assert!(!self.resume.wait_timeout(Duration::from_secs(10)));
        }
    }
}

impl Image {
    fn new() -> Self {
        let path = std::env::temp_dir().join(std::format!("axfs-kext4-{}.img", std::process::id()));
        let file = File::create_new(&path).unwrap();
        let gate = WriteGate {
            armed: AtomicBool::new(false),
            blocked: AtomicBool::new(false),
            ready: AtomicWaker::new(),
            resume: ax_block::os::runtime_ops().unwrap().notification(),
        };
        let image = Self(path, Arc::new(gate));
        file.set_len(32 << 20).unwrap();
        assert!(
            Command::new("mke2fs")
                .args([
                    "-q",
                    "-F",
                    "-t",
                    "ext4",
                    "-b",
                    "4096",
                    "-O",
                    "extent,64bit,metadata_csum"
                ])
                .arg(&image.0)
                .status()
                .unwrap()
                .success()
        );
        image
    }

    // Stop at the first write, when the caller can no longer roll back.
    // Dropping its Future must leave a live commit and a recoverable name.
    fn cancel_publishing_unlink(&self, context: &FsContext) {
        let path = "/work/cancelled";
        context.write(path, b"orphan").unwrap();
        let mut unlink = Box::pin(context.remove_file_async(path, &AllowAllPolicy));
        self.1.armed.store(true, Ordering::Release);
        wait(poll_fn(|cx| {
            self.1.ready.register(cx.waker());
            if self.1.blocked.load(Ordering::Acquire) {
                return Poll::Ready(Ok(()));
            }
            assert!(unlink.as_mut().poll(cx).is_pending());
            Poll::Pending
        }))
        .unwrap();
        drop(unlink);
        self.1.resume.notify();
        assert!(matches!(
            wait(context.resolve_async(path)),
            Err(VfsError::NotFound)
        ));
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

struct Partition(File, Arc<WriteGate>);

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
        self.0
            .read_exact_at(out, (lba - 8) * 512)
            .map_err(|_| BlockError::Io)
    }
    fn write_block(&mut self, lba: u64, data: &[u8]) -> BlockResult {
        self.1.before_write();
        self.0
            .write_all_at(data, (lba - 8) * 512)
            .map_err(|_| BlockError::Io)
    }
    fn flush(&mut self) -> BlockResult {
        self.0.sync_all().map_err(|_| BlockError::Io)
    }
}
