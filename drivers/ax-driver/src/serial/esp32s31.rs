use core::num::NonZeroU32;

use irq_framework::{HwIrq, IrqDomainId, IrqId};
use log::info;
use rdif_serial::{
    Config, ConfigError, IRQ_RX_BATCH_CAPACITY, IrqRxBatch, RxSample, SerialAddress,
    SerialEventSet, SerialIrqEvent, SerialIrqReport, SerialParts, SplitUart, UartEmergencyTx,
    UartInfo, UartIrq, UartPort,
};
use rdrive::probe::OnProbeError;

use super::{BindingIrq, PlatformSerialDevice, erase_uart};

const UART0_PADDR: usize = 0x2038_a000;
const UART0_CLIC_ID: usize = 32;
const LINE_BAUDRATE: u32 = 115_200;

const REG_FIFO: usize = 0x00;
const REG_INT_ENA: usize = 0x0c;
const REG_INT_CLR: usize = 0x10;
const REG_STATUS: usize = 0x1c;
const REG_CONF1: usize = 0x24;
const REG_TOUT_CONF: usize = 0x64;

const INT_RXFIFO_FULL: u32 = 1 << 0;
const INT_RXFIFO_TOUT: u32 = 1 << 8;
const RX_INT_MASK: u32 = INT_RXFIFO_FULL | INT_RXFIFO_TOUT;
const RX_FIFO_FULL_THRHD: u32 = 1;
const RX_TOUT_THRHD: u32 = 10;

/// S-mode CLIC 本地输入域（与 somehal 的 CPU_LOCAL_IRQ_DOMAIN 一致）。
const CPU_LOCAL_IRQ_DOMAIN: IrqDomainId = IrqDomainId(u16::MAX);

/// ESP32-S31 UART0，仅实现 RX 中断与寄存器轮询；TX 走 OpenSBI DBCN。
///
/// 旧基线经验：直接轮询 `UART_STATUS.txfifo_cnt` 发送偶尔会假报满而卡死
/// hart，因此所有 TX（普通与紧急）都改为 M 模式 SBI console 输出。
#[derive(Clone, Copy)]
struct Esp32s31Uart {
    base: usize,
}

impl Esp32s31Uart {
    fn read(&self, offset: usize) -> u32 {
        // SAFETY: `base` is the mapped UART0 register window.
        unsafe { core::ptr::read_volatile((self.base + offset) as *const u32) }
    }

    fn write(&self, offset: usize, value: u32) {
        // SAFETY: `base` is the mapped UART0 register window.
        unsafe { core::ptr::write_volatile((self.base + offset) as *mut u32, value) };
    }

    fn rx_fifo_count(&self) -> usize {
        (self.read(REG_STATUS) & 0xff) as usize
    }

    fn read_rx_byte(&self) -> Option<u8> {
        if self.rx_fifo_count() == 0 {
            None
        } else {
            Some(self.read(REG_FIFO) as u8)
        }
    }

    fn configure_rx(&self) {
        let conf1 = self.read(REG_CONF1);
        self.write(
            REG_CONF1,
            (conf1 & !0xff) | RX_FIFO_FULL_THRHD,
        );
        let tout = self.read(REG_TOUT_CONF);
        self.write(
            REG_TOUT_CONF,
            (tout & !((0x3ff << 2) | 1)) | (RX_TOUT_THRHD << 2) | 1,
        );
    }

    fn enable_rx_interrupts(&self) {
        let enable = self.read(REG_INT_ENA);
        self.write(REG_INT_ENA, enable | RX_INT_MASK);
        raw_dbg("[ENA]");
    }

    fn disable_rx_interrupts(&self) {
        let enable = self.read(REG_INT_ENA);
        self.write(REG_INT_ENA, enable & !RX_INT_MASK);
        raw_dbg("[DIS]");
    }
}

fn sbi_console_write_byte(byte: u8) {
    // SAFETY: SBI DBCN `console_write_byte` (EID 0x4442434E, FID 2).
    unsafe {
        core::arch::asm!(
            "ecall",
            in("a0") byte as usize,
            in("a1") 0usize,
            in("a2") 0usize,
            in("a6") 2usize,
            in("a7") 0x4442_434Eusize,
            options(nostack),
        );
    }
}

fn raw_dbg(text: &str) {
    for &byte in text.as_bytes() {
        sbi_console_write_byte(byte);
    }
}

impl UartPort for Esp32s31Uart {
    fn read_baudrate(&mut self) -> Result<Option<NonZeroU32>, ConfigError> {
        Ok(NonZeroU32::new(LINE_BAUDRATE))
    }

    fn startup(&mut self, _config: &Config) -> Result<(), ConfigError> {
        // 固件（loader/OpenSBI）已把 UART0 配置为 115200 8N1；这里只接管 RX 阈值与中断。
        self.write(REG_INT_ENA, 0);
        self.write(REG_INT_CLR, RX_INT_MASK);
        self.configure_rx();
        self.mask_all();
        Ok(())
    }

    fn adopt_firmware_console(&mut self) -> Result<(), ConfigError> {
        // 沿用固件设定的波特率/帧格式，但重新配置 RX 阈值与超时，避免固件关闭
        // RX 超时中断后短输入一直躺在 FIFO 里不触发中断。清掉启动阶段可能残留的字节。
        self.write(REG_INT_ENA, 0);
        self.write(REG_INT_CLR, RX_INT_MASK);
        self.configure_rx();
        self.discard_rx();
        Ok(())
    }

    fn shutdown(&mut self) {
        self.mask_all();
    }

    fn set_config(&mut self, _config: &Config) -> Result<(), ConfigError> {
        // 行参数固定为固件设定的 115200 8N1，忽略波特率/位宽变更请求。
        Ok(())
    }

    fn read_rx(&mut self) -> Option<RxSample> {
        let byte = self.read_rx_byte();
        if byte.is_some() {
            raw_dbg("[rx]");
        }
        byte.map(|byte| RxSample {
            byte: Some(byte),
            ..RxSample::default()
        })
    }

    fn discard_rx(&mut self) {
        for _ in 0..128 {
            if self.read_rx_byte().is_none() {
                break;
            }
        }
    }

    fn write_tx(&mut self, bytes: &[u8]) -> usize {
        for &byte in bytes {
            sbi_console_write_byte(byte);
        }
        bytes.len()
    }

    fn discard_tx(&mut self) -> bool {
        // TX 由 SBI 同步写完成，没有待丢弃的硬件队列。
        true
    }

    fn tx_idle(&mut self) -> bool {
        true
    }

    fn mask(&mut self, sources: SerialEventSet) {
        if sources.has_rx() {
            self.disable_rx_interrupts();
        }
    }

    fn mask_all(&mut self) {
        self.write(REG_INT_ENA, 0);
        raw_dbg("[MALL]");
    }

    fn rearm(&mut self, sources: SerialEventSet) -> SerialEventSet {
        let mut ready = SerialEventSet::empty();
        if sources.has_rx() {
            if self.rx_fifo_count() != 0 {
                ready |= SerialEventSet::RX_DATA;
                raw_dbg("[RD-data]");
            } else {
                self.enable_rx_interrupts();
                raw_dbg("[RD-ena]");
            }
        }
        ready
    }
}

impl UartIrq for Esp32s31Uart {
    fn mask(&mut self, sources: SerialEventSet) {
        if sources.has_rx() {
            self.disable_rx_interrupts();
        }
    }

    fn handle(&mut self) -> Option<SerialIrqReport> {
        let fifo = self.rx_fifo_count();
        if fifo == 0 {
            self.write(REG_INT_CLR, RX_INT_MASK);
            raw_dbg("[IRQ0]");
            return None;
        }
        raw_dbg("[IRQ]");
        let mut rx = IrqRxBatch::new();
        for _ in 0..IRQ_RX_BATCH_CAPACITY {
            let Some(byte) = self.read_rx_byte() else {
                break;
            };
            let sample = RxSample {
                byte: Some(byte),
                ..RxSample::default()
            };
            rx.try_push(sample)
                .expect("the fixed RX batch loop cannot overflow its capacity");
        }
        self.disable_rx_interrupts();
        self.write(REG_INT_CLR, RX_INT_MASK);
        Some(SerialIrqReport::new(
            SerialIrqEvent {
                events: SerialEventSet::RX_DATA,
                rx_errors: Default::default(),
                rearm: SerialEventSet::RX,
            },
            rx,
        ))
    }
}

impl UartEmergencyTx for Esp32s31Uart {
    unsafe fn mask_interrupts_unlocked(&self) {
        self.write(REG_INT_ENA, 0);
    }

    unsafe fn try_write_unlocked(&self, bytes: &[u8]) -> usize {
        for &byte in bytes {
            sbi_console_write_byte(byte);
        }
        bytes.len()
    }
}

impl SplitUart for Esp32s31Uart {
    type Control = Self;
    type Irq = Self;
    type EmergencyTx = Self;

    fn runtime_info(&self) -> UartInfo {
        UartInfo {
            name: "ESP32-S31 UART0",
            register_base: UART0_PADDR,
            initial_baudrate: LINE_BAUDRATE,
        }
    }

    fn split(self) -> SerialParts<Self::Control, Self::Irq, Self::EmergencyTx> {
        SerialParts::new(self, self, self)
    }
}

model_register!(
    name: "ESP32-S31 UART0",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[ProbeKind::Static {
        on_probe: probe_esp32s31_uart,
    }],
);

fn probe_esp32s31_uart(plat_dev: rdrive::PlatformDevice) -> Result<(), OnProbeError> {
    let mmio = crate::mmio::iomap(UART0_PADDR, 0x1000)?;
    let uart = Esp32s31Uart {
        base: mmio.as_ptr() as usize,
    };
    let probed = erase_uart(uart);
    let irq = BindingIrq::id(IrqId::new(
        CPU_LOCAL_IRQ_DOMAIN,
        HwIrq(UART0_CLIC_ID as u32),
    ));
    info!(
        "ESP32-S31 UART0 registered at {:#x} (status={:#x} conf1={:#x} tout={:#x} int_ena={:#x})",
        uart.base,
        uart.read(REG_STATUS),
        uart.read(REG_CONF1),
        uart.read(REG_TOUT_CONF),
        uart.read(REG_INT_ENA)
    );
    plat_dev.register(PlatformSerialDevice::new(
        probed,
        "esp32s31/uart0".into(),
        Some(0),
        SerialAddress::Mmio(UART0_PADDR),
        Some(irq),
    ));
    Ok(())
}
