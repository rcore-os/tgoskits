//! Linux CPUID, MSR and FPU request translation.
use bytemuck::Zeroable;
use kvm_uapi::{self as abi, KvmCpuidEntry2 as Cpuid, KvmFpu as Fpu, KvmMsrEntry as Msr};

use crate::{
    Errno, StarryError, StarryResult,
    mm::{VmMutPtr, VmPtr, vm_load, vm_write_slice},
    task::UserTaskRef,
    virt::x86::{INDICES, State},
};

pub(super) fn msr_list(task: &UserTaskRef, arg: usize) -> StarryResult<usize> {
    let header = arg as *mut abi::KvmMsrListHeader;
    let capacity = header.vm_read(task)?.nmsrs;
    header.vm_write(
        task,
        abi::KvmMsrListHeader {
            nmsrs: INDICES.len() as u32,
        },
    )?;
    if capacity < INDICES.len() as u32 {
        return Err(Errno::E2BIG.into());
    }
    vm_write_slice(task, header.wrapping_add(1).cast::<u32>(), &INDICES)?;
    Ok(0)
}

pub(super) fn write_cpuid(
    task: &UserTaskRef,
    arg: usize,
    entries: &[Cpuid],
) -> StarryResult<usize> {
    let header = arg as *mut abi::KvmCpuid2Header;
    let mut request = header.vm_read(task)?;
    if entries.len() > request.nent as usize {
        return Err(Errno::E2BIG.into());
    }
    vm_write_slice(
        task,
        arg.checked_add(size_of::<abi::KvmCpuid2Header>())
            .ok_or(Errno::EFAULT)? as *mut Cpuid,
        entries,
    )?;
    request.nent = entries.len() as u32;
    header.vm_write(task, request)?;
    Ok(0)
}

pub(super) fn ioctl(
    state: &mut State,
    task: &UserTaskRef,
    cmd: u32,
    arg: usize,
) -> StarryResult<usize> {
    match cmd {
        abi::KVM_SET_CPUID2 => {
            let count = (arg as *const abi::KvmCpuid2Header).vm_read(task)?.nent as usize;
            if count > 256 {
                return Err(Errno::E2BIG.into());
            }
            let ptr = arg
                .checked_add(size_of::<abi::KvmCpuid2Header>())
                .ok_or(Errno::EFAULT)? as *const Cpuid;
            let entries = vm_load(task, ptr, count)?;
            // QEMU still marks leaf 2 as stateful. Linux retains those
            // legacy flags on readback but matches only the index bit.
            const FLAGS: u32 = abi::KVM_CPUID_FLAG_SIGNIFCANT_INDEX
                | abi::KVM_CPUID_FLAG_STATEFUL_FUNC
                | abi::KVM_CPUID_FLAG_STATE_READ_NEXT;
            if entries.iter().any(|entry| entry.flags & !FLAGS != 0) {
                return Err(StarryError::InvalidInput);
            }
            state.model.cpuid = entries;
        }
        abi::KVM_GET_CPUID2 => return write_cpuid(task, arg, &state.model.cpuid),
        // With a userspace LAPIC, HLT exits to the VMM. Only RUNNABLE
        // is valid for GET/SET_MP_STATE (Linux kvm_arch_vcpu_ioctl_set_mpstate).
        abi::KVM_GET_MP_STATE => (arg as *mut abi::KvmMpState).vm_write(
            task,
            abi::KvmMpState {
                mp_state: abi::KVM_MP_STATE_RUNNABLE,
            },
        )?,
        abi::KVM_SET_MP_STATE => {
            if (arg as *const abi::KvmMpState).vm_read(task)?.mp_state != abi::KVM_MP_STATE_RUNNABLE
            {
                return Err(StarryError::InvalidInput);
            }
        }
        abi::KVM_SET_FPU | abi::KVM_GET_FPU => {
            // Only the reset FPU image can be imported or exported before
            // the first entry. Live xstate is owned by ax-cpu.
            if state.model.started {
                return Err(Errno::EOPNOTSUPP.into());
            }
            let initial = Fpu {
                fcw: 0x37f,
                mxcsr: 0x1f80,
                ..Fpu::zeroed()
            };
            if cmd == abi::KVM_GET_FPU {
                (arg as *mut Fpu).vm_write(task, initial)?;
            } else if (arg as *const Fpu)
                .vm_read(task)
                .map(|f| bytemuck::bytes_of(&f) != bytemuck::bytes_of(&initial))?
            {
                return Err(Errno::EOPNOTSUPP.into());
            }
        }
        abi::KVM_SET_MSRS | abi::KVM_GET_MSRS => {
            let count = (arg as *const abi::KvmMsrsHeader).vm_read(task)?.nmsrs as usize;
            if count >= 256 {
                return Err(Errno::E2BIG.into());
            }
            let ptr = arg
                .checked_add(size_of::<abi::KvmMsrsHeader>())
                .ok_or(Errno::EFAULT)? as *mut Msr;
            let mut list = vm_load(task, ptr, count)?;
            let mut done = 0;
            for msr in &mut list {
                let input = (cmd == abi::KVM_SET_MSRS).then_some(msr.data);
                let Some(value) = state.msr(msr.index, input) else {
                    break;
                };
                msr.data = value;
                done += 1;
            }
            if cmd == abi::KVM_GET_MSRS {
                vm_write_slice(task, ptr, &list[..done])?;
            }
            return Ok(done);
        }
        abi::KVM_ENABLE_CAP => return super::unsupported_cap(task, arg),
        _ => return Err(StarryError::NotATty),
    }
    Ok(0)
}
