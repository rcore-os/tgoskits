//! PL011 console permanently owned by the static QEMU virt platform.

use core::sync::atomic::{AtomicBool, Ordering};

use arceos::platform::{
    self,
    console::{
        ConsoleDeviceIdError, ConsoleDeviceIdResult, ConsoleHandoffError, ConsoleHandoffResult,
        ConsoleIf, ConsoleIrqEvent, SerialAddress,
    },
    irq::{HwIrq, IrqId},
};

use super::interrupts::{GIC_DOMAIN, UART_LINE};

const BASE: usize = 0x0900_0000;
const DATA: usize = 0;
const FLAGS: usize = 0x18;
const IRQ_MASK: usize = 0x38;
const IRQ_STATUS: usize = 0x40;
const IRQ_CLEAR: usize = 0x44;
const RX_IRQS: u32 = (1 << 4) | (1 << 6);
const ERROR_IRQS: u32 = 0x780;
const OVERRUN_IRQ: u32 = 1 << 10;

static CLOSED: AtomicBool = AtomicBool::new(false);
struct Pl011;

pub(super) fn initialize() {
    write(0x30, 0);
    write(IRQ_MASK, 0);
    write(IRQ_CLEAR, u32::MAX);
    // QEMU virt describes a 24 MHz PL011 reference clock.
    write(0x24, 13);
    write(0x28, 1);
    write(0x2c, (3 << 5) | (1 << 4));
    write(0x30, (1 << 9) | (1 << 8) | 1);
}

pub(super) fn flush() {
    while read(FLAGS) & (1 << 3) != 0 {
        core::hint::spin_loop();
    }
}

#[platform::impl_plat_interface]
impl ConsoleIf for Pl011 {
    fn write_bytes(bytes: &[u8]) {
        for byte in bytes {
            if CLOSED.load(Ordering::Acquire) {
                return;
            }
            while read(FLAGS) & (1 << 5) != 0 {
                core::hint::spin_loop();
            }
            write(DATA, u32::from(*byte));
        }
    }

    fn read_bytes(bytes: &mut [u8]) -> usize {
        let mut len = 0;
        for byte in bytes {
            if CLOSED.load(Ordering::Acquire) || read(FLAGS) & (1 << 4) != 0 {
                break;
            }
            let value = read(DATA);
            if value & 0xf00 != 0 {
                write(4, 0);
            }
            *byte = value as u8;
            len += 1;
        }
        len
    }

    fn device_id() -> ConsoleDeviceIdResult {
        Err(ConsoleDeviceIdError::NotSpecified)
    }

    fn early_serial_address() -> Option<SerialAddress> {
        Some(SerialAddress::Mmio(BASE))
    }

    fn begin_runtime_handoff() -> ConsoleHandoffResult {
        Err(ConsoleHandoffError::InvalidState)
    }

    fn commit_runtime_handoff() -> ConsoleHandoffResult {
        Err(ConsoleHandoffError::InvalidState)
    }

    fn rollback_runtime_handoff() -> ConsoleHandoffResult {
        Err(ConsoleHandoffError::InvalidState)
    }

    fn fail_runtime_handoff_closed() {
        CLOSED.store(true, Ordering::Release);
        write(IRQ_MASK, 0);
    }

    fn irq_num() -> Option<IrqId> {
        Some(IrqId::new(GIC_DOMAIN, HwIrq(UART_LINE)))
    }

    fn set_input_irq_enabled(enabled: bool) {
        let active = enabled && !CLOSED.load(Ordering::Acquire);
        write(IRQ_MASK, if active { RX_IRQS | ERROR_IRQS } else { 0 });
    }

    fn handle_irq() -> ConsoleIrqEvent {
        let status = read(IRQ_STATUS);
        write(IRQ_CLEAR, status);
        let mut event = ConsoleIrqEvent::empty();
        event.set(ConsoleIrqEvent::RX_READY, status & RX_IRQS != 0);
        event.set(ConsoleIrqEvent::RX_ERROR, status & ERROR_IRQS != 0);
        event.set(ConsoleIrqEvent::OVERRUN, status & OVERRUN_IRQ != 0);
        event
    }
}

fn read(offset: usize) -> u32 {
    // SAFETY: the caller supplies an aligned PL011 register offset.
    unsafe { core::ptr::with_exposed_provenance::<u32>(BASE + offset).read_volatile() }
}

fn write(offset: usize, value: u32) {
    // SAFETY: the caller supplies an aligned PL011 register offset.
    unsafe { core::ptr::with_exposed_provenance_mut::<u32>(BASE + offset).write_volatile(value) };
}
