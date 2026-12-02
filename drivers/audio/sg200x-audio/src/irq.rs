// SPDX-License-Identifier: GPL-2.0-or-later
use alloc::{boxed::Box, sync::Arc};
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use rdif_audio::{GroupMask, HardIrq, IrqAck, IrqEndpoint, IrqSourceId};

use crate::{Error, GROUP, Mmio, dma::Channel, io_fence};

pub(super) const I2S_ENABLE: usize = 0x18;
const I2S_IRQ_ENABLE: usize = 0x20;
const FIFO_STATUS: usize = 0x24;
const FIFO_ERRORS: u32 = 0x606;
const XRUN: u8 = 1;
const DEVICE_FAULT: u8 = 2;

pub(super) struct Registers {
    pub i2s: Mmio,
    pub channel: Channel,
    armed: AtomicBool,
    faults: AtomicU8,
    dma_ack: AckGate,
    i2s_ack: AckGate,
    #[cfg(test)]
    pub(crate) controls: Option<Arc<crate::tests::RegisterModel>>,
}

impl Registers {
    pub fn new(i2s: Mmio, channel: Channel) -> Self {
        Self {
            i2s,
            channel,
            armed: AtomicBool::new(false),
            faults: AtomicU8::new(0),
            dma_ack: AckGate::default(),
            i2s_ack: AckGate::default(),
            #[cfg(test)]
            controls: None,
        }
    }

    pub fn endpoints(self: &Arc<Self>) -> Box<[IrqEndpoint]> {
        Box::new([self.endpoint(0, Source::Dma), self.endpoint(1, Source::I2s)])
    }

    fn endpoint(self: &Arc<Self>, id: u16, source: Source) -> IrqEndpoint {
        IrqEndpoint {
            source_id: IrqSourceId(id),
            handler: Box::new(Endpoint {
                registers: self.clone(),
                source,
            }),
        }
    }

    pub fn disarm(&self) {
        // A callback that already started may still publish the old run's
        // faults. The next start resets both sources under their ack gates.
        self.armed.store(false, Ordering::Release);
        self.i2s.write(I2S_IRQ_ENABLE, 0u32);
        self.channel.mask_irq();
    }

    pub fn prepare_irqs(&self) -> Result<bool, Error> {
        // Sources are masked here. An in-flight callback from the old run
        // must finish before either W1C register or the fault latch is reset.
        let Some(_dma) = self.dma_ack.try_enter() else {
            return Ok(false);
        };
        let Some(_i2s) = self.i2s_ack.try_enter() else {
            return Ok(false);
        };
        self.channel.prepare_status()?;
        self.i2s.write(FIFO_STATUS, FIFO_ERRORS);
        io_fence();
        self.faults.store(0, Ordering::Relaxed);
        Ok(true)
    }

    pub fn arm(&self) {
        // Enable only after releasing both ack gates, so a newly asserted
        // level IRQ can be acknowledged immediately.
        self.armed.store(true, Ordering::Release);
        io_fence();
        self.channel.unmask_irq();
        self.i2s.write(I2S_IRQ_ENABLE, 0x106u32);
    }

    pub fn check_faults(&self) -> Result<(), Error> {
        let faults = self.faults.load(Ordering::Acquire);
        if faults & DEVICE_FAULT != 0 {
            return Err(Error::Device);
        }
        if faults & XRUN != 0 {
            return Err(Error::Xrun);
        }
        Ok(())
    }

    pub fn set_capture_enabled(&self, enabled: bool) {
        #[cfg(test)]
        if let Some(controls) = &self.controls {
            controls.write_i2s_enable(enabled);
            return;
        }
        self.i2s.write(I2S_ENABLE, u32::from(enabled));
    }

    pub fn capture_enable(&self) -> u32 {
        #[cfg(test)]
        if let Some(controls) = &self.controls {
            return controls.read_i2s_enable();
        }
        self.i2s.read(I2S_ENABLE)
    }

    fn ack_i2s(&self) -> Result<bool, Error> {
        let status = self.i2s.read::<u32>(FIFO_STATUS);
        if status == u32::MAX {
            return Err(Error::Device);
        }
        let faults = status & FIFO_ERRORS;
        if faults != 0 {
            self.i2s.write(FIFO_STATUS, faults);
        }
        Ok(faults != 0)
    }
}

#[derive(Clone, Copy)]
enum Source {
    Dma,
    I2s,
}

struct Endpoint {
    registers: Arc<Registers>,
    source: Source,
}

impl HardIrq for Endpoint {
    fn ack(&mut self) -> IrqAck {
        let registers = &self.registers;
        let gate = match self.source {
            Source::Dma => &registers.dma_ack,
            Source::I2s => &registers.i2s_ack,
        };
        let Some(_exclusive) = gate.try_enter() else {
            return IrqAck::NONE;
        };
        if !registers.armed.load(Ordering::Acquire) {
            return IrqAck::NONE;
        }
        let fault = match self.source {
            Source::Dma => registers.channel.ack_irq(),
            Source::I2s => registers.ack_i2s(),
        };
        match fault {
            Ok(false) => return IrqAck::NONE,
            Ok(true) => {
                io_fence();
                registers.faults.fetch_or(XRUN, Ordering::Release);
            }
            Err(_) => {
                // A failed read cannot attribute a shared interrupt. The
                // periodic service will still observe the device fault.
                registers.faults.fetch_or(DEVICE_FAULT, Ordering::Release);
                return IrqAck::NONE;
            }
        }
        IrqAck {
            handled: true,
            control_work: false,
            groups: GroupMask::for_group(GROUP).unwrap_or(GroupMask::EMPTY),
        }
    }
}

// Separate one-shot gates allow pre-arm status reset to exclude in-flight
// callbacks. Task code enters only with both physical sources masked.
#[derive(Default)]
struct AckGate(AtomicBool);

impl AckGate {
    fn try_enter(&self) -> Option<AckGuard<'_>> {
        self.0
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()?;
        Some(AckGuard(&self.0))
    }
}

struct AckGuard<'a>(&'a AtomicBool);

impl Drop for AckGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}
