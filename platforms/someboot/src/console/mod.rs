use core::{fmt, fmt::Write, ptr::NonNull};

use byte_unit::{Byte, UnitType};
use kernutil::memory::{MemoryDescriptor, MemoryType};
#[cfg(target_arch = "x86_64")]
use some_serial::ns16550::Port;
use some_serial::{
    ConfigError, PollingUart, SerialEvent, TransferError,
    ns16550::{self, Mmio, Ns16550},
    pl011,
};

use crate::{
    boot_cell::{BootCell, BootLocalWord},
    cmdline::EarlyconConfig,
    mem::{_fixmap_io, page_size},
};

pub(crate) static mut DEBUG_BASE: usize = 0;
pub(crate) static mut DEBUG_IS_MMIO: bool = false;

pub trait ArchConsoleOps {
    fn init() -> bool {
        false
    }

    fn read_byte() -> Option<u8> {
        None
    }

    fn irq_num() -> Option<usize> {
        None
    }

    fn set_input_irq_enabled(_enabled: bool) {}

    fn handle_irq() -> u32 {
        0
    }
}

pub const CONSOLE_IRQ_RX_READY: u32 = 1 << 0;
pub const CONSOLE_IRQ_RX_ERROR: u32 = 1 << 1;
pub const CONSOLE_IRQ_OVERRUN: u32 = 1 << 2;

pub(crate) fn debug_to_memory_desc() -> Option<MemoryDescriptor> {
    let debug_base = unsafe { DEBUG_BASE };
    let debug_is_mmio = unsafe { DEBUG_IS_MMIO };
    if debug_base == 0 || !debug_is_mmio {
        return None;
    }

    Some(MemoryDescriptor::new_aligned(
        debug_base,
        100,
        MemoryType::Mmio,
        page_size(),
    ))
}

#[cfg(not(test))]
pub fn _print(args: fmt::Arguments<'_>) {
    if let Some(print) = BOOT_CONSOLE.runtime_print() {
        print(args);
        return;
    }
    with_boot_console(|console| write_record(args, |text| console.write_str(text)));
}

// Host unit tests render to an unbound console without accessing the boot UART.
#[cfg(test)]
pub fn _print(args: fmt::Arguments<'_>) {
    let mut console = BootConsole::new();
    write_record(args, |text| console.write_str(text));
}

#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => ($crate::console::_print(core::format_args!($($arg)*)));
}

#[macro_export]
macro_rules! println {
    () => ($crate::print!("\n"));
    ($($arg:tt)*) => ($crate::console::_print(core::format_args!("{}{}", core::format_args!($($arg)*), "\n")));
}

#[macro_export]
macro_rules! pr_range {
    ($name:expr, $b:expr, $s:expr) => {
        $crate::println!(
            "{:<20}: [0x{:0>16x}, 0x{:0>16x}) ({:>5} Mb)",
            $name,
            $b,
            $b + $s,
            ($s) / 1024 / 1024
        );
    };
    ($name:expr, $b:expr, $s:expr, $($arg:tt)*) => {
        $crate::println!(
            "{:<20}: [0x{:0>16x}, 0x{:0>16x}) ({:>5} Mb) {}",
            $name,
            $b,
            $b + $s,
            ($s) / 1024 / 1024,
            core::format_args!($($arg)*)
        );
    };
}

pub fn print_mapping(name: &str, virt: usize, phys: usize, size: usize) {
    let fmt = Byte::from(size).get_appropriate_unit(UnitType::Binary);
    println!(
        "{:<20}: [0x{:0>16x}, 0x{:0>16x}) -> [0x{:0>16x}, 0x{:0>16x}) ({:#.2})",
        name,
        virt,
        virt + size,
        phys,
        phys + size,
        fmt
    );
}

/// Writes a formatted console record using CRLF for line endings.
#[doc(hidden)]
pub fn write_record(args: fmt::Arguments<'_>, mut write: impl FnMut(&str)) {
    struct RecordWriter<'a, F>(&'a mut F);

    impl<F: FnMut(&str)> Write for RecordWriter<'_, F> {
        fn write_str(&mut self, mut remaining: &str) -> fmt::Result {
            while let Some(pos) = remaining.find('\n') {
                (self.0)(&remaining[..pos]);
                (self.0)("\r\n");
                remaining = &remaining[pos + 1..];
            }
            if !remaining.is_empty() {
                (self.0)(remaining);
            }
            Ok(())
        }
    }

    let _ = RecordWriter(&mut write).write_fmt(args);
}

pub(crate) trait Con: Send + Sync {
    fn write_bytes(&self, bytes: &[u8]) -> usize {
        bytes.len()
    }

    fn write_str(&self, s: &str) {
        let mut remaining = s.as_bytes();
        while !remaining.is_empty() {
            let written = self.write_bytes(remaining);
            remaining = &remaining[written..];
        }
    }
}

static BOOT_CONSOLE: BootConsoleSlot = BootConsoleSlot::new();
type RuntimePrint = fn(fmt::Arguments<'_>);

#[derive(Clone, Copy)]
#[repr(usize)]
enum BootConsoleState {
    Idle,
    InUse,
    Transferred,
}

struct BootConsoleSlot {
    state: BootLocalWord,
    console: BootCell<BootConsole>,
    runtime_print: BootCell<Option<RuntimePrint>>,
}

impl BootConsoleSlot {
    const fn new() -> Self {
        Self {
            state: BootLocalWord::new(BootConsoleState::Idle as usize),
            console: BootCell::new(BootConsole::new()),
            runtime_print: BootCell::new(None),
        }
    }

    fn state_is(&self, state: BootConsoleState) -> bool {
        // SAFETY: before CPU startup only the BSP runs console code. The
        // final state is published to secondary CPUs before they enter it.
        unsafe { self.state.load() == state as usize }
    }

    fn runtime_print(&self) -> Option<RuntimePrint> {
        if self.state_is(BootConsoleState::Transferred) {
            *self.runtime_print
        } else {
            None
        }
    }

    fn acquire(&self) -> Option<BootConsoleAccess<'_>> {
        if !self.state_is(BootConsoleState::Idle) {
            return None;
        }
        let restore_irqs = mask_boot_console_irqs();
        // SAFETY: only the BSP can see Idle. A reentrant diagnostic can
        // finish before this store or see InUse and skip boot-console access.
        unsafe { self.state.store(BootConsoleState::InUse as usize) };
        Some(BootConsoleAccess {
            state: &self.state,
            restore_irqs,
            release_state: BootConsoleState::Idle,
        })
    }

    fn with_console<R>(&self, operation: impl FnOnce(&mut BootConsole) -> R) -> Option<R> {
        let access = self.acquire()?;
        if access.restore_irqs && self.console.firmware_output.is_some() {
            // Preserve the firmware calling context for EFI and SBI output.
            // Reentrant diagnostics only inspect the busy flag and return.
            ax_cpu::interrupt::enable_irqs();
        }
        // SAFETY: the guard excludes reentrant access before the BSP hands off.
        Some(unsafe { self.console.update(operation) })
    }

    fn transfer(&self, receive: impl FnOnce(BootConsole), print: RuntimePrint) {
        let mut access = self
            .acquire()
            .expect("boot console must be idle and transferred exactly once");
        // SAFETY: the BSP holds the guard throughout the transfer, including
        // calls into the new owner.
        let console = unsafe {
            self.console
                .update(|slot| core::mem::replace(slot, BootConsole::new()))
        };
        receive(console);
        // SAFETY: the BSP installs the callback while diagnostics still
        // observe InUse. Secondary CPUs start after the transfer.
        unsafe { self.runtime_print.update(|slot| *slot = Some(print)) };
        access.release_state = BootConsoleState::Transferred;
    }
}

struct BootConsoleAccess<'a> {
    state: &'a BootLocalWord,
    restore_irqs: bool,
    release_state: BootConsoleState,
}

impl Drop for BootConsoleAccess<'_> {
    fn drop(&mut self) {
        if self.restore_irqs {
            ax_cpu::interrupt::disable_irqs();
        }
        // SAFETY: only the BSP can acquire and release boot-console access.
        unsafe { self.state.store(self.release_state as usize) };
        if self.restore_irqs {
            ax_cpu::interrupt::enable_irqs();
        }
    }
}

fn mask_boot_console_irqs() -> bool {
    #[cfg(not(test))]
    {
        let restore_irqs = ax_cpu::interrupt::irqs_enabled();
        ax_cpu::interrupt::disable_irqs();
        restore_irqs
    }

    // Local host fixtures exercise transitions without privileged instructions.
    #[cfg(test)]
    {
        false
    }
}

/// Writes bytes while the boot CPU owns the console.
///
/// Returns `None` after the platform takes ownership. Reentrant output during
/// a boot-console operation is dropped so it cannot borrow the UART again.
#[doc(hidden)]
pub fn try_write_boot_bytes(bytes: &[u8]) -> Option<usize> {
    if BOOT_CONSOLE.state_is(BootConsoleState::Transferred) {
        return None;
    }
    Some(
        with_boot_console(|console| write_bytes(bytes, |pending| console.try_write(pending)))
            .unwrap_or(bytes.len()),
    )
}

fn with_boot_console<R>(operation: impl FnOnce(&mut BootConsole) -> R) -> Option<R> {
    BOOT_CONSOLE.with_console(operation)
}

/// Sets or retires EFI boot-services output while the boot CPU owns the console.
///
/// # Safety
/// The caller must run on the boot CPU while EFI boot services are available.
#[cfg(efi)]
pub(crate) unsafe fn set_efi_output(out: Option<&'static dyn Con>) {
    with_boot_console(|console| console.firmware_output = out.map(|out| (out, false)))
        .expect("cannot change EFI output during console access or after transfer");
}

#[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))]
pub(crate) fn set_sbi_output(out: &'static dyn Con) {
    with_boot_console(|console| console.firmware_output = Some((out, true)))
        .expect("cannot bind the boot console during access or after transfer");
}

/// Transfers the selected early console to its synchronized platform owner.
///
/// Boot-console output is suppressed while the owner and callback are installed.
///
/// # Safety
/// Call once on the BSP before starting any secondary CPU, with IRQs masked
/// and all earlier console calls finished.
/// `receive` must install the console before returning. The callback remains
/// callable through shutdown and must provide its own synchronization.
#[doc(hidden)]
pub unsafe fn transfer_boot_console(receive: impl FnOnce(BootConsole), print: RuntimePrint) {
    BOOT_CONSOLE.transfer(receive, print);
}

pub struct EarlySerial {
    raw: EarlySerialRaw,
    tx_state: SerialEvent,
    rx_state: SerialEvent,
}

pub enum EarlySerialRaw {
    Ns16550Mmio(Ns16550<Mmio>),
    #[cfg(target_arch = "x86_64")]
    Ns16550Port(Ns16550<Port>),
    Pl011(pl011::Pl011),
}

impl EarlySerial {
    pub fn new(raw: EarlySerialRaw) -> Self {
        Self {
            raw,
            tx_state: SerialEvent::empty(),
            rx_state: SerialEvent::empty(),
        }
    }

    pub fn try_write(&mut self, bytes: &[u8]) -> usize {
        let mut written = 0;
        while written < bytes.len() {
            self.refresh_status();
            if !self.tx_state.tx_ready() {
                break;
            }
            self.with_raw(|serial| serial.write_byte(bytes[written]));
            self.tx_state
                .remove(SerialEvent::TX_READY | SerialEvent::TX_ERROR);
            written += 1;
        }
        written
    }

    pub fn try_read(&mut self, bytes: &mut [u8]) -> Result<usize, some_serial::TransBytesError> {
        let mut read = 0;
        let mut first_error = None;
        for byte in bytes.iter_mut() {
            self.refresh_status();
            if !self.rx_state.rx_ready() && !self.rx_state.rx_error() {
                break;
            }
            let status = self.rx_state;
            self.rx_state
                .remove(SerialEvent::RX_READY | SerialEvent::RX_ERROR | SerialEvent::OVERRUN);
            match self.with_raw(|serial| serial.read_byte(status)) {
                Some(Ok(b)) => {
                    *byte = b;
                    read += 1;
                }
                Some(Err(TransferError::Overrun(b))) => {
                    *byte = b;
                    read += 1;
                    first_error.get_or_insert(TransferError::Overrun(b));
                }
                Some(Err(err)) => {
                    first_error.get_or_insert(err);
                }
                None => break,
            }
        }
        if let Some(kind) = first_error {
            Err(some_serial::TransBytesError {
                bytes_transferred: read,
                kind,
            })
        } else {
            Ok(read)
        }
    }

    fn refresh_status(&mut self) {
        let event = self.with_raw(|serial| serial.poll_status());
        self.tx_state |= event & (SerialEvent::TX_READY | SerialEvent::TX_ERROR);
        self.rx_state |=
            event & (SerialEvent::RX_READY | SerialEvent::RX_ERROR | SerialEvent::OVERRUN);
    }

    fn with_raw<R>(&mut self, f: impl FnOnce(&mut dyn PollingUart) -> R) -> R {
        match &mut self.raw {
            EarlySerialRaw::Ns16550Mmio(serial) => f(serial),
            #[cfg(target_arch = "x86_64")]
            EarlySerialRaw::Ns16550Port(serial) => f(serial),
            EarlySerialRaw::Pl011(serial) => f(serial),
        }
    }
}

pub(crate) fn set_earlycon_serial(serial: EarlySerial) {
    with_boot_console(|console| {
        console.serial = Some(serial);
        console.firmware_output = None;
    })
    .expect("cannot bind the boot console during access or after transfer");
}

/// Failure when binding the early console to a PL011 register block.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Pl011BindError {
    /// The register window of the device could not be resolved.
    InvalidAddress,
    /// The device stayed busy until the driver's polling budget expired.
    Busy,
    /// The device rejected the early console configuration.
    Config,
}

impl From<ConfigError> for Pl011BindError {
    fn from(error: ConfigError) -> Self {
        match error {
            ConfigError::Timeout => Self::Busy,
            ConfigError::InvalidBaudrate
            | ConfigError::UnsupportedDataBits
            | ConfigError::UnsupportedStopBits
            | ConfigError::UnsupportedParity
            | ConfigError::RegisterError => Self::Config,
        }
    }
}

impl Pl011BindError {
    /// Message describing the failure on the `earlycon=` command line path.
    fn message(self) -> &'static str {
        match self {
            Self::InvalidAddress => "Invalid base address for pl011 earlycon",
            Self::Busy => "PL011 earlycon remained busy until the polling timeout",
            Self::Config => "Failed to initialize PL011 earlycon",
        }
    }
}

/// Binds the early console to the PL011 register block of physical device `paddr`.
///
/// The first successful binding of a physical device initializes it and
/// propagates failure. Selecting the same device again after an MMU or
/// relocation change only moves the software register window: the UART keeps
/// running, so pending TX bytes are neither drained nor discarded.
pub(crate) fn bind_earlycon_pl011(paddr: usize, clock: u32) -> Result<(), Pl011BindError> {
    let registers = NonNull::new(_fixmap_io(paddr)).ok_or(Pl011BindError::InvalidAddress)?;
    with_boot_console(|console| console.bind_pl011(paddr, registers, clock))
        .expect("cannot bind the boot console during access or after transfer")
}

/// The selected boot output and its exclusively owned register-level state.
#[doc(hidden)]
pub struct BootConsole {
    serial: Option<EarlySerial>,
    firmware_output: Option<(&'static dyn Con, bool)>,
    /// Physical base of the PL011 whose hardware initialization succeeded.
    initialized_pl011_paddr: Option<usize>,
}

/// Firmware console operations that remain available after boot.
#[doc(hidden)]
pub struct FirmwareConsole(&'static dyn Con);

impl FirmwareConsole {
    /// Sends bytes using the firmware console's calling context.
    pub fn write_bytes(&self, bytes: &[u8]) -> usize {
        self.0.write_bytes(bytes)
    }

    /// Polls firmware input without borrowing a UART register window.
    pub fn read_byte(&self) -> Option<u8> {
        <crate::arch::Arch as crate::ArchTrait>::Console::read_byte()
    }
}

impl BootConsole {
    const fn new() -> Self {
        Self {
            serial: None,
            firmware_output: None,
            initialized_pl011_paddr: None,
        }
    }

    /// Separates a shared firmware console from the exclusive register state.
    pub fn take_firmware_console(&mut self) -> Option<FirmwareConsole> {
        let (output, retained) = self.firmware_output?;
        if !retained {
            return None;
        }
        self.firmware_output = None;
        Some(FirmwareConsole(output))
    }

    /// Attempts to write a chunk without waiting for transmit space.
    pub fn try_write(&mut self, bytes: &[u8]) -> usize {
        if let Some((out, _)) = self.firmware_output {
            return out.write_bytes(bytes);
        }
        self.serial
            .as_mut()
            .map_or(bytes.len(), |serial| serial.try_write(bytes))
    }

    fn write_str(&mut self, text: &str) {
        if let Some((out, _)) = self.firmware_output {
            out.write_str(text);
            return;
        }
        write_bytes(text.as_bytes(), |remaining| self.try_write(remaining));
    }

    /// Polls the selected boot input once.
    pub fn read_byte(&mut self) -> Option<u8> {
        if let Some(byte) = <crate::arch::Arch as crate::ArchTrait>::Console::read_byte() {
            return Some(byte);
        }
        let serial = self.serial.as_mut()?;
        let mut byte = [0];
        match serial.try_read(&mut byte) {
            Ok(1) => Some(byte[0]),
            Err(err) if err.bytes_transferred == 1 => Some(byte[0]),
            _ => None,
        }
    }

    /// Returns the architecture-specific interrupt number for polling input.
    pub fn irq_num(&self) -> Option<usize> {
        <crate::arch::Arch as crate::ArchTrait>::Console::irq_num()
    }

    /// Enables or disables interrupts for boot console input.
    pub fn set_input_irq_enabled(&mut self, enabled: bool) {
        <crate::arch::Arch as crate::ArchTrait>::Console::set_input_irq_enabled(enabled);
    }

    /// Services one architecture-specific boot console interrupt.
    pub fn handle_irq(&mut self) -> u32 {
        <crate::arch::Arch as crate::ArchTrait>::Console::handle_irq()
    }

    /// Binds the early console to the PL011 register block at `registers`.
    ///
    /// `paddr` identifies the physical device, while `registers` is the
    /// software window that is valid for the current address translation. The
    /// first binding of a device initializes the hardware; binding the same
    /// device again only republishes the window, because `open()` on a running
    /// UART waits for TX to drain, disables the UART and clears its FIFO, which
    /// discards output the host has not consumed yet.
    fn bind_pl011(
        &mut self,
        paddr: usize,
        registers: NonNull<u8>,
        clock: u32,
    ) -> Result<(), Pl011BindError> {
        let mut serial = pl011::Pl011::new(registers, clock);
        if self.initialized_pl011_paddr != Some(paddr) {
            serial.open()?;
            self.initialized_pl011_paddr = Some(paddr);
        }
        self.serial = Some(EarlySerial::new(EarlySerialRaw::Pl011(serial)));
        self.firmware_output = None;
        Ok(())
    }
}

/// Writes best-effort console output with a bounded wait for transmit space.
#[doc(hidden)]
pub fn write_bytes(bytes: &[u8], mut write: impl FnMut(&[u8]) -> usize) -> usize {
    const MAX_NO_PROGRESS_SPINS: usize = 1 << 20;

    let mut written = 0;
    let mut no_progress_spins = 0;
    while written < bytes.len() {
        let count = write(&bytes[written..]);
        if count == 0 {
            no_progress_spins += 1;
            if no_progress_spins >= MAX_NO_PROGRESS_SPINS {
                return bytes.len();
            }
            core::hint::spin_loop();
            continue;
        }
        no_progress_spins = 0;
        written += count;
    }
    written
}

pub(crate) fn set_earlycon_by_cmdline() -> Result<(), &'static str> {
    let config = crate::cmdline::earlycon().ok_or("No earlycon parameter found")?;
    let debug_is_mmio = match config.uart_type {
        "ns16550" => match config.io_type {
            "io" => {
                #[cfg(target_arch = "x86_64")]
                {
                    let base = config.base_addr.ok_or("missing io base address")? as u16;
                    let mut uart = some_serial::ns16550::Ns16550::new_port(base, 1_843_200);
                    uart.open();
                    set_earlycon_serial(EarlySerial::new(EarlySerialRaw::Ns16550Port(uart)));
                    false
                }
                #[cfg(not(target_arch = "x86_64"))]
                {
                    return Err("io type not supported on this architecture");
                }
            }
            _ => {
                set_16550_mmio(&config)?;
                true
            }
        },
        "pl011" => {
            set_pl011(&config)?;
            true
        }
        _ => {
            return Err("unsupported earlycon uart type");
        }
    };
    unsafe {
        DEBUG_BASE = config
            .base_addr
            .map(<crate::arch::Arch as crate::ArchTrait>::canonicalize_paddr)
            .unwrap_or(0);
        DEBUG_IS_MMIO = debug_is_mmio;
    }
    Ok(())
}

fn set_pl011(config: &EarlyconConfig) -> Result<(), &'static str> {
    let base_addr = earlycon_base_addr(config, "No base address specified for pl011 earlycon")?;
    bind_earlycon_pl011(base_addr, 0).map_err(Pl011BindError::message)
}

fn set_16550_mmio(config: &EarlyconConfig) -> Result<(), &'static str> {
    let base_addr = earlycon_base_addr(config, "No base address specified for ns16550 earlycon")?;
    let base_addr =
        NonNull::new(_fixmap_io(base_addr)).ok_or("Invalid base address for ns16550 earlycon")?;
    let width = match config.io_type {
        "mmio" => 1,
        "mmio16" => 2,
        "mmio32" => 4,
        _ => return Err("Invalid io_type for ns16550 earlycon"),
    };

    let mut serial = ns16550::Ns16550::new_mmio(base_addr, 0, width);
    serial.open();
    set_earlycon_serial(EarlySerial::new(EarlySerialRaw::Ns16550Mmio(serial)));

    Ok(())
}

fn earlycon_base_addr(
    config: &EarlyconConfig,
    missing: &'static str,
) -> Result<usize, &'static str> {
    let addr = config.base_addr.ok_or(missing)?;
    Ok(<crate::arch::Arch as crate::ArchTrait>::canonicalize_paddr(
        addr,
    ))
}

#[cfg(test)]
mod pl011_binding_tests {
    extern crate std;

    use core::{cell::UnsafeCell, ptr};
    use std::boxed::Box;

    use super::*;

    // The fixture is programmed through the same volatile register accesses as
    // the production driver, so these tests observe real PL011 driver behaviour
    // instead of a mock. MMIO is replaced by ordinary memory here; the MMU and
    // page-table path that produces the window is covered by the boot runtime
    // tests, not by this rule.
    const WINDOW_SIZE: usize = 0x1000;
    const WINDOW_WORDS: usize = WINDOW_SIZE / 4;

    const DR: usize = 0x00;
    const FR: usize = 0x18;
    const IBRD: usize = 0x24;
    const FBRD: usize = 0x28;
    const LCR_H: usize = 0x2c;
    const CR: usize = 0x30;
    const IMSC: usize = 0x38;

    const FR_CTS: u32 = 1 << 0;
    const FR_BUSY: u32 = 1 << 3;
    const FR_RXFE: u32 = 1 << 4;
    const FR_TXFF: u32 = 1 << 5;
    const FR_TXFE: u32 = 1 << 7;

    const CR_UARTEN: u32 = 1 << 0;
    const CR_TXE: u32 = 1 << 8;
    const CR_RXE: u32 = 1 << 9;
    const CR_TRANSCEIVE: u32 = CR_UARTEN | CR_TXE | CR_RXE;

    /// Eight-bit words with FIFOs still disabled.
    const LCR_H_EIGHT_BIT: u32 = 0x60;
    const LCR_H_FEN: u32 = 1 << 4;

    const PL011_PADDR: usize = 0x0900_0000;
    const OTHER_PL011_PADDR: usize = 0x0900_1000;
    const RETRY_PL011_PADDR: usize = 0x0900_2000;
    const CLOCK: u32 = 24_000_000;

    #[repr(align(4096))]
    struct Pl011Window {
        registers: UnsafeCell<[u8; WINDOW_SIZE]>,
    }

    impl Pl011Window {
        fn new() -> Box<Self> {
            Box::new(Self {
                registers: UnsafeCell::new([0; WINDOW_SIZE]),
            })
        }

        fn registers(&self) -> NonNull<u8> {
            NonNull::new(self.registers.get().cast::<u8>())
                .expect("the fixture window is always addressable")
        }

        fn write(&self, offset: usize, value: u32) {
            // SAFETY: `offset` is one of the 32-bit register offsets declared in
            // this module and the fixture owns `WINDOW_SIZE` bytes, so the access
            // stays inside the fixture. Volatile accesses keep the driver's
            // register writes and these observations in program order.
            unsafe {
                ptr::write_volatile(self.registers.get().cast::<u8>().add(offset).cast(), value)
            }
        }

        fn read(&self, offset: usize) -> u32 {
            // SAFETY: see `write`.
            unsafe { ptr::read_volatile(self.registers.get().cast::<u8>().add(offset).cast()) }
        }

        /// Returns the whole register block so any register write becomes visible.
        fn image(&self) -> [u32; WINDOW_WORDS] {
            let mut image = [0; WINDOW_WORDS];
            for (index, word) in image.iter_mut().enumerate() {
                *word = self.read(index * 4);
            }
            image
        }

        fn assert_image_unchanged(&self, before: &[u32; WINDOW_WORDS]) {
            for (index, expected) in before.iter().enumerate() {
                assert_eq!(
                    self.read(index * 4),
                    *expected,
                    "register at {:#x} changed",
                    index * 4
                );
            }
        }
    }

    #[test]
    fn rebinding_initialized_pl011_keeps_the_running_device() {
        let mut state = BootConsole::new();
        let device = Pl011Window::new();
        device.write(IBRD, 13);
        device.write(FBRD, 2);
        device.write(LCR_H, LCR_H_EIGHT_BIT);
        device.write(FR, FR_TXFE | FR_RXFE);

        state
            .bind_pl011(PL011_PADDR, device.registers(), CLOCK)
            .expect("the first binding initializes the PL011");
        assert_eq!(device.read(CR), CR_TRANSCEIVE);
        assert_eq!(device.read(LCR_H), LCR_H_EIGHT_BIT | LCR_H_FEN);
        assert_eq!(device.read(IMSC), 0);
        assert_eq!(device.read(IBRD), 13);
        assert_eq!(device.read(FBRD), 2);
        let initialized = device.image();

        // After the MMU is enabled the same device is reached through another
        // software window while the host has not drained the FIFO yet. This is
        // the BUSY/TXFF/RXFE/CTS state recorded for the #2672 stall.
        let remapped = Pl011Window::new();
        remapped.write(IBRD, 13);
        remapped.write(FBRD, 2);
        remapped.write(LCR_H, LCR_H_EIGHT_BIT | LCR_H_FEN);
        remapped.write(CR, CR_TRANSCEIVE);
        remapped.write(FR, FR_BUSY | FR_TXFF | FR_RXFE | FR_CTS);
        let running = remapped.image();

        state
            .bind_pl011(PL011_PADDR, remapped.registers(), CLOCK)
            .expect("rebinding a running PL011 must not wait for TX to drain");
        remapped.assert_image_unchanged(&running);

        // The rebound console keeps working through the new window, and the
        // device left behind is not touched again.
        remapped.write(FR, FR_TXFE | FR_RXFE);
        let serial = state
            .serial
            .as_mut()
            .expect("the rebind publishes the early serial");
        assert_eq!(serial.try_write(b"ok"), 2);
        assert_eq!(remapped.read(DR), u32::from(b'k'));
        device.assert_image_unchanged(&initialized);
    }

    #[test]
    fn unbound_pl011_still_requires_initialization() {
        let mut state = BootConsole::new();
        let first = Pl011Window::new();
        first.write(FR, FR_TXFE | FR_RXFE);
        state
            .bind_pl011(PL011_PADDR, first.registers(), CLOCK)
            .expect("the first binding initializes the PL011");

        // A different physical PL011 is a different device, so the successful
        // binding of another UART cannot authorize skipping its initialization.
        let second = Pl011Window::new();
        second.write(FR, FR_TXFE | FR_RXFE);
        state
            .bind_pl011(OTHER_PL011_PADDR, second.registers(), CLOCK)
            .expect("a newly selected PL011 is initialized");
        assert_eq!(second.read(CR), CR_TRANSCEIVE);

        // A device that cannot become idle reports the bounded wait failure,
        // without writing any register and without being recorded as initialized.
        let stuck = Pl011Window::new();
        stuck.write(FR, FR_BUSY);
        let untouched = stuck.image();
        assert_eq!(
            state.bind_pl011(RETRY_PL011_PADDR, stuck.registers(), CLOCK),
            Err(Pl011BindError::Busy)
        );
        stuck.assert_image_unchanged(&untouched);

        let serial = state
            .serial
            .as_mut()
            .expect("the failed binding keeps the previous console");
        assert_eq!(serial.try_write(b"y"), 1);
        assert_eq!(second.read(DR), u32::from(b'y'));

        // The failed device was not remembered, so selecting it again initializes it.
        stuck.write(FR, FR_TXFE | FR_RXFE);
        state
            .bind_pl011(RETRY_PL011_PADDR, stuck.registers(), CLOCK)
            .expect("a device that failed once is initialized on the next binding");
        assert_eq!(stuck.read(CR), CR_TRANSCEIVE);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_console_stays_busy_until_the_runtime_callback_is_installed() {
        let slot = BootConsoleSlot::new();
        assert_eq!(slot.with_console(|_| slot.with_console(|_| ())), Some(None));

        slot.transfer(
            |_| {
                assert!(slot.with_console(|_| ()).is_none());
                assert!(slot.runtime_print().is_none());
            },
            |_| {},
        );

        assert!(slot.runtime_print().is_some());
        assert!(slot.with_console(|_| ()).is_none());
    }
}
