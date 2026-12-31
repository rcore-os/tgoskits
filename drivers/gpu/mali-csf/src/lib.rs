//! Boot-time Mali-G610 control, firmware mapping and isolated CSF command execution.
#![no_std]

extern crate alloc;
mod firmware;
pub use dma_api::{DeviceDma, DmaAddr, DmaMapping};
pub use firmware::{
    Access, BootError, ClientJob, ClientQueue, ClientRegion, FirmwareInfo, Geometry, Properties,
    Renderer, TilerHeap,
};
use mmio_api::MmioRaw;

// Arm CSF GPU_CONTROL register map. All accesses are aligned 32-bit words.
const RAW: usize = 0x20;
const CLEAR: usize = 0x24;
const MASK: usize = 0x28;
const STATUS: usize = 0x2c;
const COMMAND: usize = 0x30;
const RESET_COMPLETED: u32 = 1 << 8;
// CSF encodes the soft-reset payload in bits 8.., unlike Job Manager.
const SOFT_RESET: u32 = (1 << 8) | 1;

/// Read-only capabilities sampled before resetting the GPU.
#[derive(Debug)]
pub struct Identity {
    /// GPU_ID, including revision and product fields.
    pub id: u32,
    /// Shader-present bitmap, not a count of powered cores.
    pub shaders: u64,
    /// MMU address-space presence bitmap.
    pub address_spaces: u32,
    /// Command stream frontend identifier.
    pub csf: u32,
}

/// Reasons to refuse a boot-time reset.
#[derive(Debug)]
pub enum Error {
    /// The register mapping is truncated or unaligned.
    Mapping,
    /// The GPU_ID does not encode the G610 product.
    Product(u32),
    /// The MCU or interrupt masks indicate an existing owner.
    Busy,
    /// A stale reset or fault indication could invalidate the IRQ test.
    Pending(u32),
}

/// Exclusive task-side control endpoint.
pub struct Gpu(MmioRaw);
/// Single-owner interrupt endpoint for the reset completion source.
pub struct ResetIrq(MmioRaw);

// SAFETY: The constructor requires a permanent, CPU-independent Device mapping.
// Only this endpoint reads masked status and acknowledges a live reset IRQ.
// The control side masks the source before teardown; it never unmaps the page.
unsafe impl Send for ResetIrq {}

impl Gpu {
    /// Identify an idle G610 and split control from interrupt handling.
    ///
    /// # Safety
    /// The caller must own the powered GPU exclusively and keep this device
    /// mapping valid on all CPUs until both endpoints and callbacks are gone.
    /// No other agent may start firmware or issue commands during the test.
    pub unsafe fn take(regs: MmioRaw) -> Result<(Self, ResetIrq, Identity), Error> {
        if regs.size() < 0x708 || !regs.as_ptr().cast::<u32>().is_aligned() {
            return Err(Error::Mapping);
        }
        let id = regs.read::<u32>(0);
        if id & 0xf00f_0000 != 0xa007_0000 {
            return Err(Error::Product(id));
        }
        let identity = Identity {
            id,
            shaders: u64::from(regs.read::<u32>(0x100))
                | (u64::from(regs.read::<u32>(0x104)) << 32),
            address_spaces: regs.read(0x18),
            csf: regs.read(0x1c),
        };
        if regs.read::<u32>(0x704) != 0 || regs.read::<u32>(MASK) != 0 {
            return Err(Error::Busy);
        }
        Ok((Self(regs.clone()), ResetIrq(regs), identity))
    }

    /// Issue one soft reset after installing the interrupt handler.
    pub fn start_reset(&mut self) -> Result<(), Error> {
        self.0.write(CLEAR, RESET_COMPLETED);
        let pending = self.raw_status();
        if pending != 0 {
            return Err(Error::Pending(pending));
        }
        self.0.write(MASK, RESET_COMPLETED);
        self.0.write(COMMAND, SOFT_RESET);
        Ok(())
    }

    /// Read the unmasked interrupt state for timeout diagnostics.
    pub fn raw_status(&self) -> u32 {
        self.0.read(RAW)
    }

    /// Mask the source and drain posted writes before removing the handler.
    pub fn quiesce(&mut self) {
        self.0.write(MASK, 0u32);
        let _ = self.0.read::<u32>(MASK);
    }
}

impl ResetIrq {
    /// Acknowledge only a masked reset completion (write-one-to-clear).
    pub fn handle(&mut self) -> bool {
        if self.0.read::<u32>(STATUS) & RESET_COMPLETED == 0 {
            return false;
        }
        self.0.write(CLEAR, RESET_COMPLETED);
        self.0.read::<u32>(RAW) & RESET_COMPLETED == 0
    }
}
