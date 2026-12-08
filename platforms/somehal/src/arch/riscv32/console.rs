//! Firmware-initialized UART and optional boot-panel snapshot.

unsafe extern "C" {
    fn uart_tx_one_char(byte: u8) -> i32;
}

#[cfg(boot_lcd)]
mod panel {
    use core::{
        fmt::Write,
        sync::atomic::{AtomicBool, Ordering},
    };

    use esp32s31_peripherals::lcd::{BootDisplay, PanelTiming};
    use spin::Mutex;

    include!(concat!(env!("OUT_DIR"), "/panel.rs"));
    static TAKEN: AtomicBool = AtomicBool::new(false);
    static mut STORAGE: Display = Display::new();
    static WRITER: Mutex<Option<&'static mut Display>> = Mutex::new(None);

    pub(super) unsafe fn init() {
        if !TAKEN.swap(true, Ordering::Relaxed) {
            let storage = &raw mut STORAGE;
            // SAFETY: Only the successful claimant obtains this exclusive
            // reference. It moves from WRITER to the DMA engine exactly once.
            *WRITER.lock() = Some(unsafe { &mut *storage });
        }
    }

    pub(super) fn write(bytes: &[u8]) {
        if let Some(mut slot) = WRITER.try_lock()
            && let Some(display) = slot.as_mut()
            && let Ok(text) = core::str::from_utf8(bytes)
        {
            let _ = display.write_str(text);
        }
    }

    pub(super) fn finish() {
        let display = WRITER.try_lock().and_then(|mut slot| slot.take());
        if let Some(display) = display {
            // SAFETY: init reserves the LCD, native pads, SRAM APM and TX0 for
            // this image. No writer can access the storage after take().
            match unsafe { display.show(&super::super::SOC, &PANEL) } {
                Ok(()) => super::write_bytes(b"LCD scanout: 3 DMA frames with VSYNC\r\n"),
                Err(reason) => super::write_bytes(reason.as_bytes()),
            }
        }
    }
}

/// Claims the boot display before the first runtime record.
///
/// # Safety
/// The boot owner must permanently reserve the configured LCD resources.
pub unsafe fn init() {
    #[cfg(boot_lcd)]
    // SAFETY: The caller owns the resources named by the static board configuration.
    unsafe {
        panel::init()
    };
}

pub fn write_bytes(bytes: &[u8]) {
    #[cfg(boot_lcd)]
    panel::write(bytes);
    for &byte in bytes {
        // SAFETY: The second-stage firmware initialized this ROM UART.
        unsafe {
            uart_tx_one_char(byte);
        }
    }
}

pub fn finish() {
    #[cfg(boot_lcd)]
    panel::finish();
}
