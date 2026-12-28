#![no_std]
#![no_main]

use core::ptr;

use ax_std::println;
use uefi_raw::{Status, table::system::SystemTable, time::Time};

fn check_runtime_services() {
    const SV39_HIGH_START: usize = 0xffff_ffc0_0000_0000;

    let table = someboot::firmware_system_table()
        .expect("EFI runtime table missing")
        .cast::<SystemTable>();
    assert!(table.as_ptr().addr() >= SV39_HIGH_START);
    // SAFETY: someboot publishes the retained EFI table after converting
    // runtime addresses. The application's kernel mappings are now active.
    let runtime = unsafe { table.as_ref() }.runtime_services;
    assert!(runtime.addr() >= SV39_HIGH_START);
    // SAFETY: the converted table is backed by EFI Runtime Services memory.
    let get_time = unsafe { &*runtime }.get_time;
    assert!(get_time as usize >= SV39_HIGH_START);

    let mut time = Time::default();
    // SAFETY: this read-only call runs on the sole boot CPU with an initialized
    // EFI structure. The optional capabilities output may be null.
    let status = unsafe { get_time(&mut time, ptr::null_mut()) };
    assert_eq!(status, Status::SUCCESS, "EFI GetTime failed");
    assert!((1900..=9999).contains(&time.year));
    assert!((1..=12).contains(&time.month));
    assert!((1..=31).contains(&time.day));
    println!("UEFI_RUNTIME_SERVICES_PASSED");
    ax_std::process::exit(0);
}

axplat_dyn::default_platform!(Machine);

#[axplat_dyn::primary_cpu]
fn start(boot: arceos::PrimaryBoot) -> ! {
    arceos::Kernel::<Machine>::new(boot).run(check_runtime_services)
}

#[axplat_dyn::secondary_cpu]
fn start_secondary(boot: arceos::platform::boot::SecondaryBoot) -> ! {
    arceos::Kernel::<Machine>::start_secondary(boot)
}
