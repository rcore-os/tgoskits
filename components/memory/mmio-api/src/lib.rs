//! Portable memory-mapped I/O address, mapping, and volatile access API.
//!
//! Platform code installs one [`MmioOp`] backend with [`init`]. Drivers map
//! physical MMIO ranges with [`ioremap`] and receive an RAII [`Mmio`] handle
//! whose volatile accessors operate through the backend's virtual mapping.

#![cfg_attr(target_os = "none", no_std)]

use core::{fmt::Display, ops::Deref, ptr::NonNull, sync::atomic::Ordering};

#[cfg(test)]
extern crate alloc;

/// Errors returned while mapping or tracking an MMIO region.
#[derive(thiserror::Error, Debug)]
pub enum MapError {
    /// The physical address or requested mapping size is invalid.
    #[error("Invalid MMIO address or size")]
    Invalid,
    /// The platform could not allocate virtual address space for the mapping.
    #[error("Failed to allocate memory for MMIO mapping")]
    NoMemory,
    /// The physical MMIO range is already mapped by another owner.
    #[error("MMIO address is already in use")]
    Busy,
}

/// Platform backend that creates and removes MMIO virtual mappings.
pub trait MmioOp: Sync + Send + 'static {
    /// Maps `size` bytes starting at physical address `addr`.
    ///
    /// Returns a raw mapping token that the platform can later unmap.
    fn ioremap(&self, addr: MmioAddr, size: usize) -> Result<MmioRaw, MapError>;
    /// Removes a mapping previously returned by [`Self::ioremap`].
    fn iounmap(&self, mmio: &MmioRaw);
}

static mut MMIO_OP: Option<&'static dyn MmioOp> = None;
static INIT: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Installs the process-wide MMIO backend exactly once.
///
/// Later calls are ignored, so the first registered backend remains the one
/// used by all subsequent mappings.
pub fn init(mmio_op: &'static dyn MmioOp) {
    if INIT
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        return;
    }

    unsafe {
        MMIO_OP = Some(mmio_op);
    }
}

/// # Safety
///
/// Caller should manually unmap the returned `Mmio` by calling `iounmap` when it is no longer needed.
pub unsafe fn ioremap_raw(addr: MmioAddr, size: usize) -> Result<MmioRaw, MapError> {
    let mmio_op = unsafe { MMIO_OP.expect("MmioOp is not initialized") };
    mmio_op.ioremap(addr, size)
}

/// # Safety
///
/// Caller must ensure that `mmio` was previously mapped by `ioremap`.
pub unsafe fn iounmap(mmio: &MmioRaw) {
    let mmio_op = unsafe { MMIO_OP.expect("MmioOp is not initialized") };
    mmio_op.iounmap(mmio);
}

/// Maps `size` bytes starting at physical address `addr` and returns an RAII
/// [`Mmio`] handle.
///
/// The mapping is removed automatically when the returned value is dropped.
///
/// # Panics
///
/// Panics if [`init`] has not installed an MMIO backend.
pub fn ioremap(addr: MmioAddr, size: usize) -> Result<Mmio, MapError> {
    let mmio = unsafe { ioremap_raw(addr, size)? };
    Ok(Mmio(mmio))
}

/// Physical MMIO Address
#[derive(
    Default,
    derive_more::From,
    derive_more::Into,
    Clone,
    Copy,
    derive_more::Debug,
    derive_more::Display,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
)]
#[repr(transparent)]
#[debug("PhysAddr({_0:#x})")]
#[display("{_0:#x}")]
pub struct MmioAddr(usize);

impl MmioAddr {
    /// Returns the raw physical address as a `usize`.
    pub fn as_usize(&self) -> usize {
        self.0
    }
}

impl From<u64> for MmioAddr {
    fn from(value: u64) -> Self {
        let address = usize::try_from(value).expect("MMIO physical address exceeds PhysAddr");
        MmioAddr(address)
    }
}

/// Raw MMIO mapping produced by [`MmioOp::ioremap`].
///
/// The value records the physical base address, virtual base pointer, and
/// mapped byte length. It does not unmap itself; see [`Mmio`] for an RAII
/// wrapper.
#[derive(Debug, Clone)]
pub struct MmioRaw {
    phys: MmioAddr,
    virt: NonNull<u8>,
    size: usize,
}

impl MmioRaw {
    /// Creates a raw MMIO descriptor from an existing virtual mapping.
    ///
    /// # Safety
    ///
    /// Caller must ensure that `virt` is a valid mapping for the given `phys` and `size`.
    pub unsafe fn new(phys: MmioAddr, virt: NonNull<u8>, size: usize) -> Self {
        MmioRaw { phys, virt, size }
    }

    /// Returns the mapped physical base address.
    pub fn phys_addr(&self) -> MmioAddr {
        self.phys
    }

    /// Borrows the mapped region as a byte slice for the full mapping size.
    pub fn as_slice(&self) -> &[u8] {
        unsafe { core::slice::from_raw_parts(self.virt.as_ptr(), self.size) }
    }

    /// Returns the raw virtual base pointer.
    pub fn as_ptr(&self) -> *mut u8 {
        self.virt.as_ptr()
    }

    /// Returns the non-null virtual base pointer.
    pub fn as_nonnull_ptr(&self) -> NonNull<u8> {
        self.virt
    }

    /// Returns the mapped size in bytes.
    pub fn size(&self) -> usize {
        self.size
    }

    /// Performs a volatile read of `T` at byte `offset`.
    ///
    /// The caller must ensure `offset` is properly aligned for `T` and that
    /// `offset + size_of::<T>() <= self.size()`.
    ///
    /// # Panics
    ///
    /// Panics when `offset >= self.size()`.
    pub fn read<T>(&self, offset: usize) -> T {
        assert!(offset < self.size);
        unsafe { self.virt.add(offset).cast::<T>().read_volatile() }
    }

    /// Performs a volatile write of `value` at byte `offset`.
    ///
    /// The caller must ensure `offset` is properly aligned for `T` and that
    /// `offset + size_of::<T>() <= self.size()`.
    ///
    /// # Panics
    ///
    /// Panics when `offset >= self.size()`.
    pub fn write<T>(&self, offset: usize, value: T) {
        assert!(offset < self.size);
        unsafe { self.virt.add(offset).cast::<T>().write_volatile(value) }
    }
}

/// RAII MMIO mapping that unmaps itself when dropped.
///
/// The handle dereferences to [`MmioRaw`] for address, slice, pointer, and
/// volatile access operations.
pub struct Mmio(MmioRaw);

impl Deref for Mmio {
    type Target = MmioRaw;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for Mmio {
    fn drop(&mut self) {
        let mmio_op = unsafe { MMIO_OP.expect("MmioOp is not initialized") };
        mmio_op.iounmap(self);
    }
}

unsafe impl Send for MmioRaw {}
unsafe impl Sync for MmioRaw {}

impl Display for MmioRaw {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "Mmio [{}, {:#x}) -> virt: {:#p}",
            self.phys,
            self.phys.0 + self.size,
            self.virt
        )
    }
}
