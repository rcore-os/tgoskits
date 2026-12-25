//! Explicit application-owned text consoles. No stdin or logger redirection.
use alloc::{collections::VecDeque, sync::Arc, vec::Vec};
use core::{
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::Duration,
};

use ax_boot_splash::{Extent, FourCc, Pixels, Scanout};
use ax_graphics::{ConsoleLease, DisplayError};
use ax_input::{ErasedInputDevice, InputDevice};
use ax_sync::Mutex;
use ax_terminal::{Font, Terminal};
pub use ax_terminal::{Key, Keyboard};

use crate::irq::FixedIrqWorkerSignal;

static FONT: ax_lazyinit::OnceLock<Font> = ax_lazyinit::OnceLock::new();

pub(crate) fn load_font(archive: Option<&ax_hal::boot::Initramfs>) {
    if let Some(font) = archive
        .and_then(|a| ax_boot_splash::BootAssets::open(a.bytes()))
        .and_then(|a| a.font())
        .and_then(Font::parse)
    {
        FONT.call_once(|| font);
    }
}

/// Text screens sharing one private scanout. Indices are zero-based.
pub struct Seat {
    screens: Vec<Mutex<Terminal>>,
    active: AtomicUsize,
    visible: AtomicBool,
    changed: FixedIrqWorkerSignal,
    dimensions: (usize, usize),
    stopped: AtomicBool,
}

impl Seat {
    /// Start a dedicated painter. Call only after the splash writer exits.
    pub fn start(count: usize) -> Result<Arc<Self>, DisplayError> {
        if !(1..=6).contains(&count) {
            return Err(DisplayError::InvalidState);
        }
        let lease = ConsoleLease::acquire()?;
        let info = lease.info();
        let (w, h) = ax_terminal::cell_size(FONT.get());
        let dimensions = (info.width as usize / w, info.height as usize / h);
        let screens = (0..count)
            .map(|_| Terminal::new(dimensions.0, dimensions.1).map(Mutex::new))
            .collect::<Option<Vec<_>>>()
            .ok_or(DisplayError::InvalidState)?;
        let seat = Arc::new(Self {
            screens,
            active: AtomicUsize::new(0),
            visible: AtomicBool::new(false),
            changed: FixedIrqWorkerSignal::new(),
            dimensions,
            stopped: AtomicBool::new(false),
        });
        let worker = seat.clone();
        crate::thread::builder("text-console".into())
            .spawn(move || worker.run(lease))
            .map_err(|_| DisplayError::NotReady)?;
        Ok(seat)
    }

    pub fn dimensions(&self) -> (usize, usize) {
        self.dimensions
    }

    pub fn write(&self, index: usize, bytes: &[u8]) {
        if let Some(term) = self.screens.get(index) {
            term.lock().write(bytes);
            if index == self.active() {
                self.changed.notify();
            }
        }
    }

    pub fn active(&self) -> usize {
        self.active.load(Ordering::Acquire)
    }
    pub fn visible(&self) -> bool {
        self.visible.load(Ordering::Acquire) && ConsoleLease::visible()
    }

    /// Select a screen and request a fresh primary-plane commit.
    pub fn select(&self, index: usize) {
        if index < self.screens.len() {
            self.active.store(index, Ordering::Release);
            self.restore();
        }
    }

    /// Asynchronous restore for DRM master release or application handback.
    pub fn restore(&self) {
        ax_graphics::request_console();
        self.changed.notify();
    }

    /// Release the worker and its image after any outstanding commit.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        self.changed.notify();
    }

    fn run(&self, mut lease: ConsoleLease) {
        let info = lease.info();
        let Some(layout) = Scanout::new(
            Extent {
                width: info.width,
                height: info.height,
            },
            info.stride,
            FourCc::XRGB8888,
            info.fb_size,
        ) else {
            return;
        };
        let mut last = None;
        while !self.stopped.load(Ordering::Acquire) {
            let index = self.active();
            let restore = lease.needs_restore() || last != Some(index);
            let mut screen = self.screens[index].lock();
            if restore {
                screen.invalidate()
            }
            let rows = screen.take_damage();
            if let Some(rows) = rows {
                let result = lease.paint(move |pixels| {
                    let mut target = Pixels::new(layout, |offset, bytes| {
                        if let Ok(pixel) = bytes.try_into() {
                            pixels.write(offset, pixel)
                        }
                    });
                    let Ok(()) = ax_terminal::draw(&screen, rows, FONT.get(), &mut target);
                });
                if let Err(e) = result {
                    warn!("Text console update failed: {e}");
                    break;
                }
                last = Some(index);
            } else {
                drop(screen)
            }
            self.visible.store(true, Ordering::Release);
            if self
                .changed
                .wait_timeout(Duration::from_millis(30))
                .is_err()
            {
                break;
            }
        }
        self.visible.store(false, Ordering::Release);
    }
}

/// Optional single-application input path. Multi-user systems feed their
/// existing evdev reader into Keyboard instead of taking devices here.
pub struct LocalConsole {
    seat: Arc<Seat>,
    input: Mutex<Input>,
}

struct Input {
    devices: Vec<(ErasedInputDevice, Keyboard)>,
    pending: VecDeque<u8>,
}

impl LocalConsole {
    /// Claim local input once. A missing display leaves input untouched.
    pub fn open() -> Result<Self, DisplayError> {
        let seat = Seat::start(1)?;
        let devices: Vec<_> = ax_input::take_inputs()
            .into_iter()
            .map(|device| (device, Keyboard::default()))
            .collect();
        if devices.is_empty() {
            seat.stop();
            return Err(DisplayError::NotAvailable);
        }
        Ok(Self {
            seat,
            input: Mutex::new(Input {
                devices,
                pending: VecDeque::new(),
            }),
        })
    }
    pub fn write(&self, bytes: &[u8]) {
        self.seat.write(0, bytes)
    }
    pub fn read(&self) -> Option<u8> {
        let mut input = self.input.lock();
        let Input { devices, pending } = &mut *input;
        if let Some(b) = pending.pop_front() {
            return Some(b);
        }
        for (device, keyboard) in devices {
            device.handle_irq();
            for _ in 0..64 {
                let Ok(ev) = device.read_event() else { break };
                if ev.event_type != 1 {
                    continue;
                }
                let key = keyboard.event(ev.code, ev.value);
                if !self.seat.visible() {
                    continue;
                }
                match key {
                    Some(Key::Byte(b)) => return Some(b),
                    Some(Key::Sequence(s)) => {
                        pending.extend(s);
                        return pending.pop_front();
                    }
                    _ => {}
                }
            }
        }
        None
    }
    pub fn restore(&self) {
        self.seat.restore()
    }
}

impl Drop for LocalConsole {
    fn drop(&mut self) {
        self.seat.stop()
    }
}
