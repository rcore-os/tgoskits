//! Platform ownership of the console inherited from the boot CPU.

use core::{
    cell::UnsafeCell,
    fmt,
    hint::spin_loop,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use ax_lazyinit::OnceLock;
pub use rdif_serial::SerialAddress;
#[doc(hidden)]
pub use someboot::console::deferred_boot_console_failure;
use someboot::console::{BootConsole, FirmwareConsole, write_bytes, write_record};
pub use someboot::console::{CONSOLE_IRQ_OVERRUN, CONSOLE_IRQ_RX_ERROR, CONSOLE_IRQ_RX_READY};

static ACCESS: ConsoleAccess = ConsoleAccess::new();
static CONSOLE: OnceLock<Console> = OnceLock::new();

enum Console {
    Firmware(FirmwareConsole),
    Registers(Hardware),
}

/// Installs the console inherited from the boot CPU.
///
/// # Safety
/// The boot CPU must call this once, with interrupts masked, before starting
/// any secondary CPU or exposing the platform console to concurrent users.
pub(crate) unsafe fn initialize() {
    // SAFETY: the caller owns the boot console until Console is published.
    // The callback always enters the shared access gate.
    unsafe {
        someboot::console::transfer_boot_console(
            |mut console| {
                CONSOLE.call_once(|| match console.take_firmware_console() {
                    Some(firmware) => Console::Firmware(firmware),
                    None => Console::Registers(Hardware {
                        locked: AtomicBool::new(false),
                        serial_address: console.serial_address(),
                        console: UnsafeCell::new(console),
                    }),
                });
            },
            print,
        );
    }
}

/// Writes raw bytes while the platform still owns the early console.
pub fn _write_bytes(bytes: &[u8]) -> usize {
    if let Some(written) = someboot::console::try_write_boot_bytes(bytes) {
        return written;
    }
    ACCESS
        .with_early_access(|| write_bytes(bytes, try_write))
        .unwrap_or(bytes.len())
}

fn print(args: fmt::Arguments<'_>) {
    ACCESS.with_early_access(|| {
        write_record(args, |text| {
            write_bytes(text.as_bytes(), try_write);
        });
    });
}

fn try_write(bytes: &[u8]) -> usize {
    match CONSOLE.get() {
        Some(Console::Firmware(console)) => console.write_bytes(bytes),
        Some(Console::Registers(console)) => console.with(|console| console.try_write(bytes)),
        None => bytes.len(),
    }
}

/// Polls one byte through the inherited platform console.
pub fn read_byte() -> Option<u8> {
    ACCESS
        .with_early_access(|| match CONSOLE.get()? {
            Console::Firmware(console) => console.read_byte(),
            Console::Registers(console) => console.with(BootConsole::read_byte),
        })
        .flatten()
}

/// Returns the physical register address inherited from the boot CPU.
pub fn early_serial_address() -> Option<SerialAddress> {
    registers()?.serial_address
}

/// Returns the early console interrupt number while the platform owns it.
pub fn irq_num() -> Option<usize> {
    ACCESS
        .with_early_access(|| registers()?.with(|console| console.irq_num()))
        .flatten()
}

/// Enables or disables input interrupts on the inherited console.
pub fn set_input_irq_enabled(enabled: bool) {
    ACCESS.with_early_access(|| {
        if let Some(console) = registers() {
            console.with(|console| console.set_input_irq_enabled(enabled));
        }
    });
}

/// Services one interrupt on the inherited console.
pub fn handle_irq() -> u32 {
    ACCESS
        .with_early_access(|| {
            registers().map_or(0, |console| console.with(BootConsole::handle_irq))
        })
        .unwrap_or(0)
}

fn registers() -> Option<&'static Hardware> {
    match CONSOLE.get()? {
        Console::Registers(console) => Some(console),
        Console::Firmware(_) => None,
    }
}

/// A requested console ownership transition was invalid.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ConsoleHandoffError {
    /// The transition is invalid from the current ownership state.
    #[error("invalid console ownership transition")]
    InvalidState,
}

/// Stops new accesses and waits for current accesses to finish.
pub fn begin_runtime_handoff() -> Result<(), ConsoleHandoffError> {
    ACCESS.begin()
}

/// Commits the handoff after the runtime driver takes ownership.
pub fn commit_runtime_handoff() -> Result<(), ConsoleHandoffError> {
    ACCESS.transition(ConsoleAccess::PREPARING, ConsoleAccess::RUNTIME)
}

/// Restores the platform console after a recoverable handoff failure.
pub fn rollback_runtime_handoff() -> Result<(), ConsoleHandoffError> {
    ACCESS.transition(ConsoleAccess::PREPARING, ConsoleAccess::EARLY)
}

/// Stops all platform accesses after an uncertain handoff failure.
pub fn fail_runtime_handoff_closed() {
    ACCESS.fail_closed();
}

struct ConsoleAccess(AtomicUsize);

impl ConsoleAccess {
    const MODE_SHIFT: u32 = usize::BITS - 2;
    const EARLY: usize = 0;
    const PREPARING: usize = 1 << Self::MODE_SHIFT;
    const RUNTIME: usize = 2 << Self::MODE_SHIFT;
    const FAILED_CLOSED: usize = 3 << Self::MODE_SHIFT;
    const MODE_MASK: usize = Self::FAILED_CLOSED;
    const COUNT_MASK: usize = !Self::MODE_MASK;

    const fn new() -> Self {
        Self(AtomicUsize::new(Self::EARLY))
    }

    fn with_early_access<R>(&self, operation: impl FnOnce() -> R) -> Option<R> {
        struct InFlight<'a>(&'a AtomicUsize);

        impl Drop for InFlight<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::Release);
            }
        }

        // Updating the count and checking ownership in one operation means a
        // handoff can never miss a user that already entered the console.
        self.0
            .try_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                (state & Self::MODE_MASK == Self::EARLY && state < Self::COUNT_MASK)
                    .then(|| state + 1)
            })
            .ok()?;
        let _in_flight = InFlight(&self.0);
        Some(operation())
    }

    fn begin(&self) -> Result<(), ConsoleHandoffError> {
        self.transition(Self::EARLY, Self::PREPARING)?;
        self.wait_for_idle();
        (self.0.load(Ordering::Acquire) & Self::MODE_MASK == Self::PREPARING)
            .then_some(())
            .ok_or(ConsoleHandoffError::InvalidState)
    }

    fn transition(&self, from: usize, to: usize) -> Result<(), ConsoleHandoffError> {
        self.0
            .try_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                let count = state & Self::COUNT_MASK;
                (state & Self::MODE_MASK == from && (from == Self::EARLY || count == 0))
                    .then_some(count | to)
            })
            .map(|_| ())
            .map_err(|_| ConsoleHandoffError::InvalidState)
    }

    fn fail_closed(&self) {
        self.0.fetch_or(Self::FAILED_CLOSED, Ordering::AcqRel);
        self.wait_for_idle();
    }

    fn wait_for_idle(&self) {
        while self.0.load(Ordering::Acquire) & Self::COUNT_MASK != 0 {
            #[cfg(test)]
            if let Some(entered) = tests::IDLE_WAIT.take() {
                let _ = entered.send(());
            }
            spin_loop();
        }
    }
}

struct Hardware {
    locked: AtomicBool,
    serial_address: Option<SerialAddress>,
    console: UnsafeCell<BootConsole>,
}

// SAFETY: the register state and its Rust borrow are accessible only while
// the lock is held. Only the boot CPU installs the inherited console.
unsafe impl Sync for Hardware {}

impl Hardware {
    fn with<R>(&self, operation: impl FnOnce(&mut BootConsole) -> R) -> R {
        struct Guard<'a> {
            locked: &'a AtomicBool,
            restore_irqs: bool,
        }

        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                self.locked.store(false, Ordering::Release);
                if self.restore_irqs {
                    ax_cpu::interrupt::enable_irqs();
                }
            }
        }

        // Console access starts before the runtime lock provider and CPU-local
        // state are installed. Use only hardware IRQ masking and the local lock.
        let restore_irqs = ax_cpu::interrupt::irqs_enabled();
        ax_cpu::interrupt::disable_irqs();
        while self
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            while self.locked.load(Ordering::Acquire) {
                spin_loop();
            }
        }
        let _guard = Guard {
            locked: &self.locked,
            restore_irqs,
        };
        // SAFETY: the guard serializes cross-CPU access; IRQ masking prevents
        // re-entry on this CPU while the slot is exclusively borrowed.
        operation(unsafe { &mut *self.console.get() })
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{Arc, mpsc},
        thread,
        time::Duration,
    };

    use super::*;

    std::thread_local! {
        pub(super) static IDLE_WAIT: std::cell::Cell<Option<mpsc::Sender<()>>> = const { std::cell::Cell::new(None) };
    }

    #[test]
    fn committed_handoff_stops_platform_access() {
        let access = ConsoleAccess::new();
        access.begin().unwrap();
        access
            .transition(ConsoleAccess::PREPARING, ConsoleAccess::RUNTIME)
            .unwrap();
        assert_eq!(access.with_early_access(|| 1), None);
    }

    #[test]
    fn preparing_waits_for_in_flight_access_and_blocks_new_access() {
        const WAIT: Duration = Duration::from_secs(2);
        let access = Arc::new(ConsoleAccess::new());
        let (finished_tx, finished_rx) = mpsc::channel();

        let (entered, waiting) = mpsc::channel();
        let (worker, preparing, finished_before_release, late_access, premature_commit) = access
            .with_early_access(|| {
                let handoff = Arc::clone(&access);
                let worker = thread::spawn(move || {
                    IDLE_WAIT.set(Some(entered));
                    let _ = finished_tx.send(handoff.begin());
                });
                let preparing = waiting.recv_timeout(WAIT).is_ok()
                    && access.0.load(Ordering::Acquire) & ConsoleAccess::MODE_MASK
                        == ConsoleAccess::PREPARING;
                (
                    worker,
                    preparing,
                    finished_rx.try_recv(),
                    access.with_early_access(|| 1),
                    access.transition(ConsoleAccess::PREPARING, ConsoleAccess::RUNTIME),
                )
            })
            .expect("the platform console must allow access before handoff");

        let finished = finished_rx.recv_timeout(WAIT);
        if finished.is_err() {
            // Release the test's spinning worker if the access count was leaked.
            access
                .0
                .fetch_and(ConsoleAccess::MODE_MASK, Ordering::Release);
        }
        worker.join().unwrap();

        assert!(
            preparing,
            "handoff must enter PREPARING before waiting for the current access"
        );
        assert!(matches!(
            finished_before_release,
            Err(mpsc::TryRecvError::Empty)
        ));
        assert_eq!(late_access, None);
        assert_eq!(premature_commit, Err(ConsoleHandoffError::InvalidState));
        assert_eq!(
            finished.expect("handoff must finish after the current access ends"),
            Ok(())
        );
    }

    #[test]
    fn recoverable_failure_restores_platform_access() {
        let access = ConsoleAccess::new();
        access.begin().unwrap();
        assert_eq!(access.with_early_access(|| 1), None);
        access
            .transition(ConsoleAccess::PREPARING, ConsoleAccess::EARLY)
            .unwrap();
        assert_eq!(access.with_early_access(|| 1), Some(1));
    }

    #[test]
    fn uncertain_failure_permanently_stops_platform_access() {
        let access = ConsoleAccess::new();
        access.begin().unwrap();
        access.fail_closed();
        assert_eq!(access.with_early_access(|| 1), None);
        assert_eq!(
            access.transition(ConsoleAccess::PREPARING, ConsoleAccess::EARLY),
            Err(ConsoleHandoffError::InvalidState)
        );
    }
}
