//! StarryOS policy for task-driven x86 virtualization. The caller owns the
//! thread and signal checks. No fd, user pointer or request number enters here.

mod memory;
mod model;
mod state;
mod vmx;

use alloc::sync::Arc;

use self::{memory::Memory, vmx::Stop};
pub(crate) use self::{
    memory::{PAGE, Pages, Region, SLOTS},
    model::{INDICES, Model, supported},
    state::{Cpuid, Regs, Sregs},
    vmx::{IntelCpu, available},
};
use crate::{
    Errno, StarryResult,
    mm::{MmPin, SecondaryExecution, SecondaryMappings},
    sync::Mutex,
};

/// Only exits which need a userspace device or termination decision escape.
pub(crate) enum Exit {
    Window,
    Halt,
    Shutdown,
    Unsupported(u32),
    Port { input: bool, port: u16, size: u8 },
}

/// One registered secondary address space and one interrupt destination.
pub(crate) struct Machine {
    execution: Arc<SecondaryExecution>,
    memory: Arc<Mutex<Memory>>,
    pending: Mutex<Option<u8>>,
}

impl Machine {
    pub(crate) fn new(pin: &MmPin) -> StarryResult<Self> {
        let memory = Arc::try_new(Mutex::new(Memory::new()?)).map_err(|_| Errno::ENOMEM)?;
        let observer: Arc<dyn SecondaryMappings> = memory.clone();
        let execution = pin.lock().register_secondary(Arc::downgrade(&observer))?;
        Ok(Self {
            execution,
            memory,
            pending: Mutex::new(None),
        })
    }

    pub(crate) fn update(&self, pin: &MmPin, region: Region) -> StarryResult {
        self.execution.check_mm(pin)?;
        let old = {
            let mm = pin.lock();
            if !mm.secondary_ready() {
                return Err(Errno::EAGAIN.into());
            }
            let mut memory = self.memory.lock();
            memory.update(region)?
        };
        drop(old);
        Ok(())
    }

    pub(crate) fn reserve_tss(&self, address: usize) -> StarryResult {
        self.memory.lock().reserve_tss(address)
    }

    pub(crate) fn queue(&self, vector: u8) -> StarryResult {
        let mut pending = self.pending.lock();
        if pending.is_some() {
            return Err(Errno::EEXIST.into());
        }
        *pending = Some(vector);
        drop(pending);
        self.execution.kick();
        Ok(())
    }

    pub(crate) fn ready(&self, cpu: &IntelCpu) -> bool {
        cpu.ready && self.pending.lock().is_none()
    }

    /// Execute at most one entry. Return to the caller between entries so
    /// that even an internally handled exit cannot starve cancellation.
    pub(crate) fn step(
        &self,
        pin: &MmPin,
        cpu: &mut IntelCpu,
        window: bool,
    ) -> StarryResult<Option<Exit>> {
        let stop = {
            let interval = pin.secondary_interval(&self.execution)?;
            let root = self.memory.lock().root()?;
            let pending = *self.pending.lock();
            cpu.enter(&interval, root, pending, window)?
        };
        if cpu.delivered {
            *self.pending.lock() = None;
        }
        let exit = match stop {
            Stop::Interrupt | Stop::Resume => return Ok(None),
            Stop::Fault { address, write } => {
                memory::fault(&self.memory, pin, address, write)?;
                return Ok(None);
            }
            Stop::Cpuid => {
                let r = &mut cpu.regs;
                let [a, b, c, d] = cpu.model.cpuid(r.rax as u32, r.rcx as u32);
                r.rax = a.into();
                r.rbx = b.into();
                r.rcx = c.into();
                r.rdx = d.into();
                return Ok(None);
            }
            Stop::Window => Exit::Window,
            Stop::Halt => Exit::Halt,
            Stop::Shutdown => Exit::Shutdown,
            Stop::Unsupported(reason) => Exit::Unsupported(reason),
            Stop::Io(io) => Exit::Port {
                input: io.is_in,
                port: io.port,
                size: io.access_size,
            },
        };
        Ok(Some(exit))
    }
}
