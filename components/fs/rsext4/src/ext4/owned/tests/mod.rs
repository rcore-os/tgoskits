//! Mounted-core fixtures shared by transactional boundary regressions.

use alloc::sync::Arc;
use core::ops::Range;
use std::sync::Mutex;

use super::*;
use crate::{DeviceCapabilities, DeviceGeometry, ForkBlockIo, NoopObserver, SectorId};

mod data_before_extent;
mod directory_read;
mod index_split;
mod inode_load;
#[cfg(feature = "USE_MULTILEVEL_CACHE")]
mod inode_writeback;
mod metadata;
mod namespace;
mod pending_shrink;
mod power_cut;
mod read;
mod split_faults;
mod split_power_loss;
mod write;

type TestMount = Ext4<MemoryDevice, MountedServices<(), NoopObserver>>;

const DEVICE_BYTES: usize = 24 * 1024 * 1024;

fn formatted_device() -> MemoryDevice {
    formatted_device_of(DEVICE_BYTES)
}

fn formatted_device_of(bytes: usize) -> MemoryDevice {
    let device = MemoryDevice {
        bytes: Arc::new(Mutex::new(alloc::vec![0; bytes])),
    };
    format(device, TestClock, MkfsOptions::default()).unwrap()
}

fn mounted_filesystem() -> TestMount {
    mounted_filesystem_of(DEVICE_BYTES)
}

fn mounted_filesystem_of(bytes: usize) -> TestMount {
    Ext4::mount(
        formatted_device_of(bytes),
        MountServices::new(TestClock, (), NoopObserver),
        MountOptions::read_write(),
    )
    .unwrap()
}

fn create_file(mount: &mut TestMount) -> InodeNumber {
    mount
        .create_regular_file(
            MutationContext::new(0, 0, 0, 0),
            mount.root_inode(),
            FileName::new(b"input").unwrap(),
            FilePermissions::new(0o600).unwrap(),
        )
        .unwrap()
        .number
}

#[derive(Clone)]
struct MemoryDevice {
    bytes: Arc<Mutex<Vec<u8>>>,
}

impl MemoryDevice {
    fn transfer_range(sector: SectorId, count: u32, bytes: usize) -> Ext4Result<Range<usize>> {
        let start = sector
            .as_usize()?
            .checked_mul(512)
            .ok_or_else(Ext4Error::overflow)?;
        let length = (count as usize)
            .checked_mul(512)
            .ok_or_else(Ext4Error::overflow)?;
        if length != bytes {
            return Err(Ext4Error::invalid_input());
        }
        let end = start.checked_add(length).ok_or_else(Ext4Error::overflow)?;
        Ok(start..end)
    }
}

impl BlockIo for MemoryDevice {
    fn read(&mut self, buffer: &mut [u8], sector: SectorId, count: u32) -> Ext4Result<()> {
        read::observe_read()?;
        write::observe_read()?;
        directory_read::observe_read()?;
        inode_load::observe_read()?;
        #[cfg(feature = "USE_MULTILEVEL_CACHE")]
        inode_writeback::observe_read()?;
        let range = Self::transfer_range(sector, count, buffer.len())?;
        let bytes = self.bytes.lock().unwrap();
        buffer.copy_from_slice(bytes.get(range).ok_or_else(Ext4Error::invalid_input)?);
        Ok(())
    }

    fn write(&mut self, buffer: &[u8], sector: SectorId, count: u32) -> Ext4Result<()> {
        namespace::observe_write(false)?;
        write::observe_write(buffer.len())?;
        pending_shrink::observe_write(sector, count)?;
        let range = Self::transfer_range(sector, count, buffer.len())?;
        self.bytes
            .lock()
            .unwrap()
            .get_mut(range)
            .ok_or_else(Ext4Error::invalid_input)?
            .copy_from_slice(buffer);
        power_cut::record_write(sector, buffer);
        namespace::observe_write(true)
    }

    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(512, self.bytes.lock().unwrap().len() as u64 / 512)
    }

    fn capabilities(&self) -> DeviceCapabilities {
        DeviceCapabilities {
            flush: true,
            barrier: true,
            ..Default::default()
        }
    }

    fn flush(&mut self) -> Ext4Result<()> {
        namespace::observe_flush()?;
        power_cut::record_flush();
        Ok(())
    }

    fn barrier(&mut self) -> Ext4Result<()> {
        namespace::observe_flush()
    }
}

impl ForkBlockIo for MemoryDevice {
    fn fork_io(&self) -> Ext4Result<Self> {
        directory_read::check_fork()?;
        Ok(self.clone())
    }
}

struct TestClock;

impl Clock for TestClock {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        namespace::observe_clock()?;
        Ok(pending_shrink::clock_time())
    }
}

#[test]
fn failed_growth_preflight_prevents_publication() {
    let mut session = Ext4Session::new(
        formatted_device(),
        MountServices::new(TestClock, (), NoopObserver),
        MountOptions::read_write(),
    )
    .unwrap();
    let error = session
        .growth_capacity_if_supported(DEVICE_BYTES as u64 - 1)
        .unwrap_err();
    assert_eq!(error.kind(), Ext4ErrorKind::InvalidInput);
    assert!(
        session
            .growth_capacity_if_supported(DEVICE_BYTES as u64)
            .is_err()
    );
    assert!(session.publish().is_err());
}
