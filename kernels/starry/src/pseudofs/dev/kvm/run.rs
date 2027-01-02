//! One ioctl owns a session. The stopped vCPU owns the continuation across
//! ioctls, so completing I/O never requires re-entering the guest.
#![forbid(unsafe_code)]

use ax_io::Read;
use ax_memory_addr::PAGE_SIZE_4K as PAGE;
use axvm_execution::NestedPageFaultExit;
use kvm_uapi::{self as abi, KvmExitMmio};

use super::{
    Cpu, Vm,
    area::{PIO_BATCH, Request, RunArea},
    slots::Slots,
};
use crate::{
    Errno, StarryResult,
    mm::{MmPin, VmBytes, VmPtr},
    task::UserTaskRef,
    virt::{
        MappingFlags,
        x86::{Exit, State, X86Exit},
    },
};

enum Target {
    Port(u16),
    RepOutsb { port: u16, si: u16, cx: u16 },
    Mmio(u64),
}

/// Kernel-owned decode state. Userspace supplies only the read bytes.
pub(super) struct Pending {
    target: Target,
    next_rip: u64,
    width: usize,
    done: usize,
    bytes: [u8; PIO_BATCH],
    write: bool,
}

impl Pending {
    fn new(target: Target, next_rip: u64, width: usize, value: Option<u64>) -> Self {
        let mut bytes = [0; PIO_BATCH];
        bytes[..8].copy_from_slice(&value.unwrap_or_default().to_le_bytes());
        Self {
            target,
            next_rip,
            width,
            done: 0,
            bytes,
            write: value.is_some(),
        }
    }

    fn chunk(&self) -> usize {
        let remaining = self.width - self.done;
        match self.target {
            Target::Port(_) | Target::RepOutsb { .. } => remaining,
            Target::Mmio(base) => remaining.min(PAGE - ((base as usize + self.done) % PAGE)),
        }
    }

    fn publish(&self, area: &RunArea) {
        let size = self.chunk();
        match self.target {
            Target::Port(port) => area.port(port, size, self.write.then_some(&self.bytes[..size])),
            Target::RepOutsb { port, .. } => area.port(port, 1, Some(&self.bytes[..size])),
            Target::Mmio(base) => {
                let mut exit = KvmExitMmio {
                    phys_addr: base + self.done as u64,
                    len: size as u32,
                    is_write: u8::from(self.write),
                    ..Default::default()
                };
                if self.write {
                    exit.data[..size].copy_from_slice(&self.bytes[self.done..self.done + size]);
                }
                area.payload(abi::KVM_EXIT_MMIO, &exit);
            }
        }
    }

    fn complete(mut self, area: &RunArea, state: &mut State) -> Option<Self> {
        let end = self.done + self.chunk();
        if !self.write {
            area.reply(
                matches!(self.target, Target::Mmio(_)),
                &mut self.bytes[self.done..end],
            );
        }
        self.done = end;
        if end < self.width {
            self.publish(area);
            return Some(self);
        }
        if let Target::RepOutsb { si, cx, .. } = self.target {
            // Only commit our saved progress, never the user-writable I/O count.
            state.regs.rsi = (state.regs.rsi & !0xffff) | u64::from(si);
            state.regs.rcx = (state.regs.rcx & !0xffff) | u64::from(cx);
            if cx != 0 {
                state.regs.rip = self.next_rip;
                return None;
            }
        } else if !self.write {
            // AL/AX preserve the high bits, EAX clears them.
            let mut value = if self.width == 4 {
                [0; 8]
            } else {
                state.regs.rax.to_le_bytes()
            };
            value[..self.width].copy_from_slice(&self.bytes[..self.width]);
            state.regs.rax = u64::from_le_bytes(value);
        }
        state.complete_instruction(self.next_rip);
        None
    }
}

impl Cpu {
    pub(super) fn run(
        &mut self,
        task: &UserTaskRef,
        pin: &MmPin,
        vm: &Vm,
        area: &RunArea,
    ) -> StarryResult {
        let mut session = vm.machine.begin(pin)?;
        let request = area.sample();
        let result = area.apply(&request, self.vcpu.state()).and_then(|()| {
            if let Some(pending) = self.pending.take() {
                self.pending = pending.complete(area, self.vcpu.state());
            }
            if self.pending.is_some() {
                // A follow-up fragment takes precedence over immediate_exit.
                return Ok(());
            }
            self.execute(task, pin, vm, area, &request, &mut session)
        });
        // Return the stopped state even on EINVAL, without consuming a
        // pending read if the entry checks failed.
        let state = self.vcpu.state();
        area.finish(&request, state, vm.machine.ready(state));
        result
    }

    fn execute(
        &mut self,
        task: &UserTaskRef,
        pin: &MmPin,
        vm: &Vm,
        area: &RunArea,
        request: &Request,
        session: &mut crate::virt::x86::Session<'_>,
    ) -> StarryResult {
        if request.immediate {
            return Err(Errno::EINTR.into());
        }
        // Installing the vCPU mask can expose a signal queued while
        // blocked, for which the task has never received an interrupt.
        if self.signal_mask.is_some() {
            let signals = task.as_thread().signal();
            if !(signals.pending() & !signals.blocked()).is_empty() {
                area.reason(abi::KVM_EXIT_INTR);
                return Err(Errno::EINTR.into());
            }
        }
        loop {
            if task.interrupted() || task.as_thread().pending_exit() {
                area.reason(abi::KVM_EXIT_INTR);
                return Err(Errno::EINTR.into());
            }
            let exit = match session.step(&mut self.vcpu, request.window) {
                Err(e) if e.linux_errno() == Errno::EAGAIN && vm.machine.needs_root() => {
                    vm.slots.lock().restore(&vm.machine, pin)?;
                    continue;
                }
                other => other?,
            };
            let pending = match exit {
                Exit::Nothing | Exit::Interrupt => continue,
                Exit::Halt => {
                    area.reason(abi::KVM_EXIT_HLT);
                    return Ok(());
                }
                Exit::Shutdown => {
                    area.reason(abi::KVM_EXIT_SHUTDOWN);
                    return Ok(());
                }
                Exit::Arch(X86Exit::Window) => {
                    area.reason(abi::KVM_EXIT_IRQ_WINDOW_OPEN);
                    return Ok(());
                }
                Exit::Arch(X86Exit::Unknown(code)) => {
                    area.payload(
                        abi::KVM_EXIT_UNKNOWN,
                        &abi::KvmExitHw {
                            hardware_exit_reason: code,
                        },
                    );
                    return Ok(());
                }
                Exit::FailEntry(failure) => {
                    area.payload(
                        abi::KVM_EXIT_FAIL_ENTRY,
                        &abi::KvmExitFailEntry {
                            hardware_entry_failure_reason: failure.reason,
                            cpu: failure.cpu,
                            ..Default::default()
                        },
                    );
                    return Ok(());
                }
                Exit::Arch(X86Exit::RepOutsb { port, next_rip }) => {
                    let state = self.vcpu.state();
                    let Some(out) = rep_outsb(&vm.slots.lock(), task, state, port, next_rip)? else {
                        continue;
                    };
                    out
                }
                Exit::PortIoRead { exit, next_rip } => Pending::new(
                    Target::Port(exit.port.number()),
                    next_rip,
                    exit.width.size(),
                    None,
                ),
                Exit::PortIoWrite { exit, next_rip } => Pending::new(
                    Target::Port(exit.port.number()),
                    next_rip,
                    exit.width.size(),
                    Some(exit.data),
                ),
                Exit::NestedPageFault(fault) => {
                    decode_mmio(&vm.slots.lock(), task, self.vcpu.state(), fault)?
                }
                _ => return Err(Errno::EOPNOTSUPP.into()),
            };
            pending.publish(area);
            self.pending = Some(pending);
            return Ok(());
        }
    }
}

// Hardware identified a repeated byte output. Two instruction bytes leave
// no room for an address-size or segment override. Never reread mutable code.
fn rep_outsb(
    slots: &Slots,
    task: &UserTaskRef,
    state: &mut State,
    port: u16,
    next_rip: u64,
) -> StarryResult<Option<Pending>> {
    let s = &state.sregs;
    let r = &state.regs;
    if s.cr0 & ((1 << 31) | 1) != 0
        || s.cs.db != 0
        || r.rflags & (1 << 8) != 0
        || r.rip > 0xfffe
        || r.rip + 1 > u64::from(s.cs.limit)
        || next_rip & 0xffff != (r.rip + 2) & 0xffff
    {
        return Err(Errno::EOPNOTSUPP.into());
    }
    let cx = r.rcx as u16;
    if cx == 0 {
        state.complete_instruction(next_rip & 0xffff);
        return Ok(None);
    }

    let si = r.rsi as u16;
    if u32::from(si) > s.ds.limit {
        return Err(Errno::EFAULT.into());
    }
    let source = s.ds.base.checked_add(u64::from(si)).ok_or(Errno::EFAULT)?;
    let (ptr, _) = slots.lookup(source).ok_or(Errno::EFAULT)?;
    // One lookup is enough: every slot is page aligned. Stop before the
    // next page, segment limit or SI wrap so a fault cannot lose a prefix.
    let backward = r.rflags & (1 << 10) != 0;
    let count = if backward {
        1
    } else {
        usize::from(cx)
            .min(PIO_BATCH)
            .min(PAGE - source as usize % PAGE)
            .min(usize::from(u16::MAX - si) + 1)
            .min(s.ds.limit as usize - usize::from(si) + 1)
    };
    let mut bytes = [0; PIO_BATCH];
    VmBytes::new(task, ptr as *const u8, count).read_exact(&mut bytes[..count])?;
    let si = if backward { si.wrapping_sub(1) } else { si.wrapping_add(count as u16) };
    let cx = cx - count as u16;
    Ok(Some(Pending {
        target: Target::RepOutsb { port, si, cx },
        next_rip: if cx == 0 { next_rip & 0xffff } else { r.rip },
        width: count,
        done: 0,
        bytes,
        write: true,
    }))
}

// Only real-mode MOV moffs ↔ AL/AX/EAX is currently decoded. Verify both
// the instruction and the hardware GPA. Never reinterpret a lost RAM grant,
// an instruction-fetch fault, or an unsupported opcode as a device read.
fn decode_mmio(
    slots: &Slots,
    task: &UserTaskRef,
    state: &State,
    fault: NestedPageFaultExit,
) -> StarryResult<Pending> {
    let addr = fault.addr.as_usize() as u64;
    let write = fault.access_flags.contains(MappingFlags::WRITE);
    if fault.access_flags.contains(MappingFlags::EXECUTE)
        || slots
            .lookup(addr)
            .is_some_and(|(_, writable)| !write || writable)
    {
        return Err(Errno::EFAULT.into());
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
        Target::Mmio(addr),
        ip & 0xffff,
        width,
        write.then_some(state.regs.rax),
    ))
}
