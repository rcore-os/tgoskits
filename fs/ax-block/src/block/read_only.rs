use super::BlockDevice;
use crate::{BlockError, BlockResult};

/// Read-only block view over a mapped, byte-addressable range.
pub struct ReadOnlyBlockDevice {
    name: &'static str,
    base: usize,
    len: usize,
    block_size: usize,
}

impl ReadOnlyBlockDevice {
    pub fn new(name: &'static str, base: usize, len: usize, block_size: usize) -> Self {
        Self {
            name,
            base,
            len,
            block_size,
        }
    }
}

impl BlockDevice for ReadOnlyBlockDevice {
    fn name(&self) -> &str {
        self.name
    }

    fn num_blocks(&self) -> u64 {
        (self.len / self.block_size) as u64
    }

    fn block_size(&self) -> usize {
        self.block_size
    }

    fn is_read_only(&self) -> bool {
        true
    }

    #[cfg(feature = "write-zeroes")]
    fn supports_flush(&self) -> bool {
        false
    }

    fn read_block(&mut self, block_id: u64, buf: &mut [u8]) -> BlockResult {
        if buf.is_empty() || !buf.len().is_multiple_of(self.block_size) {
            return Err(BlockError::InvalidRequest);
        }
        let offset = usize::try_from(block_id)
            .ok()
            .and_then(|block| block.checked_mul(self.block_size))
            .ok_or(BlockError::InvalidRequest)?;
        if offset
            .checked_add(buf.len())
            .is_none_or(|end| end > self.len)
        {
            return Err(BlockError::InvalidRequest);
        }
        // SAFETY: the range is validated to lie inside the mapped window.
        unsafe {
            core::ptr::copy_nonoverlapping(
                (self.base + offset) as *const u8,
                buf.as_mut_ptr(),
                buf.len(),
            )
        };
        Ok(())
    }

    #[cfg(feature = "cache")]
    fn write_block(&mut self, _block_id: u64, _buf: &[u8]) -> BlockResult {
        Err(BlockError::Unsupported)
    }

    #[cfg(feature = "cache")]
    fn flush(&mut self) -> BlockResult {
        Ok(())
    }

    #[cfg(feature = "write-zeroes")]
    fn fork_io(&self) -> BlockResult<alloc::boxed::Box<dyn BlockDevice>> {
        Ok(alloc::boxed::Box::new(Self {
            name: self.name,
            base: self.base,
            len: self.len,
            block_size: self.block_size,
        }))
    }
}
