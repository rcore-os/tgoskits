//! One backend is selected per VM. The device sees only a stopped x86 state
//! and owned exits, never a VMCS, an EPT pointer or a hardware lease.

mod ept;
mod model;
mod pages;
mod state;
mod vmx;

use alloc::sync::Arc;

use axvm_execution::{CpuSet, VcpuRunResult, VmExit};
use kvm_uapi::{KvmRegs, KvmSregs};

pub(crate) use self::{
    model::{INDICES, supported},
    pages::Pages,
    state::{PHYS_BITS, canonical},
};
use super::{HostVm, Runner, UserRegion};
use crate::{Errno, StarryResult, mm::MmPin, sync::Mutex};

#[derive(Debug)]
pub(crate) enum X86Exit {
    Window,
    TprLowered,
    Unknown(u64),
}

/// Capture the executing host CPU before the common layer releases the pin.
#[derive(Debug)]
pub(crate) struct EntryFailure {
    pub reason: u64,
    pub cpu: u32,
}
pub(crate) type Exit = VmExit<X86Exit, EntryFailure>;

/// State shared by the instruction model and the userspace adapter.
pub(crate) struct State {
    pub regs: KvmRegs,
    pub sregs: KvmSregs,
    pub model: model::Model,
    reload_sregs: bool,
    interrupt_shadow: bool,
    pending_gp: bool,
    delivered: bool,
}

impl State {
    fn reset() -> Self {
        Self {
            model: model::Model::reset(),
            delivered: false,
            interrupt_shadow: false,
            pending_gp: false,
            reload_sregs: true,
            regs: KvmRegs {
                rip: 0xfff0,
                rflags: 2,
                ..KvmRegs::default()
            },
            sregs: state::reset(),
        }
    }

    pub(crate) fn interrupts_enabled(&self) -> bool {
        self.regs.rflags & 0x200 != 0
    }

    fn can_inject_irq(&self) -> bool {
        self.interrupts_enabled() && !self.interrupt_shadow && !self.pending_gp
    }

    /// Only retiring an instruction consumes the STI/MOV SS shadow. A fault,
    /// an intermediate I/O fragment or a userspace register write does not.
    pub(crate) fn complete_instruction(&mut self, next_rip: u64) {
        self.regs.rip = next_rip;
        self.interrupt_shadow = false;
    }
}

pub(crate) enum Vcpu {
    Vmx(vmx::Cpu),
}

impl Vcpu {
    pub(crate) fn state(&mut self) -> &mut State {
        match self {
            Self::Vmx(cpu) => &mut cpu.state,
        }
    }

    pub(crate) fn set_sregs(&mut self, regs: KvmSregs) -> StarryResult {
        match self {
            Self::Vmx(cpu) => cpu.set_sregs(regs),
        }
    }
}

pub(crate) fn available() -> bool {
    vmx::available()
}

enum Engine {
    Vmx(HostVm<ept::Ept>),
}

pub(crate) struct Machine {
    engine: Engine,
    pending: Mutex<Option<u8>>,
}

impl Machine {
    pub(crate) fn new(pin: &MmPin, cpus: Arc<CpuSet>) -> StarryResult<Self> {
        if !available() {
            return Err(Errno::ENODEV.into());
        }
        Ok(Self {
            engine: Engine::Vmx(HostVm::new(pin, cpus, 1usize << 48)?),
            pending: Mutex::new(None),
        })
    }

    pub(crate) fn create_vcpu(&self) -> StarryResult<Vcpu> {
        match &self.engine {
            Engine::Vmx(host) => vmx::Cpu::new(host.cpus.clone()).map(Vcpu::Vmx),
        }
    }

    pub(crate) fn update(&self, pin: &MmPin, regions: &[UserRegion]) -> StarryResult {
        match &self.engine {
            Engine::Vmx(host) => host.replace_memory(pin, regions),
        }
    }

    pub(crate) fn needs_root(&self) -> bool {
        match &self.engine {
            Engine::Vmx(host) => host.memory.lock().root().is_err(),
        }
    }

    pub(crate) fn queue(&self, vector: u8) -> StarryResult {
        let mut pending = self.pending.lock();
        if pending.is_some() {
            return Err(Errno::EEXIST.into());
        }
        *pending = Some(vector);
        drop(pending);
        match &self.engine {
            Engine::Vmx(host) => host.kick(),
        }
        Ok(())
    }

    pub(crate) fn ready(&self, state: &State) -> bool {
        state.can_inject_irq() && self.pending.lock().is_none()
    }

    pub(crate) fn begin<'a>(&'a self, pin: &'a MmPin) -> StarryResult<Session<'a>> {
        let runner = match &self.engine {
            Engine::Vmx(host) => host.begin_run(pin)?,
        };
        Ok(Session {
            runner,
            pending: &self.pending,
        })
    }
}

/// Stays alive throughout one ioctl, including signal checks between entries.
pub(crate) struct Session<'a> {
    runner: Runner<'a, ept::Ept>,
    pending: &'a Mutex<Option<u8>>,
}

impl Session<'_> {
    pub(crate) fn step(&mut self, cpu: &mut Vcpu, window: bool) -> StarryResult<Exit> {
        // The runner can decline entry before calling the backend.
        cpu.state().delivered = false;
        let pending = *self.pending.lock();
        let result = match cpu {
            Vcpu::Vmx(vmx) => self.runner.run_on(vmx, |vmx, root, resume| {
                if !resume() {
                    return Ok(Exit::Interrupt);
                }
                vmx.enter(root, pending, window)
            }),
        };
        // Unloading is complete. A decode error cannot undo delivery. Only
        // this session can consume the slot, and queue() never replaces it.
        if core::mem::take(&mut cpu.state().delivered) {
            *self.pending.lock() = None;
        }
        let VcpuRunResult::VmExit(exit) = result? else {
            return Ok(Exit::Interrupt);
        };
        Ok(exit)
    }
}
