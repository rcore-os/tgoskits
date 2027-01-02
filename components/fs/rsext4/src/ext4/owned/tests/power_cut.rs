//! Records the writes a device receives, and mounts what a power loss between
//! them can leave.

use core::cell::{Cell, RefCell};

use super::*;
use crate::bmalloc::AbsoluteBN;

const BLOCK: u64 = 4096;

struct DeviceWrite {
    sector: u64,
    bytes: Vec<u8>,
    /// How many device flushes completed before this write.
    flushes: usize,
}

impl DeviceWrite {
    fn apply(&self, image: &mut [u8]) {
        let start = self.sector as usize * 512;
        image[start..start + self.bytes.len()].copy_from_slice(&self.bytes);
    }
}

std::thread_local! {
    static WRITES: RefCell<Option<Vec<DeviceWrite>>> = const { RefCell::new(None) };
    static FLUSHES: Cell<usize> = const { Cell::new(0) };
}

/// Counts the device flushes that separate the recorded writes.
pub(super) fn record_flush() {
    FLUSHES.set(FLUSHES.get() + 1);
}

/// Keeps the bytes of every device write while a test records them.
pub(super) fn record_write(sector: SectorId, buffer: &[u8]) {
    WRITES.with_borrow_mut(|writes| {
        if let Some(writes) = writes {
            writes.push(DeviceWrite {
                sector: sector.raw(),
                bytes: buffer.to_vec(),
                flushes: FLUSHES.get(),
            });
        }
    });
}

/// Runs `operation` and returns the first sector of each device write it made.
pub(super) fn written_sectors(operation: impl FnOnce()) -> Vec<u64> {
    WRITES.set(Some(Vec::new()));
    operation();
    let writes = WRITES.take().unwrap();
    writes.iter().map(|write| write.sector).collect()
}

/// Runs `operation` and mounts what a power loss at each of its device writes
/// can leave: every write so far, as on a disk that writes through, and those
/// writes without any one that no flush covers yet, as on a disk with a
/// volatile cache. Returns how many writes there were.
pub(super) fn cut_at_every_write(
    mount: &mut TestMount,
    operation: impl FnOnce(&mut TestMount),
    mut check: impl FnMut(&mut TestMount),
) -> usize {
    let mut durable = device_image(mount);
    WRITES.set(Some(Vec::new()));
    operation(mount);
    let writes = WRITES.take().unwrap();

    check(&mut mount_image(durable.clone()));
    let mut flushed = 0;
    for (last, write) in writes.iter().enumerate() {
        while writes[flushed].flushes < write.flushes {
            writes[flushed].apply(&mut durable);
            flushed += 1;
        }
        // Skipping `last` itself would repeat an earlier cut, so that index
        // stands for the cut that lost nothing.
        for lost in flushed..=last {
            let mut image = durable.clone();
            for (index, unflushed) in writes[flushed..=last].iter().enumerate() {
                if flushed + index != lost || lost == last {
                    unflushed.apply(&mut image);
                }
            }
            check(&mut mount_image(image));
        }
    }
    writes.len()
}

/// The bytes the device holds.
pub(super) fn device_image(mount: &mut TestMount) -> Vec<u8> {
    let blocks = mount.device.total_blocks();
    let mut image = alloc::vec![0; (blocks * BLOCK) as usize];
    mount
        .device
        .read_blocks_uncached(&mut image, AbsoluteBN::new(0), blocks as u32)
        .unwrap();
    image
}

pub(super) fn mount_image(image: Vec<u8>) -> TestMount {
    Ext4::mount(
        MemoryDevice {
            bytes: Arc::new(Mutex::new(image)),
        },
        MountServices::new(TestClock, (), NoopObserver),
        MountOptions::read_write(),
    )
    .unwrap()
}
