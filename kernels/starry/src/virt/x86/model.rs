//! User-configured virtual CPU model. Never pass through host CPUID or
//! guest-supplied MSR writes to the host processor.

use alloc::vec::Vec;

use kvm_uapi::{KVM_CPUID_FLAG_SIGNIFCANT_INDEX, KvmCpuidEntry2 as Cpuid, KvmRegs as Regs};

const SYSENTER_CS: u32 = 0x174;
const SYSENTER_ESP: u32 = 0x175;
const SYSENTER_EIP: u32 = 0x176;
const PAT: u32 = 0x277;
const TSC: u32 = 0x10;
pub(crate) const INDICES: [u32; 5] = [TSC, SYSENTER_CS, SYSENTER_ESP, SYSENTER_EIP, PAT];

pub(crate) fn supported() -> [Cpuid; 3] {
    // A flat, uniprocessor i486-class model with an x87 FPU, TSC and MSRs.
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
            eax: 0x480,
            ebx: 0x10000,
            edx: 0x39,
            ..Cpuid::default()
        },
        Cpuid {
            function: 0x80000000,
            eax: 0x80000000,
            ..Cpuid::default()
        },
    ]
}

#[derive(Default)]
pub(crate) struct Model {
    pub cpuid: Vec<Cpuid>,
    pub sysenter: [u64; 3],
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

    pub fn cpuid(&self, leaf: u32, sub: u32) -> [u32; 4] {
        self.cpuid
            .iter()
            .find(|entry| {
                entry.function == leaf
                    && (entry.flags & KVM_CPUID_FLAG_SIGNIFCANT_INDEX == 0 || entry.index == sub)
            })
            .map_or([0; 4], |e| [e.eax, e.ebx, e.ecx, e.edx])
    }

    // Guest instructions may access only the advertised model. In particular,
    // the zero-only state accepted for VMM restore below is not a guest MSR.
    pub fn emulate_msr(&mut self, regs: &mut Regs, write: bool) -> bool {
        let index = regs.rcx as u32;
        if !INDICES.contains(&index) {
            return false;
        }
        let input = write.then_some((regs.rdx << 32) | u64::from(regs.rax as u32));
        let Some(value) = self.msr(index, input) else {
            return false;
        };
        if !write {
            regs.rax = u64::from(value as u32);
            regs.rdx = value >> 32;
        }
        true
    }

    pub(crate) fn msr(&mut self, index: u32, set: Option<u64>) -> Option<u64> {
        match index {
            TSC => {
                // SAFETY: kernel mode on x86-64 always permits RDTSC.
                let now = unsafe { core::arch::x86_64::_rdtsc() };
                if let Some(value) = set {
                    self.tsc_offset = value.wrapping_sub(now);
                }
                Some(now.wrapping_add(self.tsc_offset))
            }
            SYSENTER_CS..=SYSENTER_EIP => {
                let value = &mut self.sysenter[(index - SYSENTER_CS) as usize];
                if let Some(new) = set {
                    // The guest is 32-bit. Do not install a noncanonical
                    // SYSENTER target into the VMCS on the next entry.
                    if new > u32::MAX as u64 {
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
                    self.pat = new;
                }
                Some(self.pat)
            }
            // The 32-bit model has no long mode or paravirtual clocks. Only
            // their architecturally disabled (zero) state is representable.
            0xc0000082..=0xc0000084 | 0xc0000102 | 0x11 | 0x12 | 0x4b564d00 | 0x4b564d01
                if set.unwrap_or_default() == 0 =>
            {
                Some(0)
            }
            _ => None,
        }
    }
}

#[cfg(all(test, axtest))]
mod tests {
    use super::{Model, PAT, Regs};

    #[axtest::axtest]
    fn guest_msr_fault_preserves_the_vcpu_pat() {
        let mut model = Model::reset();
        let mut regs = Regs {
            rcx: PAT.into(),
            rdx: 0x0007_0406,
            rax: 0x0604_0700,
            ..Regs::default()
        };
        assert!(model.emulate_msr(&mut regs, true));
        // Reserved memory type in the top byte must reject the entire write.
        regs.rdx = 0x0200_0000;
        regs.rax = 0;
        assert!(!model.emulate_msr(&mut regs, true));
        assert!(model.emulate_msr(&mut regs, false));
        assert_eq!((regs.rdx, regs.rax), (0x0007_0406, 0x0604_0700));

        // A zero-only placeholder accepted on VMM restore is not guest-visible.
        regs.rcx = 0xc000_0082;
        assert!(!model.emulate_msr(&mut regs, false));
    }
}
