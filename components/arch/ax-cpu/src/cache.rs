//! CPU cache maintenance.

pub use crate::arch::current::cache::*;

/// A checked byte range for CPU cache maintenance.
/// Construction validates arithmetic, not mapping or memory ownership.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ByteRange {
    start: usize,
    last: Option<usize>,
}

/// Cache maintenance action for one region produced by [`plan_dcache_invalidate`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InvalidateAction {
    /// Discards complete cache lines without writing them back.
    Invalidate,
    /// Writes dirty bytes back before discarding a partial cache line.
    CleanInvalidate,
}

/// One contiguous cache-line-aligned sub-region to maintain during invalidation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InvalidateRegion {
    /// Maintenance action required for this sub-region.
    pub action: InvalidateAction,
    /// First address of the cache-line-aligned sub-region.
    pub start: usize,
    /// Byte length of the sub-region, always a nonzero multiple of `line_size`.
    pub len: usize,
}

/// Splits a byte range into aligned invalidation regions without discarding
/// adjacent dirty bytes that share an edge cache line.
///
/// Partial edge lines use [`InvalidateAction::CleanInvalidate`] while complete
/// interior lines use [`InvalidateAction::Invalidate`]. A partial range inside
/// a single line collapses to one clean-and-invalidate region.
pub fn plan_dcache_invalidate(
    start: usize,
    size: usize,
    line_size: usize,
) -> [Option<InvalidateRegion>; 3] {
    assert!(line_size.is_power_of_two());
    let range = ByteRange::new(start, size).expect("cache range wraps the address space");
    range.plan_invalidate(line_size)
}

fn plan_dcache_invalidate_inclusive(
    start: usize,
    last: usize,
    line_size: usize,
) -> [Option<InvalidateRegion>; 3] {
    assert!(line_size.is_power_of_two());
    let mask = line_size - 1;
    let first_line = start & !mask;
    let last_line = last & !mask;
    let start_unaligned = start & mask != 0;
    let end_unaligned = (last & mask) != mask;
    if first_line == last_line {
        let action = if start_unaligned || end_unaligned {
            InvalidateAction::CleanInvalidate
        } else {
            InvalidateAction::Invalidate
        };
        let region = Some(InvalidateRegion {
            action,
            start: first_line,
            len: line_size,
        });
        return if action == InvalidateAction::CleanInvalidate {
            [region, None, None]
        } else {
            [None, region, None]
        };
    }
    let mut regions = [None; 3];
    if start_unaligned {
        regions[0] = Some(InvalidateRegion {
            action: InvalidateAction::CleanInvalidate,
            start: first_line,
            len: line_size,
        });
    }
    let first_full = if start_unaligned {
        first_line + line_size
    } else {
        first_line
    };
    let last_full = if end_unaligned {
        last_line - line_size
    } else {
        last_line
    };
    if first_full <= last_full {
        regions[1] = Some(InvalidateRegion {
            action: InvalidateAction::Invalidate,
            start: first_full,
            len: (last_full - first_full) + line_size,
        });
    }
    if end_unaligned {
        regions[2] = Some(InvalidateRegion {
            action: InvalidateAction::CleanInvalidate,
            start: last_line,
            len: line_size,
        });
    }
    regions
}

/// The requested cache byte range wraps the CPU address space.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CacheRangeOverflow;

impl core::fmt::Display for CacheRangeOverflow {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("cache range wraps the address space")
    }
}
impl core::error::Error for CacheRangeOverflow {}

impl ByteRange {
    /// Checks the inclusive endpoint. A zero-byte request touches no cache line.
    const fn new(start: usize, bytes: usize) -> Result<Self, CacheRangeOverflow> {
        let last = if bytes == 0 {
            None
        } else {
            match start.checked_add(bytes - 1) {
                Some(last) => Some(last),
                None => return Err(CacheRangeOverflow),
            }
        };
        Ok(Self { start, last })
    }

    #[cfg(any(
        target_arch = "aarch64",
        target_arch = "loongarch64",
        all(target_arch = "riscv64", feature = "riscv-thead-mae")
    ))]
    pub(crate) fn for_each_line(self, line_size: usize, mut operation: impl FnMut(usize)) {
        let Some(last) = self.last else { return };
        let mask = line_size - 1;
        let last_line = last & !mask;
        let mut line = self.start & !mask;
        loop {
            operation(line);
            if line == last_line {
                break;
            }
            line += line_size;
        }
    }

    pub(crate) fn plan_invalidate(self, line_size: usize) -> [Option<InvalidateRegion>; 3] {
        let Some(last) = self.last else {
            return [None; 3];
        };
        plan_dcache_invalidate_inclusive(self.start, last, line_size)
    }
}

/// A checked virtual byte range. Construction validates arithmetic, not mapping.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CacheRange(ByteRange);
impl CacheRange {
    /// Checks the inclusive endpoint; empty ranges perform no maintenance.
    pub const fn new(start: crate::VirtAddr, bytes: usize) -> Result<Self, CacheRangeOverflow> {
        match ByteRange::new(start.as_usize(), bytes) {
            Ok(range) => Ok(Self(range)),
            Err(error) => Err(error),
        }
    }
    /// Returns the first requested virtual byte.
    pub const fn start(self) -> crate::VirtAddr {
        crate::VirtAddr::from_usize(self.0.start)
    }
    /// Reports a zero-length request.
    pub const fn is_empty(self) -> bool {
        self.0.last.is_none()
    }
    #[cfg(any(target_arch = "aarch64", target_arch = "loongarch64"))]
    pub(crate) fn for_each_line(self, size: usize, operation: impl FnMut(usize)) {
        self.0.for_each_line(size, operation);
    }
    #[cfg(target_arch = "aarch64")]
    pub(crate) fn plan_invalidate(self, line_size: usize) -> [Option<InvalidateRegion>; 3] {
        self.0.plan_invalidate(line_size)
    }
}

/// A checked physical byte range for physical-address cache instructions.
#[cfg(all(target_arch = "riscv64", feature = "riscv-thead-mae"))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PhysicalCacheRange(ByteRange);
#[cfg(all(target_arch = "riscv64", feature = "riscv-thead-mae"))]
impl PhysicalCacheRange {
    /// Checks physical endpoint arithmetic without converting a virtual alias.
    pub const fn new(start: crate::PhysAddr, bytes: usize) -> Result<Self, CacheRangeOverflow> {
        match ByteRange::new(start.as_usize(), bytes) {
            Ok(range) => Ok(Self(range)),
            Err(error) => Err(error),
        }
    }
    /// Returns the first requested physical byte.
    pub const fn start(self) -> crate::PhysAddr {
        crate::PhysAddr::from_usize(self.0.start)
    }
    /// Reports a zero-length request.
    pub const fn is_empty(self) -> bool {
        self.0.last.is_none()
    }
    pub(crate) fn for_each_line(self, size: usize, operation: impl FnMut(usize)) {
        self.0.for_each_line(size, operation);
    }
    pub(crate) fn plan_invalidate(self, line_size: usize) -> [Option<InvalidateRegion>; 3] {
        self.0.plan_invalidate(line_size)
    }
}

/// Completes local translation and instruction synchronization for modified text.
/// The owner must first publish the modified bytes using
/// `clean_dcache_range_to_pou`, and coordinate any other CPUs executing this text.
pub fn sync_kernel_text(start: crate::VirtAddr, size: usize) {
    crate::mmu::flush_tlb_range(start, size);
    flush_icache_all();
}
