//! Linux CPUID, MSR and FPU request translation.
use bytemuck::Zeroable;

use super::abi::{self, Fpu, Msr};
use crate::{
    Errno, StarryError, StarryResult,
    mm::{VmMutPtr, VmPtr, vm_load, vm_write_slice},
    task::UserTaskRef,
    virt::{Cpuid, INDICES, Model},
};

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

pub(super) fn ioctl(
    model: &mut Model,
    task: &UserTaskRef,
    cmd: u32,
    arg: usize,
) -> StarryResult<usize> {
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
            model.cpuid = entries;
        }
        abi::GET_CPUID2 => return write_cpuid(task, arg, &model.cpuid),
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
            if model.started {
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
                let Some(value) = model.msr(msr.index, input) else {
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
