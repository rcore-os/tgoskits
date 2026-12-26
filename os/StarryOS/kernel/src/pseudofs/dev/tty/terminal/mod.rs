//! Terminal module.

use alloc::sync::Arc;
use core::sync::atomic::AtomicU32;

use ax_sync::Mutex;
use bytemuck::AnyBitPattern;

use crate::sync::RawSpinLock;

pub mod job;
#[cfg(all(test, axtest))]
mod job_axtest;
pub mod ldisc;
pub mod packet;
pub mod termios;

#[repr(C)]
#[derive(Debug, Copy, Clone, AnyBitPattern, bytemuck::NoUninit)]
pub struct WindowSize {
    pub ws_row: u16,
    pub ws_col: u16,
    pub ws_xpixel: u16,
    pub ws_ypixel: u16,
}

pub struct Terminal {
    pub job_control: job::JobControl,
    pub window_size: RawSpinLock<WindowSize>,
    pub termios: RawSpinLock<Arc<termios::Termios2>>,
    /// Serializes termios transactions with readers' sample-and-copy critical
    /// sections. The pty master and slave share the same `termios`, so this
    /// lock also covers a setter issued on either end.
    pub termios_serial: crate::sync::Mutex<()>,
    pub(super) termios_update: Mutex<()>,
    pub pty_number: AtomicU32,
}
impl Default for Terminal {
    fn default() -> Self {
        Self::new(termios::Termios2::default())
    }
}

impl Terminal {
    pub(super) fn new(termios: termios::Termios2) -> Self {
        Self {
            job_control: job::JobControl::new(),
            window_size: RawSpinLock::new(WindowSize {
                // 24x80 is the standard VT100 fallback that applications
                // expect when TIOCGWINSZ reports a "default" terminal.
                ws_row: 24,
                ws_col: 80,
                ws_xpixel: 0,
                ws_ypixel: 0,
            }),
            termios: RawSpinLock::new(Arc::new(termios)),
            termios_serial: crate::sync::Mutex::new(()),
            termios_update: Mutex::new(()),
            pty_number: AtomicU32::new(0),
        }
    }

    pub fn load_termios(&self) -> Arc<termios::Termios2> {
        self.termios.lock_irqsave().clone()
    }
}
