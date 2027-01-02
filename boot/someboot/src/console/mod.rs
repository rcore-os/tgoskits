//! Early boot console and UART initialization.

use core::{fmt, fmt::Write, ops::Range, ptr::NonNull};

use byte_unit::{Byte, UnitType};
use kernutil::memory::{MemoryDescriptor, MemoryType};
#[cfg(target_arch = "x86_64")]
use some_serial::ns16550::Port;
use some_serial::{
    PollingUart, SerialEvent, TransferError,
    ns16550::{self, Mmio, MmioLayout, Ns16550},
    pl011,
};

use crate::{
    boot_cell::{BootCell, BootLocalWord},
    cmdline::{EarlyconConfig, EarlyconIo},
    mem::{_fixmap_io, mmu::PagingError, no_map::page_range},
};

mod error;

pub(crate) use error::EarlyUartInitError;
use error::{BootConsoleFailure, EarlyUartRebindError, UartMappingFailure};

type ArchConsole = <crate::arch::Arch as crate::ArchTrait>::Console;

/// Architecture-specific console backend used during early boot.
pub trait ArchConsoleOps {
    /// Initializes the architecture console and returns whether the backend
    /// was configured.
    fn init() -> bool {
        false
    }

    /// Writes a prefix of `bytes` and returns the number of bytes accepted.
    fn write_bytes(bytes: &[u8]) -> usize {
        bytes.len()
    }

    /// Reads one input byte without blocking, or returns `None` if none is
    /// available.
    fn read_byte() -> Option<u8> {
        None
    }

    /// Enables or disables receive-interrupt delivery for the console.
    fn set_input_irq_enabled(_enabled: bool) {}

    /// Services the console interrupt and returns a mask of
    /// [`CONSOLE_IRQ_RX_READY`], [`CONSOLE_IRQ_RX_ERROR`], and
    /// [`CONSOLE_IRQ_OVERRUN`] events.
    fn handle_irq() -> u32 {
        0
    }
}

/// Console interrupt event bit indicating that received data is available.
pub const CONSOLE_IRQ_RX_READY: u32 = 1 << 0;
/// Console interrupt event bit indicating a receive error.
pub const CONSOLE_IRQ_RX_ERROR: u32 = 1 << 1;
/// Console interrupt event bit indicating that the receive queue overflowed.
pub const CONSOLE_IRQ_OVERRUN: u32 = 1 << 2;

#[cfg(not(test))]
/// Formats and writes output to the runtime console hook or the boot console.
pub fn _print(args: fmt::Arguments<'_>) {
    if let Some(print) = BOOT_CONSOLE.runtime_print() {
        print(args);
        return;
    }
    with_boot_console(|console| write_record(args, |text| console.write_str(text)));
}

// Host unit tests render to an unbound console without accessing the boot UART.
#[cfg(test)]
/// Formats and writes output to the test boot console.
pub fn _print(args: fmt::Arguments<'_>) {
    let mut console = BootConsole::NONE;
    write_record(args, |text| console.write_str(text));
}

#[macro_export]
/// Writes formatted text to the boot or runtime console without a trailing
/// newline.
macro_rules! print {
    ($($arg:tt)*) => ($crate::console::_print(core::format_args!($($arg)*)));
}

#[macro_export]
/// Writes formatted text followed by a newline to the boot or runtime console.
macro_rules! println {
    () => ($crate::print!("\n"));
    ($($arg:tt)*) => ($crate::console::_print(core::format_args!("{}{}", core::format_args!($($arg)*), "\n")));
}

#[macro_export]
/// Prints a named half-open physical range and its size in mebibytes.
///
/// The optional trailing arguments are formatted after the size.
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

/// Prints a named virtual-to-physical mapping and its binary-formatted size.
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

#[cfg(efi)]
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

#[repr(usize)]
#[derive(Clone, Copy)]
enum BootConsoleState {
    BootExclusive,
    InUse,
    Relocating,
    Ready,
    Transferred,
}

struct BootConsoleSlot {
    state: BootLocalWord,
    console: BootCell<BootConsole>,
    deferred_failure: BootCell<Option<BootConsoleFailure>>,
    runtime_print: BootCell<Option<RuntimePrint>>,
}

#[derive(Debug, PartialEq, Eq)]
struct ReboundUart {
    phys: usize,
    virt: usize,
    len: usize,
}

enum ConsoleRelocationOutcome {
    Unchanged,
    Rebound(ReboundUart),
    Failed(BootConsoleFailure),
}

impl BootConsoleSlot {
    const fn new() -> Self {
        Self {
            state: BootLocalWord::new(BootConsoleState::BootExclusive as usize),
            console: BootCell::new(BootConsole::NONE),
            deferred_failure: BootCell::new(None),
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
        let previous = if self.state_is(BootConsoleState::BootExclusive) {
            BootConsoleState::BootExclusive
        } else if self.state_is(BootConsoleState::Ready) {
            BootConsoleState::Ready
        } else {
            return None;
        };
        let restore_irqs = mask_boot_console_irqs();
        // SAFETY: only the BSP can acquire the console. A reentrant diagnostic
        // finishes before this store or sees InUse and skips console access.
        unsafe { self.state.store(BootConsoleState::InUse as usize) };
        Some(BootConsoleAccess {
            state: &self.state,
            restore_irqs,
            release_state: previous,
        })
    }

    fn with_console<R>(&self, operation: impl FnOnce(&mut BootConsole) -> R) -> Option<R> {
        let access = self.acquire()?;
        if access.restore_irqs && self.console.is_firmware() {
            // Preserve the firmware calling context for EFI and SBI output.
            // Reentrant diagnostics only inspect the busy flag and return.
            ax_cpu::interrupt::enable_irqs();
        }
        // SAFETY: the guard excludes reentrant access before the BSP hands off.
        Some(unsafe { self.console.update(operation) })
    }

    fn report_or_defer(&self, failure: impl fmt::Display + Into<BootConsoleFailure>) {
        let reported = self.with_console(|console| {
            if matches!(console.output, EarlyConsole::None) {
                return false;
            }
            let mut complete = true;
            write_record(format_args!("{failure}\n"), |text| {
                complete = complete
                    && write_bytes_bounded(text.as_bytes(), |bytes| console.try_write(bytes));
            });
            complete
        });
        if reported != Some(true) {
            let failure = failure.into();
            // SAFETY: only the BSP reports failures before console transfer.
            unsafe {
                self.deferred_failure
                    .update(|pending| *pending = Some(failure))
            };
        }
    }

    /// # Safety
    /// Only the boot CPU may call this, with interrupts masked and no
    /// console borrow live, while the old register window is still valid.
    unsafe fn start_relocation(&self, mapping: Result<(), PagingError>) {
        assert!(self.state_is(BootConsoleState::BootExclusive));
        if let Err(error) = mapping {
            if let Some(phys) = self
                .with_console(|console| console.mmio_address())
                .flatten()
            {
                self.report_or_defer(UartMappingFailure { phys, error });
            }
            // Discard the driver before the old mapping becomes unavailable.
            self.with_console(|console| *console = BootConsole::fallback())
                .expect("boot console must be exclusive");
        }
        // SAFETY: only the BSP can enter relocation, with IRQs masked.
        unsafe { self.state.store(BootConsoleState::Relocating as usize) };
    }

    /// # Safety
    /// The BSP owns the console and its final register window. The
    /// translation must name the same UART when it returns a usable window.
    unsafe fn complete_relocation(
        &self,
        translate: impl FnOnce(usize) -> *mut u8,
    ) -> ConsoleRelocationOutcome {
        assert!(self.state_is(BootConsoleState::Relocating));
        // SAFETY: the Relocating state excludes normal and reentrant console
        // access. Only this CPU can update the driver.
        let outcome = unsafe {
            self.console
                .update(|console| match console.rebind_mmio(translate) {
                    Ok(Some(mapping)) => ConsoleRelocationOutcome::Rebound(mapping),
                    Ok(None) => ConsoleRelocationOutcome::Unchanged,
                    Err((phys, reason)) => {
                        *console = BootConsole::fallback();
                        ConsoleRelocationOutcome::Failed(BootConsoleFailure::Rebind {
                            phys,
                            reason,
                        })
                    }
                })
        };
        // SAFETY: the mutable driver borrow is over before I/O can resume.
        unsafe { self.state.store(BootConsoleState::Ready as usize) };
        outcome
    }

    fn transfer(&self, receive: impl FnOnce(BootConsole), print: RuntimePrint) {
        assert!(self.state_is(BootConsoleState::Ready));
        let mut access = self
            .acquire()
            .expect("boot console must be idle and transferred exactly once");
        // SAFETY: the BSP holds the guard throughout the transfer, including
        // calls into the new owner.
        let console = unsafe {
            self.console
                .update(|slot| core::mem::replace(slot, BootConsole::NONE))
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
    if boot_console_transferred() {
        return None;
    }
    Some(
        with_boot_console(|console| write_bytes(bytes, |pending| console.try_write(pending)))
            .unwrap_or(bytes.len()),
    )
}

pub(crate) fn boot_console_transferred() -> bool {
    BOOT_CONSOLE.state_is(BootConsoleState::Transferred)
}

fn with_boot_console<R>(operation: impl FnOnce(&mut BootConsole) -> R) -> Option<R> {
    BOOT_CONSOLE.with_console(operation)
}

pub(crate) fn report_initialization_failure(reason: EarlyUartInitError) {
    BOOT_CONSOLE.report_or_defer(BootConsoleFailure::Initialize(reason));
}

/// Returns a diagnostic that needs an independently initialized runtime console.
#[doc(hidden)]
pub fn deferred_boot_console_failure() -> Option<&'static (dyn fmt::Display + Sync)> {
    if boot_console_transferred() {
        BOOT_CONSOLE
            .deferred_failure
            .as_ref()
            .map(|failure| failure as &(dyn fmt::Display + Sync))
    } else {
        None
    }
}

/// Marks the interval in which normal I/O must be silent.
///
/// # Safety
/// The boot CPU calls this once with local IRQs masked after all boot UART
/// accesses, immediately before replacing mappings or resetting relocations.
pub(crate) unsafe fn begin_relocation(mapping: Result<(), PagingError>) {
    // SAFETY: the caller owns the console with interrupts masked.
    unsafe { BOOT_CONSOLE.start_relocation(mapping) };
}

/// Updates the selected UART's window before logging resumes.
///
/// # Safety
/// The boot CPU must have installed the final boot mappings, completed
/// relocation and any required barriers, and still have local IRQs masked.
pub(crate) unsafe fn finish_relocation() {
    // SAFETY: the caller owns the final mappings and the boot console.
    match unsafe { BOOT_CONSOLE.complete_relocation(_fixmap_io) } {
        ConsoleRelocationOutcome::Unchanged => {}
        ConsoleRelocationOutcome::Rebound(ReboundUart { phys, virt, len }) => {
            println!("EARLY_UART_REBOUND phys={phys:#x} virt={virt:#x} len={len:#x}");
        }
        ConsoleRelocationOutcome::Failed(failure) => BOOT_CONSOLE.report_or_defer(failure),
    }
}

/// Sets or retires EFI boot-services output while the boot CPU owns the console.
///
/// # Safety
/// The caller must run on the boot CPU while EFI boot services are available.
#[cfg(efi)]
pub(crate) unsafe fn set_efi_output(output: Option<&'static dyn Con>) {
    with_boot_console(|console| {
        *console = output.map_or_else(BootConsole::fallback, |output| BootConsole {
            output: EarlyConsole::Efi(output),
        });
    })
    .expect("cannot change EFI output during console access or after transfer");
}

#[cfg(target_arch = "riscv64")]
pub(crate) fn set_sbi_output() {
    with_boot_console(|console| *console = BootConsole::SBI)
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

struct EarlySerial {
    raw: EarlySerialRaw,
    tx_state: SerialEvent,
    rx_state: SerialEvent,
}

enum EarlySerialRaw {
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
        // The port driver sets the batch limit from the FIFO enable bits and
        // latches receive errors on status reads. The caller retries short writes.
        #[cfg(target_arch = "x86_64")]
        if let EarlySerialRaw::Ns16550Port(port) = &mut self.raw {
            let written = port.try_write(bytes);
            if written != 0 {
                self.tx_state
                    .remove(SerialEvent::TX_READY | SerialEvent::TX_ERROR);
            }
            return written;
        }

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

    /// # Safety
    /// The address must map the same physical UART and only this driver may
    /// access either window. This runs before any endpoints are transferred.
    unsafe fn rebind_mmio(
        &mut self,
        base: NonNull<u8>,
        len: usize,
    ) -> Result<(), EarlyUartRebindError> {
        // SAFETY: the caller supplies the new window with exclusive access.
        unsafe {
            match &mut self.raw {
                EarlySerialRaw::Ns16550Mmio(driver) => driver
                    .rebind_mmio(base, len)
                    .map_err(|_| EarlyUartRebindError::Ns16550Window),
                EarlySerialRaw::Pl011(driver) => driver
                    .rebind_mmio(base, len)
                    .map_err(|_| EarlyUartRebindError::Pl011Window),
                #[cfg(target_arch = "x86_64")]
                EarlySerialRaw::Ns16550Port(_) => unreachable!(),
            }
        }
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

/// Operations for an MMIO UART described by firmware or the boot command line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UartKind {
    Pl011,
    Ns16550 {
        layout: MmioLayout,
        variant: ns16550::UartVariant,
    },
}

impl UartKind {
    pub(crate) fn register_len(self) -> usize {
        match self {
            Self::Pl011 => pl011::Pl011::REGISTER_LEN,
            Self::Ns16550 { layout, .. } => layout.required_len(),
        }
    }

    pub(crate) fn validate_window(self, base: usize, len: usize) -> Result<(), EarlyUartInitError> {
        match self {
            Self::Pl011 => pl011::Pl011::validate_window(base, len)
                .map_err(|_| EarlyUartInitError::InvalidPl011Window),
            Self::Ns16550 { layout, .. } => layout
                .validate_window(base, len)
                .map_err(|_| EarlyUartInitError::InvalidNs16550Window),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct MmioUart {
    pub(crate) paddr: usize,
    pub(crate) clock: u32,
    pub(crate) kind: UartKind,
}

impl MmioUart {
    pub(crate) fn registers(self) -> Result<Range<usize>, EarlyUartInitError> {
        let end = self
            .paddr
            .checked_add(self.kind.register_len())
            .ok_or(EarlyUartInitError::InvalidMmioPageRange)?;
        Ok(self.paddr..end)
    }

    pub(crate) fn mmio_region(self) -> Result<MemoryDescriptor, EarlyUartInitError> {
        let pages =
            page_range(self.registers()?).map_err(|_| EarlyUartInitError::InvalidMmioPageRange)?;
        // The uncached DMW drops high physical bits, even for a reserved UART.
        #[cfg(target_arch = "loongarch64")]
        if !crate::arch::dmw_contains(&pages) {
            return Err(EarlyUartInitError::InvalidMmioPageRange);
        }
        Ok(MemoryDescriptor::new_with_range(pages, MemoryType::Mmio))
    }
}

pub(crate) enum ConsoleSpec {
    Mmio(MmioUart),
    #[cfg(target_arch = "x86_64")]
    Port {
        base: u16,
        clock: u32,
    },
}

enum SerialResource {
    Mmio {
        paddr: usize,
        len: usize,
    },
    #[cfg(target_arch = "x86_64")]
    Port(u16),
}

/// The selected boot output and its exclusively owned register-level state.
#[doc(hidden)]
pub struct BootConsole {
    output: EarlyConsole,
}

enum EarlyConsole {
    None,
    #[cfg(efi)]
    Efi(&'static dyn Con),
    #[cfg(target_arch = "riscv64")]
    Sbi,
    Serial {
        resource: SerialResource,
        driver: EarlySerial,
    },
}

/// Firmware console operations that remain available after boot.
#[doc(hidden)]
pub struct FirmwareConsole(());

impl FirmwareConsole {
    /// Sends bytes using the firmware console's calling context.
    pub fn write_bytes(&self, bytes: &[u8]) -> usize {
        ArchConsole::write_bytes(bytes)
    }

    /// Polls firmware input without borrowing a UART register window.
    pub fn read_byte(&self) -> Option<u8> {
        ArchConsole::read_byte()
    }
}

impl BootConsole {
    const NONE: Self = Self {
        output: EarlyConsole::None,
    };
    #[cfg(target_arch = "riscv64")]
    const SBI: Self = Self {
        output: EarlyConsole::Sbi,
    };

    const fn fallback() -> Self {
        #[cfg(target_arch = "riscv64")]
        return Self::SBI;
        #[cfg(not(target_arch = "riscv64"))]
        Self::NONE
    }

    fn is_firmware(&self) -> bool {
        match self.output {
            #[cfg(efi)]
            EarlyConsole::Efi(_) => true,
            #[cfg(target_arch = "riscv64")]
            EarlyConsole::Sbi => true,
            _ => false,
        }
    }

    /// Separates a shared firmware console from the exclusive register state.
    pub fn take_firmware_console(&mut self) -> Option<FirmwareConsole> {
        #[cfg(target_arch = "riscv64")]
        if matches!(self.output, EarlyConsole::Sbi) {
            self.output = EarlyConsole::None;
            return Some(FirmwareConsole(()));
        }
        None
    }

    /// Attempts to write a chunk without waiting for transmit space.
    pub fn try_write(&mut self, bytes: &[u8]) -> usize {
        match &mut self.output {
            EarlyConsole::None => bytes.len(),
            #[cfg(target_arch = "riscv64")]
            EarlyConsole::Sbi => ArchConsole::write_bytes(bytes),
            #[cfg(efi)]
            EarlyConsole::Efi(output) => output.write_bytes(bytes),
            EarlyConsole::Serial { driver, .. } => driver.try_write(bytes),
        }
    }

    fn write_str(&mut self, text: &str) {
        write_bytes(text.as_bytes(), |remaining| self.try_write(remaining));
    }

    /// Polls the selected boot input once.
    pub fn read_byte(&mut self) -> Option<u8> {
        let serial = match &mut self.output {
            #[cfg(target_arch = "riscv64")]
            EarlyConsole::Sbi => return ArchConsole::read_byte(),
            EarlyConsole::Serial { driver, .. } => driver,
            _ => return None,
        };
        let mut byte = [0];
        match serial.try_read(&mut byte) {
            Ok(1) => Some(byte[0]),
            Err(err) if err.bytes_transferred == 1 => Some(byte[0]),
            _ => None,
        }
    }

    /// Identifies the UART actually acquired by the boot console.
    ///
    /// The MMIO address remains physical across page-table changes. SBI, EFI,
    /// and absent or failed UART selections have no hardware address here.
    pub const fn serial_address(&self) -> Option<rdif_serial::SerialAddress> {
        match self.output {
            EarlyConsole::Serial {
                resource: SerialResource::Mmio { paddr, .. },
                ..
            } => Some(rdif_serial::SerialAddress::Mmio(paddr)),
            #[cfg(target_arch = "x86_64")]
            EarlyConsole::Serial {
                resource: SerialResource::Port(port),
                ..
            } => Some(rdif_serial::SerialAddress::Port(port)),
            _ => None,
        }
    }

    /// Returns the interrupt associated with the selected UART, when available.
    pub fn irq_num(&self) -> Option<usize> {
        #[cfg(target_arch = "x86_64")]
        if let EarlyConsole::Serial {
            resource: SerialResource::Port(port),
            ..
        } = self.output
        {
            return crate::arch::console::port_irq(port);
        }
        None
    }

    /// Enables or disables interrupts for boot console input.
    pub fn set_input_irq_enabled(&mut self, enabled: bool) {
        if self.irq_num().is_some() {
            ArchConsole::set_input_irq_enabled(enabled);
        }
    }

    /// Services the selected boot console interrupt.
    pub fn handle_irq(&mut self) -> u32 {
        if self.irq_num().is_some() {
            ArchConsole::handle_irq()
        } else {
            0
        }
    }

    /// # Safety
    /// The validated window must map this UART and the boot CPU must own it.
    unsafe fn activate_mmio(
        &mut self,
        spec: MmioUart,
        registers: NonNull<u8>,
    ) -> Result<(), EarlyUartInitError> {
        let len = spec.kind.register_len();
        spec.kind
            .validate_window(registers.as_ptr() as usize, len)?;
        let raw = match spec.kind {
            UartKind::Pl011 => {
                let mut uart = pl011::Pl011::new(registers, spec.clock);
                uart.open().map_err(|_| EarlyUartInitError::Pl011Busy)?;
                EarlySerialRaw::Pl011(uart)
            }
            UartKind::Ns16550 { layout, variant } => {
                // SAFETY: the caller owns the validated UART window.
                let mut uart = unsafe {
                    Ns16550::new_mmio_with_layout(registers, len, spec.clock, layout, variant)
                }
                .map_err(|_| EarlyUartInitError::InvalidNs16550Window)?;
                uart.open();
                EarlySerialRaw::Ns16550Mmio(uart)
            }
        };
        self.output = EarlyConsole::Serial {
            resource: SerialResource::Mmio {
                paddr: spec.paddr,
                len,
            },
            driver: EarlySerial::new(raw),
        };
        Ok(())
    }

    /// # Safety
    /// The new active mapping must cover the previously selected UART window.
    unsafe fn rebind_mmio(
        &mut self,
        translated: impl FnOnce(usize) -> *mut u8,
    ) -> Result<Option<ReboundUart>, (usize, EarlyUartRebindError)> {
        if let EarlyConsole::Serial {
            resource: SerialResource::Mmio { paddr, len },
            driver,
        } = &mut self.output
        {
            let base = NonNull::new(translated(*paddr))
                .ok_or((*paddr, EarlyUartRebindError::InvalidFinalAddress))?;
            // SAFETY: the caller supplies the active mapping of this UART.
            unsafe { driver.rebind_mmio(base, *len) }.map_err(|reason| (*paddr, reason))?;
            return Ok(Some(ReboundUart {
                phys: *paddr,
                virt: base.as_ptr() as usize,
                len: *len,
            }));
        }
        Ok(None)
    }

    fn mmio_address(&self) -> Option<usize> {
        match self.output {
            EarlyConsole::Serial {
                resource: SerialResource::Mmio { paddr, .. },
                ..
            } => Some(paddr),
            _ => None,
        }
    }
}

#[cfg(target_arch = "x86_64")]
pub(crate) fn activate_port(base: u16, clock: u32) {
    with_boot_console(|console| {
        if matches!(console.output, EarlyConsole::Serial { resource: SerialResource::Port(port), .. } if port == base) {
            return;
        }
        let mut uart = Ns16550::new_port(base, clock);
        uart.open();
        console.output = EarlyConsole::Serial {
            resource: SerialResource::Port(base),
            driver: EarlySerial::new(EarlySerialRaw::Ns16550Port(uart)),
        };
    })
    .expect("boot console must be exclusive");
}

/// # Safety
/// A checked boot resource covers the hardware window and the boot CPU has
/// exclusive access to the device.
pub(crate) unsafe fn activate_mmio(spec: MmioUart) -> Result<(), EarlyUartInitError> {
    let base =
        NonNull::new(_fixmap_io(spec.paddr)).ok_or(EarlyUartInitError::InvalidUartAddress)?;
    with_boot_console(|console| {
        // SAFETY: the caller owns the UART through its current mapping.
        unsafe { console.activate_mmio(spec, base) }
    })
    .ok_or(EarlyUartInitError::ConsoleUnavailable)??;
    println!(
        "EARLY_UART_SELECTED phys={:#x} kind={:?}",
        spec.paddr, spec.kind
    );
    Ok(())
}

/// Writes best-effort console output with a bounded wait for transmit space.
#[doc(hidden)]
pub fn write_bytes(bytes: &[u8], write: impl FnMut(&[u8]) -> usize) -> usize {
    write_bytes_bounded(bytes, write);
    bytes.len()
}

fn write_bytes_bounded(bytes: &[u8], mut write: impl FnMut(&[u8]) -> usize) -> bool {
    const MAX_NO_PROGRESS_SPINS: usize = 1 << 20;

    let mut written = 0;
    let mut no_progress_spins = 0;
    while written < bytes.len() {
        let count = write(&bytes[written..]);
        if count == 0 {
            no_progress_spins += 1;
            if no_progress_spins >= MAX_NO_PROGRESS_SPINS {
                return false;
            }
            core::hint::spin_loop();
            continue;
        }
        no_progress_spins = 0;
        written += count;
    }
    true
}

pub(crate) fn cmdline_console() -> Option<Result<ConsoleSpec, EarlyUartInitError>> {
    let config = match crate::cmdline::earlycon()? {
        Ok(config) => config,
        Err(error) => return Some(Err(error)),
    };
    #[cfg(target_arch = "riscv64")]
    if config.uart_type == "pl011" || (config.uart_type == "ns16550" && config.io_type.is_none()) {
        return None;
    }
    Some(parse_cmdline_console(config))
}

fn parse_cmdline_console(config: EarlyconConfig) -> Result<ConsoleSpec, EarlyUartInitError> {
    let address = config
        .base_addr
        .ok_or(EarlyUartInitError::MissingBaseAddress)?;
    #[cfg(target_arch = "x86_64")]
    if config.uart_type == "ns16550" && matches!(config.io_type, None | Some(EarlyconIo::Io)) {
        return Ok(ConsoleSpec::Port {
            base: u16::try_from(address)
                .ok()
                .filter(|base| *base != 0 && *base <= u16::MAX - 7)
                .ok_or(EarlyUartInitError::InvalidIoPort)?,
            clock: 1_843_200,
        });
    }
    let kind = match config.uart_type {
        // PL011 uses its own fixed register layout for the legacy MMIO forms.
        "pl011" if config.io_type != Some(EarlyconIo::Io) => UartKind::Pl011,
        "ns16550" | "xscale" => {
            let variant = if config.uart_type == "xscale" {
                ns16550::UartVariant::XScale
            } else {
                ns16550::UartVariant::Standard
            };
            UartKind::Ns16550 {
                layout: ns16550_cmdline_layout(config.io_type, variant)?,
                variant,
            }
        }
        _ => return Err(EarlyUartInitError::UnsupportedUartOrIoMode),
    };
    let paddr = <crate::arch::Arch as crate::ArchTrait>::canonicalize_paddr(address);
    kind.validate_window(paddr, kind.register_len())?;
    Ok(ConsoleSpec::Mmio(MmioUart {
        paddr,
        kind,
        clock: 0,
    }))
}

fn ns16550_cmdline_layout(
    io_type: Option<EarlyconIo>,
    variant: ns16550::UartVariant,
) -> Result<MmioLayout, EarlyUartInitError> {
    let (shift, width) = match io_type {
        // The legacy MMIO shorthand uses byte accesses to four-byte-spaced registers.
        None => (2, 1),
        Some(EarlyconIo::Mmio) => (0, 1),
        Some(EarlyconIo::Mmio16) => (1, 2),
        Some(EarlyconIo::Mmio32) => (2, 4),
        Some(EarlyconIo::Io) => return Err(EarlyUartInitError::Ns16550IoMode),
    };
    let register_shift = match variant {
        ns16550::UartVariant::Standard => Some(shift),
        ns16550::UartVariant::XScale => None,
    };
    variant
        .mmio_layout(register_shift, Some(width))
        .map_err(|_| EarlyUartInitError::InvalidNs16550Layout)
}

#[cfg(test)]
mod binding_tests {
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

    #[test]
    fn pl011_cmdline_keeps_legacy_mmio_forms() {
        for io_type in [
            None,
            Some(EarlyconIo::Mmio),
            Some(EarlyconIo::Mmio16),
            Some(EarlyconIo::Mmio32),
            Some(EarlyconIo::Io),
        ] {
            let result = parse_cmdline_console(EarlyconConfig {
                uart_type: "pl011",
                io_type,
                base_addr: Some(PL011_PADDR),
                options: None,
            });
            if io_type == Some(EarlyconIo::Io) {
                assert!(result.is_err());
            } else {
                assert!(
                    matches!(
                        result,
                        Ok(ConsoleSpec::Mmio(MmioUart {
                            paddr: PL011_PADDR,
                            kind: UartKind::Pl011,
                            ..
                        }))
                    ),
                    "{io_type:?}"
                );
            }
        }
    }

    #[cfg(target_arch = "loongarch64")]
    #[test]
    fn early_uart_requires_all_register_pages_in_the_dmw() {
        let region = |address| {
            parse_cmdline_console(EarlyconConfig {
                uart_type: "ns16550",
                io_type: Some(EarlyconIo::Mmio),
                base_addr: Some(address),
                options: None,
            })
            .and_then(|ConsoleSpec::Mmio(uart)| uart.mmio_region())
        };
        let limit = 1usize << loongArch64::cpu::get_palen().min(48);
        let last = limit - MmioLayout::new(1, 1).unwrap().required_len();
        assert_eq!(
            region(0x8000_0000_0000_0000 | last),
            Ok(MemoryDescriptor::new_with_range(
                limit - crate::consts::PAGE_SIZE..limit,
                MemoryType::Mmio,
            ))
        );
        for address in [last + 1, limit, 0x9001_0000_1fe0_01e0] {
            assert_eq!(
                region(address),
                Err(EarlyUartInitError::InvalidMmioPageRange),
                "address={address:#x}"
            );
        }

        let overflowing_uart = MmioUart {
            paddr: usize::MAX - 3,
            clock: 0,
            kind: UartKind::Pl011,
        };
        assert_eq!(
            overflowing_uart.mmio_region(),
            Err(EarlyUartInitError::InvalidMmioPageRange)
        );
    }

    #[test]
    fn ns16550_cmdline_uses_variant_register_spacing() {
        assert_eq!(
            ns16550_cmdline_layout(Some(EarlyconIo::Mmio), ns16550::UartVariant::XScale),
            Ok(MmioLayout::new(4, 1).unwrap())
        );
        assert_eq!(
            ns16550_cmdline_layout(Some(EarlyconIo::Mmio), ns16550::UartVariant::Standard),
            Ok(MmioLayout::new(1, 1).unwrap())
        );
        for (mode, width) in [(EarlyconIo::Mmio16, 2), (EarlyconIo::Mmio32, 4)] {
            assert_eq!(
                ns16550_cmdline_layout(Some(mode), ns16550::UartVariant::Standard),
                Ok(MmioLayout::new(width, width).unwrap())
            );
            assert_eq!(
                ns16550_cmdline_layout(Some(mode), ns16550::UartVariant::XScale),
                Ok(MmioLayout::new(4, width).unwrap())
            );
        }
        for variant in [ns16550::UartVariant::Standard, ns16550::UartVariant::XScale] {
            assert_eq!(
                ns16550_cmdline_layout(None, variant),
                Ok(MmioLayout::new(4, 1).unwrap())
            );
        }
    }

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

    fn serial(state: &mut BootConsole) -> &mut EarlySerial {
        match &mut state.output {
            EarlyConsole::Serial { driver, .. } => driver,
            _ => panic!("expected a selected UART"),
        }
    }

    fn activate_pl011(
        state: &mut BootConsole,
        paddr: usize,
        device: &Pl011Window,
    ) -> Result<(), EarlyUartInitError> {
        let spec = MmioUart {
            paddr,
            clock: CLOCK,
            kind: UartKind::Pl011,
        };
        // SAFETY: each fixture owns an aligned, live register window.
        unsafe { state.activate_mmio(spec, device.registers()) }
    }

    #[test]
    fn rebinding_initialized_ns16550_keeps_the_running_device() {
        const PADDR: usize = 0xd401_7000;
        let mut boot_registers = [0_u32; 8];
        let mut relocated_registers = [u32::from(b'R'), 0x45, 1, 3, 0x0b, 1, 0, 0];
        let running = relocated_registers;
        let base = |registers: &mut [u32; 8]| NonNull::new(registers.as_mut_ptr().cast()).unwrap();
        {
            let mut state = BootConsole::NONE;
            let spec = MmioUart {
                paddr: PADDR,
                clock: CLOCK,
                kind: UartKind::Ns16550 {
                    layout: MmioLayout::new(4, 4).unwrap(),
                    variant: ns16550::UartVariant::XScale,
                },
            };
            // SAFETY: the fixture owns an aligned window of eight registers.
            unsafe { state.activate_mmio(spec, base(&mut boot_registers)) }.unwrap();
            serial(&mut state).tx_state = SerialEvent::TX_ERROR;

            // SAFETY: both fixtures remain live and only the boot console
            // touches the modeled active register window.
            let rebound = unsafe {
                state.rebind_mmio(|paddr| {
                    assert_eq!(paddr, PADDR);
                    base(&mut relocated_registers).as_ptr()
                })
            }
            .unwrap()
            .unwrap();
            assert_eq!(rebound.phys, PADDR);
            assert_eq!(rebound.len, 28);
            assert_eq!(serial(&mut state).tx_state, SerialEvent::TX_ERROR);
            assert_eq!(state.read_byte(), Some(b'R'));
        }
        assert_eq!(boot_registers[1], 0x40);
        assert_eq!(boot_registers[2], 0x07);
        assert_eq!(relocated_registers, running);
    }

    #[test]
    fn rebinding_initialized_pl011_keeps_the_running_device() {
        let mut state = BootConsole::NONE;
        let device = Pl011Window::new();
        device.write(IBRD, 13);
        device.write(FBRD, 2);
        device.write(LCR_H, LCR_H_EIGHT_BIT);
        device.write(FR, FR_TXFE | FR_RXFE);

        activate_pl011(&mut state, PL011_PADDR, &device)
            .expect("the first binding initializes the PL011");
        assert_eq!(device.read(CR), CR_TRANSCEIVE);
        assert_eq!(device.read(LCR_H), LCR_H_EIGHT_BIT | LCR_H_FEN);
        assert_eq!(device.read(IMSC), 0);
        assert_eq!(device.read(IBRD), 13);
        assert_eq!(device.read(FBRD), 2);
        serial(&mut state).rx_state = SerialEvent::OVERRUN;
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

        // SAFETY: the second live fixture models the same leased UART.
        let rebound = unsafe { state.rebind_mmio(|_| remapped.registers().as_ptr()) }
            .expect("rebinding a running PL011 must not wait for TX to drain");
        assert_eq!(
            rebound,
            Some(ReboundUart {
                phys: PL011_PADDR,
                virt: remapped.registers().as_ptr() as usize,
                len: pl011::Pl011::REGISTER_LEN,
            })
        );
        remapped.assert_image_unchanged(&running);

        // The rebound console keeps working through the new window, and the
        // device left behind is not touched again.
        remapped.write(FR, FR_TXFE | FR_RXFE);
        let serial = serial(&mut state);
        assert_eq!(serial.rx_state, SerialEvent::OVERRUN);
        assert_eq!(serial.try_write(b"ok"), 2);
        assert_eq!(remapped.read(DR), u32::from(b'k'));
        device.assert_image_unchanged(&initialized);

        assert_eq!(
            // SAFETY: the invalid window is rejected before register access.
            unsafe { state.rebind_mmio(|_| ptr::null_mut()) },
            Err((PL011_PADDR, EarlyUartRebindError::InvalidFinalAddress))
        );
        assert_eq!(state.try_write(b"!"), 1);
        assert_eq!(remapped.read(DR), u32::from(b'!'));
        device.assert_image_unchanged(&initialized);
    }

    #[test]
    fn relocation_failure_retires_the_old_window_before_transfer() {
        let device = Pl011Window::new();
        device.write(FR, FR_TXFE | FR_RXFE);
        for fail_mapping in [false, true] {
            let slot = BootConsoleSlot::new();
            slot.with_console(|console| activate_pl011(console, PL011_PADDR, &device))
                .unwrap()
                .unwrap();
            let mapping = if fail_mapping {
                Err(PagingError::NotMapped)
            } else {
                Ok(())
            };
            // SAFETY: the fixture exclusively owns a live boot window.
            unsafe { slot.start_relocation(mapping) };
            if fail_mapping {
                assert_eq!(device.read(DR), u32::from(b'\n'));
            }
            let old_window = device.image();
            assert!(
                slot.with_console(|console| console.try_write(b"x"))
                    .is_none()
            );
            assert!(
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    slot.transfer(|_| panic!("UART transferred while relocating"), |_| {});
                }))
                .is_err()
            );

            // SAFETY: a missing final window never accesses hardware.
            let result = unsafe {
                slot.complete_relocation(|_| {
                    assert!(!fail_mapping, "a failed mapping must never try rebinding");
                    ptr::null_mut()
                })
            };
            if fail_mapping {
                assert!(matches!(result, ConsoleRelocationOutcome::Unchanged));
            } else {
                let ConsoleRelocationOutcome::Failed(failure) = result else {
                    panic!("rebind failure must be reported");
                };
                assert!(matches!(
                    failure,
                    BootConsoleFailure::Rebind {
                        phys: PL011_PADDR,
                        ..
                    }
                ));
                slot.report_or_defer(failure);
                #[cfg(not(target_arch = "riscv64"))]
                assert_eq!(
                    format!("{}", slot.deferred_failure.as_ref().unwrap()),
                    "EARLY_UART_RELOCATION_FAILED phase=rebind phys=0x9000000 reason=invalid \
                     final UART address"
                );
            }
            slot.transfer(|console| assert!(console.mmio_address().is_none()), |_| {});
            device.assert_image_unchanged(&old_window);
        }
    }

    #[test]
    fn mapping_failure_is_deferred_when_the_old_uart_cannot_transmit() {
        let device = Pl011Window::new();
        device.write(FR, FR_TXFE | FR_RXFE);
        let slot = BootConsoleSlot::new();
        slot.with_console(|console| activate_pl011(console, PL011_PADDR, &device))
            .unwrap()
            .unwrap();
        device.write(FR, FR_BUSY | FR_TXFF | FR_RXFE);
        let old_window = device.image();

        // SAFETY: the fixture exclusively owns the old boot window.
        unsafe {
            slot.start_relocation(Err(PagingError::invalid_range(
                "invalid boot UART page mapping",
            )))
        };
        // SAFETY: mapping failed and the old UART has already been retired.
        let outcome = unsafe { slot.complete_relocation(|_| unreachable!("retired UART")) };
        assert!(matches!(outcome, ConsoleRelocationOutcome::Unchanged));
        slot.transfer(|console| assert!(console.mmio_address().is_none()), |_| {});

        let deferred = slot
            .deferred_failure
            .as_ref()
            .expect("unwritten diagnostic");
        assert_eq!(
            format!("{deferred}"),
            "EARLY_UART_RELOCATION_FAILED phase=mapping phys=0x9000000 reason=Invalid address \
             range",
        );
        device.assert_image_unchanged(&old_window);
    }

    #[test]
    fn unbound_pl011_still_requires_initialization() {
        let mut state = BootConsole::NONE;
        let first = Pl011Window::new();
        first.write(FR, FR_TXFE | FR_RXFE);
        activate_pl011(&mut state, PL011_PADDR, &first)
            .expect("the first binding initializes the PL011");

        // A different physical PL011 is a different device, so the successful
        // binding of another UART cannot authorize skipping its initialization.
        let second = Pl011Window::new();
        second.write(FR, FR_TXFE | FR_RXFE);
        activate_pl011(&mut state, OTHER_PL011_PADDR, &second)
            .expect("a newly selected PL011 is initialized");
        assert_eq!(second.read(CR), CR_TRANSCEIVE);

        // A device that cannot become idle reports the bounded wait failure,
        // without writing any register and without being recorded as initialized.
        let stuck = Pl011Window::new();
        stuck.write(FR, FR_BUSY);
        let untouched = stuck.image();
        assert_eq!(
            activate_pl011(&mut state, RETRY_PL011_PADDR, &stuck),
            Err(EarlyUartInitError::Pl011Busy)
        );
        stuck.assert_image_unchanged(&untouched);

        let serial = serial(&mut state);
        assert_eq!(serial.try_write(b"y"), 1);
        assert_eq!(second.read(DR), u32::from(b'y'));

        // The failed device was not remembered, so selecting it again initializes it.
        stuck.write(FR, FR_TXFE | FR_RXFE);
        activate_pl011(&mut state, RETRY_PL011_PADDR, &stuck)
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

        // SAFETY: this test exclusively owns its slot and has no live UART.
        unsafe { slot.state.store(BootConsoleState::Ready as usize) };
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
