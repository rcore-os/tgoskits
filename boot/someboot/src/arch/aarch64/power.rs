use core::{arch::asm, mem::offset_of};

use aarch64_cpu::asm::wfi;
use acpi::sdt::{
    Signature,
    fadt::{ArmBootArchFlags, Fadt},
};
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
    let method = match crate::fdt::fdt_base() {
        Some(fdt) => fdt_method(fdt),
        None => acpi_method(),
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

fn fdt_method(fdt: fdt_raw::Fdt<'_>) -> Option<Method> {
    let method = fdt
        .all_nodes()
        .find(|node| {
            node.compatibles()
                .any(|name| matches!(name, "arm,psci-1.0" | "arm,psci-0.2" | "arm,psci"))
        })?
        .find_property("method")?
        .as_str();
    match method {
        Some("smc") => Some(Method::Smc),
        Some("hvc") => Some(Method::Hvc),
        _ => None,
    }
}

fn acpi_method() -> Option<Method> {
    let tables = crate::acpi::tables().ok()?;
    let (address, header) = tables
        .table_headers()
        .find(|(_, header)| header.signature == Signature::FADT)?;
    let flags_offset = offset_of!(Fadt, arm_boot_arch);
    let flags_end = flags_offset + size_of::<ArmBootArchFlags>();
    if header.revision() < 5 || (header.length() as usize) < flags_end {
        return None;
    }
    address.checked_add(flags_end)?;
    let flags = crate::mem::phys_to_virt(address + flags_offset).cast::<ArmBootArchFlags>();
    // SAFETY: the retained firmware FADT covers the complete flags field.
    // Read only that field because older FADTs can end before the latest layout.
    let flags = unsafe { flags.read_unaligned() };
    flags.implements_psci().then(|| {
        if flags.use_hvc_as_psci_conduit() {
            Method::Hvc
        } else {
            Method::Smc
        }
    })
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

/// Requests PSCI `CPU_OFF` for the calling secondary CPU.
///
/// # Safety
/// Local interrupts must be masked on the calling CPU and runtime participation
/// must have ended; on success, firmware takes ownership of this CPU and this
/// function never returns.
pub(crate) unsafe fn cpu_off() -> smccc::psci::error::Error {
    let Some(method) = *METHOD else {
        return smccc::psci::error::Error::NotSupported;
    };
    let result = match method {
        Method::Smc => psci::cpu_off::<Smc>(),
        Method::Hvc => psci::cpu_off::<Hvc>(),
    };
    match result {
        Err(error) => error,
        // PSCI CPU_OFF must never return on success; returning SUCCESS
        // indicates a non-compliant firmware response.
        Ok(()) => smccc::psci::error::Error::InternalFailure,
    }
}

pub(crate) fn affinity_info(cpu_id: u64) -> Result<psci::AffinityState, smccc::psci::error::Error> {
    let method = (*METHOD).ok_or(smccc::psci::error::Error::NotSupported)?;
    match method {
        Method::Smc => psci::affinity_info::<Smc>(cpu_id, psci::LowestAffinityLevel::All),
        Method::Hvc => psci::affinity_info::<Hvc>(cpu_id, psci::LowestAffinityLevel::All),
    }
}
