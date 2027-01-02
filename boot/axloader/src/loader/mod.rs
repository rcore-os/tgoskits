mod cache;
pub mod console;
pub mod elf_loader;
mod execution;

cfg_select! {
    target_arch = "riscv64" => {
        mod esp;
        use esp::run;
    }
    _ => {
        mod boot_server;
        mod direct;
        mod http_boot;
        mod network;
        mod serial;
        mod smbios;
        use http_boot::run;
    }
}

use core::time::Duration;

use uefi::{Status, boot, prelude::*};

use crate::logln;

const WATCHDOG_APPLICATION_CODE: u64 = 0x0001_0000;

#[entry]
fn efi_main() -> Status {
    uefi::helpers::init().expect("failed to initialize UEFI helpers");
    if let Err(error) = boot::set_watchdog_timer(0, WATCHDOG_APPLICATION_CODE, None) {
        let status = error.status();
        logln!("loader_watchdog_disable_failed: {status:?}");
        return status;
    }
    run()
}

fn reset_failed_handoff(status: usize) -> ! {
    reset_firmware(Status(status));
}

fn reset_firmware(status: Status) -> ! {
    uefi::runtime::reset(uefi::runtime::ResetType::COLD, status, None);
    // A failed reset must not resume a handoff or free pending firmware tokens.
    // Boot Services may already be unavailable, so do not stall through them.
    loop {
        core::hint::spin_loop();
    }
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    logln!("panic: {info}");
    loop {
        boot::stall(Duration::from_secs(1));
    }
}
