//! CPU hardware identity, cache geometry, and topology discovery.

/// Maximum number of cache leaves captured from one CPU without allocation.
pub const MAX_CACHE_LEAVES: usize = 16;

/// Architectural cache type matching Linux `enum cache_type`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CacheType {
    /// Data cache.
    Data,
    /// Instruction cache.
    Instruction,
    /// Unified data and instruction cache.
    Unified,
}

impl CacheType {
    /// Returns the Linux sysfs `type` string.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Data => "Data",
            Self::Instruction => "Instruction",
            Self::Unified => "Unified",
        }
    }
}

/// Sharing relationship reported by the architecture for a cache leaf.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CacheSharing {
    /// Private to the owning CPU.
    Private,
    /// Shared across CPUs whose hardware IDs match above the low `shift` bits.
    IdShift {
        /// Number of low hardware-ID bits ignored when grouping sharers.
        shift: u32,
    },
    /// Shared across CPUs belonging to the same NUMA node.
    SameNode,
    /// Hardware registers did not report a sharing domain for this leaf.
    Unspecified,
}

/// Structured description of one cache leaf discovered on a single CPU.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CacheLeaf {
    /// Cache level (1 = L1, 2 = L2, ...).
    pub level: u32,
    /// Cache type (data, instruction, or unified).
    pub cache_type: CacheType,
    /// Total cache size in bytes, if reported.
    pub size: Option<u32>,
    /// Coherency line size in bytes, if reported.
    pub line_size: Option<u32>,
    /// Number of sets, if reported.
    pub sets: Option<u32>,
    /// Ways of associativity, if reported.
    pub ways: Option<u32>,
    /// Physical line partitions (lines per tag), if reported.
    pub partition: Option<u32>,
    /// Architecture-reported sharing scope.
    pub sharing: CacheSharing,
}

/// Fixed-capacity buffer of cache leaves safe to fill in hard-IRQ context.
#[derive(Clone, Copy, Debug)]
pub struct CacheLeaves {
    entries: [Option<CacheLeaf>; MAX_CACHE_LEAVES],
    len: usize,
}

impl Default for CacheLeaves {
    fn default() -> Self {
        Self::new()
    }
}

impl CacheLeaves {
    /// Creates an empty cache leaf buffer.
    pub const fn new() -> Self {
        Self {
            entries: [None; MAX_CACHE_LEAVES],
            len: 0,
        }
    }

    /// Appends a leaf if capacity remains. Returns `true` when stored.
    pub fn push(&mut self, leaf: CacheLeaf) -> bool {
        if self.len >= MAX_CACHE_LEAVES {
            return false;
        }
        self.entries[self.len] = Some(leaf);
        self.len += 1;
        true
    }

    /// Returns the number of stored leaves.
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` when no leaves were stored.
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Iterates over the stored leaves in discovery order.
    pub fn iter(&self) -> impl Iterator<Item = &CacheLeaf> {
        self.entries[..self.len].iter().filter_map(Option::as_ref)
    }
}

/// Per-CPU topology identifiers read from architectural registers.
///
/// Fields left as `None` mean the current architecture does not expose that
/// level without firmware tables (e.g. ACPI PPTT/SRAT or FDT `cpu-map`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CpuTopologySample {
    /// Physical package (socket) identifier.
    pub package_id: Option<u32>,
    /// Die identifier within the package.
    pub die_id: Option<u32>,
    /// Cluster/module identifier within the die or package.
    pub cluster_id: Option<u32>,
    /// Physical core identifier within its parent domain.
    pub core_id: Option<u32>,
    /// Hardware thread (SMT) identifier within its core.
    pub thread_id: Option<u32>,
}

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
pub use crate::arch::current::capability::has_hypervisor_extension;
#[cfg(target_arch = "loongarch64")]
pub use crate::arch::current::capability::read_cpucfg;
#[cfg(all(target_arch = "riscv64", feature = "virtualization"))]
pub use crate::arch::current::capability::vector_register_bytes;
#[cfg(target_arch = "x86_64")]
pub use crate::arch::current::capability::{
    CpuId, CpuidResult, Hypervisor, cpuid, physical_address_bits,
};
#[cfg(target_arch = "aarch64")]
pub use crate::arch::current::capability::{
    IdRegister, Midr, physical_address_bits, read_midr_el1, read_mpidr_el1,
};
pub use crate::arch::current::capability::{discover_cache_leaves, discover_cpu_topology};
