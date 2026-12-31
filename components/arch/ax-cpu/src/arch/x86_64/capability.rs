//! Current CPU identification, raw CPUID leaves, cache, and topology discovery.

pub use core::arch::x86_64::CpuidResult;

pub use x86::cpuid::{CpuId, Hypervisor};

use crate::capability::{CacheLeaf, CacheLeaves, CacheSharing, CacheType, CpuTopologySample};

/// Reads one CPUID leaf and subleaf from the current CPU.
/// The caller interprets only leaves advertised by the corresponding maximum
/// basic or extended leaf and keeps CPU affinity when combining observations.
pub fn cpuid(leaf: u32, subleaf: u32) -> CpuidResult {
    core::arch::x86_64::__cpuid_count(leaf, subleaf)
}

/// Returns the implemented physical-address width, or None without leaf 80000008.
pub fn physical_address_bits() -> Option<usize> {
    (cpuid(0x8000_0000, 0).eax >= 0x8000_0008).then(|| (cpuid(0x8000_0008, 0).eax & 0xff) as usize)
}

/// Discovers cache leaves on the executing CPU using CPUID.
///
/// Checks the maximum basic/extended CPUID leaf before probing leaf 4,
/// AMD extended leaf `0x8000_001D`, or legacy leaf `0x2`.
pub fn discover_cache_leaves() -> CacheLeaves {
    let max_basic = cpuid(0, 0).eax;
    if max_basic >= 4 {
        let leaves = discover_cache_leaves_deterministic(4);
        if !leaves.is_empty() {
            return leaves;
        }
    }
    let max_ext = cpuid(0x8000_0000, 0).eax;
    if max_ext >= 0x8000_001d && (cpuid(0x8000_0001, 0).ecx & (1 << 22)) != 0 {
        let leaves = discover_cache_leaves_deterministic(0x8000_001d);
        if !leaves.is_empty() {
            return leaves;
        }
    }
    if max_basic >= 2 {
        return discover_cache_leaves_leaf2();
    }
    CacheLeaves::new()
}

fn discover_cache_leaves_deterministic(leaf: u32) -> CacheLeaves {
    let mut leaves = CacheLeaves::new();
    for subleaf in 0..u32::MAX {
        let r = cpuid(leaf, subleaf);
        let cache_type = match r.eax & 0x1f {
            1 => CacheType::Data,
            2 => CacheType::Instruction,
            3 => CacheType::Unified,
            _ => break,
        };
        let level = (r.eax >> 5) & 0x7;
        let threads_sharing = ((r.eax >> 14) & 0xfff) + 1;
        let line = (r.ebx & 0xfff) + 1;
        let partition = ((r.ebx >> 12) & 0x3ff) + 1;
        let ways = ((r.ebx >> 22) & 0x3ff) + 1;
        let sets = r.ecx.saturating_add(1);
        let size = sets
            .checked_mul(line)
            .and_then(|v| v.checked_mul(partition))
            .and_then(|v| v.checked_mul(ways));
        let sharing = if threads_sharing <= 1 {
            CacheSharing::Private
        } else {
            CacheSharing::IdShift {
                shift: threads_sharing.next_power_of_two().trailing_zeros(),
            }
        };
        if !leaves.push(CacheLeaf {
            level,
            cache_type,
            size,
            line_size: Some(line),
            sets: Some(sets),
            ways: Some(ways),
            partition: Some(partition),
            sharing,
        }) {
            break;
        }
    }
    leaves
}

fn leaf2_cache_descriptor(desc: u8) -> Option<(u32, CacheType, u32, u32)> {
    use CacheType::{Data, Instruction, Unified};
    const K: u32 = 1024;
    const M: u32 = 1024 * 1024;
    Some(match desc {
        0x06 => (1, Instruction, 8 * K, 32),
        0x08 => (1, Instruction, 16 * K, 32),
        0x09 => (1, Instruction, 32 * K, 64),
        0x0a => (1, Data, 8 * K, 32),
        0x0c => (1, Data, 16 * K, 32),
        0x0d => (1, Data, 16 * K, 64),
        0x0e => (1, Data, 24 * K, 64),
        0x21 => (2, Unified, 256 * K, 64),
        0x22 => (3, Unified, 512 * K, 64),
        0x23 => (3, Unified, M, 64),
        0x25 => (3, Unified, 2 * M, 64),
        0x29 => (3, Unified, 4 * M, 64),
        0x2c => (1, Data, 32 * K, 64),
        0x30 => (1, Instruction, 32 * K, 64),
        0x39 => (2, Unified, 128 * K, 64),
        0x3a => (2, Unified, 192 * K, 64),
        0x3b => (2, Unified, 128 * K, 64),
        0x3c => (2, Unified, 256 * K, 64),
        0x3d => (2, Unified, 384 * K, 64),
        0x3e => (2, Unified, 512 * K, 64),
        0x3f => (2, Unified, 256 * K, 64),
        0x41 => (2, Unified, 128 * K, 32),
        0x42 => (2, Unified, 256 * K, 32),
        0x43 => (2, Unified, 512 * K, 32),
        0x44 => (2, Unified, M, 32),
        0x45 => (2, Unified, 2 * M, 32),
        0x46 => (3, Unified, 4 * M, 64),
        0x47 => (3, Unified, 8 * M, 64),
        0x48 => (2, Unified, 3 * M, 64),
        0x49 => (3, Unified, 4 * M, 64),
        0x4a => (3, Unified, 6 * M, 64),
        0x4b => (3, Unified, 8 * M, 64),
        0x4c => (3, Unified, 12 * M, 64),
        0x4d => (3, Unified, 16 * M, 64),
        0x4e => (2, Unified, 6 * M, 64),
        0x60 => (1, Data, 16 * K, 64),
        0x66 => (1, Data, 8 * K, 64),
        0x67 => (1, Data, 16 * K, 64),
        0x68 => (1, Data, 32 * K, 64),
        0x78 => (2, Unified, M, 64),
        0x79 => (2, Unified, 128 * K, 64),
        0x7a => (2, Unified, 256 * K, 64),
        0x7b => (2, Unified, 512 * K, 64),
        0x7c => (2, Unified, M, 64),
        0x7d => (2, Unified, 2 * M, 64),
        0x7f => (2, Unified, 512 * K, 64),
        0x80 => (2, Unified, 512 * K, 64),
        0x82 => (2, Unified, 256 * K, 32),
        0x83 => (2, Unified, 512 * K, 32),
        0x84 => (2, Unified, M, 32),
        0x85 => (2, Unified, 2 * M, 32),
        0x86 => (2, Unified, 512 * K, 64),
        0x87 => (2, Unified, M, 64),
        0xd0 => (3, Unified, 512 * K, 64),
        0xd1 => (3, Unified, M, 64),
        0xd2 => (3, Unified, 2 * M, 64),
        0xd6 => (3, Unified, M, 64),
        0xd7 => (3, Unified, 2 * M, 64),
        0xd8 => (3, Unified, 4 * M, 64),
        0xdc => (3, Unified, 2 * M, 64),
        0xdd => (3, Unified, 4 * M, 64),
        0xde => (3, Unified, 8 * M, 64),
        0xe2 => (3, Unified, 2 * M, 64),
        0xe3 => (3, Unified, 4 * M, 64),
        0xe4 => (3, Unified, 8 * M, 64),
        0xea => (3, Unified, 12 * M, 64),
        0xeb => (3, Unified, 18 * M, 64),
        0xec => (3, Unified, 24 * M, 64),
        _ => return None,
    })
}

fn discover_cache_leaves_leaf2() -> CacheLeaves {
    let r = cpuid(2, 0);
    if r.eax & 0xff != 0x01 {
        return CacheLeaves::new();
    }

    #[derive(Clone, Copy, Default)]
    struct Acc {
        size: u32,
        line: u32,
    }
    let mut l1i = Acc::default();
    let mut l1d = Acc::default();
    let mut l2 = Acc::default();
    let mut l3 = Acc::default();

    for (reg_idx, reg) in [r.eax, r.ebx, r.ecx, r.edx].into_iter().enumerate() {
        if reg & 0x8000_0000 != 0 {
            continue;
        }
        for byte in 0..4 {
            if reg_idx == 0 && byte == 0 {
                continue;
            }
            let desc = ((reg >> (byte * 8)) & 0xff) as u8;
            if let Some((level, ctype, size, line)) = leaf2_cache_descriptor(desc) {
                let acc = match (level, ctype) {
                    (1, CacheType::Instruction) => &mut l1i,
                    (1, CacheType::Data) => &mut l1d,
                    (2, _) => &mut l2,
                    _ => &mut l3,
                };
                acc.size = acc.size.saturating_add(size);
                acc.line = line;
            }
        }
    }

    let mut leaves = CacheLeaves::new();
    let mut push = |acc: Acc, level: u32, cache_type: CacheType| {
        if acc.size > 0 {
            let _ = leaves.push(CacheLeaf {
                level,
                cache_type,
                size: Some(acc.size),
                line_size: (acc.line > 0).then_some(acc.line),
                sets: None,
                ways: None,
                partition: None,
                sharing: CacheSharing::Unspecified,
            });
        }
    };
    push(l1i, 1, CacheType::Instruction);
    push(l1d, 1, CacheType::Data);
    push(l2, 2, CacheType::Unified);
    push(l3, 3, CacheType::Unified);
    leaves
}

/// Discovers CPU topology IDs on the executing CPU using CPUID.
///
/// Prefers leaf `0x1F` (V2 Extended Topology), falls back to leaf `0x0B`
/// (Extended Topology), and finally legacy `CPUID.1` + `CPUID.4` core count.
pub fn discover_cpu_topology() -> CpuTopologySample {
    let max_basic = cpuid(0, 0).eax;
    if max_basic >= 0x1f && (cpuid(0x1f, 0).ebx & 0xffff) != 0 {
        return discover_topology_x2apic(0x1f);
    }
    if max_basic >= 0x0b && (cpuid(0x0b, 0).ebx & 0xffff) != 0 {
        return discover_topology_x2apic(0x0b);
    }
    if max_basic >= 1 {
        let leaf1 = cpuid(1, 0);
        let apic_id = leaf1.ebx >> 24;
        let htt = (leaf1.edx & (1 << 28)) != 0;
        let max_logical = if htt {
            ((leaf1.ebx >> 16) & 0xff).max(1)
        } else {
            1
        };
        let max_cores = if max_basic >= 4 {
            ((cpuid(4, 0).eax >> 26) & 0x3f) + 1
        } else {
            1
        };
        let smt_per_core = (max_logical / max_cores).max(1);
        let smt_shift = smt_per_core.next_power_of_two().trailing_zeros();
        let pkg_shift = max_logical.next_power_of_two().trailing_zeros();
        let smt_mask = if smt_shift == 0 {
            0
        } else {
            (1u32 << smt_shift) - 1
        };
        let core_mask = if pkg_shift <= smt_shift {
            0
        } else {
            (1u32 << (pkg_shift - smt_shift)) - 1
        };
        return CpuTopologySample {
            package_id: Some(apic_id >> pkg_shift),
            die_id: Some(0),
            cluster_id: None,
            core_id: Some((apic_id >> smt_shift) & core_mask),
            thread_id: Some(apic_id & smt_mask),
        };
    }
    CpuTopologySample::default()
}

fn discover_topology_x2apic(leaf: u32) -> CpuTopologySample {
    let mut apic_id = 0u32;
    let mut smt_shift = None;
    let mut core_shift = None;
    let mut cluster_shift = None;
    let mut die_shift = None;
    let mut highest_shift = 0u32;

    for subleaf in 0..32u32 {
        let r = cpuid(leaf, subleaf);
        let level_type = (r.ecx >> 8) & 0xff;
        if level_type == 0 {
            break;
        }
        apic_id = r.edx;
        let shift = r.eax & 0x1f;
        highest_shift = highest_shift.max(shift);
        match level_type {
            1 => smt_shift = Some(shift),
            2 => core_shift = Some(shift),
            3 => cluster_shift = Some(shift),
            5 => die_shift = Some(shift),
            _ => {}
        }
    }

    let mask_below = |shift: u32| -> u32 {
        if shift >= 32 {
            u32::MAX
        } else if shift == 0 {
            0
        } else {
            (1u32 << shift) - 1
        }
    };
    let field_between = |lo: u32, hi: u32| -> u32 {
        if hi <= lo {
            0
        } else {
            (apic_id >> lo) & mask_below(hi - lo)
        }
    };

    let t_shift = smt_shift.unwrap_or(0);
    let c_shift = core_shift.unwrap_or(highest_shift);
    let package_id = Some(if highest_shift >= 32 {
        0
    } else {
        apic_id >> highest_shift
    });
    let die_id = match die_shift {
        Some(ds) => Some(field_between(c_shift, ds)),
        None => Some(0),
    };
    let cluster_id = cluster_shift.map(|ms| field_between(c_shift, ms));
    let core_id = Some(field_between(t_shift, c_shift));
    let thread_id = smt_shift.map(|ss| apic_id & mask_below(ss));

    CpuTopologySample {
        package_id,
        die_id,
        cluster_id,
        core_id,
        thread_id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaf2_descriptors_match_linux_table() {
        const K: u32 = 1024;
        const M: u32 = 1024 * K;
        assert_eq!(
            leaf2_cache_descriptor(0x49),
            Some((3, CacheType::Unified, 4 * M, 64))
        );
        assert_eq!(
            leaf2_cache_descriptor(0xdc),
            Some((3, CacheType::Unified, 2 * M, 64))
        );
        assert_eq!(
            leaf2_cache_descriptor(0xdd),
            Some((3, CacheType::Unified, 4 * M, 64))
        );
        assert_eq!(
            leaf2_cache_descriptor(0xde),
            Some((3, CacheType::Unified, 8 * M, 64))
        );
        assert_eq!(
            leaf2_cache_descriptor(0x68),
            Some((1, CacheType::Data, 32 * K, 64))
        );
        assert_eq!(
            leaf2_cache_descriptor(0x78),
            Some((2, CacheType::Unified, M, 64))
        );
        assert_eq!(leaf2_cache_descriptor(0x00), None);
    }
}
