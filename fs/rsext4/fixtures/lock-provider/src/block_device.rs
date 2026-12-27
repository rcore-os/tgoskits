use core::sync::atomic::{AtomicI64, Ordering};

use rsext4::{
    BlockIo, Clock, DeviceCapabilities, DeviceGeometry, Ext4Error, Ext4Result, Ext4Timestamp,
    SectorId,
};

const BLOCKS: usize = 8 * 1024;

pub(crate) struct MemoryDisk {
    bytes: alloc::vec::Vec<u8>,
    clock: AtomicI64,
}

impl MemoryDisk {
    pub(crate) fn new() -> Self {
        Self {
            bytes: alloc::vec![0; BLOCKS * rsext4::BLOCK_SIZE],
            clock: AtomicI64::new(1_700_000_000),
        }
    }
}

impl BlockIo for MemoryDisk {
    fn read(&mut self, output: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let sector_number = sector.to_u32()?;
        let start = sector
            .as_usize()?
            .checked_mul(rsext4::BLOCK_SIZE)
            .ok_or_else(Ext4Error::overflow)?;
        let end = start
            .checked_add(output.len())
            .ok_or_else(Ext4Error::overflow)?;
        let source = self
            .bytes
            .get(start..end)
            .ok_or_else(|| Ext4Error::block_out_of_range(sector_number, BLOCKS as u64))?;
        output.copy_from_slice(source);
        Ok(())
    }

    fn write(&mut self, input: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let sector_number = sector.to_u32()?;
        let start = sector
            .as_usize()?
            .checked_mul(rsext4::BLOCK_SIZE)
            .ok_or_else(Ext4Error::overflow)?;
        let end = start
            .checked_add(input.len())
            .ok_or_else(Ext4Error::overflow)?;
        let destination = self
            .bytes
            .get_mut(start..end)
            .ok_or_else(|| Ext4Error::block_out_of_range(sector_number, BLOCKS as u64))?;
        destination.copy_from_slice(input);
        Ok(())
    }

    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(
            rsext4::BLOCK_SIZE as u32,
            (self.bytes.len() / rsext4::BLOCK_SIZE) as u64,
        )
    }

    fn capabilities(&self) -> DeviceCapabilities {
        DeviceCapabilities {
            flush: true,
            ..DeviceCapabilities::default()
        }
    }

    fn flush(&mut self) -> Ext4Result<()> {
        Ok(())
    }
}

impl Clock for MemoryDisk {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        Ok(Ext4Timestamp::new(
            self.clock.fetch_add(1, Ordering::Relaxed),
            0,
        ))
    }
}
