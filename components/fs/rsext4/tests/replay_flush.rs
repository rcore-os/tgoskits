//! The blocks that a mount replays must be durable at their home locations
//! before the journal superblock stops describing them.

use std::{cell::RefCell, rc::Rc};

use rsext4::*;

const DEVICE_BYTES: usize = 64 * 1024 * 1024;
const NAMES: [&[u8]; 3] = [b"first", b"second", b"third"];

struct Storage {
    /// What the mounted filesystem reads.
    bytes: Vec<u8>,
    /// What is certain to survive a power loss.
    durable: Vec<u8>,
    /// The medium after a power loss that kept only one cached write: the
    /// journal superblock that records an empty log.
    cut: Option<Vec<u8>>,
}

/// A device with a volatile write cache and without FUA. Between two flushes
/// it may write its cached blocks to the medium in any order.
#[derive(Clone)]
struct CachedDevice(Rc<RefCell<Storage>>);

impl CachedDevice {
    fn new(bytes: Vec<u8>) -> Self {
        Self(Rc::new(RefCell::new(Storage {
            durable: bytes.clone(),
            bytes,
            cut: None,
        })))
    }
}

/// Whether the block is a journal superblock with `s_start` 0.
fn records_empty_log(block: &[u8]) -> bool {
    let be32 = |at: usize| u32::from_be_bytes(block[at..at + 4].try_into().unwrap());
    be32(0) == 0xC03B_3998 && matches!(be32(4), 3 | 4) && be32(28) == 0
}

impl BlockIo for CachedDevice {
    fn read(&mut self, output: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * BLOCK_SIZE;
        output.copy_from_slice(&self.0.borrow().bytes[start..start + output.len()]);
        Ok(())
    }

    fn write(&mut self, input: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let mut storage = self.0.borrow_mut();
        let start = sector.as_usize()? * BLOCK_SIZE;
        if storage.cut.is_none() && records_empty_log(input) {
            let mut medium = storage.durable.clone();
            medium[start..start + input.len()].copy_from_slice(input);
            storage.cut = Some(medium);
        }
        storage.bytes[start..start + input.len()].copy_from_slice(input);
        Ok(())
    }

    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(BLOCK_SIZE as u32, (DEVICE_BYTES / BLOCK_SIZE) as u64)
    }

    fn capabilities(&self) -> DeviceCapabilities {
        DeviceCapabilities {
            flush: true,
            ..Default::default()
        }
    }

    fn flush(&mut self) -> Ext4Result<()> {
        let mut storage = self.0.borrow_mut();
        storage.durable = storage.bytes.clone();
        Ok(())
    }
}

struct FixedClock;

impl Clock for FixedClock {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        Ok(Ext4Timestamp::new(1_700_000_000, 0))
    }
}

impl Clock for CachedDevice {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        FixedClock.now()
    }
}

type Mounted = Ext4<CachedDevice, MountedServices<(), NoopObserver>>;

fn mount(device: &CachedDevice) -> Ext4Result<Mounted> {
    let services = MountServices::new(FixedClock, (), NoopObserver);
    Ext4::mount(device.clone(), services, MountOptions::read_write())
}

#[test]
fn a_second_power_loss_during_replay_keeps_committed_files() {
    let device = CachedDevice::new(vec![0; DEVICE_BYTES]);
    mkfs(&mut Jbd2Dev::initial_jbd2dev(0, device.clone(), true)).unwrap();

    let mut filesystem = mount(&device).unwrap();
    for name in NAMES {
        filesystem
            .create_regular_file(
                MutationContext::new(0, 0, 0, 0),
                filesystem.root_inode(),
                FileName::new(name).unwrap(),
                FilePermissions::new(0o644).unwrap(),
            )
            .unwrap();
        filesystem.sync().unwrap();
    }

    // The first power loss. The files are committed, only the log holds them.
    let crashed = CachedDevice::new(device.0.borrow().durable.clone());
    drop(mount(&crashed).unwrap());

    // The second one, while that mount was emptying the log.
    let medium = crashed.0.borrow_mut().cut.take();
    let medium = medium.expect("the mount must replay the log and empty it");
    let mut filesystem = mount(&CachedDevice::new(medium))
        .expect("the volume must mount after a power loss during replay");
    for name in NAMES {
        let root = filesystem.root_inode();
        let file = filesystem.lookup_child_number(root, FileName::new(name).unwrap());
        assert!(
            matches!(file, Ok(Some(_))),
            "a committed file is lost: {} {file:?}",
            String::from_utf8_lossy(name)
        );
    }
}
