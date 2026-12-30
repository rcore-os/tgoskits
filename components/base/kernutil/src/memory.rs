use core::fmt::{Debug, Display};

use num_align::NumAlign;

#[derive(Debug, Clone, PartialEq, Eq)]
/// Describes one contiguous physical memory interval and its mapping policy.
pub struct MemoryDescriptor {
    /// Physical start address of the interval.
    pub physical_start: usize,
    /// Length of the interval in bytes.
    pub size_in_bytes: usize,
    /// Ownership and backing type of this interval.
    pub memory_type: MemoryType,
    /// Mapping policy independent of allocation ownership.
    pub mapping: MemoryMapping,
}

impl MemoryDescriptor {
    /// Creates a descriptor for `range`, deriving its mapping from `memory_type`.
    ///
    /// Panics if `range.start` is greater than `range.end`.
    pub fn new_with_range(range: core::ops::Range<usize>, memory_type: MemoryType) -> Self {
        MemoryDescriptor {
            physical_start: range.start,
            size_in_bytes: range.end - range.start,
            memory_type,
            mapping: memory_type.default_mapping(),
        }
    }

    /// Creates a descriptor whose range is expanded outward to `align` boundaries.
    pub fn new_with_range_aligned(
        range: core::ops::Range<usize>,
        memory_type: MemoryType,
        align: usize,
    ) -> Self {
        let start = range.start.align_down(align);
        let end = range.end.align_up(align);
        MemoryDescriptor {
            physical_start: start,
            size_in_bytes: end - start,
            memory_type,
            mapping: memory_type.default_mapping(),
        }
    }

    /// Creates a descriptor for `physical_start..physical_start + size_in_bytes`,
    /// expanded outward to `align` boundaries.
    pub fn new_aligned(
        physical_start: usize,
        size_in_bytes: usize,
        memory_type: MemoryType,
        align: usize,
    ) -> Self {
        let start = physical_start.align_down(align);
        let end = (physical_start + size_in_bytes).align_up(align);
        MemoryDescriptor {
            physical_start: start,
            size_in_bytes: end - start,
            memory_type,
            mapping: memory_type.default_mapping(),
        }
    }
}

impl Default for MemoryDescriptor {
    fn default() -> Self {
        Self::new_with_range(0..0, MemoryType::Free)
    }
}

/// Cache policy required for a physical mapping.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MemoryCache {
    /// Default cacheable mapping policy for RAM.
    #[default]
    Normal,
    /// Mapping without data-cache allocation, suitable for shared DMA buffers.
    Uncached,
    /// Device/MMIO mapping policy with device attributes.
    Device,
}

/// Permissions and cache policy for mappings of a physical resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryMapping {
    /// The physical interval is left unmapped.
    NoMap,
    /// The interval is mapped with explicit cache and access permissions.
    Mapped {
        /// Cache policy applied to the mapping.
        cache: MemoryCache,
        /// Whether writes are permitted through the mapping.
        writable: bool,
        /// Whether instruction fetches are permitted through the mapping.
        executable: bool,
    },
}

impl MemoryMapping {
    /// Returns the cache policy for a mapped interval, or `None` when unmapped.
    pub const fn cache(self) -> Option<MemoryCache> {
        match self {
            Self::NoMap => None,
            Self::Mapped { cache, .. } => Some(cache),
        }
    }
}

/// Ownership and intended use of a physical memory interval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MemoryType {
    /// Unallocated memory available to the allocator.
    #[default]
    Free,
    /// General-purpose allocatable RAM.
    Ram,
    /// Kernel image code or data.
    KImage,
    /// Memory reserved by firmware, hardware, or platform policy.
    Reserved,
    /// RAM or device memory owned by EFI Runtime Services.
    FirmwareRuntime,
    /// Memory-mapped I/O address range.
    Mmio,
    /// Per-CPU runtime data area.
    PerCpuData,
    /// Memory owned by this boot stage, distinct from firmware reservations.
    BootData,
    /// Archive pages returned to the allocator after consuming the initramfs.
    ReclaimableInitramfs,
    /// Previous execution context, unavailable until the receiver takes over.
    BootReclaimable,
}

impl MemoryType {
    /// Default mapping used by boot sources without explicit attributes.
    pub const fn default_mapping(self) -> MemoryMapping {
        let device = matches!(self, Self::Mmio);
        MemoryMapping::Mapped {
            cache: if device {
                MemoryCache::Device
            } else {
                MemoryCache::Normal
            },
            writable: true,
            executable: !matches!(self, Self::Free | Self::Mmio | Self::PerCpuData),
        }
    }
}

impl Display for MemoryType {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let s = match self {
            MemoryType::Free => "Free  ",
            MemoryType::Ram => "RAM   ",
            MemoryType::KImage => "KImg  ",
            MemoryType::Reserved => "Rsv   ",
            MemoryType::FirmwareRuntime => "EFI RT",
            MemoryType::Mmio => "MMIO  ",
            MemoryType::PerCpuData => "PerCPU",
            MemoryType::BootData => "Boot  ",
            MemoryType::ReclaimableInitramfs => "Initrd",
            MemoryType::BootReclaimable => "Retire",
        };
        write!(f, "{}", s)
    }
}

impl ranges_ext::RangeOp for MemoryDescriptor {
    type Kind = (MemoryType, MemoryMapping);

    type Type = usize;

    fn range(&self) -> core::ops::Range<Self::Type> {
        self.physical_start..(self.physical_start + self.size_in_bytes)
    }

    fn kind(&self) -> Self::Kind {
        (self.memory_type, self.mapping)
    }

    fn overwritable(&self, _other: &Self) -> bool {
        matches!(self.memory_type, MemoryType::Free)
    }

    fn clone_with_range(&self, range: core::ops::Range<Self::Type>) -> Self {
        MemoryDescriptor {
            physical_start: range.start,
            size_in_bytes: range.end - range.start,
            memory_type: self.memory_type,
            mapping: self.mapping,
        }
    }
}

#[derive(Debug, Clone, Copy)]
#[repr(C)]
/// Page-table address metadata passed to architecture paging code.
pub struct PageTableInfo {
    /// Address-space identifier associated with the page table.
    pub asid: usize,
    /// Physical base address of the page table.
    pub addr: usize,
}

impl PageTableInfo {
    /// Returns a zero-initialized page-table descriptor.
    pub const fn zero() -> Self {
        PageTableInfo { asid: 0, addr: 0 }
    }
}
