//! Which error a preallocation reports when more than one step fails.

use std::{cell::Cell, collections::BTreeMap, rc::Rc};

use rsext4::{
    BLOCK_SIZE, BlockIo, Clock, DeviceCapabilities, DeviceGeometry, Ext4Error, Ext4ErrorKind,
    Ext4FileSystem, Ext4Result, Ext4Timestamp, FileExtentTarget, Jbd2Dev, PreallocationOptions,
    SectorId, dir, inspect_inode_extents, mkfile, mkfs, preallocate_inode, write_file,
};

const BLOCK: u64 = BLOCK_SIZE as u64;

/// A device that stores only the blocks written to it and reads zeros
/// elsewhere, and fails every read of one chosen block.
struct SparseDevice {
    blocks: BTreeMap<u64, Box<[u8]>>,
    total_blocks: u64,
    seconds: Cell<i64>,
    failing_read: Rc<Cell<Option<u64>>>,
}

impl BlockIo for SparseDevice {
    fn write(&mut self, buffer: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        for (index, chunk) in buffer.chunks(BLOCK_SIZE).enumerate() {
            let block = sector.raw() + index as u64;
            if block >= self.total_blocks {
                return Err(Ext4Error::io());
            }
            self.blocks.insert(block, chunk.into());
        }
        Ok(())
    }

    fn read(&mut self, buffer: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        for (index, chunk) in buffer.chunks_mut(BLOCK_SIZE).enumerate() {
            let block = sector.raw() + index as u64;
            if block >= self.total_blocks || self.failing_read.get() == Some(block) {
                return Err(Ext4Error::io());
            }
            match self.blocks.get(&block) {
                Some(stored) => chunk.copy_from_slice(stored),
                None => chunk.fill(0),
            }
        }
        Ok(())
    }

    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(BLOCK_SIZE as u32, self.total_blocks)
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

impl Clock for SparseDevice {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        let seconds = self.seconds.get();
        self.seconds.set(seconds + 1);
        Ok(Ext4Timestamp::new(seconds, 0))
    }
}

#[test]
fn a_reservation_that_runs_out_of_space_reports_no_space_when_the_tail_also_fails() {
    let failing_read = Rc::new(Cell::new(None));
    let mut dev = Jbd2Dev::initial_jbd2dev(
        0,
        SparseDevice {
            blocks: BTreeMap::new(),
            total_blocks: 16 * 1024,
            seconds: Cell::new(1_700_000_000),
            failing_read: failing_read.clone(),
        },
        true,
    );
    mkfs(&mut dev).expect("mkfs");
    let mut fs = Ext4FileSystem::mount(&mut dev).expect("mount");
    mkfile(&mut dev, &mut fs, "/f", None, None).expect("mkfile");
    write_file(&mut dev, &mut fs, "/f", 0, &[7; 100]).expect("write");
    fs.umount(&mut dev).expect("unmount");
    let mut fs = Ext4FileSystem::mount(&mut dev).expect("remount");
    let file = dir::get_inode_with_num(&mut fs, &mut dev, "/f")
        .expect("lookup")
        .expect("present")
        .0;
    let tail_block =
        inspect_inode_extents(&mut dev, &mut fs, file, 0, BLOCK, FileExtentTarget::Data, 1)
            .unwrap()
            .extents[0]
            .physical_start
            / BLOCK;
    failing_read.set(Some(tail_block));
    let free = fs.superblock.free_blocks_count();
    // The reservation runs out of space, and zeroing the tail of the last
    // block past the old size then fails to read that block.
    let error = preallocate_inode(
        &mut dev,
        &mut fs,
        file,
        BLOCK,
        (free + 1_000) * BLOCK,
        PreallocationOptions::EXTEND_SIZE,
    )
    .expect_err("the space runs out");
    assert_eq!(error.kind(), Ext4ErrorKind::NoSpace);
    assert_eq!(fs.get_inode_by_num(&mut dev, file).unwrap().size(), 100);
}
