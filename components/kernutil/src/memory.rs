use core::fmt::{Debug, Display};

use num_align::NumAlign;

#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct MemoryDescriptor {
    pub physical_start: usize,
    pub size_in_bytes: usize,
    pub memory_type: MemoryType,
}

impl MemoryDescriptor {
    pub fn new_with_range(range: core::ops::Range<usize>, memory_type: MemoryType) -> Self {
        MemoryDescriptor {
            physical_start: range.start,
            size_in_bytes: range.end - range.start,
            memory_type,
        }
    }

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
        }
    }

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
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MemoryType {
    #[default]
    Free,
    Ram,
    KImage,
    Reserved,
    Mmio,
    PerCpuData,
    /// Memory owned by this boot stage, distinct from firmware reservations.
    BootData,
    /// Previous execution context, unavailable until the receiver takes over.
    BootReclaimable,
    /// Firmware reservation that must stay outside every mapping.
    ///
    /// Device-tree `no-map` reservations describe memory the operating system
    /// must neither allocate nor reach through a direct map. It is stricter
    /// than [`MemoryType::Reserved`], which is reserved but still mapped.
    ReservedNoMap,
}

impl Display for MemoryType {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let s = match self {
            MemoryType::Free => "Free  ",
            MemoryType::Ram => "RAM   ",
            MemoryType::KImage => "KImg  ",
            MemoryType::Reserved => "Rsv   ",
            MemoryType::Mmio => "MMIO  ",
            MemoryType::PerCpuData => "PerCPU",
            MemoryType::BootData => "Boot  ",
            MemoryType::BootReclaimable => "Retire",
            MemoryType::ReservedNoMap => "NoMap ",
        };
        write!(f, "{}", s)
    }
}

impl ranges_ext::RangeOp for MemoryDescriptor {
    type Kind = MemoryType;

    type Type = usize;

    fn range(&self) -> core::ops::Range<Self::Type> {
        self.physical_start..(self.physical_start + self.size_in_bytes)
    }

    fn kind(&self) -> Self::Kind {
        self.memory_type
    }

    fn overwritable(&self, other: &Self) -> bool {
        match self.memory_type {
            // Free RAM is the only kind a later owner may claim outright.
            MemoryType::Free => true,
            // A firmware `no-map` claim narrows an ordinary reservation, so the
            // same range can move to the stricter kind but never back again.
            MemoryType::Reserved => other.memory_type == MemoryType::ReservedNoMap,
            _ => false,
        }
    }

    fn clone_with_range(&self, range: core::ops::Range<Self::Type>) -> Self {
        MemoryDescriptor {
            physical_start: range.start,
            size_in_bytes: range.end - range.start,
            memory_type: self.memory_type,
        }
    }
}

#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct PageTableInfo {
    pub asid: usize,
    pub addr: usize,
}

impl PageTableInfo {
    pub const fn zero() -> Self {
        PageTableInfo { asid: 0, addr: 0 }
    }
}
