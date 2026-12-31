//! An accepted native read can outlive the future borrowing the caller's buffer.

use core::{future::poll_fn, task::Poll};
use std::sync::Mutex;

use ax_block::{AsyncBlockIo, BlockFuture, IoHold};
use axfs_ng_vfs::{NodeOps, RegularFileOps};

use super::*;

#[test]
fn cancelled_native_read_holds_layout_until_device_retirement() {
    ax_block::os::task::install_test_runtime_ops();
    ax_fs_ng::os::memory::test_support::with_test_page_provider(true, |_| {
        crate::ext4::test_register_ext4();
        let queue = Arc::new(Queue::formatted());
        let device = Disk(queue.clone());
        let region = BlockRegion::from_num_blocks(device.num_blocks());
        let fs = crate::ext4::mount_test_volume(Box::new(device), region, false, None).unwrap();
        let context = FsContext::new(Mountpoint::new_root(&fs).root_location()).unwrap();
        wait(async {
            context.write_async("/data", &[0x23; 4096]).await?;
            fs.flush_async().await?;
            let path = context.resolve_async("/data").await?;
            let inode = path.entry().downcast::<Inode>()?;
            let mut page = [0; 4096];
            assert_eq!(inode.read_at_async(&mut page, 0).await?, page.len());
            assert_eq!(page, [0x23; 4096]);

            // The mapping is resident. Hold the data request after submission.
            queue.arm.store(true, Ordering::Release);
            let mut read = inode.read_at_async(&mut page, 0);
            poll_fn(|cx| {
                assert!(read.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            assert!(!queue.arm.load(Ordering::Acquire));
            drop(read);
            let mut truncate = Box::pin(inode.identity.writes.exclusive());
            let fenced = poll_fn(|cx| Poll::Ready(truncate.as_mut().poll(cx).is_pending())).await;
            drop(queue.accepted.lock().unwrap().take());
            assert!(
                fenced,
                "cancelled read released its block before device completion"
            );
            drop(truncate.await?);
            inode.set_len_async(0).await?;
            assert_eq!(inode.len_async().await?, 0);
            Ok(())
        })
        .unwrap();
        drop(context);
        fs.shutdown().unwrap();
    });
}

struct Disk(Arc<Queue>);

impl BlockDevice for Disk {
    fn name(&self) -> &str {
        "kext4-native"
    }
    fn block_size(&self) -> usize {
        512
    }
    fn num_blocks(&self) -> u64 {
        self.0.bytes.lock().unwrap().len() as u64 / 512
    }
    fn async_io(&self) -> Option<Arc<dyn AsyncBlockIo>> {
        Some(self.0.clone())
    }
    fn read_block(&mut self, _: u64, _: &mut [u8]) -> BlockResult {
        Err(BlockError::Unsupported)
    }
    fn write_block(&mut self, _: u64, _: &[u8]) -> BlockResult {
        Err(BlockError::Unsupported)
    }
    fn flush(&mut self) -> BlockResult {
        Ok(())
    }
}

struct Queue {
    bytes: Mutex<alloc::vec::Vec<u8>>,
    arm: AtomicBool,
    accepted: Mutex<Option<IoHold>>,
}

impl Queue {
    fn formatted() -> Self {
        let bytes = formatted_bytes(8 << 20);
        Self {
            bytes: Mutex::new(bytes),
            arm: AtomicBool::new(false),
            accepted: Mutex::new(None),
        }
    }
}

impl AsyncBlockIo for Queue {
    fn read_retained<'a>(
        &'a self,
        lba: u64,
        out: &'a mut [u8],
        hold: Option<IoHold>,
    ) -> BlockFuture<'a> {
        Box::pin(async move {
            if self.arm.swap(false, Ordering::AcqRel) {
                *self.accepted.lock().unwrap() = hold;
                return core::future::pending().await;
            }
            out.copy_from_slice(&self.bytes.lock().unwrap()[lba as usize * 512..][..out.len()]);
            Ok(())
        })
    }

    fn write<'a>(&'a self, lba: u64, data: &'a [u8]) -> BlockFuture<'a> {
        Box::pin(async move {
            self.bytes.lock().unwrap()[lba as usize * 512..][..data.len()].copy_from_slice(data);
            Ok(())
        })
    }

    fn flush(&self) -> BlockFuture<'_> {
        Box::pin(async { Ok(()) })
    }
}
