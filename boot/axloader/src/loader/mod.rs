mod arch;
mod boot_server;
pub mod console;
pub mod elf_loader;
mod esp;
mod execution;
#[cfg(target_arch = "riscv64")]
mod fdt;
mod http;
mod identity;
mod serial;
mod smbios;
mod snp;

use core::time::Duration;

use uefi::{Status, boot, prelude::*};

use crate::logln;

const WATCHDOG_APPLICATION_CODE: u64 = 0x0001_0000;

#[entry]
fn efi_main() -> Status {
    if let Err(error) = uefi::helpers::init() {
        return error.status();
    }
    if let Err(error) = boot::set_watchdog_timer(0, WATCHDOG_APPLICATION_CODE, None) {
        let status = error.status();
        logln!("loader_watchdog_disable_failed: {status:?}");
        return status;
    }
    // A verified A/B slot always serves HTTP, even on a reused ESP.
    let ota = match axloader::ota::OtaController::open() {
        Ok(ota) => ota,
        Err(error) => {
            logln!("loader_ota_open_failed: {:?}", error.status());
            return error.status();
        }
    };
    if ota.is_none() {
        match esp::read_kernel() {
            Ok(Some(bytes)) => return esp::run(bytes),
            Ok(None) => {}
            Err(error) => {
                logln!("kernel_read_failed: {error:?}");
                return error.status();
            }
        }
    }
    snp::run(ota)
}

fn reset_failed_handoff(status: usize) -> ! {
    uefi::runtime::reset(uefi::runtime::ResetType::COLD, Status(status), None);
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    logln!("panic: {info}");
    loop {
        boot::stall(Duration::from_secs(1));
    }
}
