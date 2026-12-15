//! Publishes the firmware console to the boot CPU until EFI exit.

use efi_boot::FirmwareBootContext;

use crate::boot_cell::BootCell;

struct UefiPrinter {
    output: BootCell<usize>,
}

static UEFI_PRINTER: UefiPrinter = UefiPrinter {
    output: BootCell::new(0),
};

/// # Safety
/// The boot CPU must retire this output before dropping the context or attempting
/// ExitBootServices.
pub(crate) unsafe fn setup_console(boot: &FirmwareBootContext) {
    // SAFETY: before publishing the endpoint, the EFI entry exclusively owns
    // the live firmware table and console state on this CPU.
    unsafe {
        UEFI_PRINTER
            .output
            .update(|slot| *slot = boot.console_output() as usize);
        crate::console::set_efi_output(Some(&UEFI_PRINTER));
    }
    println!("UEFI console ok.");
}

pub(crate) fn retire_firmware_output() {
    // SAFETY: the context's boot CPU exclusively owns the console. Reentrant
    // output can no longer reach the pointer after the endpoint is removed.
    unsafe {
        crate::console::set_efi_output(None);
        UEFI_PRINTER.output.update(|slot| *slot = 0);
    }
}

impl crate::console::Con for UefiPrinter {
    fn write_bytes(&self, bytes: &[u8]) -> usize {
        if let Ok(text) = core::str::from_utf8(bytes) {
            self.write_str(text);
        }
        bytes.len()
    }

    fn write_str(&self, s: &str) {
        // SAFETY: the boot console guard excludes reentrant accesses and
        // retires this endpoint before the context exits Boot Services.
        unsafe { efi_boot::console::write(*self.output as *mut _, s) };
    }
}
