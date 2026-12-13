//! ESP32-S31 UART.
//!
//! The block is the ESP32-C6 generation: configuration registers suffixed
//! `_SYNC` are shadow registers that take effect after `REG_UPDATE`, and the
//! baud divider has a 1/16 fractional part. The clock source is the 40 MHz
//! XTAL; the ROM leaves the divider programmed for the firmware console.

use core::ptr;

use rdif_serial::{
    Config, ConfigError, IrqRxBatch, Parity, RxErrorFlags, RxFlag, RxSample, SerialEventSet,
    SerialIrqEvent, SerialIrqReport, SerialParts, SplitUart, StopBits, UartEmergencyTx, UartInfo,
    UartIrq, UartPort,
};

const FIFO: usize = 0x00;
const INT_ST: usize = 0x08;
const INT_ENA: usize = 0x0c;
const INT_CLR: usize = 0x10;
const CLKDIV_SYNC: usize = 0x14;
const STATUS: usize = 0x1c;
const CONF0_SYNC: usize = 0x20;
const CONF1: usize = 0x24;
const TOUT_CONF_SYNC: usize = 0x64;
const CLK_CONF: usize = 0x88;
const REG_UPDATE: usize = 0x98;

const RXFIFO_FULL_INT: u32 = 1 << 0;
const TXFIFO_EMPTY_INT: u32 = 1 << 1;
const BRK_DET_INT: u32 = 1 << 7;
const RXFIFO_TOUT_INT: u32 = 1 << 8;

const RXFIFO_CNT: u32 = 0xff;
const TXFIFO_CNT: u32 = 0xff << 16;

const PARITY: u32 = 1 << 0;
const PARITY_EN: u32 = 1 << 1;
const BIT_NUM: u32 = 0b11 << 2;
const STOP_BIT_NUM: u32 = 0b11 << 4;
const STOP_BIT_NUM_1: u32 = 1 << 4;
const STOP_BIT_NUM_2: u32 = 3 << 4;

const RXFIFO_FULL_THRHD: u32 = 0xff;
const TXFIFO_EMPTY_THRHD: u32 = 0xff << 8;
const RX_TOUT_EN: u32 = 1 << 0;

const TX_SCLK_EN: u32 = 1 << 24;
const RX_SCLK_EN: u32 = 1 << 25;
const REG_UPDATE_BIT: u32 = 1 << 0;

const CLKDIV: u32 = 0x0fff;
const CLKDIV_FRAG_SHIFT: u32 = 20;

const TX_FIFO_SIZE: u32 = 127;
const RX_THRESHOLD: u32 = 64;
const RX_TIMEOUT: u32 = 10;
const DIV16_MIN: u64 = 16 * 8;
const DIV16_MAX: u64 = 16 * 0x0fff + 15;
const RX_INTS: u32 = RXFIFO_FULL_INT | RXFIFO_TOUT_INT | BRK_DET_INT;

#[derive(Clone, Copy)]
struct Regs {
    base: usize,
    clock_hz: u32,
}

impl Regs {
    fn read(self, offset: usize) -> u32 {
        // SAFETY: the probe mapped the register window and every endpoint
        // shares the same exclusive ownership.
        unsafe { ptr::read_volatile((self.base + offset) as *const u32) }
    }

    fn write(self, offset: usize, value: u32) {
        // SAFETY: see `read`.
        unsafe { ptr::write_volatile((self.base + offset) as *mut u32, value) }
    }

    fn update(self) {
        self.write(REG_UPDATE, REG_UPDATE_BIT);
        for _ in 0..100_000 {
            if self.read(REG_UPDATE) & REG_UPDATE_BIT == 0 {
                return;
            }
            core::hint::spin_loop();
        }
    }

    fn tx_fifo_used(self) -> u32 {
        (self.read(STATUS) & TXFIFO_CNT) >> 16
    }

    fn rx_fifo_used(self) -> u32 {
        self.read(STATUS) & RXFIFO_CNT
    }

    fn set_baudrate(self, baudrate: u32) -> Result<(), ConfigError> {
        if baudrate == 0 {
            return Err(ConfigError::InvalidBaudrate);
        }
        let div16 = (u64::from(self.clock_hz) * 16 + u64::from(baudrate) / 2) / u64::from(baudrate);
        if !(DIV16_MIN..=DIV16_MAX).contains(&div16) {
            return Err(ConfigError::InvalidBaudrate);
        }
        self.write(
            CLKDIV_SYNC,
            ((div16 >> 4) as u32 & CLKDIV) | ((div16 & 0xf) as u32) << CLKDIV_FRAG_SHIFT,
        );
        Ok(())
    }

    fn baudrate(self) -> Option<u32> {
        let value = self.read(CLKDIV_SYNC);
        let div16 = ((value & CLKDIV) << 4) | (value >> CLKDIV_FRAG_SHIFT) & 0xf;
        (div16 != 0).then(|| (u64::from(self.clock_hz) * 16 / u64::from(div16)) as u32)
    }

    fn apply_line_config(self, config: &Config) -> Result<(), ConfigError> {
        let mut conf0 = self.read(CONF0_SYNC) & !(PARITY | PARITY_EN | BIT_NUM | STOP_BIT_NUM);
        if let Some(parity) = config.parity {
            match parity {
                Parity::None => {}
                Parity::Even => conf0 |= PARITY_EN,
                Parity::Odd => conf0 |= PARITY_EN | PARITY,
                Parity::Mark | Parity::Space => return Err(ConfigError::UnsupportedParity),
            }
        }
        if let Some(bits) = config.data_bits {
            conf0 |= ((bits as u32) - 5) << 2;
        } else {
            conf0 |= 3 << 2;
        }
        conf0 |= match config.stop_bits {
            None | Some(StopBits::One) => STOP_BIT_NUM_1,
            Some(StopBits::Two) => STOP_BIT_NUM_2,
        };
        self.write(CONF0_SYNC, conf0);
        if let Some(baudrate) = config.baudrate {
            self.set_baudrate(baudrate)?;
        }
        self.update();
        Ok(())
    }

    fn startup(self, config: &Config) -> Result<(), ConfigError> {
        self.write(INT_ENA, 0);
        self.write(INT_CLR, u32::MAX);

        let clk = self.read(CLK_CONF) | TX_SCLK_EN | RX_SCLK_EN;
        self.write(CLK_CONF, clk);

        let conf1 = (self.read(CONF1) & !(RXFIFO_FULL_THRHD | TXFIFO_EMPTY_THRHD))
            | RX_THRESHOLD
            | (1 << 8);
        self.write(CONF1, conf1);
        self.write(TOUT_CONF_SYNC, RX_TOUT_EN | RX_TIMEOUT << 2);
        self.update();

        self.apply_line_config(config)?;
        self.write(INT_CLR, u32::MAX);
        Ok(())
    }
}

/// ESP32 UART driver shared by the task, IRQ, and emergency endpoints.
pub struct EspUart {
    regs: Regs,
}

impl EspUart {
    pub fn new(base: usize, clock_hz: u32) -> Self {
        Self {
            regs: Regs { base, clock_hz },
        }
    }
}

impl SplitUart for EspUart {
    type Control = EspUartControl;
    type Irq = EspUartIrq;
    type EmergencyTx = EspUartEmergencyTx;

    fn runtime_info(&self) -> UartInfo {
        UartInfo {
            name: "esp32-uart",
            register_base: self.regs.base,
            initial_baudrate: 0,
        }
    }

    fn split(self) -> SerialParts<Self::Control, Self::Irq, Self::EmergencyTx> {
        SerialParts::new(
            EspUartControl { regs: self.regs },
            EspUartIrq { regs: self.regs },
            EspUartEmergencyTx { regs: self.regs },
        )
    }
}

pub struct EspUartControl {
    regs: Regs,
}

impl UartPort for EspUartControl {
    fn adopt_firmware_console(&mut self) -> Result<(), ConfigError> {
        self.regs.write(INT_ENA, 0);
        Ok(())
    }

    fn read_baudrate(&mut self) -> Result<Option<core::num::NonZeroU32>, ConfigError> {
        Ok(self.regs.baudrate().and_then(core::num::NonZeroU32::new))
    }

    fn startup(&mut self, config: &Config) -> Result<(), ConfigError> {
        self.regs.startup(config)
    }

    fn shutdown(&mut self) {
        self.regs.write(INT_ENA, 0);
    }

    fn set_config(&mut self, config: &Config) -> Result<(), ConfigError> {
        self.regs.apply_line_config(config)
    }

    fn read_rx(&mut self) -> Option<RxSample> {
        if self.regs.rx_fifo_used() == 0 {
            return None;
        }
        let value = self.regs.read(FIFO);
        let byte = (value & 0xff) as u8;
        if byte == 0 && self.regs.read(INT_ST) & BRK_DET_INT != 0 {
            self.regs.write(INT_CLR, BRK_DET_INT);
            return Some(RxSample {
                byte: None,
                flag: RxFlag::Break,
                overrun: false,
            });
        }
        Some(RxSample {
            byte: Some(byte),
            flag: RxFlag::Normal,
            overrun: false,
        })
    }

    fn discard_rx(&mut self) {
        while self.regs.rx_fifo_used() != 0 {
            self.regs.read(FIFO);
        }
        self.regs.write(INT_CLR, RX_INTS);
    }

    fn write_tx(&mut self, bytes: &[u8]) -> usize {
        let space = TX_FIFO_SIZE.saturating_sub(self.regs.tx_fifo_used());
        let count = (bytes.len() as u32).min(space) as usize;
        for byte in &bytes[..count] {
            self.regs.write(FIFO, u32::from(*byte));
        }
        count
    }

    fn discard_tx(&mut self) -> bool {
        false
    }

    fn tx_idle(&mut self) -> bool {
        self.regs.tx_fifo_used() == 0
    }

    fn mask(&mut self, sources: SerialEventSet) {
        let bits = int_bits(sources);
        let enable = self.regs.read(INT_ENA);
        self.regs.write(INT_ENA, enable & !bits);
    }

    fn mask_all(&mut self) {
        self.regs.write(INT_ENA, 0);
    }

    fn rearm(&mut self, sources: SerialEventSet) -> SerialEventSet {
        let bits = int_bits(sources);
        let pending = events_from_int_status(self.regs.read(INT_ST));
        let ready = pending & sources;
        let enable = self.regs.read(INT_ENA);
        self.regs.write(INT_ENA, enable | (bits & !int_bits(ready)));
        ready
    }
}

pub struct EspUartIrq {
    regs: Regs,
}

impl UartIrq for EspUartIrq {
    fn mask(&mut self, sources: SerialEventSet) {
        let bits = int_bits(sources);
        let enable = self.regs.read(INT_ENA);
        self.regs.write(INT_ENA, enable & !bits);
    }

    fn handle(&mut self) -> Option<SerialIrqReport> {
        let status = self.regs.read(INT_ST);
        if status == 0 {
            return None;
        }

        let mut rx = IrqRxBatch::new();
        if status & RX_INTS != 0 {
            let mut pending = self.regs.rx_fifo_used();
            while pending != 0 {
                let value = self.regs.read(FIFO);
                let byte = (value & 0xff) as u8;
                let flag = if byte == 0 && status & BRK_DET_INT != 0 {
                    RxFlag::Break
                } else {
                    RxFlag::Normal
                };
                if rx
                    .try_push(RxSample {
                        byte: (flag != RxFlag::Break).then_some(byte),
                        flag,
                        overrun: false,
                    })
                    .is_err()
                {
                    break;
                }
                pending -= 1;
            }
        }

        let event = SerialIrqEvent {
            events: events_from_int_status(status),
            rx_errors: RxErrorFlags::empty(),
            rearm: SerialEventSet::empty(),
        };
        self.regs.write(INT_CLR, status);
        Some(SerialIrqReport::new(event, rx))
    }
}

pub struct EspUartEmergencyTx {
    regs: Regs,
}

impl UartEmergencyTx for EspUartEmergencyTx {
    unsafe fn mask_interrupts_unlocked(&self) {
        self.regs.write(INT_ENA, 0);
    }

    unsafe fn try_write_unlocked(&self, bytes: &[u8]) -> usize {
        let mut written = 0;
        for byte in bytes {
            if self.regs.tx_fifo_used() >= TX_FIFO_SIZE {
                break;
            }
            self.regs.write(FIFO, u32::from(*byte));
            written += 1;
        }
        written
    }
}

fn int_bits(sources: SerialEventSet) -> u32 {
    let mut bits = 0;
    if sources.intersects(SerialEventSet::RX_DATA) {
        bits |= RXFIFO_FULL_INT;
    }
    if sources.contains(SerialEventSet::RX_TIMEOUT) {
        bits |= RXFIFO_TOUT_INT;
    }
    if sources.contains(SerialEventSet::RX_STATUS) {
        bits |= BRK_DET_INT;
    }
    if sources.contains(SerialEventSet::TX_SPACE) {
        bits |= TXFIFO_EMPTY_INT;
    }
    bits
}

fn events_from_int_status(status: u32) -> SerialEventSet {
    let mut events = SerialEventSet::empty();
    if status & RXFIFO_FULL_INT != 0 {
        events |= SerialEventSet::RX_DATA;
    }
    if status & RXFIFO_TOUT_INT != 0 {
        events |= SerialEventSet::RX_TIMEOUT;
    }
    if status & BRK_DET_INT != 0 {
        events |= SerialEventSet::RX_STATUS;
    }
    if status & TXFIFO_EMPTY_INT != 0 {
        events |= SerialEventSet::TX_SPACE;
    }
    events
}
