//! Checked, independently retained windows in a device mapping.

use alloc::sync::Arc;

use mmio_api::Mmio;

use crate::{Config, Error, Result};

#[derive(Clone)]
pub(super) struct Region {
    mapping: Arc<Mmio>,
    start: usize,
    len: usize,
}

impl Region {
    pub(super) fn new(
        mapping: Arc<Mmio>,
        start: usize,
        len: usize,
        alignment: usize,
    ) -> Result<Self> {
        if len == 0
            || start
                .checked_add(len)
                .is_none_or(|end| end > mapping.size() || end > isize::MAX as usize)
            || !address_fits(mapping.phys_addr().as_usize(), start, len, alignment)
            || !address_fits(mapping.as_ptr().addr(), start, len, alignment)
        {
            return Err(Error::BadMapping);
        }
        Ok(Self {
            mapping,
            start,
            len,
        })
    }

    pub(super) fn slice(&self, offset: usize, len: usize, alignment: usize) -> Result<Self> {
        if offset.checked_add(len).is_none_or(|end| end > self.len) {
            return Err(Error::BadMapping);
        }
        Self::new(self.mapping.clone(), self.start + offset, len, alignment)
    }

    pub(super) fn read_config(&self, offset: usize, width: Config) -> Result<u32> {
        self.check_config(offset, width.bytes())?;
        Ok(match width {
            Config::U8 => self.read_u8(offset).into(),
            Config::U16 => self.read_u16(offset).into(),
            Config::U32 => self.read_u32(offset),
        })
    }

    pub(super) fn write_config(&self, offset: usize, width: Config, value: u32) -> Result<()> {
        self.check_config(offset, width.bytes())?;
        match width {
            Config::U8 => self.write_u8(offset, value as u8),
            Config::U16 => self.write_u16(offset, value as u16),
            Config::U32 => self.write_u32(offset, value),
        }
        Ok(())
    }

    fn check_config(&self, offset: usize, width: usize) -> Result<()> {
        if !offset.is_multiple_of(width) {
            return Err(Error::InvalidParam);
        }
        if offset.checked_add(width).is_none_or(|end| end > self.len) {
            return Err(Error::ConfigSpaceTooSmall);
        }
        Ok(())
    }

    pub(super) fn read_u8(&self, offset: usize) -> u8 {
        self.mapping.read(self.register_offset(offset, 1))
    }

    pub(super) fn read_u16(&self, offset: usize) -> u16 {
        u16::from_le(self.mapping.read(self.register_offset(offset, 2)))
    }

    pub(super) fn read_u32(&self, offset: usize) -> u32 {
        u32::from_le(self.mapping.read(self.register_offset(offset, 4)))
    }

    pub(super) fn write_u8(&self, offset: usize, value: u8) {
        self.mapping.write(self.register_offset(offset, 1), value);
    }

    pub(super) fn write_u16(&self, offset: usize, value: u16) {
        self.mapping
            .write(self.register_offset(offset, 2), value.to_le());
    }

    pub(super) fn write_u32(&self, offset: usize, value: u32) {
        self.mapping
            .write(self.register_offset(offset, 4), value.to_le());
    }

    pub(super) fn write_address(&self, offset: usize, addr: dma_api::DmaAddr) {
        let addr = addr.as_u64();
        self.write_u32(offset, addr as u32);
        self.write_u32(offset + 4, (addr >> 32) as u32);
    }

    fn register_offset(&self, offset: usize, width: usize) -> usize {
        assert!(offset <= self.len && width <= self.len - offset);
        let absolute = self.start + offset;
        assert!((self.mapping.as_ptr().addr() + absolute).is_multiple_of(width));
        absolute
    }
}

fn address_fits(base: usize, offset: usize, len: usize, alignment: usize) -> bool {
    base.checked_add(offset)
        .is_some_and(|start| start.is_multiple_of(alignment) && start.checked_add(len).is_some())
}

#[cfg(test)]
pub(super) mod test_mapping {
    extern crate std;

    use core::{alloc::Layout, ptr::NonNull};

    use mmio_api::{MapError, Mmio, MmioAddr, MmioOp, MmioRaw};

    pub(crate) fn map(addr: MmioAddr, size: usize) -> Result<Mmio, MapError> {
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(|| mmio_api::init(&TEST_MMIO));
        mmio_api::ioremap(addr, size)
    }

    struct TestMmio;

    static TEST_MMIO: TestMmio = TestMmio;

    impl MmioOp for TestMmio {
        fn ioremap(&self, addr: MmioAddr, size: usize) -> Result<MmioRaw, MapError> {
            if size == 0 {
                return Err(MapError::Invalid);
            }
            let layout = Layout::from_size_align(size, 8).map_err(|_| MapError::Invalid)?;
            // SAFETY: Tests request nonempty mappings and the fake backend owns their storage.
            let ptr = unsafe { alloc::alloc::alloc_zeroed(layout) };
            let ptr = NonNull::new(ptr).ok_or(MapError::NoMemory)?;
            // SAFETY: The allocation persists until this same backend receives the token.
            Ok(unsafe { MmioRaw::new(addr, ptr, size) })
        }

        fn iounmap(&self, mmio: &MmioRaw) {
            let layout = Layout::from_size_align(mmio.size(), 8).unwrap();
            // SAFETY: This is the pointer and layout returned by TestMmio::ioremap.
            unsafe { alloc::alloc::dealloc(mmio.as_ptr(), layout) };
        }
    }
}
