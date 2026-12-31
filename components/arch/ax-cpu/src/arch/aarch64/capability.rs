//! AArch64 CPU identity.

/// Architectural MIDR_EL1 identity, independent of platform CPU numbering.
/// Cluster grouping and Linux PMU source names belong to the caller.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Midr(u64);

impl Midr {
    /// Reads this CPU's architectural identity.
    pub fn read() -> Self {
        Self(read_midr_el1())
    }

    /// Wraps a previously captured identity without accessing hardware.
    pub const fn from_raw(value: u64) -> Self {
        Self(value)
    }

    /// Returns the complete captured MIDR value.
    pub const fn raw(self) -> u64 {
        self.0
    }

    /// Returns the implementer code in bits 31:24.
    pub const fn implementer(self) -> u8 {
        (self.0 >> 24) as u8
    }

    /// Returns the implementation's part number in bits 15:4.
    pub const fn part_number(self) -> u16 {
        ((self.0 >> 4) & 0xfff) as u16
    }

    /// Returns the major revision in bits 23:20.
    pub const fn variant(self) -> u8 {
        ((self.0 >> 20) & 15) as u8
    }

    /// Returns the minor revision in bits 3:0.
    pub const fn revision(self) -> u8 {
        (self.0 & 15) as u8
    }
}

/// Reads the raw MIDR_EL1 identity of the current CPU.
pub fn read_midr_el1() -> u64 {
    let value;
    // SAFETY: callers of CPU primitives execute in privileged kernel context.
    unsafe {
        core::arch::asm!("mrs {}, MIDR_EL1", out(reg) value, options(nomem, nostack));
    }
    value
}

/// Raw architectural feature registers used by upper-layer capability policy.
/// Values are not filtered for any operating system's supported user context.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IdRegister {
    /// Processor features, including implemented exception levels and FP/SIMD.
    Pfr0,
    /// Instruction-set attributes, first group.
    Isar0,
    /// Instruction-set attributes, second group.
    Isar1,
    /// Memory-model attributes, first group.
    Mmfr0,
    /// Memory-model attributes, second group.
    Mmfr1,
    /// Memory-model attributes, third group.
    Mmfr2,
}

impl IdRegister {
    /// Reads this CPU's unmodified architectural feature value at a privileged EL.
    pub fn read(self) -> u64 {
        let value;
        // SAFETY: the CPU API is used in privileged context; these architectural
        // identification registers are read-only and do not transfer ownership.
        unsafe {
            match self {
                Self::Pfr0 => {
                    core::arch::asm!("mrs {}, ID_AA64PFR0_EL1", out(reg) value, options(nomem, nostack))
                }
                Self::Isar0 => {
                    core::arch::asm!("mrs {}, ID_AA64ISAR0_EL1", out(reg) value, options(nomem, nostack))
                }
                Self::Isar1 => {
                    core::arch::asm!("mrs {}, ID_AA64ISAR1_EL1", out(reg) value, options(nomem, nostack))
                }
                Self::Mmfr0 => {
                    core::arch::asm!("mrs {}, ID_AA64MMFR0_EL1", out(reg) value, options(nomem, nostack))
                }
                Self::Mmfr1 => {
                    core::arch::asm!("mrs {}, ID_AA64MMFR1_EL1", out(reg) value, options(nomem, nostack))
                }
                Self::Mmfr2 => {
                    core::arch::asm!("mrs {}, ID_AA64MMFR2_EL1", out(reg) value, options(nomem, nostack))
                }
            }
        }
        value
    }
}

/// Reads the raw MPIDR_EL1 affinity register of the current CPU.
pub fn read_mpidr_el1() -> u64 {
    let value;
    // SAFETY: callers execute in privileged kernel context; MPIDR_EL1 is read-only.
    unsafe {
        core::arch::asm!("mrs {}, MPIDR_EL1", out(reg) value, options(nomem, nostack));
    }
    value
}

/// Discovers cache leaves on the executing PE from `CLIDR_EL1` and `CCSIDR_EL1`.
///
/// The caller must prevent preemption/migration for the duration of this call
/// (e.g. hard-IRQ context via `run_on_cpu_sync`) because `CSSELR_EL1` is per-PE.
pub fn discover_cache_leaves() -> crate::capability::CacheLeaves {
    use core::arch::asm;

    use crate::capability::{CacheLeaf, CacheLeaves, CacheSharing, CacheType};

    let clidr: u64;
    // SAFETY: read-only architectural cache-level identification register.
    unsafe {
        asm!("mrs {}, clidr_el1", out(reg) clidr, options(nomem, nostack, preserves_flags));
    }
    let ccidx = ((IdRegister::Mmfr2.read() >> 20) & 0xf) != 0;

    let read_ccsidr = |level: u32, instr: bool| -> u64 {
        let sel = ((level as u64 - 1) << 1) | (instr as u64);
        let saved: u64;
        let val: u64;
        // SAFETY: caller prevents migration so CSSELR_EL1 save/select/read/restore
        // execute on the same PE.
        unsafe {
            asm!("mrs {}, csselr_el1", out(reg) saved, options(nomem, nostack, preserves_flags));
            asm!("msr csselr_el1, {}", in(reg) sel, options(nomem, nostack, preserves_flags));
            asm!("isb", options(nomem, nostack, preserves_flags));
            asm!("mrs {}, ccsidr_el1", out(reg) val, options(nomem, nostack, preserves_flags));
            asm!("msr csselr_el1, {}", in(reg) saved, options(nomem, nostack, preserves_flags));
            asm!("isb", options(nomem, nostack, preserves_flags));
        }
        val
    };

    let mut leaves = CacheLeaves::new();
    for level in 1u32..=7 {
        let ctype = (clidr >> (3 * (level - 1))) & 0x7;
        let found: &[(CacheType, bool)] = match ctype {
            0 => break,
            1 => &[(CacheType::Instruction, true)],
            2 => &[(CacheType::Data, false)],
            3 => &[(CacheType::Data, false), (CacheType::Instruction, true)],
            4 => &[(CacheType::Unified, false)],
            _ => break,
        };
        for &(cache_type, instr) in found {
            let ccsidr = read_ccsidr(level, instr);
            let (assoc, sets_raw) = if ccidx {
                (
                    ((ccsidr >> 3) & 0x1f_ffff) as u32,
                    ((ccsidr >> 32) & 0xff_ffff) as u32,
                )
            } else {
                (
                    ((ccsidr >> 3) & 0x3ff) as u32,
                    ((ccsidr >> 13) & 0x7fff) as u32,
                )
            };
            let line = 1u32 << (((ccsidr & 0x7) as u32) + 4);
            let ways = assoc + 1;
            let sets = sets_raw + 1;
            let size = line.checked_mul(sets).and_then(|v| v.checked_mul(ways));
            let _ = leaves.push(CacheLeaf {
                level,
                cache_type,
                size,
                line_size: Some(line),
                sets: Some(sets),
                ways: Some(ways),
                partition: Some(1),
                sharing: CacheSharing::Unspecified,
            });
        }
    }
    leaves
}

/// Discovers CPU topology IDs from `MPIDR_EL1` following Linux's
/// `arch/arm64/kernel/topology.c:store_cpu_topology()`.
pub fn discover_cpu_topology() -> crate::capability::CpuTopologySample {
    decode_mpidr_topology(read_mpidr_el1())
}

pub(crate) fn decode_mpidr_topology(mpidr: u64) -> crate::capability::CpuTopologySample {
    let u_bit = (mpidr >> 30) & 1 != 0;
    let mt_bit = (mpidr >> 24) & 1 != 0;
    let aff0 = (mpidr & 0xff) as u32;
    let aff1 = ((mpidr >> 8) & 0xff) as u32;
    let aff2 = ((mpidr >> 16) & 0xff) as u32;
    let aff3 = ((mpidr >> 32) & 0xff) as u32;

    if u_bit {
        crate::capability::CpuTopologySample {
            package_id: Some(0),
            die_id: None,
            cluster_id: None,
            core_id: Some(0),
            thread_id: None,
        }
    } else if mt_bit {
        crate::capability::CpuTopologySample {
            package_id: Some(aff2 | (aff3 << 8)),
            die_id: None,
            cluster_id: None,
            core_id: Some(aff1),
            thread_id: Some(aff0),
        }
    } else {
        crate::capability::CpuTopologySample {
            package_id: Some(aff1 | (aff2 << 8) | (aff3 << 16)),
            die_id: None,
            cluster_id: None,
            core_id: Some(aff0),
            thread_id: None,
        }
    }
}

/// Returns the implemented physical-address width from ID_AA64MMFR0_EL1.
/// Reserved encodings return None; consumers choose their supported format cap.
pub fn physical_address_bits() -> Option<usize> {
    match IdRegister::Mmfr0.read() & 15 {
        0 => Some(32),
        1 => Some(36),
        2 => Some(40),
        3 => Some(42),
        4 => Some(44),
        5 => Some(48),
        6 => Some(52),
        7 => Some(56),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::decode_mpidr_topology;

    #[test]
    fn mpidr_decoding_folds_aff2_and_aff3_into_package_id() {
        let u = decode_mpidr_topology((1 << 30) | 0x0302_01);
        assert_eq!(u.package_id, Some(0));
        assert_eq!(u.core_id, Some(0));
        assert_eq!(u.thread_id, None);

        let non_mt = decode_mpidr_topology((0x04 << 32) | (0x03 << 16) | (0x02 << 8) | 0x01);
        assert_eq!(non_mt.package_id, Some(0x0004_0302));
        assert_eq!(non_mt.core_id, Some(0x01));
        assert_eq!(non_mt.thread_id, None);

        let mt =
            decode_mpidr_topology((1 << 24) | (0x04 << 32) | (0x03 << 16) | (0x02 << 8) | 0x01);
        assert_eq!(mt.package_id, Some(0x0403));
        assert_eq!(mt.core_id, Some(0x02));
        assert_eq!(mt.thread_id, Some(0x01));
    }
}
