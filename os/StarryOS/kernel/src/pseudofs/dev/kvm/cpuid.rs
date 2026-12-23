//! Filtered `KVM_GET_SUPPORTED_CPUID` and `KVM_GET_MSR_INDEX_LIST` tables for
//! nested `x86_64` guests.

use alloc::vec::Vec;
use core::arch::x86_64::__cpuid_count;

use ax_cpu::virtualization::XstateLayout;
use kvm_uapi::{KVM_CPUID_FLAG_SIGNIFCANT_INDEX, KvmCpuidEntry2};

/// Architectural and paravirtualized MSRs advertised via `KVM_GET_MSR_INDEX_LIST`.
pub(crate) const SUPPORTED_MSRS: &[u32] = &[
    0x0000_0010, // IA32_TIME_STAMP_COUNTER
    0x0000_001b, // IA32_APIC_BASE
    0x0000_00fe, // IA32_MTRRCAP
    0x0000_0174, // IA32_SYSENTER_CS
    0x0000_0175, // IA32_SYSENTER_ESP
    0x0000_0176, // IA32_SYSENTER_EIP
    0x0000_0179, // IA32_MCG_CAP
    0x0000_017a, // IA32_MCG_STATUS
    0x0000_01a0, // IA32_MISC_ENABLE
    0x0000_01d9, // IA32_DEBUGCTL
    0x0000_0277, // IA32_PAT
    0x0000_02ff, // IA32_MTRR_DEF_TYPE
    0x0000_06e0, // IA32_TSC_DEADLINE
    0x4b56_4d00, // MSR_KVM_WALL_CLOCK_NEW
    0x4b56_4d01, // MSR_KVM_SYSTEM_TIME_NEW
    0xc000_0080, // IA32_EFER
    0xc000_0081, // IA32_STAR
    0xc000_0082, // IA32_LSTAR
    0xc000_0083, // IA32_CSTAR
    0xc000_0084, // IA32_FMASK
    0xc000_0100, // IA32_FS_BASE
    0xc000_0101, // IA32_GS_BASE
    0xc000_0102, // IA32_KERNEL_GS_BASE
    0xc000_0103, // IA32_TSC_AUX
    0xc001_0114, // MSR_VM_CR (reads report SVM disabled/locked in L2)
];

/// Feature MSRs advertised via `KVM_GET_MSR_FEATURE_INDEX_LIST`.
pub(crate) const SUPPORTED_FEATURE_MSRS: &[u32] = &[
    0x0000_010a, // IA32_ARCH_CAPABILITIES
];

/// Builds the host-backed `KVM_GET_SUPPORTED_CPUID` table while filtering out
/// nested virtualization and supervisor control bits that are intentionally
/// unexposed to L2 guests.
pub(crate) fn build_supported_cpuid() -> Vec<KvmCpuidEntry2> {
    let mut entries = Vec::with_capacity(80);
    // SAFETY: Ring-0 kernel thread reading invariant CPUID/CR4 state.
    let xstate = unsafe { XstateLayout::current() };
    let xcr0_mask = xstate.user_features();

    let leaf0 = __cpuid_count(0, 0);
    let max_basic = leaf0.eax.min(0x1f);
    for func in 0..=max_basic {
        match func {
            4 => {
                for sub in 0..16u32 {
                    let r = __cpuid_count(4, sub);
                    if r.eax & 0x1f == 0 {
                        break;
                    }
                    entries.push(entry(4, sub, KVM_CPUID_FLAG_SIGNIFCANT_INDEX, r));
                }
            }
            7 => {
                let mut r0 = __cpuid_count(7, 0);
                // Mask features requiring special nested VMCS/VMCB controls:
                // EBX: SGX(2), HLE(4), INVPCID(10), RTM(11), RDT-M(12), MPX(14), RDT-A(15)
                r0.ebx &= !((1 << 2)
                    | (1 << 4)
                    | (1 << 10)
                    | (1 << 11)
                    | (1 << 12)
                    | (1 << 14)
                    | (1 << 15));
                // Mask FSGSBASE(0), SMEP(7), and SMAP(20) in line with `CR4` filtering so L2
                // guests remain portable across nested virtualization runners.
                r0.ebx &= !((1 << 0) | (1 << 7) | (1 << 20));
                if xcr0_mask & (1 << 5) == 0 {
                    // Clear AVX-512 bits if host OSXSAVE did not enable AVX-512 banks.
                    r0.ebx &= !((1 << 16)
                        | (1 << 17)
                        | (1 << 21)
                        | (1 << 26)
                        | (1 << 27)
                        | (1 << 28)
                        | (1 << 30)
                        | (1 << 31));
                    r0.ecx &= !((1 << 1) | (1 << 6) | (1 << 11) | (1 << 12) | (1 << 14));
                }
                // ECX: UMIP(2), PKU(3), OSPKE(4), WAITPKG(5), CET_SS(7), TME(13), LA57(16), RDPID(22), BUS_LOCK(24), PKS(31)
                r0.ecx &= !((1 << 2)
                    | (1 << 3)
                    | (1 << 4)
                    | (1 << 5)
                    | (1 << 7)
                    | (1 << 13)
                    | (1 << 16)
                    | (1 << 24)
                    | (1 << 31));
                // EDX: CET_IBT(20), AMX(22, 24, 25), ARCH_CAPABILITIES(29)
                r0.edx &= !((1 << 20) | (1 << 22) | (1 << 24) | (1 << 25));
                let sub_max = r0.eax.min(1);
                r0.eax = sub_max;
                entries.push(entry(7, 0, KVM_CPUID_FLAG_SIGNIFCANT_INDEX, r0));
                if sub_max >= 1 {
                    let mut r1 = __cpuid_count(7, 1);
                    r1.eax = 0;
                    r1.ebx = 0;
                    r1.ecx = 0;
                    r1.edx = 0;
                    entries.push(entry(7, 1, KVM_CPUID_FLAG_SIGNIFCANT_INDEX, r1));
                }
            }
            0xb | 0x1f => {
                for sub in 0..8u32 {
                    let r = __cpuid_count(func, sub);
                    if sub > 0 && ((r.ecx >> 8) & 0xff) == 0 {
                        break;
                    }
                    entries.push(entry(func, sub, KVM_CPUID_FLAG_SIGNIFCANT_INDEX, r));
                }
            }
            0xd => {
                if xcr0_mask != 0 {
                    let mut r0 = __cpuid_count(0xd, 0);
                    r0.eax &= xcr0_mask as u32;
                    r0.edx &= (xcr0_mask >> 32) as u32;
                    entries.push(entry(0xd, 0, KVM_CPUID_FLAG_SIGNIFCANT_INDEX, r0));

                    let mut r1 = __cpuid_count(0xd, 1);
                    // Advertise XSAVEOPT(0) and XSAVEEC(1) / XGETBV1(2), but mask XSAVES(3) and XFD(4)
                    // so L2 guests do not touch supervisor IA32_XSS MSRs.
                    r1.eax &= 0b0111;
                    r1.ecx = 0;
                    r1.edx = 0;
                    entries.push(entry(0xd, 1, KVM_CPUID_FLAG_SIGNIFCANT_INDEX, r1));

                    for sub in 2..63u32 {
                        if xcr0_mask & (1u64 << sub) == 0 {
                            continue;
                        }
                        let mut rs = __cpuid_count(0xd, sub);
                        rs.ecx &= !0b111;
                        if rs.eax != 0 {
                            entries.push(entry(0xd, sub, KVM_CPUID_FLAG_SIGNIFCANT_INDEX, rs));
                        }
                    }
                }
            }
            1 => {
                let mut r1 = __cpuid_count(1, 0);
                // ECX: mask MONITOR/MWAIT(3), DS-CPL(4), VMX(5), SMX(6), TM2(8), CNXT-ID(10),
                // SDBG(11), XTPR(14), PDCM(15), PCID(17), DCA(18).
                r1.ecx &= !((1 << 3)
                    | (1 << 4)
                    | (1 << 5)
                    | (1 << 6)
                    | (1 << 8)
                    | (1 << 10)
                    | (1 << 11)
                    | (1 << 14)
                    | (1 << 15)
                    | (1 << 17)
                    | (1 << 18));
                // Advertise X2APIC(21) and HYPERVISOR(31), while clearing TSC_DEADLINE(24)
                // so guests use `x86_vlapic`'s Initial-Count APIC timer mode.
                r1.ecx &= !(1 << 24);
                r1.ecx |= (1 << 21) | (1 << 31);
                if xcr0_mask == 0 {
                    r1.ecx &= !((1 << 26) | (1 << 27) | (1 << 28));
                }
                // EDX: mask DS(21), ACPI(22), SS(27), TM(29), PBE(31).
                r1.edx &= !((1 << 21) | (1 << 22) | (1 << 27) | (1 << 29) | (1 << 31));
                entries.push(entry(1, 0, 0, r1));
            }
            0xa => {
                // Disable architectural PMU in nested L2 to avoid unhandled PMU MSRs.
                entries.push(KvmCpuidEntry2 {
                    function: 0xa,
                    ..KvmCpuidEntry2::default()
                });
            }
            _ => {
                let r = __cpuid_count(func, 0);
                entries.push(entry(func, 0, 0, r));
            }
        }
    }

    // Paravirtualized KVM signature leaf 0x4000_0000 ("KVMKVMKVM\0\0\0"), features 0x4000_0001,
    // and virtual TSC frequency leaf 0x4000_0010 so L2 guests skip PIT calibration loops.
    let tsc_khz = super::vm::detect_host_tsc_khz().unwrap_or(2_500_000);
    entries.push(KvmCpuidEntry2 {
        function: 0x4000_0000,
        eax: 0x4000_0010,
        ebx: 0x4b4d_564b,
        ecx: 0x564b_4d56,
        edx: 0x0000_004d,
        ..KvmCpuidEntry2::default()
    });
    entries.push(KvmCpuidEntry2 {
        function: 0x4000_0001,
        eax: (1 << 0) | (1 << 1) | (1 << 3) | (1 << 24),
        ..KvmCpuidEntry2::default()
    });
    entries.push(KvmCpuidEntry2 {
        function: 0x4000_0010,
        eax: tsc_khz,
        ebx: 1_000_000, // 1 GHz virtual LAPIC bus timer frequency matching `x86_vlapic`
        ..KvmCpuidEntry2::default()
    });

    let ext0 = __cpuid_count(0x8000_0000, 0);
    let max_ext = ext0.eax.clamp(0x8000_0000, 0x8000_0021);
    for func in 0x8000_0000..=max_ext {
        match func {
            0x8000_0001 => {
                let mut r = __cpuid_count(0x8000_0001, 0);
                // Mask nested SVM(2), EXTAPIC(3), IBS(10), OSVW(9), SKINIT(12), WDT(13),
                // LWP(15), NODEID_MSR(19), TBM(21), TOPOEXT(22), PERFCTR_CORE(23), PERFCTR_NB(24),
                // DBX(26), PERFTSC(27), PCX_L2I(28), MONITORX(29), ADDRMASKEXT(30).
                r.ecx &= !((1 << 2)
                    | (1 << 3)
                    | (1 << 9)
                    | (1 << 10)
                    | (1 << 12)
                    | (1 << 13)
                    | (1 << 15)
                    | (1 << 19)
                    | (1 << 22)
                    | (1 << 23)
                    | (1 << 24)
                    | (1 << 26)
                    | (1 << 27)
                    | (1 << 28)
                    | (1 << 29)
                    | (1 << 30));
                // Preserve EDX architectural long-mode bits (NX, PDPE1GB, RDTSCP, LM) from host.
                entries.push(entry(func, 0, 0, r));
            }
            0x8000_000a | 0x8000_001f => {
                // Zero out SVM and SEV capability leaves for L2.
                entries.push(KvmCpuidEntry2 {
                    function: func,
                    ..KvmCpuidEntry2::default()
                });
            }
            0x8000_001d => {
                for sub in 0..8u32 {
                    let r = __cpuid_count(func, sub);
                    if r.eax & 0x1f == 0 {
                        break;
                    }
                    entries.push(entry(func, sub, KVM_CPUID_FLAG_SIGNIFCANT_INDEX, r));
                }
            }
            _ => {
                let r = __cpuid_count(func, 0);
                entries.push(entry(func, 0, 0, r));
            }
        }
    }

    entries
}

/// Builds the `KVM_GET_EMULATED_CPUID` list (features emulated purely in software).
pub(crate) fn build_emulated_cpuid() -> Vec<KvmCpuidEntry2> {
    alloc::vec![
        KvmCpuidEntry2 {
            function: 1,
            ecx: (1 << 21) | (1 << 31), // x2APIC, Hypervisor
            ..KvmCpuidEntry2::default()
        },
        KvmCpuidEntry2 {
            function: 7,
            flags: KVM_CPUID_FLAG_SIGNIFCANT_INDEX,
            ..KvmCpuidEntry2::default()
        },
    ]
}

fn entry(
    function: u32,
    index: u32,
    flags: u32,
    raw: core::arch::x86_64::CpuidResult,
) -> KvmCpuidEntry2 {
    KvmCpuidEntry2 {
        function,
        index,
        flags,
        eax: raw.eax,
        ebx: raw.ebx,
        ecx: raw.ecx,
        edx: raw.edx,
        padding: [0; 3],
    }
}
