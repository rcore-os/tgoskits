//! LoongArch CPU configuration, cache, and topology discovery.

use crate::capability::{CacheLeaf, CacheLeaves, CacheSharing, CacheType, CpuTopologySample};

/// Reports the CPUCFG2 LVZ extension bit of the current CPU.
pub fn has_hypervisor_extension() -> bool {
    let config = read_cpucfg(2);
    config & (1 << 10) != 0
}

/// Reads an architectural CPUCFG word without applying operating-system policy.
pub fn read_cpucfg(index: usize) -> usize {
    let value;
    // SAFETY: CPUCFG reads immutable hardware identity and capability information.
    unsafe {
        core::arch::asm!("cpucfg {}, {}", out(reg) value, in(reg) index, options(nomem, nostack));
    }
    value
}

/// Discovers cache leaves on the executing CPU from `CPUCFG` leaves 16..=20.
///
/// Follows Linux `arch/loongarch/mm/cache.c` and
/// `arch/loongarch/kernel/cacheinfo.c`: preserves the per-level private bits
/// (`CPUCFG16`) instead of assuming L2+ is always system-wide.
pub fn discover_cache_leaves() -> CacheLeaves {
    let cfg16 = read_cpucfg(16) as u32;
    let mut leaves = CacheLeaves::new();
    let mut cfg_index = 17usize;

    let mut push_leaf = |level: u32, cache_type: CacheType, sharing: CacheSharing| {
        let word = read_cpucfg(cfg_index) as u32;
        cfg_index += 1;
        let ways = (word & 0xffff) + 1;
        let sets_log2 = (word >> 16) & 0xff;
        let line_log2 = (word >> 24) & 0x7f;
        let sets = (sets_log2 < 32).then(|| 1u32 << sets_log2);
        let line_size = (line_log2 < 32).then(|| 1u32 << line_log2);
        let size = sets
            .zip(line_size)
            .and_then(|(s, l)| s.checked_mul(l))
            .and_then(|v| v.checked_mul(ways));
        let _ = leaves.push(CacheLeaf {
            level,
            cache_type,
            size,
            line_size,
            sets,
            ways: Some(ways),
            partition: Some(1),
            sharing,
        });
    };

    // L1: I/U present (bit 0), unified (bit 1), D present (bit 2). Always core-private.
    if cfg16 & (1 << 0) != 0 {
        let ctype = if cfg16 & (1 << 1) != 0 {
            CacheType::Unified
        } else {
            CacheType::Instruction
        };
        push_leaf(1, ctype, CacheSharing::Private);
    }
    if cfg16 & (1 << 2) != 0 {
        push_leaf(1, CacheType::Data, CacheSharing::Private);
    }

    // L2 (shift 3) and L3 (shift 10):
    // bit +0: IU present, +1: IU unified, +2: IU private, +3: IU inclusive,
    // bit +4: D present,  +5: D private,  +6: D inclusive.
    let mut config = cfg16 >> 3;
    for level in 2u32..=3 {
        if config == 0 {
            break;
        }
        if config & (1 << 0) != 0 {
            let ctype = if config & (1 << 1) != 0 {
                CacheType::Unified
            } else {
                CacheType::Instruction
            };
            let sharing = if config & (1 << 2) != 0 {
                CacheSharing::Private
            } else {
                CacheSharing::SameNode
            };
            push_leaf(level, ctype, sharing);
        }
        if config & (1 << 4) != 0 {
            let sharing = if config & (1 << 5) != 0 {
                CacheSharing::Private
            } else {
                CacheSharing::SameNode
            };
            push_leaf(level, CacheType::Data, sharing);
        }
        config >>= 7;
    }

    leaves
}

/// LoongArch `CPUCFG` does not expose socket/package boundaries without
/// firmware tables (ACPI PPTT/SRAT or FDT `cpu-map`).
pub fn discover_cpu_topology() -> CpuTopologySample {
    CpuTopologySample::default()
}
