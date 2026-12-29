//! x86_64 CPUID synthesis and architectural MSR emulation for `/dev/kvm`.

use alloc::vec::Vec;
use core::arch::x86_64::{__cpuid_count, CpuidResult};

use ax_cpu::virtualization::{SyscallRegisters, XstateLayout};
use ax_time::monotonic_time_nanos;

use super::abi::{KVM_CPUID_FLAG_SIGNIFCANT_INDEX, KvmCpuidEntry2};

const LEAF_HYPERVISOR_INFO: u32 = 0x4000_0000;
const LEAF_HYPERVISOR_FEATURE: u32 = 0x4000_0001;

// KVM paravirt MSRs
pub const MSR_KVM_WALL_CLOCK_NEW: u32 = 0x4b56_4d00;
pub const MSR_KVM_SYSTEM_TIME_NEW: u32 = 0x4b56_4d01;
pub const MSR_KVM_ASYNC_PF_EN: u32 = 0x4b56_4d02;
pub const MSR_KVM_STEAL_TIME: u32 = 0x4b56_4d03;
pub const MSR_KVM_PV_EOI_EN: u32 = 0x4b56_4d04;
pub const MSR_KVM_POLL_CONTROL: u32 = 0x4b56_4d05;

// Architectural x86 MSRs
pub const MSR_IA32_TSC: u32 = 0x0000_0010;
pub const MSR_IA32_PLATFORM_ID: u32 = 0x0000_0017;
pub const MSR_IA32_APIC_BASE: u32 = 0x0000_001B;
pub const MSR_IA32_FEATURE_CONTROL: u32 = 0x0000_003A;
pub const MSR_IA32_TSC_ADJUST: u32 = 0x0000_003B;
pub const MSR_IA32_BIOS_SIGN_ID: u32 = 0x0000_008B;
pub const MSR_IA32_MTRRCAP: u32 = 0x0000_00FE;
pub const MSR_IA32_SYSENTER_CS: u32 = 0x0000_0174;
pub const MSR_IA32_SYSENTER_ESP: u32 = 0x0000_0175;
pub const MSR_IA32_SYSENTER_EIP: u32 = 0x0000_0176;
pub const MSR_IA32_MCG_CAP: u32 = 0x0000_0179;
pub const MSR_IA32_MCG_STATUS: u32 = 0x0000_017A;
pub const MSR_IA32_MISC_ENABLE: u32 = 0x0000_01A0;
pub const MSR_IA32_PAT: u32 = 0x0000_0277;
pub const MSR_IA32_MTRR_DEF_TYPE: u32 = 0x0000_02FF;
pub const MSR_IA32_EFER: u32 = 0xC000_0080;
pub const MSR_IA32_STAR: u32 = 0xC000_0081;
pub const MSR_IA32_LSTAR: u32 = 0xC000_0082;
pub const MSR_IA32_CSTAR: u32 = 0xC000_0083;
pub const MSR_IA32_FMASK: u32 = 0xC000_0084;
pub const MSR_IA32_FS_BASE: u32 = 0xC000_0100;
pub const MSR_IA32_GS_BASE: u32 = 0xC000_0101;
pub const MSR_IA32_KERNEL_GS_BASE: u32 = 0xC000_0102;
pub const MSR_IA32_TSC_AUX: u32 = 0xC000_0103;

pub const SUPPORTED_MSR_INDICES: &[u32] = &[
    MSR_IA32_TSC,
    MSR_IA32_APIC_BASE,
    MSR_IA32_TSC_ADJUST,
    MSR_IA32_SYSENTER_CS,
    MSR_IA32_SYSENTER_ESP,
    MSR_IA32_SYSENTER_EIP,
    MSR_IA32_MISC_ENABLE,
    MSR_IA32_PAT,
    MSR_IA32_MTRR_DEF_TYPE,
    MSR_IA32_EFER,
    MSR_IA32_STAR,
    MSR_IA32_LSTAR,
    MSR_IA32_CSTAR,
    MSR_IA32_FMASK,
    MSR_IA32_FS_BASE,
    MSR_IA32_GS_BASE,
    MSR_IA32_KERNEL_GS_BASE,
    MSR_IA32_TSC_AUX,
    MSR_KVM_WALL_CLOCK_NEW,
    MSR_KVM_SYSTEM_TIME_NEW,
];

fn sanitize_cpuid_result(leaf: u32, subleaf: u32, mut res: CpuidResult) -> CpuidResult {
    match leaf {
        0 => {
            res.eax = res.eax.clamp(0x16, 0x1f);
        }
        1 => {
            // Expose APIC & HYPERVISOR; hide VMX, SMX, MONITOR, MWAIT, TSC_DEADLINE.
            const ECX_HIDE: u32 = (1 << 3)  // MONITOR
                | (1 << 5)   // VMX
                | (1 << 6)   // SMX
                | (1 << 7)   // EIST
                | (1 << 8)   // TM2
                | (1 << 14)  // xTPR
                | (1 << 15)  // PDCM
                | (1 << 18)  // DCA
                | (1 << 24); // TSC_DEADLINE
            const EDX_HIDE: u32 = (1 << 7)  // MCE
                | (1 << 14)  // MCA
                | (1 << 21)  // DS
                | (1 << 22)  // ACPI thermal
                | (1 << 27)  // SS
                | (1 << 29)  // TM
                | (1 << 31); // PBE
            res.ecx = (res.ecx & !ECX_HIDE) | (1 << 31) | (1 << 21); // HYPERVISOR | X2APIC
            res.edx = (res.edx & !EDX_HIDE) | (1 << 9); // APIC
        }
        0x7 if subleaf == 0 => {
            // Hide SGX (ebx[2]), WAITPKG (ecx[5]), LA57 (ecx[16]), PKU (ecx[3]/4).
            res.ebx &= !((1 << 2) | (1 << 14));
            res.ecx &= !((1 << 3) | (1 << 4) | (1 << 5) | (1 << 16));
        }
        0x0a => {
            // Hide PMU architectural counters cleanly so guests don't expect unemulated PMU MSRs.
            res = CpuidResult {
                eax: 0,
                ebx: 0,
                ecx: 0,
                edx: 0,
            };
        }
        0x15 => {
            if res.eax == 0 || res.ebx == 0 || res.ecx == 0 {
                res = CpuidResult {
                    eax: 1,
                    ebx: read_host_tsc_khz(),
                    ecx: 1_000,
                    edx: 0,
                };
            }
        }
        0x16 => {
            if res.eax == 0 {
                let mhz = (read_host_tsc_khz() / 1000).max(1000);
                res = CpuidResult {
                    eax: mhz,
                    ebx: mhz,
                    ecx: 100,
                    edx: 0,
                };
            }
        }
        LEAF_HYPERVISOR_INFO => {
            res = CpuidResult {
                eax: LEAF_HYPERVISOR_FEATURE,
                ebx: u32::from_le_bytes(*b"KVMK"),
                ecx: u32::from_le_bytes(*b"VMKV"),
                edx: u32::from_le_bytes(*b"M\0\0\0"),
            };
        }
        LEAF_HYPERVISOR_FEATURE => {
            // Report KVM signature without pvclock/asyncpf traps so guest uses native TSC/PIT/LAPIC.
            res = CpuidResult {
                eax: 0,
                ebx: 0,
                ecx: 0,
                edx: 0,
            };
        }
        0x8000_0001 => {
            // Hide SVM (ecx[2]).
            res.ecx &= !(1 << 2);
        }
        _ => {}
    }
    res
}

fn push_cpuid(out: &mut Vec<KvmCpuidEntry2>, leaf: u32, subleaf: u32, indexed: bool) {
    let raw = __cpuid_count(leaf, subleaf);
    let res = sanitize_cpuid_result(leaf, subleaf, raw);
    out.push(KvmCpuidEntry2 {
        function: leaf,
        index: subleaf,
        flags: if indexed {
            KVM_CPUID_FLAG_SIGNIFCANT_INDEX
        } else {
            0
        },
        eax: res.eax,
        ebx: res.ebx,
        ecx: res.ecx,
        edx: res.edx,
        padding: [0; 3],
    });
}

pub(super) fn supported_cpuid_entries() -> Vec<KvmCpuidEntry2> {
    let mut entries = Vec::new();
    let max_basic = __cpuid_count(0, 0).eax.clamp(0x16, 0x1f);

    for leaf in 0..=max_basic {
        match leaf {
            0x04 => {
                for sub in 0..16 {
                    let r = __cpuid_count(leaf, sub);
                    if (r.eax & 0x1f) == 0 {
                        break;
                    }
                    push_cpuid(&mut entries, leaf, sub, true);
                }
            }
            0x07 => {
                let max_sub = __cpuid_count(leaf, 0).eax.min(2);
                for sub in 0..=max_sub {
                    push_cpuid(&mut entries, leaf, sub, true);
                }
            }
            0x0b | 0x1f => {
                for sub in 0..4 {
                    let r = __cpuid_count(leaf, sub);
                    if sub > 0 && ((r.ecx >> 8) & 0xff) == 0 {
                        break;
                    }
                    push_cpuid(&mut entries, leaf, sub, true);
                }
            }
            0x0d => {
                // SAFETY: executed in kernel context with stable CPU.
                let layout = unsafe { XstateLayout::current() };
                let valid_mask = layout.user_features() | layout.supervisor_features();
                for sub in 0..64u32 {
                    if sub < 2 || (valid_mask & (1u64 << sub)) != 0 {
                        push_cpuid(&mut entries, leaf, sub, true);
                    }
                }
            }
            0x0f | 0x10 | 0x12 | 0x14 | 0x17 | 0x18 | 0x1b => {
                push_cpuid(&mut entries, leaf, 0, true);
            }
            _ => push_cpuid(&mut entries, leaf, 0, false),
        }
    }

    push_cpuid(&mut entries, LEAF_HYPERVISOR_INFO, 0, false);
    push_cpuid(&mut entries, LEAF_HYPERVISOR_FEATURE, 0, false);

    let max_ext = __cpuid_count(0x8000_0000, 0).eax.min(0x8000_0021);
    if max_ext >= 0x8000_0000 {
        for leaf in 0x8000_0000..=max_ext {
            push_cpuid(&mut entries, leaf, 0, false);
        }
    }
    entries
}

pub(super) fn emulated_cpuid_entries() -> Vec<KvmCpuidEntry2> {
    let mut entries = Vec::new();
    push_cpuid(&mut entries, LEAF_HYPERVISOR_INFO, 0, false);
    push_cpuid(&mut entries, LEAF_HYPERVISOR_FEATURE, 0, false);
    entries
}

pub(super) fn lookup_cpuid(
    table: Option<&[KvmCpuidEntry2]>,
    leaf: u32,
    subleaf: u32,
    guest_cr4: u64,
    apic_enabled: bool,
    x2apic_enabled: bool,
) -> CpuidResult {
    let mut res = if let Some(entries) = table {
        if let Some(found) = entries.iter().find(|e| {
            e.function == leaf
                && ((e.flags & KVM_CPUID_FLAG_SIGNIFCANT_INDEX) == 0 || e.index == subleaf)
        }) {
            CpuidResult {
                eax: found.eax,
                ebx: found.ebx,
                ecx: found.ecx,
                edx: found.edx,
            }
        } else {
            CpuidResult {
                eax: 0,
                ebx: 0,
                ecx: 0,
                edx: 0,
            }
        }
    } else {
        sanitize_cpuid_result(leaf, subleaf, __cpuid_count(leaf, subleaf))
    };

    if leaf == 1 {
        const CR4_OSXSAVE: u64 = 1 << 18;
        res.ecx &= !(1 << 5); // Never expose VMX
        if guest_cr4 & CR4_OSXSAVE != 0 {
            res.ecx |= 1 << 27;
        } else {
            res.ecx &= !(1 << 27);
        }
        if apic_enabled {
            res.edx |= 1 << 9;
        } else {
            res.edx &= !(1 << 9);
        }
        if x2apic_enabled {
            res.ecx |= 1 << 21;
        } else {
            res.ecx &= !(1 << 21);
        }
    }
    res
}

pub(super) struct GuestMsrState {
    pub tsc_offset: i64,
    pub tsc_adjust: u64,
    pub tsc_aux: u64,
    pub misc_enable: u64,
    pub pat: u64,
    pub sysenter_cs: u64,
    pub sysenter_esp: u64,
    pub sysenter_eip: u64,
    pub mtrr_def_type: u64,
    pub mtrr_fixed: [u64; 11],
    pub mtrr_phys_base: [u64; 8],
    pub mtrr_phys_mask: [u64; 8],
    pub kvm_wall_clock: u64,
    pub kvm_system_time: u64,
    pub mcg_status: u64,
}

impl Default for GuestMsrState {
    fn default() -> Self {
        Self {
            tsc_offset: 0,
            tsc_adjust: 0,
            tsc_aux: 0,
            misc_enable: 0x0000_0001, // fast strings enabled
            pat: 0x0007_0406_0007_0406,
            sysenter_cs: 0,
            sysenter_esp: 0,
            sysenter_eip: 0,
            mtrr_def_type: 0x0c06, // MTRR enabled, default WB
            mtrr_fixed: [0x0606_0606_0606_0606; 11],
            mtrr_phys_base: [0; 8],
            mtrr_phys_mask: [0; 8],
            kvm_wall_clock: 0,
            kvm_system_time: 0,
            mcg_status: 0,
        }
    }
}

pub(super) fn is_canonical_addr(addr: u64) -> bool {
    let sign = ((addr as i64) >> 47) as u64;
    sign == 0 || sign == u64::MAX
}

pub(super) fn read_host_tsc() -> u64 {
    // SAFETY: RDTSC is always valid at ring 0 on x86_64.
    unsafe { core::arch::x86_64::_rdtsc() }
}

pub(super) fn read_host_tsc_khz() -> u32 {
    let leaf15 = __cpuid_count(0x15, 0);
    if leaf15.eax != 0 && leaf15.ebx != 0 && leaf15.ecx != 0 {
        return ((u64::from(leaf15.ecx) * u64::from(leaf15.ebx) / u64::from(leaf15.eax)) / 1000)
            as u32;
    }
    let leaf16 = __cpuid_count(0x16, 0);
    if leaf16.eax != 0 {
        return leaf16.eax.saturating_mul(1000);
    }
    let t0 = monotonic_time_nanos();
    let tsc0 = read_host_tsc();
    let mut spins = 0u32;
    while monotonic_time_nanos().saturating_sub(t0) < 1_000_000 && spins < 10_000_000 {
        core::hint::spin_loop();
        spins += 1;
    }
    let dt_ns = monotonic_time_nanos().saturating_sub(t0).max(1);
    let dt_tsc = read_host_tsc().saturating_sub(tsc0);
    ((dt_tsc as u128 * 1_000_000) / dt_ns as u128).clamp(100_000, 10_000_000) as u32
}

pub(super) fn is_mtrr_fixed_msr(index: u32) -> Option<usize> {
    match index {
        0x250 => Some(0),
        0x258 => Some(1),
        0x259 => Some(2),
        0x268..=0x26F => Some(3 + (index - 0x268) as usize),
        _ => None,
    }
}

pub(super) fn get_msr_from_state(
    state: &GuestMsrState,
    index: u32,
    efer: u64,
    apic_base: u64,
    fs_base: u64,
    gs_base: u64,
    syscall: &SyscallRegisters,
) -> Option<u64> {
    if let Some(slot) = is_mtrr_fixed_msr(index) {
        return Some(state.mtrr_fixed[slot]);
    }
    if (0x200..0x210).contains(&index) {
        let pair = ((index - 0x200) / 2) as usize;
        return Some(if index & 1 == 0 {
            state.mtrr_phys_base[pair]
        } else {
            state.mtrr_phys_mask[pair]
        });
    }
    match index {
        MSR_IA32_TSC => Some((read_host_tsc() as i64).wrapping_add(state.tsc_offset) as u64),
        MSR_IA32_PLATFORM_ID => Some(0),
        MSR_IA32_APIC_BASE => Some(apic_base),
        MSR_IA32_FEATURE_CONTROL => Some(1), // Lock bit set, VMX disabled
        MSR_IA32_TSC_ADJUST => Some(state.tsc_adjust),
        MSR_IA32_BIOS_SIGN_ID => Some(0),
        MSR_IA32_MTRRCAP => Some(0x0508), // 8 var ranges, fixed MTRRs, WC supported
        MSR_IA32_SYSENTER_CS => Some(state.sysenter_cs),
        MSR_IA32_SYSENTER_ESP => Some(state.sysenter_esp),
        MSR_IA32_SYSENTER_EIP => Some(state.sysenter_eip),
        MSR_IA32_MCG_CAP => Some(0),
        MSR_IA32_MCG_STATUS => Some(state.mcg_status),
        MSR_IA32_MISC_ENABLE => Some(state.misc_enable),
        MSR_IA32_PAT => Some(state.pat),
        MSR_IA32_MTRR_DEF_TYPE => Some(state.mtrr_def_type),
        MSR_IA32_EFER => Some(efer),
        MSR_IA32_STAR => Some(syscall.star),
        MSR_IA32_LSTAR => Some(syscall.lstar),
        MSR_IA32_CSTAR => Some(syscall.cstar),
        MSR_IA32_FMASK => Some(syscall.fmask),
        MSR_IA32_FS_BASE => Some(fs_base),
        MSR_IA32_GS_BASE => Some(gs_base),
        MSR_IA32_KERNEL_GS_BASE => Some(syscall.kernel_gs_base),
        MSR_IA32_TSC_AUX => Some(state.tsc_aux),
        MSR_KVM_WALL_CLOCK_NEW => Some(state.kvm_wall_clock),
        MSR_KVM_SYSTEM_TIME_NEW => Some(state.kvm_system_time),
        MSR_KVM_ASYNC_PF_EN | MSR_KVM_STEAL_TIME | MSR_KVM_PV_EOI_EN | MSR_KVM_POLL_CONTROL => {
            Some(0)
        }
        0x140 | 0x345 | 0x400..=0x4ff | 0x600..=0x6ff => Some(0),
        _ => None,
    }
}

pub(super) fn sanitize_cpuid_entries(entries: &mut [KvmCpuidEntry2]) {
    for e in entries {
        if e.function == 1 {
            e.ecx &= !(1 << 5); // VMX always masked
        }
    }
}

#[cfg(test)]
mod tests {
    use ax_cpu::virtualization::SyscallRegisters;

    use super::{
        GuestMsrState, KvmCpuidEntry2, MSR_IA32_EFER, MSR_IA32_KERNEL_GS_BASE, MSR_IA32_PAT,
        get_msr_from_state, is_canonical_addr, sanitize_cpuid_entries,
    };

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn canonical_addr_checks_sign_extension() {
        assert!(is_canonical_addr(0));
        assert!(is_canonical_addr(0x0000_7fff_ffff_ffff));
        assert!(!is_canonical_addr(0x0000_8000_0000_0000));
        assert!(!is_canonical_addr(0xffff_7fff_ffff_ffff));
        assert!(is_canonical_addr(0xffff_8000_0000_0000));
        assert!(is_canonical_addr(u64::MAX));
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn unknown_msr_returns_none_while_known_msrs_return_values() {
        let state = GuestMsrState {
            pat: 0x0007_0406_0007_0406,
            ..GuestMsrState::default()
        };
        let syscall = SyscallRegisters {
            star: 0x1111,
            lstar: 0xffff_8000_0000_1000,
            cstar: 0,
            fmask: 0x200,
            kernel_gs_base: 0xffff_8000_0000_2000,
        };
        assert_eq!(
            get_msr_from_state(&state, MSR_IA32_PAT, 0x500, 0xfee0_0900, 1, 2, &syscall),
            Some(0x0007_0406_0007_0406)
        );
        assert_eq!(
            get_msr_from_state(&state, MSR_IA32_EFER, 0x500, 0xfee0_0900, 1, 2, &syscall),
            Some(0x500)
        );
        assert_eq!(
            get_msr_from_state(&state, MSR_IA32_KERNEL_GS_BASE, 0, 0, 0, 0, &syscall),
            Some(0xffff_8000_0000_2000)
        );
        assert_eq!(
            get_msr_from_state(&state, 0xdead_beef, 0, 0, 0, 0, &syscall),
            None
        );
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn sanitize_cpuid_masks_vmx_bit() {
        let mut entries = [KvmCpuidEntry2 {
            function: 1,
            ecx: 1 << 5 | 1 << 31,
            ..KvmCpuidEntry2::default()
        }];
        sanitize_cpuid_entries(&mut entries);
        assert_eq!(entries[0].ecx, 1 << 31);
    }
}
