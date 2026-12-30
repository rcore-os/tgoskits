#![no_std]
#![no_main]

extern crate ax_std as std;

use core::num::NonZeroUsize;

use ax_alloc::{PageRequest, UsageKind};
use someboot::{
    boot_resources::{PAGE_SIZE, PhysicalRange},
    kexec::{self, KexecBootInfo},
};

fn prepare_next_handoff() {
    // Hold one contiguous allocation for the window, trampoline and image page.
    let request = PageRequest::contiguous(
        NonZeroUsize::new(kexec::WINDOW_SIZE / PAGE_SIZE as usize + 2).unwrap(),
        UsageKind::Global,
    )
    .with_physical_alignment(kexec::WINDOW_ALIGN);
    let pages = ax_alloc::global_allocator()
        .allocate_pages(request)
        .unwrap();
    let start = pages
        .contiguous_segment()
        .unwrap()
        .physical_start
        .as_usize() as u64;
    let window = PhysicalRange::new(start, kexec::WINDOW_SIZE as u64);
    let trampoline = PhysicalRange::new(window.end().unwrap(), PAGE_SIZE);
    let mut next = KexecBootInfo::empty();
    next.image = PhysicalRange::new(trampoline.end().unwrap(), PAGE_SIZE);
    next.fdt = kexec::current_fdt_range().unwrap();
    next.prepare_memory_map(window, trampoline, None).unwrap();
}

#[unsafe(no_mangle)]
fn main() {
    let record = kexec::record().expect("expected a hot entry");
    assert_eq!(record.cmdline().unwrap(), "warm=arceos");
    let ranges = record.reclaim_ranges();
    assert!(!ranges.is_empty());
    let pc = ax_plat::mem::virt_to_phys((main as *const () as usize).into());
    assert!(
        record
            .image
            .contains(PhysicalRange::new(pc.as_usize() as u64, 1))
    );
    let args = ax_plat::boot::bootargs().unwrap();
    assert_eq!(args, "warm=arceos");
    prepare_next_handoff();
    std::println!("WARM_TARGET_OK ranges={}", ranges.len());
    std::println!("HOST_CMDLINE: {args}");
    std::println!("Hello, world!");
    std::process::exit(0);
}

// The receiver needs a high-half image even on RISC-V. Bind the platform
// directly so its uspace layout is independent of the loader's TLS profile.
axplat_dyn::default_platform!(Machine);

#[axplat_dyn::primary_cpu]
fn start(boot: arceos::PrimaryBoot) -> ! {
    arceos::Kernel::<Machine>::new(boot).run(main)
}

#[axplat_dyn::secondary_cpu]
fn start_secondary(boot: arceos::SecondaryBoot) -> ! {
    arceos::Kernel::<Machine>::start_secondary(boot)
}
