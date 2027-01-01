//! Decode the limited MMIO forms supported by the userspace device model.
//! Guest page tables and instructions are accessed through stopped RAM slots.

use ax_memory_addr::PAGE_SIZE_4K as PAGE;
use axvm_execution::NestedPageFaultExit;

use super::{super::slots::Slots, MmioOp, Pending, Target};
use crate::{
    Errno, StarryResult,
    mm::VmPtr,
    task::UserTaskRef,
    virt::{
        MappingFlags,
        x86::{PHYS_BITS, State, canonical},
    },
};

// Verify the instruction and the hardware GPA. Never reinterpret a lost RAM grant,
// an instruction-fetch fault, or an unsupported opcode as a device read.
pub(super) fn decode(
    slots: &Slots,
    task: &UserTaskRef,
    state: &mut State,
    fault: NestedPageFaultExit,
) -> StarryResult<Pending> {
    let addr = fault.addr.as_usize() as u64;
    let write = fault.access_flags.contains(MappingFlags::WRITE);
    // KVM_MEM_READONLY explicitly routes guest stores to userspace as MMIO.
    // A fault on an access allowed by the slot is a backing-memory error.
    if fault.access_flags.contains(MappingFlags::EXECUTE)
        || slots
            .lookup(addr)
            .is_some_and(|(_, writable)| !write || writable)
    {
        return Err(Errno::EFAULT.into());
    }
    if state.sregs.cs.l != 0 {
        return long_mmio(slots, task, state, addr, write);
    }
    let s = &state.sregs;
    if s.cr0 & 1 != 0 || s.cs.db != 0 || state.regs.rip > 0xffff {
        return Err(Errno::EOPNOTSUPP.into());
    }
    let mut ip = state.regs.rip;
    let mut next = || -> StarryResult<u8> {
        if ip > u64::from(s.cs.limit) {
            return Err(Errno::EFAULT.into());
        }
        let code = s.cs.base.checked_add(ip).ok_or(Errno::EFAULT)?;
        let (ptr, _) = slots.lookup(code).ok_or(Errno::EFAULT)?;
        ip += 1;
        Ok((ptr as *const u8).vm_read(task)?)
    };
    let first = next()?;
    let opcode = if first == 0x66 { next()? } else { first };
    if !(0xa0..=0xa3).contains(&opcode) || (opcode & 2 != 0) != write {
        return Err(Errno::EOPNOTSUPP.into());
    }
    let offset = u64::from(u16::from_le_bytes([next()?, next()?]));
    let width = if opcode & 1 == 0 {
        1
    } else if first == 0x66 {
        4
    } else {
        2
    };
    if s.ds.base.checked_add(offset) != Some(addr)
        || offset + width as u64 - 1 > u64::from(s.ds.limit)
    {
        return Err(Errno::EFAULT.into());
    }
    for i in 1..width {
        let other = addr.checked_add(i as u64).ok_or(Errno::EFAULT)?;
        if slots
            .lookup(other)
            .is_some_and(|(_, writable)| !write || writable)
        {
            return Err(Errno::EOPNOTSUPP.into());
        }
    }
    Ok(Pending::new(
        Target::Mmio {
            base: addr,
            op: MmioOp::Mov(0),
        },
        ip & 0xffff,
        width,
        write.then_some(state.regs.rax),
    ))
}

// A stopped long-mode vCPU has four levels of paging. Read guest tables
// through the same userspace slots as the instruction itself, never through
// host physical pointers. Accept 4 KiB, 2 MiB and 1 GiB mappings.
fn translate(slots: &Slots, task: &UserTaskRef, cr3: u64, va: u64) -> StarryResult<u64> {
    const FRAME: u64 = 0x000f_ffff_ffff_f000;
    if !canonical(va) {
        return Err(Errno::EFAULT.into());
    }
    let mut table = cr3 & FRAME;
    for shift in [39, 30, 21, 12] {
        let pte = table + ((va >> shift) & 511) * 8;
        let (ptr, _) = slots.lookup(pte).ok_or(Errno::EFAULT)?;
        let entry = (ptr as *const u64).vm_read(task)?;
        table = entry & FRAME;
        if entry & 1 == 0 || table >> PHYS_BITS != 0 {
            return Err(Errno::EFAULT.into());
        }
        if shift == 12 || entry & 0x80 != 0 {
            let mask = (1u64 << shift) - 1;
            // Large pages must be aligned except for the PAT bit at 12.
            if shift == 39 || table & mask & !(1 << 12) != 0 {
                return Err(Errno::EFAULT.into());
            }
            return Ok((table & !mask) | (va & mask));
        }
    }
    Err(Errno::EFAULT.into())
}

// Aligned dword accesses to [base + index * scale + displacement] used by xAPIC
// drivers. Do not split a LOCK operation into userspace transactions.
fn long_mmio(
    slots: &Slots,
    task: &UserTaskRef,
    state: &mut State,
    addr: u64,
    write: bool,
) -> StarryResult<Pending> {
    if !addr.is_multiple_of(4) {
        return Err(Errno::EOPNOTSUPP.into());
    }
    let cr3 = state.sregs.cr3;
    // Translate once per code page. Fetch only bytes required by the
    // instruction so that a page boundary need not have a mapped successor.
    let start = state.regs.rip;
    let mut ip = start;
    let mut code = translate(slots, task, cr3, ip)?;
    let mut next = || -> StarryResult<u8> {
        if ip != start && ip.is_multiple_of(PAGE as u64) {
            code = translate(slots, task, cr3, ip)?;
        }
        let (ptr, _) = slots.lookup(code).ok_or(Errno::EFAULT)?;
        ip = ip.checked_add(1).ok_or(Errno::EFAULT)?;
        code += 1;
        Ok((ptr as *const u8).vm_read(task)?)
    };
    let first = next()?;
    let (rex, op) = if (0x40..=0x47).contains(&first) {
        (first, next()?)
    } else {
        (0, first)
    };
    let modrm = next()?;
    let mode = modrm >> 6;
    let reg = ((modrm >> 3) & 7) | ((rex & 4) << 1);
    let rm = modrm & 7;
    if mode == 3 {
        return Err(Errno::EOPNOTSUPP.into());
    }
    // SIB index 4 means no index unless REX.X extends it to R12.
    let (base, index) = if rm == 4 {
        let sib = next()?;
        let reg = ((sib >> 3) & 7) | ((rex & 2) << 2);
        let offset = if reg == 4 {
            0
        } else {
            *state.gpr(reg) << (sib >> 6)
        };
        (sib & 7, offset)
    } else {
        (rm, 0)
    };
    // Exclude RIP-relative and base-less forms.
    if mode == 0 && base == 5 {
        return Err(Errno::EOPNOTSUPP.into());
    }
    let disp = match mode {
        1 => i64::from(next()? as i8),
        2 => i64::from(i32::from_le_bytes([next()?, next()?, next()?, next()?])),
        _ => 0,
    };
    let base = *state.gpr(base | ((rex & 1) << 3));
    if translate(
        slots,
        task,
        cr3,
        base.wrapping_add(index).wrapping_add_signed(disp),
    )? != addr
    {
        return Err(Errno::EFAULT.into());
    }
    let mut imm =
        || -> StarryResult<u32> { Ok(u32::from_le_bytes([next()?, next()?, next()?, next()?])) };
    let (op, value) = match (op, write) {
        (0x8b, false) => (MmioOp::Mov(reg), None),
        (0x89, true) => (MmioOp::Mov(reg), Some(*state.gpr(reg))),
        (0x85, false) => (MmioOp::Test(*state.gpr(reg) as u32), None),
        (0xf7, false) if reg == 0 => (MmioOp::Test(imm()?), None),
        (0xc7, true) if reg == 0 => (MmioOp::Mov(0), Some(u64::from(imm()?))),
        (0x0b, false) => (MmioOp::Or(*state.gpr(reg) as u32, Some(reg)), None),
        (0x23, false) => (MmioOp::And(*state.gpr(reg) as u32, Some(reg)), None),
        // A read-modify-write may fault on either access. Never issue its
        // read to a device for an address that belongs to read-only RAM.
        (0x09 | 0x21 | 0x81, _) if slots.lookup(addr).is_none() => {
            let op = match op {
                0x09 => MmioOp::Or(*state.gpr(reg) as u32, None),
                0x21 => MmioOp::And(*state.gpr(reg) as u32, None),
                0x81 if reg == 1 => MmioOp::Or(imm()?, None),
                0x81 if reg == 4 => MmioOp::And(imm()?, None),
                _ => return Err(Errno::EOPNOTSUPP.into()),
            };
            (op, None)
        }
        _ => return Err(Errno::EOPNOTSUPP.into()),
    };
    Ok(Pending::new(Target::Mmio { base: addr, op }, ip, 4, value))
}
