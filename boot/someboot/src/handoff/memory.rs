//! Allocation-free, transactional interval reconciliation for boot ownership.
use memory_kind::{FREE, MMIO, RAM, RESERVED};

use super::{
    HandoffError,
    protocol::{MAX_REGIONS, MemoryRegion},
};
use crate::boot_resources::{PAGE_SIZE, PhysicalRange};

/// Stable ownership codes used by both EFI and kexec boot maps.
pub mod memory_kind {
    #[cfg(not(target_os = "uefi"))]
    use crate::mem::MemoryType;

    /// Unused or free physical memory.
    pub const FREE: u32 = 0;
    /// General-purpose RAM.
    pub const RAM: u32 = 1;
    /// Range covered by the running kernel image.
    pub const KIMAGE: u32 = 2;
    /// Firmware-reserved or unavailable memory.
    pub const RESERVED: u32 = 3;
    /// Memory-mapped device registers.
    pub const MMIO: u32 = 4;
    /// Per-CPU runtime data.
    pub const PER_CPU: u32 = 5;
    /// Boot data that must stay pinned until handoff completes.
    pub const BOOT_DATA: u32 = 6;
    /// Boot memory that can be reclaimed after handoff.
    pub const RECLAIMABLE: u32 = 7;

    /// Encode ownership after the architecture has checked the mapping policy.
    /// Archive pages stay pinned like ordinary boot data until a verified receipt.
    #[cfg(not(target_os = "uefi"))]
    pub(crate) fn encode(kind: MemoryType) -> u32 {
        match kind {
            MemoryType::Free => FREE,
            MemoryType::Ram => RAM,
            MemoryType::KImage => KIMAGE,
            MemoryType::Reserved | MemoryType::FirmwareRuntime => RESERVED,
            MemoryType::Mmio => MMIO,
            MemoryType::PerCpuData => PER_CPU,
            MemoryType::BootData | MemoryType::ReclaimableInitramfs => BOOT_DATA,
            MemoryType::BootReclaimable => RECLAIMABLE,
        }
    }

    #[cfg(not(target_os = "uefi"))]
    pub(crate) fn decode(kind: u32) -> Option<MemoryType> {
        Some(match kind {
            FREE => MemoryType::Free,
            RAM => MemoryType::Ram,
            KIMAGE => MemoryType::KImage,
            RESERVED => MemoryType::Reserved,
            MMIO => MemoryType::Mmio,
            PER_CPU => MemoryType::PerCpuData,
            BOOT_DATA => MemoryType::BootData,
            RECLAIMABLE => MemoryType::BootReclaimable,
            _ => return None,
        })
    }
}

#[cfg(any(
    test,
    all(feature = "x86_64-elf", target_arch = "x86_64", target_os = "none")
))]
impl MemoryRegion {
    pub(super) const fn new(start: u64, len: u64, kind: u32) -> Self {
        Self {
            range: PhysicalRange::new(start, len),
            kind,
            reserved: 0,
        }
    }
}

#[cfg(any(test, all(target_arch = "x86_64", not(target_os = "uefi"))))]
pub(crate) fn slice_covers_kind(regions: &[MemoryRegion], range: PhysicalRange, kind: u32) -> bool {
    let Some(end) = range.end() else {
        return false;
    };
    // Validated source regions are disjoint but may arrive out of order.
    let mut cursor = range.start;
    while cursor < end {
        let Some(next) = regions.iter().find_map(|r| {
            let limit = r.range.end()?;
            (r.kind == kind && r.range.start <= cursor && cursor < limit).then_some(limit)
        }) else {
            return false;
        };
        cursor = next;
    }
    range.len != 0
}

#[derive(Clone)]
pub(crate) struct BootMap<const N: usize = MAX_REGIONS> {
    pub regions: [MemoryRegion; N],
    pub len: usize,
}
impl<const N: usize> BootMap<N> {
    pub const fn new() -> Self {
        Self {
            regions: [MemoryRegion {
                range: PhysicalRange::new(0, 0),
                kind: FREE,
                reserved: 0,
            }; N],
            len: 0,
        }
    }
    pub fn from_regions(regions: &[MemoryRegion]) -> Result<Self, HandoffError> {
        Self::from_iter(regions.iter().copied())
    }

    pub(crate) fn from_iter(
        regions: impl IntoIterator<Item = MemoryRegion>,
    ) -> Result<Self, HandoffError> {
        let mut map = Self::new();
        for region in regions {
            if region.range.len == 0
                || region.kind > memory_kind::RECLAIMABLE
                || region.reserved != 0
            {
                return Err(HandoffError::InvalidProtocol);
            }
            map.push(region)?;
        }
        map.regions[..map.len].sort_unstable_by_key(|r| r.range.start);
        // Physical zero is valid in a memory map, unlike an allocation.
        let mut end = 0;
        for region in &map.regions[..map.len] {
            if region.range.start < end
                || !region.range.start.is_multiple_of(PAGE_SIZE)
                || !region.range.len.is_multiple_of(PAGE_SIZE)
            {
                return Err(HandoffError::InvalidProtocol);
            }
            end = region.range.end().ok_or(HandoffError::InvalidProtocol)?;
        }
        Ok(map)
    }
    /// Checks contiguous coverage on a coalesced map, including physical zero.
    #[cfg(any(test, all(target_arch = "x86_64", efi, not(target_os = "uefi"))))]
    pub(crate) fn contains_kind(&self, start: u64, len: u64, kind: u32) -> bool {
        let Some(end) = start.checked_add(len) else {
            return false;
        };
        len != 0
            && self.regions[..self.len].iter().any(|region| {
                region.kind == kind
                    && region.range.start <= start
                    && region.range.end().is_some_and(|limit| end <= limit)
            })
    }

    fn push(&mut self, region: MemoryRegion) -> Result<(), HandoffError> {
        if region.range.len == 0 {
            return Ok(());
        }
        if self.len == N {
            return Err(HandoffError::InvalidProtocol);
        }
        self.regions[self.len] = region;
        self.len += 1;
        Ok(())
    }
    /// Reclassifies covered stage-owned RAM only. Firmware Reserved, MMIO and
    /// the Ram address-space envelope are not owned allocations, so an overlay
    /// cannot turn them into reclaimable boot memory or claim them for a target.
    /// Only the first/last overlapping regions can split: a contiguous overlay
    /// adds at most two boundaries, even when it spans many existing regions.
    /// Build a candidate first: overflow or a protected overlap leaves self intact.
    pub fn assign(&mut self, range: PhysicalRange, kind: u32) -> Result<(), HandoffError> {
        self.assign_if(range, kind, |_| true)
    }

    /// Transactionally reclassifies a fully covered range with explicit ownership.
    pub(crate) fn assign_if(
        &mut self,
        range: PhysicalRange,
        kind: u32,
        owned: impl Fn(u32) -> bool,
    ) -> Result<(), HandoffError> {
        // Ordinary handoffs may only release BootData with a late receipt.
        self.reclassify(range, kind, |source| {
            owned(source) && (kind != FREE || source == memory_kind::BOOT_DATA)
        })
    }

    /// Replay one acknowledged allocator transfer from the previous hot boot.
    #[cfg(not(target_os = "uefi"))]
    pub(crate) fn reclaim_kexec(&mut self, range: PhysicalRange) -> Result<(), HandoffError> {
        self.reclassify(range, FREE, |source| source == memory_kind::RECLAIMABLE)
    }

    fn reclassify(
        &mut self,
        range: PhysicalRange,
        kind: u32,
        owned: impl Fn(u32) -> bool,
    ) -> Result<(), HandoffError> {
        if !range.valid()
            || !range.start.is_multiple_of(PAGE_SIZE)
            || !range.len.is_multiple_of(PAGE_SIZE)
        {
            return Err(HandoffError::InvalidProtocol);
        }
        let end = range.end().ok_or(HandoffError::InvalidProtocol)?;
        let mut cursor = range.start;
        let mut next = Self::new();
        for region in &self.regions[..self.len] {
            let a = region.range.start;
            let b = region.range.end().ok_or(HandoffError::InvalidProtocol)?;
            if a >= end || b <= range.start {
                next.push(*region)?;
                continue;
            }
            let lo = a.max(range.start);
            let hi = b.min(end);
            if !owned(region.kind) || lo != cursor || matches!(region.kind, RESERVED | MMIO | RAM) {
                return Err(HandoffError::InvalidProtocol);
            }
            cursor = hi;
            next.push(MemoryRegion {
                range: PhysicalRange::new(a, lo - a),
                ..*region
            })?;
            next.push(MemoryRegion {
                range: PhysicalRange::new(lo, hi - lo),
                kind,
                reserved: 0,
            })?;
            next.push(MemoryRegion {
                range: PhysicalRange::new(hi, b - hi),
                ..*region
            })?;
        }
        if cursor != end {
            return Err(HandoffError::InvalidProtocol);
        }
        next.coalesce();
        *self = next;
        Ok(())
    }

    /// Only pages owned by the published archive may leave the pinned boot data.
    #[cfg(any(test, not(target_os = "uefi")))]
    pub(crate) fn reclaim_initramfs(
        &mut self,
        archive: Option<PhysicalRange>,
        returned: PhysicalRange,
    ) -> Result<(), HandoffError> {
        if !archive.is_some_and(|archive| archive.contains(returned)) {
            return Err(HandoffError::InvalidProtocol);
        }
        self.assign(returned, FREE)
    }

    pub fn coalesce(&mut self) {
        let mut out = 0;
        for i in 0..self.len {
            let region = self.regions[i];
            if out != 0
                && self.regions[out - 1].kind == region.kind
                && self.regions[out - 1].range.end() == Some(region.range.start)
            {
                self.regions[out - 1].range.len += region.range.len;
            } else {
                self.regions[out] = region;
                out += 1;
            }
        }
        self.len = out;
    }
}

#[cfg(test)]
mod tests {
    use memory_kind::{BOOT_DATA, RECLAIMABLE};

    use super::*;

    #[test]
    fn warm_reserved_ranges_cover_contiguous_pages() {
        let region = |start, len, kind| MemoryRegion {
            range: PhysicalRange::new(start, len),
            kind,
            ..MemoryRegion::default()
        };
        let mut record = crate::handoff::protocol::HandoffRecord::empty();
        record.memory_map[..5].copy_from_slice(&[
            region(0x1000, 0x1000, memory_kind::RESERVED),
            region(0, 0x1000, memory_kind::RESERVED),
            region(0x2000, 0x1000, memory_kind::FREE),
            region(0x4000, 0x1000, RESERVED),
            region(0x6000, 0x1000, RESERVED),
        ]);
        record.memory_map_len = 5;
        let map = record.receiver_map(&[]).unwrap();

        assert_eq!(map.len, 4);
        for (start, len, kind, expected) in [
            (0, 0x2000, RESERVED, true),
            (0x800, 0x1800, RESERVED, true),
            (0x2000, 0x1000, FREE, true),
            (0x1000, 0x1001, RESERVED, false),
            (0x4000, 0x3000, RESERVED, false),
            (0x1000, 0, RESERVED, false),
            (0x1000, u64::MAX, RESERVED, false),
        ] {
            assert_eq!(
                slice_covers_kind(
                    &record.memory_map[..5],
                    PhysicalRange::new(start, len),
                    kind
                ),
                expected
            );
            assert_eq!(map.contains_kind(start, len, kind), expected);
        }
    }

    #[test]
    fn initramfs_reclaim_only_marks_pages_within_the_boot_archive_free() {
        let archive = PhysicalRange::new(0x3000, 0x2000);
        let range = PhysicalRange::new(0x2000, 0x4000);
        let mut map = BootMap::<MAX_REGIONS>::from_regions(&[MemoryRegion {
            range,
            kind: BOOT_DATA,
            reserved: 0,
        }])
        .unwrap();

        for (source, returned) in [
            (None, archive),
            (Some(archive), PhysicalRange::new(0x2000, 0x2000)),
        ] {
            assert_eq!(
                map.reclaim_initramfs(source, returned),
                Err(HandoffError::InvalidProtocol)
            );
            assert_eq!(map.len, 1);
            assert_eq!(map.regions[0].kind, BOOT_DATA);
            assert_eq!(map.regions[0].range, range);
        }

        for kind in [
            memory_kind::KIMAGE,
            memory_kind::PER_CPU,
            RECLAIMABLE,
            RESERVED,
            RAM,
            MMIO,
        ] {
            let mut protected = map.clone();
            protected.regions[0].kind = kind;
            assert_eq!(
                protected.reclaim_initramfs(Some(archive), archive),
                Err(HandoffError::InvalidProtocol)
            );
            assert_eq!(protected.regions[0].kind, kind);
        }

        let returned = PhysicalRange::new(0x4000, 0x1000);
        map.reclaim_initramfs(Some(archive), returned).unwrap();
        assert_eq!(map.regions[1].kind, FREE);
        assert_eq!(map.regions[1].range, returned);
        // Neither an exact duplicate nor a partially overlapping receipt can
        // free pages twice or release the still-retained prefix.
        for duplicate in [returned, archive] {
            assert_eq!(
                map.reclaim_initramfs(Some(archive), duplicate),
                Err(HandoffError::InvalidProtocol)
            );
            assert_eq!(map.regions[0].kind, BOOT_DATA);
            assert_eq!(map.regions[0].range.end(), Some(returned.start));
            assert_eq!(map.regions[1].range, returned);
        }
    }

    #[test]
    fn assignment_preserves_survivors_and_firmware_on_failure() {
        let mut map = BootMap::<MAX_REGIONS>::from_regions(&[
            MemoryRegion {
                range: PhysicalRange::new(4096, 8 * 4096),
                kind: RECLAIMABLE,
                reserved: 0,
            },
            MemoryRegion {
                range: PhysicalRange::new(9 * 4096, 4096),
                kind: RESERVED,
                reserved: 0,
            },
        ])
        .unwrap();
        map.assign(PhysicalRange::new(3 * 4096, 2 * 4096), BOOT_DATA)
            .unwrap();
        assert!(!map.regions[..map.len].iter().any(|r| r.kind == FREE));
        let before = map.len;
        assert!(
            map.assign(PhysicalRange::new(8 * 4096, 2 * 4096), FREE)
                .is_err()
        );
        assert_eq!(map.len, before);
        assert_eq!(map.regions[0].kind, RECLAIMABLE);
        assert_eq!(map.regions[2].kind, RECLAIMABLE);
        assert_eq!(map.regions[1].kind, BOOT_DATA);
        assert_eq!(map.regions[3].kind, RESERVED);
        let first = MemoryRegion {
            range: PhysicalRange::new(0, 8192),
            kind: BOOT_DATA,
            reserved: 0,
        };
        for range in [
            PhysicalRange::new(4096, 8192),
            PhysicalRange::new(8193, 4096),
            PhysicalRange::new(8192, 4095),
            PhysicalRange::new(u64::MAX - 4095, 4096),
        ] {
            assert!(BootMap::<4>::from_regions(&[MemoryRegion { range, ..first }, first]).is_err());
        }
        let mut gap = BootMap::<4>::from_regions(&[
            MemoryRegion {
                range: PhysicalRange::new(12288, 4096),
                ..first
            },
            first,
        ])
        .unwrap();
        assert_eq!(
            gap.assign(PhysicalRange::new(4096, 12288), FREE),
            Err(HandoffError::InvalidProtocol)
        );
        assert_eq!(gap.regions[0].range, first.range);
        assert_eq!(gap.regions[0].kind, BOOT_DATA);
        // Too many splits fail without publishing a partially modified map.
        let regions: alloc::vec::Vec<_> = (0..MAX_REGIONS)
            .map(|i| MemoryRegion {
                range: PhysicalRange::new((i as u64 * 2 + 1) * 4096, 8192),
                kind: FREE,
                reserved: 0,
            })
            .collect();
        let mut full = BootMap::<MAX_REGIONS>::from_regions(&regions).unwrap();
        assert!(
            full.assign(PhysicalRange::new(8192, 4096), BOOT_DATA)
                .is_err()
        );
        assert_eq!(full.len, MAX_REGIONS);
        assert!(full.regions.iter().all(|r| r.kind == FREE));
    }
}
