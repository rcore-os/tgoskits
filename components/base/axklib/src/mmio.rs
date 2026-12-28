use core::ptr::NonNull;

use mmio_api::{MapError, Mmio, MmioAddr, MmioOp, MmioRaw};

use crate::KlibError;

/// MMIO operation provider that maps device ranges through [`crate::Klib`].
pub struct KlibMmio;

static MMIO: KlibMmio = KlibMmio;

/// Returns the shared MMIO operation provider.
pub fn op() -> &'static KlibMmio {
    &MMIO
}

/// Initializes the global `mmio_api` provider with [`op`].
pub fn init_global() {
    mmio_api::init(op());
}

/// Initializes the global provider and maps `size` bytes at `addr` as MMIO.
///
/// Returns an error for a zero length or when the platform cannot map the range.
pub fn ioremap(addr: MmioAddr, size: usize) -> Result<Mmio, MapError> {
    init_global();
    mmio_api::ioremap(addr, size)
}

/// Maps `size` bytes at `addr` as raw MMIO without initializing the global provider.
pub fn ioremap_raw(addr: MmioAddr, size: usize) -> Result<MmioRaw, MapError> {
    op().ioremap(addr, size)
}

impl MmioOp for KlibMmio {
    fn ioremap(&self, addr: MmioAddr, size: usize) -> Result<MmioRaw, MapError> {
        if size == 0 {
            return Err(MapError::Invalid);
        }

        let virt = crate::klib::mem_iomap(addr.as_usize().into(), size).map_err(map_error)?;
        let virt = NonNull::new(virt.as_mut_ptr()).ok_or(MapError::Invalid)?;
        Ok(unsafe { MmioRaw::new(addr, virt, size) })
    }

    fn iounmap(&self, _mmio: &MmioRaw) {}
}

fn map_error(err: KlibError) -> MapError {
    match err {
        KlibError::NoMemory => MapError::NoMemory,
        KlibError::AlreadyExists | KlibError::ResourceBusy => MapError::Busy,
        _ => MapError::Invalid,
    }
}
