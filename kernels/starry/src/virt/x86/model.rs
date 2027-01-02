//! User-configured virtual CPU model. Only validated, per-vCPU state
//! crosses the entry boundary. Guest MSR instructions always trap.

use alloc::vec::Vec;

use ax_cpu::virtualization::SyscallRegisters;
use kvm_uapi::{KVM_CPUID_FLAG_SIGNIFCANT_INDEX, KvmCpuidEntry2 as Cpuid};

use super::{State, state};
use crate::{Errno, StarryResult};

pub(crate) const PHYS_BITS: u32 = 36;
const LINEAR_BITS: u32 = 48;
const ADDRESS_LEAF: u32 = 0x8000_0008;
const ADDRESS_WIDTHS: u32 = (LINEAR_BITS << 8) | PHYS_BITS;

const SYSENTER_CS: u32 = 0x174;
const SYSENTER_ESP: u32 = 0x175;
const SYSENTER_EIP: u32 = 0x176;
const PAT: u32 = 0x277;
const TSC: u32 = 0x10;
const APIC_BASE: u32 = 0x1b;
const EFER: u32 = 0xc000_0080;
const STAR: u32 = 0xc000_0081;
const LSTAR: u32 = 0xc000_0082;
const CSTAR: u32 = 0xc000_0083;
const FMASK: u32 = 0xc000_0084;
const FS_BASE: u32 = 0xc000_0100;
const GS_BASE: u32 = 0xc000_0101;
const KERNEL_GS_BASE: u32 = 0xc000_0102;
const LM: u32 = 1 << 29;
const NX: u32 = 1 << 20;
const SYSCALL: u32 = 1 << 11;

// Linux saves EFER and the FS/GS bases in SREGS, not this MSR list.
pub(crate) const INDICES: [u32; 10] = [
    TSC,
    SYSENTER_CS,
    SYSENTER_ESP,
    SYSENTER_EIP,
    PAT,
    STAR,
    LSTAR,
    CSTAR,
    FMASK,
    KERNEL_GS_BASE,
];

pub(super) fn canonical(address: u64) -> bool {
    matches!((address as i64) >> (LINEAR_BITS - 1), 0 | -1)
}

pub(crate) fn supported() -> [Cpuid; 5] {
    // Single CPU, four-level paging, legacy xstate. Never expose host
    // virtualization or features that need additional control registers.
    [
        Cpuid {
            function: 0,
            eax: 1,
            ebx: 0x756e6547,
            ecx: 0x6c65746e,
            edx: 0x49656e69,
            ..Cpuid::default()
        },
        Cpuid {
            function: 1,
            eax: 0x600,
            ebx: 0x10000,
            // FPU, PSE, TSC, MSR, PAE, CX8, APIC, PGE, CMOV, PAT, MMX, FXSR, SSE, SSE2.
            edx: 0x0781_a379,
            ..Cpuid::default()
        },
        Cpuid {
            function: 0x80000000,
            eax: ADDRESS_LEAF,
            ..Cpuid::default()
        },
        Cpuid {
            function: 0x8000_0001,
            edx: LM | NX | SYSCALL,
            ..Cpuid::default()
        },
        Cpuid {
            function: ADDRESS_LEAF,
            eax: ADDRESS_WIDTHS,
            ..Cpuid::default()
        },
    ]
}

#[derive(Default)]
pub(crate) struct Model {
    entries: Vec<Cpuid>,
    pub sysenter: [u64; 3],
    pub syscall: SyscallRegisters,
    pub pat: u64,
    pub tsc_offset: u64,
    pub started: bool,
}

impl Model {
    pub fn reset() -> Self {
        Self {
            pat: 0x0007040600070406,
            ..Self::default()
        }
    }

    pub fn set_cpuid(&mut self, entries: Vec<Cpuid>) -> StarryResult {
        // A partial table may omit this leaf. Check every supplied copy
        // before publishing the table, including indexed entries.
        if entries
            .iter()
            .any(|entry| entry.function == ADDRESS_LEAF && entry.eax & 0xffff != ADDRESS_WIDTHS)
        {
            return Err(Errno::EINVAL.into());
        }
        self.entries = entries;
        Ok(())
    }

    pub fn cpuid_entries(&self) -> &[Cpuid] {
        &self.entries
    }

    pub fn cpuid(&self, leaf: u32, sub: u32) -> [u32; 4] {
        self.entries
            .iter()
            .find(|entry| {
                entry.function == leaf
                    && (entry.flags & KVM_CPUID_FLAG_SIGNIFCANT_INDEX == 0 || entry.index == sub)
            })
            .map_or([0; 4], |e| [e.eax, e.ebx, e.ecx, e.edx])
    }
}

impl State {
    // Disabled paravirtual clocks accepted on VMM restore are not guest MSRs.
    pub(super) fn emulate_msr(&mut self, write: bool) -> bool {
        let index = self.regs.rcx as u32;
        if !matches!(index, APIC_BASE | EFER | FS_BASE | GS_BASE) && !INDICES.contains(&index) {
            return false;
        }
        let input = write.then_some((self.regs.rdx << 32) | u64::from(self.regs.rax as u32));
        // Userspace can restore MSRs before configuring CPUID. Guest
        // WRMSR must respect the CPU model selected by the VMM.
        if index == EFER
            && let Some(value) = input
        {
            let features = self.model.cpuid(0x8000_0001, 0)[3];
            if (value & (state::LME | state::LMA) != 0 && features & LM == 0)
                || (value & state::NXE != 0 && features & NX == 0)
            {
                return false;
            }
        }
        let Some(value) = self.msr(index, input) else {
            return false;
        };
        if !write {
            self.regs.rax = u64::from(value as u32);
            self.regs.rdx = value >> 32;
        }
        true
    }

    pub(crate) fn msr(&mut self, index: u32, set: Option<u64>) -> Option<u64> {
        let model = &mut self.model;
        match index {
            // The userspace LAPIC uses kvm_run.apic_base. x2APIC MSRs
            // require a different interrupt controller and are not exposed.
            APIC_BASE => {
                if let Some(new) = set {
                    if !state::valid_apic_base(new) {
                        return None;
                    }
                    self.sregs.apic_base = new;
                }
                Some(self.sregs.apic_base)
            }
            EFER => {
                if let Some(new) = set {
                    if !state::write_efer(&mut self.sregs, new) {
                        return None;
                    }
                    self.reload_sregs = true;
                }
                Some(self.sregs.efer)
            }
            STAR..=FMASK | FS_BASE..=KERNEL_GS_BASE => {
                let value = match index {
                    STAR => &mut model.syscall.star,
                    LSTAR => &mut model.syscall.lstar,
                    CSTAR => &mut model.syscall.cstar,
                    FMASK => &mut model.syscall.fmask,
                    FS_BASE => &mut self.sregs.fs.base,
                    GS_BASE => &mut self.sregs.gs.base,
                    _ => &mut model.syscall.kernel_gs_base,
                };
                if let Some(new) = set {
                    let valid = match index {
                        STAR => new as u32 == 0,
                        FMASK => new >> 32 == 0,
                        _ => canonical(new),
                    };
                    if !valid {
                        return None;
                    }
                    *value = new;
                    self.reload_sregs |= matches!(index, FS_BASE | GS_BASE);
                }
                Some(*value)
            }
            TSC => {
                // SAFETY: kernel mode on x86-64 always permits RDTSC.
                let now = unsafe { core::arch::x86_64::_rdtsc() };
                if let Some(value) = set {
                    model.tsc_offset = value.wrapping_sub(now);
                }
                Some(now.wrapping_add(model.tsc_offset))
            }
            SYSENTER_CS..=SYSENTER_EIP => {
                let value = &mut model.sysenter[(index - SYSENTER_CS) as usize];
                if let Some(new) = set {
                    if (index == SYSENTER_CS && new > u32::MAX as u64) || !canonical(new) {
                        return None;
                    }
                    *value = new;
                }
                Some(*value)
            }
            PAT => {
                if let Some(new) = set {
                    if new
                        .to_le_bytes()
                        .iter()
                        .any(|b| !matches!(b, 0 | 1 | 4 | 5 | 6 | 7))
                    {
                        return None;
                    }
                    model.pat = new;
                }
                Some(model.pat)
            }
            // Only disabled paravirtual clocks are representable.
            0x11 | 0x12 | 0x4b564d00 | 0x4b564d01 if set.unwrap_or_default() == 0 => Some(0),
            _ => None,
        }
    }
}

#[cfg(all(test, axtest))]
mod tests {
    use ax_cpu::virtualization::CrAccessInfo;

    use super::{
        EFER, PAT, STAR, State,
        state::{LMA, LME, NXE},
        supported,
    };

    #[axtest::axtest]
    fn long_mode_faults_leave_guest_controls_unchanged() {
        let mut cpu = State::reset();
        cpu.regs.rcx = EFER.into();
        for bit in [LME, NXE] {
            cpu.regs.rax = bit;
            assert!(!cpu.emulate_msr(true));
            assert_eq!(cpu.sregs.efer, 0);
        }
        cpu.model.set_cpuid(supported().to_vec()).unwrap();
        cpu.regs.rax = LME | LMA;
        assert!(cpu.emulate_msr(true));
        assert_eq!(cpu.sregs.efer, LME); // WRMSR cannot set LMA.

        // MOV CR0, RAX without PAE must not enable paging.
        let before = cpu.sregs.cr0;
        cpu.regs.rax = before | 1 | (1 << 31);
        assert!(!cpu.control_access(CrAccessInfo::decode(0)));
        assert_eq!((cpu.sregs.cr0, cpu.sregs.efer), (before, LME));

        cpu.sregs.cr4 = 1 << 5;
        assert!(cpu.control_access(CrAccessInfo::decode(0)));
        assert_eq!(cpu.sregs.efer, LME | LMA);
        cpu.regs.rax = 0;
        assert!(!cpu.emulate_msr(true)); // LME is locked while paging.
        assert!(!cpu.control_access(CrAccessInfo::decode(4))); // MOV CR4, RAX
        assert_eq!((cpu.sregs.cr4, cpu.sregs.efer), (1 << 5, LME | LMA));

        // A compatibility-mode stub can disable paging and leave IA-32e.
        cpu.regs.rax = before | 1;
        assert!(cpu.control_access(CrAccessInfo::decode(0)));
        assert_eq!(cpu.sregs.efer, LME);
    }

    #[axtest::axtest]
    fn invalid_msr_writes_preserve_guest_state() {
        let mut state = State::reset();
        state.regs.rcx = PAT.into();
        state.regs.rdx = 0x0007_0406;
        state.regs.rax = 0x0604_0700;
        assert!(state.emulate_msr(true));
        // Reserved memory type in the top byte must reject the entire write.
        state.regs.rdx = 0x0200_0000;
        state.regs.rax = 0;
        assert!(!state.emulate_msr(true));
        assert!(state.emulate_msr(false));
        assert_eq!((state.regs.rdx, state.regs.rax), (0x0007_0406, 0x0604_0700));

        // IA32_STAR stores both segment selectors in the upper half.
        let selectors = 0x0013_0008_0000_0000;
        assert_eq!(state.msr(STAR, Some(selectors)), Some(selectors));
        state.regs.rcx = STAR.into();
        state.regs.rdx = 0;
        state.regs.rax = 1;
        assert!(!state.emulate_msr(true));
        assert_eq!(state.msr(STAR, Some(1 << 31)), None);
        assert_eq!(state.msr(STAR, None), Some(selectors));

        // A zero-only placeholder accepted on VMM restore is not guest-visible.
        state.regs.rcx = 0x4b56_4d00;
        assert!(!state.emulate_msr(false));
    }
}
