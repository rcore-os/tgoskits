//! Byte-range access on a nonzero partition with an observable transfer boundary.

use ax_block::{BlockDevice, BlockError, BlockRegion, BlockResult};

const SECTOR: usize = 512;

#[test]
fn region_reads_clip_to_capacity_and_return_only_completed_transfers() {
    let mut disk = Disk::new();
    let region = BlockRegion::new(1, 3);
    let mut dst = [0; SECTOR * 2];
    assert_eq!(region.read_at(&mut disk, 0, &mut []), Ok(0));
    assert_eq!(region.read_at(&mut disk, u64::MAX, &mut dst), Ok(0));
    assert!(disk.reads.is_empty());

    // The same request needs a partial head, an aligned middle and a partial tail.
    let offset = (SECTOR - 3) as u64;
    let start = SECTOR + offset as usize;
    assert_eq!(region.read_at(&mut disk, offset, &mut dst), Ok(2 * SECTOR));
    assert_eq!(&dst, &disk.bytes[start..start + dst.len()]);
    assert_eq!(disk.reads.len(), 3);
    assert_eq!(disk.reads[0].1, disk.reads[2].1);
    assert_eq!(disk.reads[1].1, dst[3..].as_ptr().addr());

    dst.fill(0xff);
    assert_eq!(
        region.read_at(&mut disk, (3 * SECTOR - 2) as u64, &mut dst),
        Ok(2)
    );
    assert_eq!(&dst[..2], &disk.bytes[4 * SECTOR - 2..4 * SECTOR]);
    assert!(dst[2..].iter().all(|&byte| byte == 0xff));

    disk.fail_at = Some(3);
    dst.fill(0);
    assert_eq!(region.read_at(&mut disk, offset, &mut dst), Ok(3 + SECTOR));
    assert_eq!(&dst[..3 + SECTOR], &disk.bytes[start..start + 3 + SECTOR]);
    assert_eq!(
        region.read_at(&mut disk, (2 * SECTOR) as u64, &mut dst),
        Err(BlockError::Io)
    );
}

#[test]
fn aligned_region_reaches_the_device_in_one_direct_transfer() {
    let mut disk = Disk::new();
    let region = BlockRegion::new(1, 256);
    let mut dst = vec![0; 256 * SECTOR];
    assert_eq!(region.read_at(&mut disk, 0, &mut dst), Ok(dst.len()));
    assert_eq!(disk.reads, [(1, dst.as_ptr().addr(), dst.len())]);
    assert_eq!(dst, &disk.bytes[SECTOR..]);
}

struct Disk {
    bytes: Vec<u8>,
    reads: Vec<(u64, usize, usize)>,
    fail_at: Option<u64>,
}

impl Disk {
    fn new() -> Self {
        Self {
            bytes: (0..257 * SECTOR).map(|index| (index % 251) as u8).collect(),
            reads: Vec::with_capacity(8),
            fail_at: None,
        }
    }
}

impl BlockDevice for Disk {
    fn name(&self) -> &str {
        "region"
    }
    fn block_size(&self) -> usize {
        SECTOR
    }
    fn num_blocks(&self) -> u64 {
        (self.bytes.len() / SECTOR) as u64
    }

    fn read_block(&mut self, lba: u64, dst: &mut [u8]) -> BlockResult {
        assert!(dst.len().is_multiple_of(SECTOR));
        self.reads.push((lba, dst.as_ptr().addr(), dst.len()));
        if self.fail_at == Some(lba) {
            return Err(BlockError::Io);
        }
        let start = lba as usize * SECTOR;
        dst.copy_from_slice(&self.bytes[start..start + dst.len()]);
        Ok(())
    }

    #[cfg(feature = "cache")]
    fn write_block(&mut self, _: u64, _: &[u8]) -> BlockResult {
        unreachable!("read-only fixture")
    }

    #[cfg(feature = "cache")]
    fn flush(&mut self) -> BlockResult {
        unreachable!("read-only fixture")
    }
}
