//! NPU views of a dma-buf. The handle owns the registration, not the exporter.

use alloc::sync::{Arc, Weak};
use core::{
    num::NonZeroU64,
    sync::atomic::{AtomicU64, Ordering},
};

use ax_driver::rknpu::{self, RegisteredBuffer};
use ax_memory_addr::PAGE_SIZE_4K;
use ax_mm::{CpuSync, SharedBuffer};
use axfs_ng_vfs::{VfsError, VfsResult};
use dma_api::{ByteRange, DeviceDma, DmaAddr, DmaCpuAccess, DmaDirection};

use super::{DmaBufBacking, equivalent_dma, map_access_error};

// Reserve kernel-wide disjoint intervals, but resolve them only within the
// calling file's handles. Keep the token space positive and separate from
// kernel addresses. Dropping an allocation never makes its token reusable.
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(PAGE_SIZE_4K as u64);

#[derive(Default)]
pub(super) struct Registration {
    token: Option<ObjectToken>,
    active: Weak<RegisteredBuffer>,
    dma: Weak<DeviceDma>,
}

/// A non-address token identifying a byte in an NPU backing.
#[derive(Clone, Copy)]
pub(crate) struct ObjectToken(NonZeroU64);

/// A live registration and its exact device capability, retained by a handle.
#[derive(Clone)]
pub(crate) struct NpuRegistration {
    view: Arc<RegisteredBuffer>,
    // The exporter only keeps a weak reference; a cached token cannot pin the
    // backend or form a cycle through an IOMMU-held exporter.
    _dma: Arc<DeviceDma>,
}

impl DmaBufBacking {
    /// Returns this backing's opaque token and its live NPU registration.
    pub(crate) fn register_npu(&self) -> VfsResult<(ObjectToken, NpuRegistration)> {
        // This sleeping mutex serializes the first attach across files, so
        // concurrent imports do not allocate a second device view. The device
        // never acquires this mutex or retains a strong reference through it.
        let mut registration = self.alloc.npu.lock();
        if self.is_quarantined() {
            return Err(map_access_error(dma_api::DmaAccessError::Quarantined));
        }
        let dma = rknpu::dma().map_err(map_rknpu_error)?;
        let token = match registration.token {
            Some(token) => token,
            None => {
                let token = reserve_token(&NEXT_TOKEN, self.size() as u64)?;
                registration.token = Some(token);
                token
            }
        };
        if let Some(view) = registration.active.upgrade() {
            // A driver snapshot can briefly outlive all Starry handles. Do not
            // attempt to bind a duplicate if the cached capability is gone.
            let cached = registration.dma.upgrade().ok_or(VfsError::ResourceBusy)?;
            if !equivalent_dma(&cached, &dma) {
                return Err(VfsError::InvalidInput);
            }
            return Ok((token, NpuRegistration { view, _dma: cached }));
        }
        let dma = Arc::try_new(dma).map_err(|_| VfsError::NoMemory)?;
        let view = rknpu::register_mapping(|device_dma| {
            if !equivalent_dma(&dma, device_dma) {
                return Err(dma_api::DmaAccessError::WrongOwner);
            }
            self.alloc.buffer.attach_with_owner(
                &dma,
                DmaDirection::Bidirectional,
                self.alloc.clone(),
            )
        })
        .map_err(map_rknpu_error)?;
        registration.active = Arc::downgrade(&view);
        registration.dma = Arc::downgrade(&dma);
        Ok((token, NpuRegistration { view, _dma: dma }))
    }

    /// Runs a CPU cache handoff on a checked part of the shared backing.
    pub(crate) fn sync_range(&self, action: CpuSync, range: ByteRange) -> VfsResult {
        self.alloc
            .buffer
            .sync_range(action, range)
            .map_err(map_access_error)
    }

    /// Excludes gated DMA while copying bytes to or from the CPU alias.
    pub(crate) fn cpu_bytes(&self) -> VfsResult<CpuBytes<'_>> {
        let buffer = &self.alloc.buffer;
        let access = buffer
            .access_gate()
            .try_cpu_access()
            .map_err(map_access_error)?;
        Ok(CpuBytes {
            buffer,
            _access: access,
        })
    }

    /// Compares one checked logical byte for board diagnostics without exposing its PA.
    pub(crate) fn dma_differs_from_phys(&self, base: DmaAddr, addr: u64) -> Option<bool> {
        let mut offset = usize::try_from(addr.checked_sub(base.as_u64())?).ok()?;
        if offset >= self.size() {
            return None;
        }
        for run in self.alloc.buffer.segments() {
            let len = run.page_count.get() * PAGE_SIZE_4K;
            if offset < len {
                let pa = (run.physical_start.as_usize() as u64).checked_add(offset as u64)?;
                return Some(addr != pa);
            }
            offset -= len;
        }
        None
    }
}

fn reserve_token(next: &AtomicU64, bytes: u64) -> VfsResult<ObjectToken> {
    if bytes == 0 {
        return Err(VfsError::InvalidInput);
    }
    next.try_update(Ordering::Relaxed, Ordering::Relaxed, |start| {
        start
            .checked_add(bytes)
            .filter(|end| *end <= i64::MAX as u64)
    })
    .map_err(|_| VfsError::StorageFull)
    .and_then(|raw| ObjectToken::from_abi(raw).ok_or(VfsError::StorageFull))
}

impl ObjectToken {
    /// Decodes the positive ABI token space without authorizing the object.
    pub(crate) fn from_abi(raw: u64) -> Option<Self> {
        NonZeroU64::new(raw)
            .filter(|raw| raw.get() <= i64::MAX as u64)
            .map(Self)
    }

    /// Encodes the opaque value at the ABI boundary.
    pub(crate) const fn to_abi(self) -> u64 {
        self.0.get()
    }

    /// Resolves a token only inside the supplied backing interval.
    pub(crate) fn offset_in(self, base: Self, size: usize) -> Option<usize> {
        let relative = usize::try_from(self.0.get().checked_sub(base.0.get())?).ok()?;
        (relative < size).then_some(relative)
    }
}

impl NpuRegistration {
    /// Returns the registered device address for NPU command encoding.
    pub(crate) fn dma_addr(&self) -> DmaAddr {
        self.view.dma_addr()
    }

    /// Returns the registered logical byte length.
    pub(crate) fn len(&self) -> usize {
        self.view.len()
    }
}

/// CPU access to pinned, initialized exporter bytes; no Rust references to shared bytes escape.
pub(crate) struct CpuBytes<'a> {
    buffer: &'a SharedBuffer,
    _access: DmaCpuAccess,
}

impl CpuBytes<'_> {
    /// Snapshots initialized external bytes into kernel-owned storage.
    pub(crate) fn read_into(&self, offset: usize, dst: &mut [u8]) -> VfsResult {
        self.visit(offset, dst.len(), |ptr, offset, len| {
            for (index, byte) in dst[offset..][..len].iter_mut().enumerate() {
                // SAFETY: visit bounds this run to initialized, live pages.
                // User aliases may change bytes; no shared Rust slice is formed.
                *byte = unsafe { ptr.add(index).read_volatile() };
            }
        })
    }

    /// Writes only the specified byte fields, leaving surrounding bytes intact.
    pub(crate) fn write(&mut self, offset: usize, src: &[u8]) -> VfsResult {
        self.visit(offset, src.len(), |ptr, offset, len| {
            for (index, byte) in src[offset..][..len].iter().copied().enumerate() {
                // SAFETY: visit bounds this run to the live writable CPU alias.
                // The lease excludes gated DMA; no shared Rust slice is formed.
                unsafe { ptr.add(index).write_volatile(byte) };
            }
        })
    }

    fn visit(
        &self,
        offset: usize,
        len: usize,
        mut access: impl FnMut(*mut u8, usize, usize),
    ) -> VfsResult {
        let range = ByteRange::new(offset, len, self.buffer.len().get())
            .map_err(|_| VfsError::BadAddress)?;
        let len = range.len();
        let mut skip = range.offset();
        let mut copied = 0;
        for run in self.buffer.segments() {
            if copied == len {
                break;
            }
            let run_len = run.page_count.get() * PAGE_SIZE_4K;
            if skip >= run_len {
                skip -= run_len;
                continue;
            }
            let count = (run_len - skip).min(len - copied);
            // SAFETY: skip is inside this initialized allocator run. The
            // borrow of SharedBuffer pins it until the callback returns.
            let ptr = unsafe { run.virtual_start.as_mut_ptr().add(skip) };
            access(ptr, copied, count);
            copied += count;
            skip = 0;
        }
        if copied != len {
            return Err(VfsError::BadAddress);
        }
        Ok(())
    }
}

pub(crate) fn map_rknpu_error(error: rknpu::Error) -> VfsError {
    match error {
        rknpu::Error::NotFound => VfsError::NotFound,
        rknpu::Error::Busy => VfsError::ResourceBusy,
        rknpu::Error::TimedOut => VfsError::TimedOut,
        rknpu::Error::Quarantined => VfsError::Io,
        rknpu::Error::NoMemory => VfsError::NoMemory,
        rknpu::Error::InvalidData => VfsError::InvalidData,
        rknpu::Error::NotSupported => VfsError::OperationNotSupported,
        rknpu::Error::Dma(error) => map_access_error(error),
    }
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use super::*;

    #[test]
    fn token_intervals_do_not_overlap_or_wrap_at_exhaustion() {
        let next = AtomicU64::new(i64::MAX as u64 - 0x3000);
        let first = reserve_token(&next, 0x2000).unwrap().to_abi();
        assert!(matches!(
            reserve_token(&next, 0x2000),
            Err(VfsError::StorageFull)
        ));
        let last = reserve_token(&next, 0x1000).unwrap().to_abi();
        assert_eq!(first + 0x2000, last);
        assert!(matches!(
            reserve_token(&next, 1),
            Err(VfsError::StorageFull)
        ));
    }
}
