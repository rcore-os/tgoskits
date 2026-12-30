use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::num::{NonZeroU64, NonZeroUsize};

use crate::{
    CpuMemoryType, DeviceDma, DmaAccessError, DmaDirection, DmaDomainId, DmaError, DmaMemoryAccess,
    DmaPhysAddr, DmaSegment, mapping::validate_segments,
};

/// A checked byte interval within a logical buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    offset: usize,
    len: usize,
}

impl ByteRange {
    /// Checks that the interval fits within `limit`, without wrapping.
    ///
    /// A zero length denotes an empty interval, including at `limit`.
    /// Consumers must use the actual buffer length when validating the interval.
    pub fn new(offset: usize, len: usize, limit: usize) -> Result<Self, DmaAccessError> {
        let remaining = limit.checked_sub(offset);
        if remaining.is_none_or(|remaining| len > remaining) {
            return Err(DmaAccessError::InvalidArgument("byte range exceeds buffer"));
        }
        Ok(Self { offset, len })
    }

    /// Start of the interval relative to the buffer.
    pub const fn offset(self) -> usize {
        self.offset
    }

    /// Number of bytes in the interval.
    pub const fn len(self) -> usize {
        self.len
    }

    /// Whether the interval contains no bytes.
    pub const fn is_empty(self) -> bool {
        self.len == 0
    }
}

/// One contiguous physical run of a pinned shared buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DmaPhysRun {
    /// First physical byte in the run.
    pub start: DmaPhysAddr,
    /// Number of physical bytes described by the run.
    pub len: NonZeroUsize,
}

/// Pinned shared storage and the owner that keeps it available for binding.
pub struct SharedPages {
    runs: Box<[DmaPhysRun]>,
    len: NonZeroUsize,
    memory_type: CpuMemoryType,
    _owner: Arc<dyn Send + Sync>,
    access: Arc<DmaMemoryAccess>,
}

impl SharedPages {
    /// Describes the runs in logical byte order.
    ///
    /// The last run may extend beyond the logical length into owned padding;
    /// no run may start past the end of the logical buffer.
    ///
    /// # Safety
    ///
    /// `owner` must keep all named storage pinned and initialized, including
    /// any padding in the last page a backend can expose. The physical runs
    /// must describe the same buffer without aliasing its other runs. Every
    /// CPU alias of the buffer must use `memory_type`. The owner must retain
    /// any exporter on whose lifetime or mapping these guarantees depend.
    /// `access` must be the exact access gate shared by every device view and
    /// gated CPU access of this backing.
    pub unsafe fn new(
        runs: Box<[DmaPhysRun]>,
        len: NonZeroUsize,
        memory_type: CpuMemoryType,
        owner: Arc<dyn Send + Sync>,
        access: Arc<DmaMemoryAccess>,
    ) -> Result<Self, DmaAccessError> {
        let mut covered = 0usize;
        for run in runs.iter() {
            if covered >= len.get() {
                return Err(DmaAccessError::InvalidArgument(
                    "unused shared physical run",
                ));
            }
            run_last_byte(run)?;
            covered = covered
                .checked_add(run.len.get())
                .ok_or(DmaAccessError::LengthOverflow)?;
        }
        if covered < len.get() {
            return Err(DmaAccessError::InvalidArgument(
                "shared physical runs do not cover the buffer",
            ));
        }
        Ok(Self {
            runs,
            len,
            memory_type,
            _owner: owner,
            access,
        })
    }

    /// Marks the backing's shared access gate as terminally quarantined.
    ///
    /// Call this only when rollback or invalidation fails and the backend
    /// retains the pages and translation record so no new CPU or device
    /// access may be acquired against the same storage.
    pub fn quarantine(&self) {
        self.access.quarantine();
    }

    /// Pinned physical runs in logical byte order.
    pub fn runs(&self) -> &[DmaPhysRun] {
        &self.runs
    }

    /// Number of logical bytes, excluding any padding.
    pub const fn len(&self) -> usize {
        self.len.get()
    }

    /// Whether the logical buffer is empty. Shared pages are always nonempty.
    pub const fn is_empty(&self) -> bool {
        false
    }

    /// CPU memory attributes shared by every alias of the buffer.
    pub const fn memory_type(&self) -> CpuMemoryType {
        self.memory_type
    }

    pub(crate) fn access_gate(&self) -> Arc<DmaMemoryAccess> {
        Arc::clone(&self.access)
    }

    fn check_phys_limit(&self, limit: u64) -> Result<(), DmaAccessError> {
        for run in &self.runs {
            if run_last_byte(run)? > limit {
                return Err(DmaAccessError::InvalidArgument(
                    "shared physical range exceeds the backend limit",
                ));
            }
        }
        Ok(())
    }
}

impl core::fmt::Debug for SharedPages {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SharedPages")
            .field("len", &self.len())
            .field("memory_type", &self.memory_type)
            .finish_non_exhaustive()
    }
}

/// Persistent device address binding, without permission to initiate DMA.
pub struct SharedBinding {
    segments: Box<[DmaSegment]>,
    _owner: BindingOwner,
}

enum BindingOwner {
    Direct {
        _pages: SharedPages,
        _device: DeviceDma,
    },
    Translated {
        _release: Box<dyn Send + Sync>,
    },
}

impl SharedBinding {
    /// Creates a binding from the backend's published segments and release token.
    ///
    /// # Safety
    ///
    /// `segments` must describe the bound storage in logical byte order. The
    /// token must retain the real storage and backend until release. Dropping
    /// it must revoke any installed translations and wait for invalidations
    /// before freeing pages or IOVA. If that cannot be confirmed, it must
    /// retain the storage and translations in quarantine instead.
    pub unsafe fn new(segments: Box<[DmaSegment]>, owner: Box<dyn Send + Sync>) -> Self {
        Self {
            segments,
            _owner: BindingOwner::Translated { _release: owner },
        }
    }

    /// Borrows the device segments. The addresses alone grant no DMA access.
    pub fn segments(&self) -> &[DmaSegment] {
        &self.segments
    }
}

impl core::fmt::Debug for SharedBinding {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SharedBinding")
            .field("segment_count", &self.segments.len())
            .finish_non_exhaustive()
    }
}

impl DeviceDma {
    /// Binds pinned shared pages without copying or starting a device access.
    pub fn bind_shared(
        &self,
        pages: SharedPages,
        direction: DmaDirection,
    ) -> Result<SharedBinding, DmaAccessError> {
        let access = pages.access_gate();
        access.check_not_quarantined()?;
        let len = pages.len();
        let constraints = self.info().constraints();
        let binding = match self.info().domain() {
            DmaDomainId::Direct => self.bind_shared_direct(pages)?,
            DmaDomainId::Translated(_) => {
                if let Some(limit) = self.shared_phys_limit() {
                    pages.check_phys_limit(limit)?;
                }
                self.map_shared_translated(pages, direction)?
            }
        };
        if validate_segments(constraints, binding.segments())?.get() != len {
            return Err(DmaAccessError::InvalidArgument(
                "shared binding does not exactly cover the logical buffer",
            ));
        }
        // If another backend quarantined the storage while this binding was
        // being installed, drop this unpublished binding via normal release
        // instead of publishing a new view or reverse-quarantining.
        access.check_not_quarantined()?;
        Ok(binding)
    }

    /// Inclusive physical-address limit reported by a shared translation backend.
    ///
    /// This is not the device DMA address mask. No limit is reported by direct
    /// capabilities, for which physical placement is derived from verified windows.
    /// A translated backend returning `None` supplies no proven limit, so
    /// shared allocation and strict backends refuse to bind rather than
    /// choosing an arbitrary address.
    pub fn shared_phys_limit(&self) -> Option<u64> {
        match self.info().domain() {
            DmaDomainId::Direct => None,
            DmaDomainId::Translated(_) => self.op().shared_phys_limit(),
        }
    }

    fn bind_shared_direct(&self, pages: SharedPages) -> Result<SharedBinding, DmaAccessError> {
        let (windows, effective) = self.direct_placement(pages.len)?;
        let mut segments = Vec::new();
        segments
            .try_reserve_exact(pages.runs().len())
            .map_err(|_| DmaError::NoMemory)?;
        let mut remaining = pages.len();
        for run in pages.runs() {
            let len = NonZeroUsize::new(remaining.min(run.len.get()))
                .expect("each validated physical run covers logical bytes");
            let physical_len =
                u64::try_from(len.get()).map_err(|_| DmaAccessError::LengthOverflow)?;
            let physical_len = NonZeroU64::new(physical_len).expect("the run is nonempty");
            let addr = windows.map_range(run.start, physical_len, effective)?;
            segments.push(DmaSegment::new(addr, len));
            remaining -= len.get();
        }
        validate_segments(effective, &segments)?;
        // Verified windows produced these segments, with no IOVA installed.
        Ok(SharedBinding {
            segments: segments.into_boxed_slice(),
            _owner: BindingOwner::Direct {
                _pages: pages,
                _device: self.clone(),
            },
        })
    }
}

fn run_last_byte(run: &DmaPhysRun) -> Result<u64, DmaAccessError> {
    let offset = u64::try_from(run.len.get() - 1).map_err(|_| DmaAccessError::LengthOverflow)?;
    run.start
        .as_u64()
        .checked_add(offset)
        .ok_or(DmaAccessError::LengthOverflow)
}
