use alloc::sync::Arc;
use core::{
    ptr::NonNull,
    sync::atomic::{self, AtomicBool, AtomicU32, AtomicU64, Ordering},
};

use dma_api::{DeviceDma, DmaConstraints};
use mmio_api::MmioRaw;
use sdmmc_protocol::{
    error::{Error, ErrorContext, Phase},
    sdio::host::{BusWidth, SdMmcIrqHandle, SignalVoltage},
};
use volatile::VolatilePtr;

use crate::{
    Event, PhytiumMciIrqHandle,
    command::CommandState,
    dma::{IDMAC_MAX_TRANSFER_SIZE, IdmacRing},
    regs::{
        CARD_THRCTL_OFFSET, CLK_DIVIDER_OFFSET, CLK_SRC_OFFSET, CType, ClkEna, ClockSource, Cmd,
        IRQ_LATCH_OFFSET, RIntSts, RegisterBlock, RegisterBlockVolatileFieldAccess, Uhs,
    },
    timing::TimingTable,
};

pub(crate) const FIFO_THRESHOLD: u32 = (2 << 28) | (7 << 16) | 0x100;
pub(crate) const CARD_READ_THRESHOLD_ENABLE: u32 = 1;
pub(crate) const CARD_READ_THRESHOLD_DEPTH8: u32 = 1 << 23;
pub(crate) const BMOD_SOFTWARE_RESET: u32 = 1;
const RESET_POLL_LIMIT: usize = 1_000_000;
const CLOCK_POLL_LIMIT: usize = 1_000_000;

#[derive(Clone, Copy, Debug)]
pub(crate) struct PendingData {
    pub direction: sdmmc_protocol::DataDirection,
    pub block_size: u32,
    pub block_count: u32,
}

pub(crate) struct IrqState {
    status_mailbox: AtomicU64,
    idmac_mailbox: AtomicU64,
    next_generation: AtomicU32,
}

const IRQ_GENERATION_SHIFT: u64 = 32;
const IRQ_STATUS_MASK: u64 = u32::MAX as u64;

impl IrqState {
    const fn new() -> Self {
        Self {
            status_mailbox: AtomicU64::new(0),
            idmac_mailbox: AtomicU64::new(0),
            next_generation: AtomicU32::new(0),
        }
    }

    pub(crate) fn begin_request(&self) {
        let generation = self.next_generation();
        let clean = pack_mailbox(generation, 0);
        self.idmac_mailbox.store(clean, Ordering::Release);
        self.status_mailbox.store(clean, Ordering::Release);
    }

    pub(crate) fn end_request(&self) {
        self.status_mailbox.store(0, Ordering::Release);
        self.idmac_mailbox.store(0, Ordering::Release);
    }

    pub(crate) fn cache_if_current(&self, generation: u32, status: u32, idmac_status: u32) {
        if generation == 0 {
            return;
        }
        if status != 0 {
            cache_mailbox_if_current(&self.status_mailbox, generation, status);
        }
        if idmac_status != 0 {
            cache_mailbox_if_current(&self.idmac_mailbox, generation, idmac_status);
        }
    }

    pub(crate) fn generation(&self) -> u32 {
        mailbox_generation(self.status_mailbox.load(Ordering::Acquire))
    }

    pub(crate) fn take_status(&self, mask: u32) -> u32 {
        take_mailbox_bits(&self.status_mailbox, mask)
    }

    pub(crate) fn take_idmac_status(&self, mask: u32) -> u32 {
        take_mailbox_bits(&self.idmac_mailbox, mask)
    }

    pub(crate) fn clear_status(&self, mask: u32) {
        clear_mailbox_bits(&self.status_mailbox, mask);
    }

    pub(crate) fn clear_all(&self) {
        clear_mailbox_bits(&self.status_mailbox, u32::MAX);
        clear_mailbox_bits(&self.idmac_mailbox, u32::MAX);
    }

    pub(crate) fn diagnostic_status(&self) -> (u32, u32) {
        (
            mailbox_status(self.status_mailbox.load(Ordering::Acquire)),
            mailbox_status(self.idmac_mailbox.load(Ordering::Acquire)),
        )
    }

    #[cfg(test)]
    pub(crate) fn pending_status(&self) -> u32 {
        mailbox_status(self.status_mailbox.load(Ordering::Acquire))
    }

    #[cfg(test)]
    pub(crate) fn pending_idmac_status(&self) -> u32 {
        mailbox_status(self.idmac_mailbox.load(Ordering::Acquire))
    }

    fn next_generation(&self) -> u32 {
        let mut cur = self.next_generation.load(Ordering::Acquire);
        loop {
            let mut next = cur.wrapping_add(1);
            if next == 0 {
                next = 1;
            }
            match self.next_generation.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return next,
                Err(observed) => cur = observed,
            }
        }
    }
}

fn pack_mailbox(generation: u32, status: u32) -> u64 {
    ((generation as u64) << IRQ_GENERATION_SHIFT) | status as u64
}

fn mailbox_generation(value: u64) -> u32 {
    (value >> IRQ_GENERATION_SHIFT) as u32
}

fn mailbox_status(value: u64) -> u32 {
    (value & IRQ_STATUS_MASK) as u32
}

fn cache_mailbox_if_current(mailbox: &AtomicU64, generation: u32, status: u32) {
    let mut cur = mailbox.load(Ordering::Acquire);
    loop {
        if mailbox_generation(cur) != generation {
            return;
        }
        let next = pack_mailbox(generation, mailbox_status(cur) | status);
        match mailbox.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return,
            Err(observed) => cur = observed,
        }
    }
}

fn take_mailbox_bits(mailbox: &AtomicU64, mask: u32) -> u32 {
    let mut cur = mailbox.load(Ordering::Acquire);
    loop {
        let status = mailbox_status(cur);
        let taken = status & mask;
        if taken == 0 {
            return 0;
        }
        let next = pack_mailbox(mailbox_generation(cur), status & !mask);
        match mailbox.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return taken,
            Err(observed) => cur = observed,
        }
    }
}

fn clear_mailbox_bits(mailbox: &AtomicU64, mask: u32) {
    let mut cur = mailbox.load(Ordering::Acquire);
    loop {
        let next = pack_mailbox(mailbox_generation(cur), mailbox_status(cur) & !mask);
        match mailbox.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return,
            Err(observed) => cur = observed,
        }
    }
}

pub(crate) struct IrqCore {
    pub(crate) regs: VolatilePtr<'static, RegisterBlock>,
    base_addr: usize,
    pub(crate) state: IrqState,
}

// SAFETY: `IrqCore` is shared only between task-side polling and the IRQ
// top-half. MMIO accesses are volatile and event sharing goes through atomics.
unsafe impl Send for IrqCore {}
// SAFETY: See the `Send` impl.
unsafe impl Sync for IrqCore {}

impl IrqCore {
    fn new(regs: VolatilePtr<'static, RegisterBlock>, base_addr: usize) -> Self {
        Self {
            regs,
            base_addr,
            state: IrqState::new(),
        }
    }

    fn clear_soc_irq_latch(&self) {
        let latch = (self.base_addr + IRQ_LATCH_OFFSET) as *mut u32;
        // SAFETY: `base_addr` owns the controller's full MMIO resource and
        // Linux's Phytium MCI top half requires a 32-bit write to the private
        // IRQ latch at offset 0xfd0 before reading controller status.
        unsafe {
            latch.write_volatile(0);
        }
        atomic::fence(Ordering::SeqCst);
    }
}

/// Owned Phytium MCI/FSDIF controller instance.
pub struct PhytiumMci {
    pub(crate) regs: VolatilePtr<'static, RegisterBlock>,
    pub(crate) base_addr: usize,
    pub(crate) command_state: CommandState,
    pub(crate) pending_data: Option<PendingData>,
    pub(crate) data_cmd_index: u8,
    pub(crate) data_blocks_remaining: u32,
    pub(crate) dma: Option<DeviceDma>,
    pub(crate) idmac_ring: Option<IdmacRing>,
    pub(crate) dma_mask: u64,
    pub(crate) dma_poisoned: bool,
    pub(crate) use_hold_reg: bool,
    pub(crate) irq: Arc<IrqCore>,
    completion_irq_enabled: AtomicBool,
    pub(crate) host2_next_id: u64,
    pub(crate) host2_active_id: Option<u64>,
}

impl PhytiumMci {
    /// Constructs a controller over an already-mapped MCI register aperture.
    ///
    /// # Safety
    ///
    /// `base` must be 4-byte aligned and point to a live, exclusively owned
    /// Phytium MCI register aperture of at least `0xfd4` bytes that includes the
    /// private IRQ latch at offset `0xfd0` and remains mapped for the returned
    /// controller's lifetime.
    pub unsafe fn new(base: NonNull<u8>) -> Self {
        let regs = unsafe { VolatilePtr::new(base.cast()) };
        let base_addr = base.as_ptr() as usize;
        Self {
            regs,
            base_addr,
            command_state: CommandState::Idle,
            pending_data: None,
            data_cmd_index: 0,
            data_blocks_remaining: 0,
            dma: None,
            idmac_ring: None,
            dma_mask: u32::MAX as u64,
            dma_poisoned: false,
            use_hold_reg: true,
            irq: Arc::new(IrqCore::new(regs, base_addr)),
            completion_irq_enabled: AtomicBool::new(false),
            host2_next_id: 0,
            host2_active_id: None,
        }
    }

    /// Constructs a controller from a live `mmio-api` mapping.
    ///
    /// # Safety
    ///
    /// `mmio` must describe an exclusively owned, live Phytium MCI register
    /// aperture satisfying [`PhytiumMci::new`]'s mapping requirements.
    pub unsafe fn new_from_mmio_raw(mmio: &MmioRaw) -> Self {
        unsafe { Self::new(mmio.as_nonnull_ptr()) }
    }

    /// Constructs a controller from a non-zero mapped register address.
    ///
    /// # Safety
    ///
    /// `base_addr` must be non-zero and satisfy [`PhytiumMci::new`]'s mapping,
    /// lifetime, and exclusive-ownership requirements.
    pub unsafe fn new_from_addr(base_addr: usize) -> Self {
        let base = NonNull::new(base_addr as *mut u8).expect("MMIO base address must be non-null");
        unsafe { Self::new(base) }
    }

    /// Return whether the controller currently reports media in slot 0.
    ///
    /// Phytium MCI follows the Linux driver's active-low `MCI_CARD_DETECT`
    /// convention: bit 0 clear means present, while bit 0 set means absent.
    /// Non-removable policy remains board glue responsibility.
    pub fn card_present(&self) -> bool {
        self.regs.cdetect().read() & 1 == 0
    }

    /// Install the DMA capability and allocate the controller-lifetime IDMAC ring.
    ///
    /// PhytiumPi deployments have only been validated with a 32-bit DMA
    /// aperture. Requests outside that aperture are rejected; there is no PIO
    /// fallback.
    pub fn configure_dma(&mut self, dma: DeviceDma) -> Result<(), Error> {
        if !matches!(self.command_state, CommandState::Idle)
            || self.pending_data.is_some()
            || self.host2_active_id.is_some()
        {
            return Err(Error::Busy);
        }
        let hardware_mask = dma.info().constraints().max_dma_addr.min(u32::MAX as u64);
        let inherited = dma.info().constraints();
        let dma = dma.with_constraints(DmaConstraints {
            max_dma_addr: hardware_mask,
            align: inherited.align.max(crate::dma::IDMAC_BUFFER_ALIGN as usize),
            boundary: inherited.boundary,
            max_segment_size: Some(
                inherited
                    .max_segment_size
                    .unwrap_or(IDMAC_MAX_TRANSFER_SIZE)
                    .min(IDMAC_MAX_TRANSFER_SIZE),
            ),
            max_segments: inherited.max_segments,
        });
        let ring = IdmacRing::allocate(&dma)?;
        self.dma_mask = hardware_mask;
        self.idmac_ring = Some(ring);
        self.dma = Some(dma);
        Ok(())
    }

    pub(crate) fn check_not_poisoned(&self) -> Result<(), Error> {
        if self.dma_poisoned {
            Err(Error::BusError(ErrorContext::new(Phase::DataRead)))
        } else {
            Ok(())
        }
    }

    pub(crate) fn poison_dma(&mut self) {
        self.dma_poisoned = true;
    }

    /// Resets the controller and programs its baseline identification timing.
    ///
    /// Disables clocks, interrupts, and DMA, resets the controller, FIFO, DMA,
    /// and IDMAC state, clears pending status, and programs identification-mode
    /// timing. Returns a timeout error if hardware does not complete a reset.
    pub fn reset_and_init(&mut self) -> Result<(), Error> {
        self.regs.clkena().write(ClkEna::new());
        self.regs.ctrl().update(|r| {
            r.with_use_internal_dmac(false)
                .with_dma_enable(false)
                .with_int_enable(false)
        });
        self.regs.ctrl().update(|r| {
            r.with_controller_reset(true)
                .with_fifo_reset(true)
                .with_dma_reset(true)
        });
        self.wait_reset_clear(Phase::Init)?;
        self.start_idmac_reset();
        self.wait_idmac_reset(Phase::Init)?;

        self.regs.intmask().write(0);
        self.regs.idinten().write(0);
        self.clear_all_int_status();
        self.regs.idsts().write(u32::MAX);
        self.irq.state.clear_all();
        self.completion_irq_enabled.store(false, Ordering::Release);

        self.regs.ctype().write(CType::new());
        self.regs.uhs().write(Uhs::new());
        self.regs.tmout().write(0xffff_ffff);
        self.regs.pwren().write(1);
        self.regs.fifoth().write(FIFO_THRESHOLD);
        self.write_ext_reg(
            CARD_THRCTL_OFFSET,
            CARD_READ_THRESHOLD_ENABLE | CARD_READ_THRESHOLD_DEPTH8,
        );

        self.program_timing(TimingTable::sd_for_speed(
            sdmmc_protocol::sdio::host::ClockSpeed::Identification,
        )?)?;
        if let Some(ring) = self.idmac_ring.as_mut() {
            ring.clear_after_reset();
        }
        self.dma_poisoned = false;
        Ok(())
    }

    pub(crate) fn reset_and_init_preserving_irq(&mut self) -> Result<(), Error> {
        let was_irq_enabled = self.completion_irq_enabled();
        self.reset_and_init()?;
        if was_irq_enabled {
            self.enable_completion_irq();
        }
        Ok(())
    }

    /// Programs the external clock source, dividers, and hold behavior.
    ///
    /// Gates the card clock before changing clock registers and re-enables it
    /// afterward. Returns a timeout error if the external clock fails to become
    /// ready.
    pub fn program_timing(&mut self, timing: TimingTable) -> Result<(), Error> {
        self.use_hold_reg = timing.use_hold;
        self.update_external_clock(timing.clk_src)?;
        self.set_card_clock(false)?;
        self.send_update_clock(false)?;
        self.program_clock_dividers(timing);
        self.set_card_clock(true)?;
        self.send_update_clock(false)?;
        Ok(())
    }

    pub(crate) fn program_clock_dividers(&self, timing: TimingTable) {
        self.regs.clkdiv().write(timing.clk_div);
        if let Some(divider) = timing.mci_clock_divider() {
            self.write_ext_reg(CLK_DIVIDER_OFFSET, u32::from(divider));
        }
    }

    fn update_external_clock(&self, raw: u32) -> Result<(), Error> {
        self.write_ext_reg(CLK_SRC_OFFSET, 0);
        self.write_ext_reg(CLK_SRC_OFFSET, raw);
        for _ in 0..CLOCK_POLL_LIMIT {
            if self.regs.cksts().read().ready() {
                return Ok(());
            }
            core::hint::spin_loop();
        }
        Err(Error::Timeout(ErrorContext::new(Phase::Init)))
    }

    fn set_card_clock(&self, enable: bool) -> Result<(), Error> {
        let value = if enable {
            ClkEna::new().with_cclk_enable(1)
        } else {
            ClkEna::new()
        };
        self.regs.clkena().write(value);
        Ok(())
    }

    pub(crate) fn send_update_clock(&self, voltage_switch: bool) -> Result<(), Error> {
        self.regs.cmd().write(
            Cmd::new()
                .with_start_cmd(true)
                .with_wait_prvdata_complete(true)
                .with_update_clock_registers_only(true)
                .with_volt_switch(voltage_switch),
        );
        for _ in 0..CLOCK_POLL_LIMIT {
            if !self.regs.cmd().read().start_cmd() {
                return Ok(());
            }
            core::hint::spin_loop();
        }
        Err(Error::Timeout(ErrorContext::new(Phase::Init)))
    }

    fn wait_reset_clear(&self, phase: Phase) -> Result<(), Error> {
        for _ in 0..RESET_POLL_LIMIT {
            let c = self.regs.ctrl().read();
            if !c.controller_reset() && !c.fifo_reset() && !c.dma_reset() {
                self.send_update_clock(false)?;
                return Ok(());
            }
            core::hint::spin_loop();
        }
        Err(Error::Timeout(ErrorContext::new(phase)))
    }

    pub(crate) fn clear_all_int_status(&self) {
        let cur = self.regs.rintsts().read();
        self.regs.rintsts().write(cur);
    }

    /// Enables command, data, FIFO, and error interrupts on the controller.
    ///
    /// Callers must install the IRQ endpoint before enabling this mask.
    pub fn enable_completion_irq(&mut self) {
        self.completion_irq_enabled.store(true, Ordering::Release);
        self.regs.intmask().write(
            crate::MCI_INT_COMMAND_DONE
                | crate::MCI_INT_DATA_TRANSFER_OVER
                | crate::MCI_INT_RXDR
                | crate::MCI_INT_TXDR
                | crate::MCI_INT_ERROR_MASK,
        );
        self.regs.ctrl().update(|r| r.with_int_enable(true));
    }

    /// Disables all controller interrupt sources.
    pub fn disable_completion_irq(&mut self) {
        self.completion_irq_enabled.store(false, Ordering::Release);
        self.regs.intmask().write(0);
        self.regs.ctrl().update(|r| r.with_int_enable(false));
    }

    /// Returns whether completion interrupts are currently enabled.
    pub fn completion_irq_enabled(&self) -> bool {
        self.completion_irq_enabled.load(Ordering::Acquire)
    }

    pub(crate) fn irq_endpoint(&mut self) -> PhytiumMciIrqHandle {
        PhytiumMciIrqHandle {
            irq: self.irq.clone(),
        }
    }

    pub(crate) fn event_from_raw_irq(raw: u32, idsts: u32) -> Event {
        if raw & crate::MCI_INT_ERROR_MASK != 0 {
            Event::Error { raw_status: raw }
        } else if idsts & crate::MCI_IDSTS_LATCH_ERROR_MASK != 0 {
            Event::Error { raw_status: idsts }
        } else if raw & crate::MCI_INT_DATA_TRANSFER_OVER != 0 {
            Event::TransferComplete
        } else if raw & crate::MCI_INT_COMMAND_DONE != 0 {
            Event::CommandComplete
        } else if raw & crate::MCI_INT_RXDR != 0 {
            Event::ReceiveReady
        } else if raw & crate::MCI_INT_TXDR != 0 {
            Event::TransmitReady
        } else if raw != 0 || idsts != 0 {
            Event::Other {
                raw_status: raw | idsts,
            }
        } else {
            Event::None
        }
    }

    pub(crate) fn set_bus_width(&mut self, width: BusWidth) {
        let ctype = match width {
            BusWidth::Bit1 => CType::new(),
            BusWidth::Bit4 => CType::new().with_width4(1),
            BusWidth::Bit8 => CType::new().with_width8(1),
        };
        self.regs.ctype().write(ctype);
    }

    pub(crate) fn program_data_phase(&self, block_size: u32, block_count: u32) {
        self.regs.blksiz().write(block_size);
        self.regs.bytcnt().write(block_size * block_count);
    }

    pub(crate) fn reset_fifo(&self, phase: Phase) -> Result<(), Error> {
        self.regs.ctrl().update(|r| r.with_fifo_reset(true));
        for _ in 0..RESET_POLL_LIMIT {
            if !self.regs.ctrl().read().fifo_reset() {
                return Ok(());
            }
            core::hint::spin_loop();
        }
        Err(Error::Timeout(ErrorContext::new(phase)))
    }

    pub(crate) fn reset_dma(&self, phase: Phase) -> Result<(), Error> {
        self.regs.ctrl().update(|r| r.with_dma_reset(true));
        for _ in 0..RESET_POLL_LIMIT {
            if !self.regs.ctrl().read().dma_reset() {
                self.start_idmac_reset();
                return self.wait_idmac_reset(phase);
            }
            core::hint::spin_loop();
        }
        Err(Error::Timeout(ErrorContext::new(phase)))
    }

    pub(crate) fn start_idmac_reset(&self) {
        self.regs.dbaddrl().write(0);
        self.regs.dbaddrh().write(0);
        // Reset from a disabled bus mode so stale enable/fixed-burst state
        // cannot survive controller recovery.
        self.regs.bmod().write(BMOD_SOFTWARE_RESET);
    }

    pub(crate) fn idmac_reset_complete(&self) -> bool {
        self.regs.bmod().read() & BMOD_SOFTWARE_RESET == 0
    }

    fn wait_idmac_reset(&self, phase: Phase) -> Result<(), Error> {
        for _ in 0..RESET_POLL_LIMIT {
            if self.idmac_reset_complete() {
                return Ok(());
            }
            core::hint::spin_loop();
        }
        Err(Error::Timeout(ErrorContext::new(phase)))
    }

    pub(crate) fn translate_int_error(&self, ints: RIntSts, phase: Phase, cmd_index: u8) -> Error {
        let ctx = ErrorContext::for_cmd(phase, cmd_index);
        if ints.response_timeout() || ints.data_read_timeout() || ints.host_timeout() {
            Error::Timeout(ctx)
        } else if ints.response_crc_error() || ints.data_crc_error() {
            Error::Crc(ctx)
        } else if ints.response_error() {
            Error::BadResponse(ctx)
        } else if matches!(phase, Phase::DataRead) {
            Error::ReadError(ctx)
        } else if matches!(phase, Phase::DataWrite) {
            Error::WriteError(ctx)
        } else {
            Error::BusError(ctx)
        }
    }

    pub(crate) fn write_ext_reg(&self, offset: usize, value: u32) {
        let ptr = (self.base_addr + offset) as *mut u32;
        unsafe {
            ptr.write_volatile(value);
        }
        atomic::fence(atomic::Ordering::SeqCst);
    }

    pub(crate) fn read_clock_source_raw(&self) -> u32 {
        let ptr = (self.base_addr + CLK_SRC_OFFSET) as *const u32;
        unsafe { ptr.read_volatile() }
    }

    #[allow(dead_code)]
    fn read_clock_source(&self) -> ClockSource {
        ClockSource::from_bits(self.read_clock_source_raw())
    }
}

impl SdMmcIrqHandle for PhytiumMciIrqHandle {
    type Event = Event;

    fn handle_irq(&mut self) -> Self::Event {
        handle_irq_core(&self.irq)
    }
}

fn handle_irq_core(irq: &IrqCore) -> Event {
    irq.clear_soc_irq_latch();
    let generation = irq.state.generation();
    let raw = irq.regs.rintsts().read().into_bits();
    let idsts = irq.regs.idsts().read();
    let enabled_raw = raw & irq.regs.intmask().read();
    let enabled_idsts = idsts & irq.regs.idinten().read();
    if raw != 0 {
        irq.regs.rintsts().write(RIntSts::from_bits(raw));
    }
    if idsts != 0 {
        irq.regs.idsts().write(idsts);
    }
    irq.state
        .cache_if_current(generation, enabled_raw, enabled_idsts);

    PhytiumMci::event_from_raw_irq(enabled_raw, enabled_idsts)
}

pub(crate) fn uhs_bits_after_voltage(bits: Uhs, voltage: SignalVoltage) -> Result<Uhs, Error> {
    match voltage {
        SignalVoltage::V330 => Ok(bits.with_volt(0)),
        SignalVoltage::V180 => Ok(bits.with_volt(1)),
        SignalVoltage::V120 => Err(Error::UnsupportedCommand),
        // Future SignalVoltage variants are not supported by this controller.
        _ => Err(Error::UnsupportedCommand),
    }
}

unsafe impl Send for PhytiumMci {}
unsafe impl Sync for PhytiumMci {}

#[cfg(test)]
mod tests {
    use core::ptr::NonNull;

    use super::*;

    #[test]
    fn disabled_idmac_receive_status_is_acknowledged_without_wakeup() {
        let mut mmio = [0u32; 1024];
        let base = NonNull::new(mmio.as_mut_ptr().cast()).unwrap();
        let mut host = unsafe { PhytiumMci::new(base) };
        host.irq.state.begin_request();
        let old_generation = host.irq.state.generation();
        const IDSTS_WORD: usize = 36;
        const IDSTS_RECEIVE: u32 = 1 << 1;

        unsafe {
            mmio.as_mut_ptr()
                .add(IDSTS_WORD)
                .write_volatile(IDSTS_RECEIVE)
        };

        assert_eq!(host.irq_endpoint().handle_irq(), crate::Event::None);
        assert_eq!(host.irq.state.pending_idmac_status(), 0);
        assert_eq!(host.irq.state.pending_status(), 0);

        let _ = host.irq.state.take_idmac_status(IDSTS_RECEIVE);
        host.irq.state.end_request();
        host.irq.state.begin_request();
        assert_ne!(host.irq.state.generation(), old_generation);
        host.irq
            .state
            .cache_if_current(old_generation, 0, IDSTS_RECEIVE);
        assert_eq!(host.irq.state.pending_idmac_status(), 0);
    }

    #[test]
    fn hard_irq_ack_clears_phytium_soc_irq_latch() {
        let mut mmio = [0u32; 1024];
        mmio[IRQ_LATCH_OFFSET / size_of::<u32>()] = u32::MAX;
        let base = NonNull::new(mmio.as_mut_ptr().cast()).unwrap();
        let mut host = unsafe { PhytiumMci::new(base) };

        assert_eq!(host.irq_endpoint().handle_irq(), crate::Event::None);
        assert_eq!(mmio[IRQ_LATCH_OFFSET / size_of::<u32>()], 0);
    }
}
