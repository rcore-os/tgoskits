//! Arm PrimeCell PL011 UART register model.

use alloc::sync::Arc;

use ax_sync::{RawSpinLock, RawSpinLockIrqSaveGuard};
use axdevice_base::{AccessWidth, DeviceError, DeviceResult, IrqLine};

use super::{
    SerialBackend, SerialEndpoint,
    endpoint::{IrqUpdate, RX_POLL_BUFFER_SIZE},
    fifo::{ByteFifo, RxFifo},
};

const REG_DR: usize = 0x000;
const REG_RSR_ECR: usize = 0x004;
const REG_FR: usize = 0x018;
const REG_IBRD: usize = 0x024;
const REG_FBRD: usize = 0x028;
const REG_LCRH: usize = 0x02c;
const REG_CR: usize = 0x030;
const REG_IFLS: usize = 0x034;
const REG_IMSC: usize = 0x038;
const REG_RIS: usize = 0x03c;
const REG_MIS: usize = 0x040;
const REG_ICR: usize = 0x044;
const REG_DMACR: usize = 0x048;
const REGISTER_BLOCK_SIZE: usize = 0x1000;

const FR_TXFE: u32 = 1 << 7;
const FR_RXFF: u32 = 1 << 6;
const FR_TXFF: u32 = 1 << 5;
const FR_RXFE: u32 = 1 << 4;
const FR_BUSY: u32 = 1 << 3;
const FR_CTS: u32 = 1;

const INT_RX: u32 = 1 << 4;
const INT_TX: u32 = 1 << 5;
const INT_RX_TIMEOUT: u32 = 1 << 6;

const CR_UART_ENABLE: u32 = 1;
const CR_TX_ENABLE: u32 = 1 << 8;
const CR_RX_ENABLE: u32 = 1 << 9;

const RX_FIFO_CAPACITY: usize = 256;
const TX_FIFO_CAPACITY: usize = 16;

struct Pl011State {
    rx_fifo: RxFifo<RX_FIFO_CAPACITY>,
    tx_fifo: ByteFifo<TX_FIFO_CAPACITY>,
    irq_lowered: bool,
    tx_drain_active: bool,
    integer_baud_rate: u32,
    fractional_baud_rate: u32,
    line_control: u32,
    control: u32,
    interrupt_fifo_level: u32,
    interrupt_mask: u32,
    dma_control: u32,
    tx_interrupt_pending: bool,
    receive_error: u32,
}

impl Pl011State {
    const fn new() -> Self {
        Self {
            rx_fifo: RxFifo::new(),
            tx_fifo: ByteFifo::new(),
            irq_lowered: false,
            tx_drain_active: false,
            integer_baud_rate: 1,
            fractional_baud_rate: 0,
            line_control: 0,
            control: CR_UART_ENABLE | CR_TX_ENABLE | CR_RX_ENABLE,
            interrupt_fifo_level: 0x12,
            interrupt_mask: 0,
            dma_control: 0,
            tx_interrupt_pending: true,
            receive_error: 0,
        }
    }

    /// The transmitter is enabled only while both `UARTEN` and `TXE` are set.
    fn transmit_enabled(&self) -> bool {
        self.control & (CR_UART_ENABLE | CR_TX_ENABLE) == (CR_UART_ENABLE | CR_TX_ENABLE)
    }

    fn flags(&self) -> u32 {
        let mut flags = FR_CTS;
        if self.tx_fifo.is_empty() && !self.tx_drain_active {
            flags |= FR_TXFE;
        } else {
            // Disabling transmission pauses backend submission; it does not
            // make retained FIFO contents complete or empty.
            flags |= FR_BUSY;
        }
        if self.tx_fifo.is_full() {
            flags |= FR_TXFF;
        }
        if self.rx_fifo.is_empty() {
            flags |= FR_RXFE;
        }
        if self.rx_fifo.is_full() {
            flags |= FR_RXFF;
        }
        flags
    }

    fn raw_interrupts(&self) -> u32 {
        let mut interrupts = 0;
        if !self.rx_fifo.is_empty() && self.control & CR_RX_ENABLE != 0 {
            interrupts |= INT_RX | INT_RX_TIMEOUT;
        }
        if self.tx_interrupt_pending && self.control & CR_TX_ENABLE != 0 {
            interrupts |= INT_TX;
        }
        interrupts
    }

    fn irq_asserted(&self) -> bool {
        self.raw_interrupts() & self.interrupt_mask != 0
    }

    fn sample_irq(&mut self) -> IrqUpdate {
        IrqUpdate::sample(self.irq_asserted(), &mut self.irq_lowered)
    }
}

/// PL011 UART core with an external byte backend and virtual IRQ.
pub struct Pl011 {
    state: RawSpinLock<Pl011State>,
    endpoint: SerialEndpoint,
}

impl Pl011 {
    /// Creates a powered-on PL011 UART.
    pub fn new(backend: Arc<dyn SerialBackend>, irq: IrqLine) -> Self {
        Self {
            state: RawSpinLock::new_initialized(Pl011State::new()),
            endpoint: SerialEndpoint::new(backend, irq, "signal PL011 IRQ"),
        }
    }

    pub(super) fn attach_work(
        &mut self,
        work: Option<(axdevice_base::DeviceId, Arc<dyn crate::WorkAccessPort>)>,
    ) {
        self.endpoint.attach_work(work);
    }

    fn state(&self) -> RawSpinLockIrqSaveGuard<'_, Pl011State> {
        self.state.lock_irqsave()
    }

    fn drain_tx(&self) -> DeviceResult {
        let mut bytes = [0; TX_FIFO_CAPACITY];
        let count = {
            let mut state = self.state();
            if state.tx_drain_active {
                0
            } else if !state.transmit_enabled() {
                // A disabled transmitter keeps its retained bytes in the FIFO
                // and must not reach the backend until `UARTEN` and `TXE` are
                // set again.
                0
            } else {
                let count = state.tx_fifo.copy_to(&mut bytes);
                if count == 0 {
                    0
                } else {
                    state.tx_drain_active = true;
                    count
                }
            }
        };
        // The register guard is released here: an idle drain publishes the IRQ
        // level only after the sleepable state lock is dropped.
        if count == 0 {
            return self.refresh_irq();
        }

        let accepted = self.endpoint.try_write(&bytes[..count]);
        {
            let mut state = self.state();
            state.tx_fifo.discard(accepted);
            state.tx_drain_active = false;
            if accepted != 0 {
                state.tx_interrupt_pending = true;
            }
        }
        self.refresh_irq()
    }

    /// Runs one worker batch of TX and RX, then publishes the virtual IRQ.
    pub fn poll(&self) -> DeviceResult {
        self.endpoint.while_running(|| {
            self.refresh_irq()?;
            self.drain_tx()?;
            self.fill_rx()
        })
    }

    pub(super) fn reset(&self) -> DeviceResult {
        self.endpoint.reset(|| *self.state() = Pl011State::new())
    }

    pub(super) fn suspend(&self, stopping: bool) {
        self.endpoint.suspend(stopping);
    }

    pub(super) fn resume(&self) -> DeviceResult {
        self.endpoint.resume()
    }

    fn fill_rx(&self) -> DeviceResult {
        let capacity = self.state().rx_fifo.begin_read(RX_POLL_BUFFER_SIZE);
        let Some(capacity) = capacity else {
            return self.refresh_irq();
        };
        self.endpoint.poll_rx(
            capacity,
            |bytes| self.state().rx_fifo.finish_read(bytes),
            || self.state().sample_irq(),
        )
    }

    fn refresh_irq(&self) -> DeviceResult {
        self.endpoint.refresh_irq(|| self.state().sample_irq())
    }

    /// Reads one PL011 register.
    pub fn read(&self, offset: usize, width: AccessWidth) -> DeviceResult<u64> {
        validate_width(width)?;
        let (value, refill) = {
            let mut state = self.state();
            let was_asserted = state.irq_asserted();
            let value = match offset {
                REG_DR => state.rx_fifo.pop().unwrap_or(0) as u32 | state.receive_error,
                REG_RSR_ECR => state.receive_error,
                REG_FR => state.flags(),
                REG_IBRD => state.integer_baud_rate,
                REG_FBRD => state.fractional_baud_rate,
                REG_LCRH => state.line_control,
                REG_CR => state.control,
                REG_IFLS => state.interrupt_fifo_level,
                REG_IMSC => state.interrupt_mask,
                REG_RIS => state.raw_interrupts(),
                REG_MIS => state.raw_interrupts() & state.interrupt_mask,
                REG_DMACR => state.dma_control,
                0xfe0..=0xffc if offset & 3 == 0 => peripheral_id(offset),
                _ if offset < REGISTER_BLOCK_SIZE => 0,
                _ => {
                    return Err(DeviceError::OutOfRange {
                        addr: offset as u64,
                    });
                }
            };
            state.irq_lowered |= was_asserted && !state.irq_asserted();
            (value, offset == REG_DR && state.rx_fifo.is_empty())
        };
        if refill {
            self.endpoint.notify()?;
        }
        Ok(value as u64)
    }

    /// Writes one PL011 register.
    pub fn write(&self, offset: usize, width: AccessWidth, value: u64) -> DeviceResult {
        validate_width(width)?;
        let value = value as u32;
        let (drain_tx, tx_reenable) = {
            let mut state = self.state();
            let was_asserted = state.irq_asserted();
            let mut drain_tx = false;
            let mut tx_reenable = false;
            match offset {
                REG_DR => {
                    if state.transmit_enabled() {
                        drain_tx = state.tx_fifo.push(value as u8);
                        if drain_tx {
                            state.tx_interrupt_pending = false;
                        }
                    }
                }
                REG_RSR_ECR => state.receive_error = 0,
                REG_IBRD => state.integer_baud_rate = value & 0xffff,
                REG_FBRD => state.fractional_baud_rate = value & 0x3f,
                REG_LCRH => state.line_control = value,
                REG_CR => {
                    let enabled = state.transmit_enabled();
                    state.control = value & 0xffff;
                    // A disable keeps the retained FIFO untouched. Restoring
                    // both enable bits with a non-empty FIFO resumes the queue
                    // through one locked-out drain.
                    tx_reenable = !enabled && state.transmit_enabled() && !state.tx_fifo.is_empty();
                }
                REG_IFLS => state.interrupt_fifo_level = value & 0x3f,
                REG_IMSC => state.interrupt_mask = value & 0x7ff,
                REG_ICR => {
                    if value & INT_TX != 0 {
                        state.tx_interrupt_pending = false;
                    }
                    if value & (INT_RX | INT_RX_TIMEOUT) != 0 && state.rx_fifo.is_empty() {
                        state.receive_error = 0;
                    }
                }
                REG_DMACR => state.dma_control = value & 0x7,
                REG_FR | REG_RIS | REG_MIS | 0xfe0..=0xffc => {}
                _ if offset < REGISTER_BLOCK_SIZE => {}
                _ => {
                    return Err(DeviceError::OutOfRange {
                        addr: offset as u64,
                    });
                }
            }
            state.irq_lowered |= was_asserted && !state.irq_asserted();
            (drain_tx, tx_reenable)
        };

        if drain_tx || tx_reenable || matches!(offset, REG_CR | REG_IMSC | REG_ICR | REG_IFLS) {
            self.endpoint.notify()?;
        }
        Ok(())
    }
}

fn validate_width(width: AccessWidth) -> DeviceResult {
    if matches!(
        width,
        AccessWidth::Byte | AccessWidth::Word | AccessWidth::Dword
    ) {
        Ok(())
    } else {
        Err(DeviceError::InvalidWidth {
            expected: AccessWidth::Dword,
            actual: width,
        })
    }
}

fn peripheral_id(offset: usize) -> u32 {
    const IDS: [u32; 8] = [0x11, 0x10, 0x14, 0x00, 0x0d, 0xf0, 0x05, 0xb1];
    IDS[(offset - 0xfe0) / 4]
}
