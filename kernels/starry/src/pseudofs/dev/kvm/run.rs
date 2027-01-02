//! One ioctl owns a session. The stopped vCPU owns the continuation across
//! ioctls, so completing I/O never requires re-entering the guest.
#![forbid(unsafe_code)]

mod mmio;

use ax_memory_addr::PAGE_SIZE_4K as PAGE;
use kvm_uapi::{self as abi, KvmExitMmio};

use super::{
    Cpu, Vm,
    area::{Request, RunArea},
};
use crate::{
    Errno, StarryResult,
    mm::MmPin,
    task::UserTaskRef,
    virt::x86::{Exit, State, X86Exit},
};

enum Target {
    Port(u16),
    Mmio { base: u64, op: MmioOp },
}

#[derive(Clone, Copy)]
enum MmioOp {
    Mov(u8),
    // Snapshot the source on exit. None writes back to MMIO, Some to a GPR.
    Or(u32, Option<u8>),
    And(u32, Option<u8>),
    Test(u32),
}

/// Kernel-owned decode state. Userspace supplies only the read bytes.
pub(super) struct Pending {
    target: Target,
    next_rip: u64,
    width: usize,
    done: usize,
    bytes: [u8; 8],
    write: bool,
}

impl Pending {
    fn new(target: Target, next_rip: u64, width: usize, value: Option<u64>) -> Self {
        Self {
            target,
            next_rip,
            width,
            done: 0,
            bytes: value.unwrap_or_default().to_le_bytes(),
            write: value.is_some(),
        }
    }

    fn chunk(&self) -> usize {
        let remaining = self.width - self.done;
        match self.target {
            Target::Port(_) => remaining,
            Target::Mmio { base, .. } => remaining.min(PAGE - ((base as usize + self.done) % PAGE)),
        }
    }

    fn publish(&self, area: &RunArea) {
        let size = self.chunk();
        match self.target {
            Target::Port(port) => area.port(
                port,
                size,
                self.write.then(|| u64::from_le_bytes(self.bytes)),
            ),
            Target::Mmio { base, .. } => {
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

    // An unlocked logical operation needs a second exit. Retire it only
    // after userspace has consumed the kernel-owned write bytes.
    fn write_back(mut self, area: &RunArea, value: u32) -> Self {
        self.bytes = u64::from(value).to_le_bytes();
        self.write = true;
        self.done = 0;
        self.publish(area);
        self
    }

    fn complete(mut self, area: &RunArea, state: &mut State) -> Option<Self> {
        let end = self.done + self.chunk();
        if !self.write {
            area.reply(
                matches!(self.target, Target::Mmio { .. }),
                &mut self.bytes[self.done..end],
            );
        }
        self.done = end;
        if end < self.width {
            self.publish(area);
            return Some(self);
        }
        let op = match self.target {
            Target::Port(_) => MmioOp::Mov(0),
            Target::Mmio { op, .. } => op,
        };
        let data = u64::from_le_bytes(self.bytes) as u32;
        let result = match (op, self.write) {
            (MmioOp::Mov(reg), false) => {
                let dst = state.gpr(reg);
                // AL/AX preserve the high bits, 32-bit loads clear them.
                let mut value = if self.width == 4 {
                    [0; 8]
                } else {
                    dst.to_le_bytes()
                };
                value[..self.width].copy_from_slice(&self.bytes[..self.width]);
                *dst = u64::from_le_bytes(value);
                None
            }
            (MmioOp::Mov(_), true) => None,
            (MmioOp::Test(mask), _) => Some(data & mask),
            (MmioOp::Or(..) | MmioOp::And(..), true) => Some(data),
            (MmioOp::Or(mask, dst) | MmioOp::And(mask, dst), false) => {
                let value = if matches!(op, MmioOp::Or(..)) {
                    data | mask
                } else {
                    data & mask
                };
                let Some(reg) = dst else {
                    return Some(self.write_back(area, value));
                };
                *state.gpr(reg) = u64::from(value);
                Some(value)
            }
        };
        if let Some(value) = result {
            // Clear OF/CF and derive SF, ZF and even parity from the result.
            state.regs.rflags = (state.regs.rflags & !0x8c5)
                | (u64::from(value >> 31) << 7)
                | (u64::from(value == 0) << 6)
                | (u64::from((value as u8).count_ones().is_multiple_of(2)) << 2);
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
                Exit::Arch(X86Exit::TprLowered) => {
                    area.reason(abi::KVM_EXIT_SET_TPR);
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
                    mmio::decode(&vm.slots.lock(), task, self.vcpu.state(), fault)?
                }
                _ => return Err(Errno::EOPNOTSUPP.into()),
            };
            pending.publish(area);
            self.pending = Some(pending);
            return Ok(());
        }
    }
}
