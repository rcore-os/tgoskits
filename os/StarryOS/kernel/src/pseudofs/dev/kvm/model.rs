//! User-configured virtual CPU model. Never pass through host CPUID or
//! guest-supplied MSR writes to the host processor.

use alloc::vec::Vec;

use bytemuck::Zeroable;

use super::abi::{self, Cpuid, Fpu, Msr, Regs};
use crate::{
    Errno, StarryError, StarryResult,
    mm::{VmMutPtr, VmPtr, vm_load, vm_write_slice},
    task::UserTaskRef,
};

const SYSENTER_CS: u32 = 0x174;
const SYSENTER_ESP: u32 = 0x175;
const SYSENTER_EIP: u32 = 0x176;
const PAT: u32 = 0x277;
const TSC: u32 = 0x10;
const INDICES: [u32; 5] = [TSC, SYSENTER_CS, SYSENTER_ESP, SYSENTER_EIP, PAT];

pub(super) fn msr_list(task: &UserTaskRef, arg: usize) -> StarryResult<usize> {
    let count = arg as *mut u32;
    let capacity = count.vm_read(task)?;
    count.vm_write(task, INDICES.len() as u32)?;
    if capacity < INDICES.len() as u32 {
        return Err(Errno::E2BIG.into());
    }
    vm_write_slice(task, count.wrapping_add(1), &INDICES)?;
    Ok(0)
}

pub(super) fn supported() -> [Cpuid; 3] {
    // A flat, uniprocessor i486-class model with an x87 FPU, TSC and MSRs.
    [
        Cpuid {
            leaf: 0,
            result: [1, 0x756e6547, 0x6c65746e, 0x49656e69],
            ..Cpuid::default()
        },
        Cpuid {
            leaf: 1,
            result: [0x480, 0x10000, 0, 0x39],
            ..Cpuid::default()
        },
        Cpuid {
            leaf: 0x80000000,
            result: [0x80000000, 0, 0, 0],
            ..Cpuid::default()
        },
    ]
}

pub(super) fn write_cpuid(
    task: &UserTaskRef,
    arg: usize,
    entries: &[Cpuid],
) -> StarryResult<usize> {
    let capacity = (arg as *const u32).vm_read(task)?;
    if entries.len() > capacity as usize {
        return Err(Errno::E2BIG.into());
    }
    vm_write_slice(
        task,
        arg.checked_add(8).ok_or(Errno::EFAULT)? as *mut Cpuid,
        entries,
    )?;
    (arg as *mut u32).vm_write(task, entries.len() as u32)?;
    Ok(0)
}

#[derive(Default)]
pub(super) struct Model {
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
            .find(|entry| entry.leaf == leaf && (entry.flags & 1 == 0 || entry.sub == sub))
            .map_or([0; 4], |entry| entry.result)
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

    fn msr(&mut self, index: u32, set: Option<u64>) -> Option<u64> {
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

    pub fn ioctl(&mut self, task: &UserTaskRef, cmd: u32, arg: usize) -> StarryResult<usize> {
        match cmd {
            abi::SET_CPUID2 => {
                let count = (arg as *const u32).vm_read(task)? as usize;
                if count > 256 {
                    return Err(Errno::E2BIG.into());
                }
                let ptr = arg.checked_add(8).ok_or(Errno::EFAULT)? as *const Cpuid;
                let entries = vm_load(task, ptr, count)?;
                if entries.iter().any(|entry| entry.flags & !1 != 0) {
                    return Err(StarryError::InvalidInput);
                }
                self.cpuid = entries;
            }
            abi::GET_CPUID2 => return write_cpuid(task, arg, &self.cpuid),
            // With a userspace LAPIC, HLT exits to the VMM. Only RUNNABLE
            // is valid for GET/SET_MP_STATE (Linux kvm_arch_vcpu_ioctl_set_mpstate).
            abi::GET_MP_STATE => (arg as *mut u32).vm_write(task, 0)?,
            abi::SET_MP_STATE => {
                if (arg as *const u32).vm_read(task)? != 0 {
                    return Err(StarryError::InvalidInput);
                }
            }
            abi::SET_FPU | abi::GET_FPU => {
                // Only the reset FPU image can be imported or exported before
                // the first entry. Live xstate is owned by ax-cpu.
                if self.started {
                    return Err(Errno::EOPNOTSUPP.into());
                }
                let initial = Fpu {
                    fcw: 0x37f,
                    mxcsr: 0x1f80,
                    ..Fpu::zeroed()
                };
                if cmd == abi::GET_FPU {
                    (arg as *mut Fpu).vm_write(task, initial)?;
                } else if (arg as *const Fpu).vm_read(task)? != initial {
                    return Err(Errno::EOPNOTSUPP.into());
                }
            }
            abi::SET_MSRS | abi::GET_MSRS => {
                let count = (arg as *const u32).vm_read(task)? as usize;
                if count >= 256 {
                    return Err(Errno::E2BIG.into());
                }
                let ptr = arg.checked_add(8).ok_or(Errno::EFAULT)? as *mut Msr;
                let mut list = vm_load(task, ptr, count)?;
                let mut done = 0;
                for msr in &mut list {
                    let input = (cmd == abi::SET_MSRS).then_some(msr.value);
                    let Some(value) = self.msr(msr.index, input) else {
                        break;
                    };
                    msr.value = value;
                    done += 1;
                }
                if cmd == abi::GET_MSRS {
                    vm_write_slice(task, ptr, &list[..done])?;
                }
                return Ok(done);
            }
            _ => return Err(StarryError::NotATty),
        }
        Ok(0)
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
