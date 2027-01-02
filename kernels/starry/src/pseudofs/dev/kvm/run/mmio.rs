//! Decode the limited MMIO forms supported by the userspace device model.
//! Guest page tables and instructions are accessed through stopped RAM slots.

use ax_cpu::virtualization::translate_guest_4level;
use ax_memory_addr::PAGE_SIZE_4K as PAGE;
use axvm_execution::NestedPageFaultExit;

use super::{super::slots::Slots, MmioOp, Pending, Target};
use crate::{
    Errno, StarryResult,
    mm::VmPtr,
    task::UserTaskRef,
    virt::{
        MappingFlags,
        x86::{PHYS_BITS, State},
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
    let mut code = Instruction {
        slots,
        task,
        cr3: state.sregs.cr3,
        ip: state.regs.rip,
        next_gpa: None,
    };
    let first = code.byte()?;
    let (rex, opcode) = if (0x40..=0x47).contains(&first) {
        (first, code.byte()?)
    } else {
        (0, first)
    };
    let modrm = code.byte()?;
    let reg = ((modrm >> 3) & 7) | ((rex & 4) << 1);
    let address = code.effective_address(state, rex, modrm)?;
    if code.translate(address)? != addr {
        return Err(Errno::EFAULT.into());
    }
    let (op, value) = code.operation(state, opcode, reg, addr, write)?;
    Ok(Pending::new(
        Target::Mmio { base: addr, op },
        code.ip,
        4,
        value,
    ))
}

struct Instruction<'a> {
    slots: &'a Slots,
    task: &'a UserTaskRef,
    cr3: u64,
    ip: u64,
    next_gpa: Option<u64>,
}

impl Instruction<'_> {
    // Read page tables through the same stopped userspace slots as code.
    fn translate(&self, va: u64) -> StarryResult<u64> {
        translate_guest_4level(self.cr3, va, PHYS_BITS, |pte| -> StarryResult<u64> {
            let (ptr, _) = self.slots.lookup(pte).ok_or(Errno::EFAULT)?;
            Ok((ptr as *const u64).vm_read(self.task)?)
        })?
        .ok_or_else(|| Errno::EFAULT.into())
    }

    // Translate once per code page, only if the instruction needs that byte.
    fn byte(&mut self) -> StarryResult<u8> {
        let gpa = match self.next_gpa {
            Some(gpa) => gpa,
            None => self.translate(self.ip)?,
        };
        let (ptr, _) = self.slots.lookup(gpa).ok_or(Errno::EFAULT)?;
        self.ip = self.ip.checked_add(1).ok_or(Errno::EFAULT)?;
        self.next_gpa = (!self.ip.is_multiple_of(PAGE as u64)).then_some(gpa + 1);
        Ok((ptr as *const u8).vm_read(self.task)?)
    }

    fn dword(&mut self) -> StarryResult<u32> {
        Ok(u32::from_le_bytes([
            self.byte()?,
            self.byte()?,
            self.byte()?,
            self.byte()?,
        ]))
    }

    fn effective_address(&mut self, state: &mut State, rex: u8, modrm: u8) -> StarryResult<u64> {
        let mode = modrm >> 6;
        let rm = modrm & 7;
        if mode == 3 {
            return Err(Errno::EOPNOTSUPP.into());
        }
        // SIB index 4 means no index unless REX.X extends it to R12.
        let (base, index) = if rm == 4 {
            let sib = self.byte()?;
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
            1 => i64::from(self.byte()? as i8),
            2 => i64::from(self.dword()? as i32),
            _ => 0,
        };
        let base = *state.gpr(base | ((rex & 1) << 3));
        Ok(base.wrapping_add(index).wrapping_add_signed(disp))
    }

    fn operation(
        &mut self,
        state: &mut State,
        opcode: u8,
        reg: u8,
        addr: u64,
        write: bool,
    ) -> StarryResult<(MmioOp, Option<u64>)> {
        let result = match (opcode, write) {
            (0x8b, false) => (MmioOp::Mov(reg), None),
            (0x89, true) => (MmioOp::Mov(reg), Some(*state.gpr(reg))),
            (0x85, false) => (MmioOp::Test(*state.gpr(reg) as u32), None),
            (0xf7, false) if reg == 0 => (MmioOp::Test(self.dword()?), None),
            (0xc7, true) if reg == 0 => (MmioOp::Mov(0), Some(u64::from(self.dword()?))),
            (0x0b, false) => (MmioOp::Or(*state.gpr(reg) as u32, Some(reg)), None),
            (0x23, false) => (MmioOp::And(*state.gpr(reg) as u32, Some(reg)), None),
            // A read-modify-write may fault on either access. Never issue its
            // read to a device for an address that belongs to read-only RAM.
            (0x09 | 0x21 | 0x81, _) if self.slots.lookup(addr).is_none() => {
                let op = match opcode {
                    0x09 => MmioOp::Or(*state.gpr(reg) as u32, None),
                    0x21 => MmioOp::And(*state.gpr(reg) as u32, None),
                    0x81 if reg == 1 => MmioOp::Or(self.dword()?, None),
                    0x81 if reg == 4 => MmioOp::And(self.dword()?, None),
                    _ => return Err(Errno::EOPNOTSUPP.into()),
                };
                (op, None)
            }
            _ => return Err(Errno::EOPNOTSUPP.into()),
        };
        Ok(result)
    }
}
