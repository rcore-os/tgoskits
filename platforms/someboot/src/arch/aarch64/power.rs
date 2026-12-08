use core::arch::asm;

use aarch64_cpu::asm::wfi;
use smccc::{Hvc, Smc, psci};

use crate::boot_cell::BootCell;

#[derive(Debug, Clone, Copy)]
enum Method {
    Smc,
    Hvc,
}
static METHOD: BootCell<Option<Method>> = BootCell::new(None);

/// Captures the firmware conduit while the primary owns boot data.
pub(crate) fn prepare() {
    let method = crate::fdt::fdt_base().and_then(|fdt| {
        fdt.all_nodes()
            .find(|node| {
                node.compatibles()
                    .any(|name| matches!(name, "arm,psci-1.0" | "arm,psci-0.2" | "arm,psci"))
            })?
            .find_property("method")?
            .as_str()
    });
    let method = match method {
        Some("smc") => Some(Method::Smc),
        Some("hvc") => Some(Method::Hvc),
        _ => None,
    };
    // Shutdown from a boot exception also reads METHOD. Mask local
    // interrupts, SError and debug events during the write.
    let daif: u64;
    // SAFETY: this runs on the primary at the kernel exception level with
    // valid image memory. The mask excludes reentrant readers during the
    // write, and no secondary can run until after publication.
    unsafe {
        asm!(
            "mrs {previous}, daif",
            "msr daifset, #0xf",
            previous = out(reg) daif,
            options(nostack, preserves_flags),
        );
        METHOD.update(|saved| *saved = method);
        asm!("msr daif, {previous}", previous = in(reg) daif, options(nostack, preserves_flags));
    }
}

// Shutdown the system
pub fn shutdown() -> ! {
    let Some(method) = *METHOD else {
        loop {
            wfi();
        }
    };

    if let Err(e) = match method {
        Method::Smc => psci::system_off::<Smc>(),
        Method::Hvc => psci::system_off::<Hvc>(),
    } {
        println!("Failed to shutdown: {e}");
    }
    loop {
        wfi();
    }
}

// Reset the system through PSCI.
pub fn reset() -> ! {
    let Some(method) = *METHOD else {
        loop {
            wfi();
        }
    };

    if let Err(e) = match method {
        Method::Smc => psci::system_reset::<Smc>(),
        Method::Hvc => psci::system_reset::<Hvc>(),
    } {
        println!("Failed to reset: {e}");
    }
    loop {
        wfi();
    }
}

pub(crate) fn cpu_on(
    cpu_id: u64,
    entry: u64,
    stack_top: u64,
) -> Result<(), smccc::psci::error::Error> {
    let method = (*METHOD).ok_or(smccc::psci::error::Error::NotSupported)?;
    match method {
        Method::Smc => psci::cpu_on::<Smc>(cpu_id, entry, stack_top)?,
        Method::Hvc => psci::cpu_on::<Hvc>(cpu_id, entry, stack_top)?,
    };
    Ok(())
}
