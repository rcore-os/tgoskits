//! Physically-contiguous DMA buffer for RGA image/command data.
//! Contiguous + direct physical addressing means neither the RGA2 local MMU nor a system IOMMU is
//! needed (see design doc §2 D3).
use dma_api::{ContiguousArray, DeviceDma, DmaDirection};

use crate::error::{Result, RgaError};

/// Physically contiguous, device-visible byte buffer for RGA image or command data.
pub struct RgaDmaBuffer {
    inner: ContiguousArray<u8>,
    len: usize,
}

impl RgaDmaBuffer {
    /// Allocates a zero-filled contiguous DMA region of `len` bytes.
    ///
    /// `direction` describes how the CPU and device access the region. Returns
    /// [`RgaError::Dma`] when the DMA allocator cannot satisfy the request.
    pub fn alloc(dma: &DeviceDma, len: usize, direction: DmaDirection) -> Result<Self> {
        let inner = dma
            .contiguous_array_zero::<u8>(len, direction)
            .map_err(|_| RgaError::Dma)?;
        Ok(Self { inner, len })
    }

    /// Returns the device (bus) physical base address of the allocation.
    pub fn phys_addr(&self) -> u64 {
        self.inner.dma_addr().as_u64()
    }

    /// Returns the requested allocation length in bytes.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` when the allocation length is zero.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Borrows CPU-visible bytes for initialization or readback.
    ///
    /// Call [`Self::complete_for_cpu`] before reading data written by the device.
    pub fn cpu_bytes(&self) -> &[u8] {
        self.inner.as_slice_cpu()
    }

    /// # Safety
    /// Caller must not retain the slice across a device submission.
    pub unsafe fn cpu_bytes_mut(&mut self) -> &mut [u8] {
        unsafe { self.inner.as_mut_slice_cpu() }
    }

    /// Hand ownership to the device before starting hardware (flush CPU writes).
    pub fn prepare_for_device(&self) {
        self.inner.prepare_for_device(0..self.inner.bytes_len());
    }

    /// Reclaim ownership after completion (invalidate so the CPU sees device writes).
    pub fn complete_for_cpu(&self) {
        self.inner.complete_for_cpu(0..self.inner.bytes_len());
    }
}

/// Where an RGA image's pixels live.
///
/// The RGA core programs a raw physical base address into the hardware (`ImageDesc::phys_addr`),
/// so it is backing-agnostic. This enum is the typed seam consumers use to distinguish a
/// driver-owned allocation from an externally-owned one (e.g. a dma-buf resolved from a userspace
/// fd). It carries no fd or OS types — the OS glue resolves an fd to `Imported { phys_addr, len }`.
pub enum RgaBufferBacking {
    /// Driver-owned contiguous DMA allocation (e.g. the selftest's scratch buffers).
    Owned(
        /// Driver-owned contiguous allocation retained for the backing's lifetime.
        RgaDmaBuffer,
    ),
    /// Externally-owned buffer referenced by physical address. The caller guarantees the memory
    /// stays alive and cache-coherent (via the dma-buf sync ABI) for the operation's duration.
    Imported {
        /// Device (bus) physical address of the external pixel storage.
        phys_addr: u64,
        /// Byte length of the external backing, used for plane bounds checks.
        len: usize,
    },
}

impl RgaBufferBacking {
    /// Device (bus) physical base address of the pixel data.
    pub fn phys_addr(&self) -> u64 {
        match self {
            Self::Owned(buf) => buf.phys_addr(),
            Self::Imported { phys_addr, .. } => *phys_addr,
        }
    }

    /// Byte length of the backing.
    pub fn len(&self) -> usize {
        match self {
            Self::Owned(buf) => buf.len(),
            Self::Imported { len, .. } => *len,
        }
    }

    /// Returns `true` if the backing has zero bytes.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
