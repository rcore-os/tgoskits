//! A reap holds a bounded amount of memory, however many extents the file has.
//!
//! Each test fills a file with unwritten extents, one block apart so that no
//! two merge, unlinks it, and measures the most heap held at once while
//! `reap_unlinked_inode` runs, past what the mount held before the call. This
//! binary's allocator counts live bytes and keeps their peak.
//!
//! A reap of many extents commits several transactions, and the peak also
//! holds the block images of committed transactions that the journal keeps
//! until a checkpoint. The size of the log bounds those, whatever the file,
//! so the test compares two files rather than checking a fixed figure.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::RefCell,
    rc::Rc,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use rsext4::*;

struct Counting;

static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
static PEAK_BYTES: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call is forwarded to `System` with the same arguments; the
// counters only record sizes.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let live = LIVE_BYTES.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
        PEAK_BYTES.fetch_max(live, Ordering::Relaxed);
        // SAFETY: forwarded from this function's own contract.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        LIVE_BYTES.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: forwarded from this function's own contract.
        unsafe { System.dealloc(pointer, layout) }
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

/// The counters are global, so the tests here run one at a time.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

const SECTOR: usize = 512;
const BLOCK: u64 = 4096;
const DISK_BYTES: usize = 128 << 20;

#[derive(Clone)]
struct Disk(Rc<RefCell<Vec<u8>>>);

impl BlockIo for Disk {
    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(SECTOR as u32, (self.0.borrow().len() / SECTOR) as u64)
    }

    fn capabilities(&self) -> DeviceCapabilities {
        DeviceCapabilities {
            flush: true,
            ..Default::default()
        }
    }

    fn read(&mut self, bytes: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.raw() as usize * SECTOR;
        bytes.copy_from_slice(&self.0.borrow()[start..start + bytes.len()]);
        Ok(())
    }

    fn write(&mut self, bytes: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.raw() as usize * SECTOR;
        self.0.borrow_mut()[start..start + bytes.len()].copy_from_slice(bytes);
        Ok(())
    }

    fn flush(&mut self) -> Ext4Result<()> {
        Ok(())
    }
}

struct TestClock;

impl Clock for TestClock {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        Ok(Ext4Timestamp::new(1_700_000_000, 0))
    }
}

/// The most heap that reaping a file of `extents` unwritten extents holds at
/// once, past what the mount held before.
fn reap_peak_bytes(extents: u64) -> usize {
    let disk = Disk(Rc::new(RefCell::new(vec![0; DISK_BYTES])));
    let disk = format(disk, TestClock, MkfsOptions::default()).unwrap();
    let mut filesystem = Ext4::mount(
        disk,
        MountServices::new(TestClock, (), NoopObserver),
        MountOptions::read_write(),
    )
    .unwrap();
    let free_before = filesystem.statfs().free_blocks;
    let root = filesystem.root_inode();
    let name = FileName::new(b"file").unwrap();
    let number = filesystem
        .create_regular_file(
            MutationContext::new(0, 0, 0, 0),
            root,
            name,
            FilePermissions::new(0o600).unwrap(),
        )
        .unwrap()
        .number;
    for extent in 0..extents {
        filesystem
            .preallocate_inode(
                number,
                2 * extent * BLOCK,
                BLOCK,
                PreallocationOptions::KEEP_SIZE,
            )
            .unwrap();
    }
    assert!(filesystem.unlink(root, name).unwrap().requires_reap());
    filesystem.sync().unwrap();

    let before = LIVE_BYTES.load(Ordering::Relaxed);
    PEAK_BYTES.store(before, Ordering::Relaxed);
    filesystem.reap_unlinked_inode(number).unwrap();
    let peak = PEAK_BYTES.load(Ordering::Relaxed) - before;

    assert_eq!(filesystem.statfs().free_blocks, free_before);
    filesystem.unmount().unwrap();
    peak
}

/// A run is 16 bytes, so a plan of every extent of the larger file would
/// hold 16 bytes for each of its 6000 extents more than the smaller one,
/// some 94 KiB, before counting the copy of the extents that a walk of the
/// whole tree gathers.
#[test]
fn the_heap_a_reap_holds_does_not_grow_with_the_extents_of_the_file() {
    let _guard = ONE_AT_A_TIME.lock().unwrap();
    let small = reap_peak_bytes(2000);
    let large = reap_peak_bytes(8000);
    assert!(
        large <= small + (16 << 10),
        "{large} bytes for 8000 extents, {small} for 2000"
    );
}
