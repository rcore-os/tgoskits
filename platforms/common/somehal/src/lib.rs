//! Kernel-side platform HAL built on `someboot`.
//!
//! Provides CPU-local setup, boot resource ownership, interrupt-controller
//! management, timer integration, and power control for TGOSKits runtimes.

#![no_std]
#![cfg_attr(not(test), no_main)]
#![allow(unused_features)]
#![feature(used_with_arg)]

#[macro_use]
extern crate alloc;

#[macro_use]
extern crate log;

#[cfg(test)]
extern crate std;

mod boot_console;
pub mod boot_resources;
#[cfg(not(target_arch = "x86_64"))]
pub mod boot_timer;
pub mod cache;
pub(crate) mod common;
pub mod console;
pub mod cpu;
mod driver;
mod host_initramfs;
/// Interrupt-domain, controller, routing, and IPI management.
pub mod irq;
mod irq_routing;
/// Platform identification helpers.
pub mod platform;
/// Secondary CPU startup and platform power controls.
pub mod power;
#[cfg(any(test, target_arch = "riscv64"))]
mod riscv_aia;
#[cfg(any(test, target_arch = "riscv64"))]
mod riscv_plic;
/// Kernel callbacks and logical CPU binding used by the platform HAL.
pub mod setup;

cfg_select! {
    any(
        target_arch = "loongarch64",
        target_arch = "x86_64",
        target_arch = "aarch64",
    ) => {
        pub mod rtc;
    }
    _ => {
        pub mod rtc {
            /// Returns the current firmware wall-clock time as Unix epoch nanoseconds.
            pub fn epoch_time_nanos() -> Option<u64> {
                None
            }
        }
    }
}

pub use boot_console::{ConsoleDeviceIdError, ConsoleSelection, device_id as console_device_id};
pub use host_initramfs::{
    Initramfs, InitramfsReclaim, initramfs_range, reclaimed_initramfs, take_initramfs_range,
};
pub use page_table_generic::{PagingError, PagingResult};
pub use platform::platform_name;
pub use setup::KernelOp;
pub use someboot::{
    FirmwareScanout, InitramfsRange, boot_entropy, boot_resources::PhysicalRange, bootargs,
    draw_early_display, entry, fdt_addr, fdt_addr_phys, fdt_bytes, handoff::HandoffError, mem,
    retire_early_display, rsdp_addr_phys, smp, take_early_display,
};
/// Declares the callback that continues secondary CPU startup in the kernel.
///
/// ```no_run
/// #[somehal::secondary_entry]
/// fn secondary() -> ! {
///     loop {
///         core::hint::spin_loop();
///     }
/// }
/// const _: unsafe extern "C" fn(&somehal::smp::PerCpuMeta) = __somehal_secondary;
/// ```
///
/// A callback declared as diverging must not return.
///
/// ```compile_fail,E0069
/// #[somehal::secondary_entry]
/// fn secondary() -> ! {
///     return;
/// }
/// ```
pub use somehal_macros::somehal_secondary_entry as secondary_entry;

#[cfg(target_arch = "x86_64")]
pub use crate::arch::timer;
// The system-timer surface differs by where the timer lives: on x86_64 it is
// inside the local APIC and armed by the interrupt-controller driver in
// `arch::x86_64::timer`; other architectures arm it through someboot's
// `SystimerArch` capability.
#[cfg(not(target_arch = "x86_64"))]
pub use crate::boot_timer as timer;
use crate::common::PlatOp;

#[cfg(target_arch = "loongarch64")]
#[path = "arch/loongarch64/mod.rs"]
/// Architecture-specific platform implementation.
pub mod arch;

#[cfg(any(target_arch = "aarch64", test))]
#[path = "arch/aarch64/gic/lpi_domain.rs"]
mod lpi_domain;

#[cfg(target_arch = "aarch64")]
#[path = "arch/aarch64/mod.rs"]
/// Architecture-specific platform implementation.
pub mod arch;

#[cfg(target_arch = "x86_64")]
#[path = "arch/x86_64/mod.rs"]
/// Architecture-specific platform implementation.
pub mod arch;

#[cfg(target_arch = "riscv64")]
#[path = "arch/riscv64/mod.rs"]
/// Architecture-specific platform implementation.
pub mod arch;

/// Installs the kernel operation callbacks used by the platform HAL.
///
/// Call this once during early kernel initialization before CPU-local or MMIO
/// operations rely on platform services.
pub fn init(kernel: &'static dyn KernelOp) {
    setup::set_kernel_op(kernel);
}

/// Installs primary platform state on the final stack supplied by someboot.
///
/// # Safety
/// Call exactly once on the primary CPU with IRQs masked and before other
/// contexts can use the reserved boot resources.
#[doc(hidden)]
pub unsafe fn initialize_primary_runtime() {
    use core::{num::NonZeroU32, ptr::NonNull};

    #[cfg(any(
        target_arch = "aarch64",
        target_arch = "loongarch64",
        target_arch = "x86_64"
    ))]
    if let Some(table) = someboot::firmware_system_table() {
        // SAFETY: someboot retained the firmware table and entered on the
        // final kernel mapping. No Runtime Services caller has started yet.
        unsafe { uefi::table::set_system_table(table.cast().as_ptr()) };
    }

    let reserved = smp::reserved_percpu_layout().expect("someboot must reserve CPU areas");
    let region = ax_percpu::PerCpuRegion::new(
        NonNull::new(reserved.runtime_base as *mut u8).expect("CPU area base must be nonzero"),
        reserved.area_stride,
        NonZeroU32::new(reserved.area_count).expect("the primary CPU requires an area"),
    );
    // SAFETY: someboot reserved the mapped, exclusive areas on the boot CPU.
    // Publish metadata only once their typed contents have been constructed.
    unsafe {
        ax_percpu::initialize_layout(region).expect("failed to initialize CPU areas");
        console::initialize();
        someboot::initialize_primary_runtime();
    }
    #[cfg(target_arch = "x86_64")]
    timer::initialize_counter();
}

/// Receives boot resources after the platform binds the primary CPU.
///
/// # Safety
/// Call once on the bound primary CPU with IRQs masked, before boot memory
/// takeover or any concurrent consumer of the resources.
pub unsafe fn initialize_boot_resources() {
    // SAFETY: CPU-local state is installed for lockdep, and no other context
    // can access the arena or the archive during this transfer.
    unsafe {
        boot_resources::initialize();
        host_initramfs::initialize();
    }
}

static POST_PAGING: ax_lazyinit::OnceLock<bool> = ax_lazyinit::OnceLock::new();

/// Publishes secondary startup metadata after the bound primary installs its page table.
///
/// The stored value is the boot root's retirement, so the wake gate and that
/// fact are published by the same one-time step.
///
/// # Panics
/// Panics if `KernelOp::current_cpu_idx()` does not report logical CPU zero
/// or if local IRQs are enabled.
pub fn post_paging() {
    assert_eq!(
        setup::kernel().current_cpu_idx(),
        Some(0),
        "primary CPU must finalize platform paging"
    );
    assert!(
        !ax_cpu::interrupt::irqs_enabled(),
        "finalizing platform paging requires masked IRQs"
    );
    POST_PAGING.call_once(|| {
        // SAFETY: only the primary may enter, with IRQs masked. The wake path
        // requires this OnceLock to have published the completed metadata.
        let boot_root_retired = unsafe { someboot::post_allocator() };
        driver::rdrive_setup();
        boot_root_retired
    });
}

/// Reports whether the boot CPU retired the initial wide boot page table as the
/// root for later CPU startup.
///
/// `false` before [`post_paging`] completes and on every boot without the fact,
/// including a build whose final root is the boot root. The value proves that no
/// later CPU startup loads the wide boot root; it does not claim any TLB
/// invalidation for CPUs that already run.
pub fn initial_wb_root_retired() -> bool {
    POST_PAGING.get().copied().unwrap_or(false)
}

#[unsafe(no_mangle)]
/// Default secondary-CPU entry that parks the CPU indefinitely.
///
/// This fallback is used when the kernel does not install a custom
/// `#[somehal::secondary_entry]` callback.
pub extern "C" fn __somehal_secondary_default(_meta: &smp::PerCpuMeta) {
    loop {
        core::hint::spin_loop();
    }
}

#[someboot::secondary_entry]
fn secondary_entry() {
    #[cfg(target_arch = "x86_64")]
    timer::validate_counter();
    power::synchronize_secondary_boot(meta.cpu_idx);
    let cpu_index =
        setup::cpu_index(meta.cpu_idx).expect("someboot must publish the secondary CPU-local area");
    setup::kernel()
        .bind_current_cpu(cpu_index)
        .unwrap_or_else(|error| {
            panic!(
                "the platform must bind CPU-local state before secondary HAL initialization: \
                 {error}"
            )
        });

    // AArch64 installs the final kernel root in someboot before this shared
    // entry: the minimal transition root must not outlive the low-PC window.
    #[cfg(not(target_arch = "aarch64"))]
    someboot::set_kernel_page_table_paddr(meta.primary_table_paddr);
    arch::Plat::secondary_init();
    irq::init_secondary_boot_irqs(meta.cpu_idx).unwrap_or_else(|error| {
        panic!(
            "secondary CPU {} failed to initialize boot IRQs: {error:?}",
            meta.cpu_idx
        )
    });

    unsafe extern "C" {
        fn __somehal_secondary(meta: &crate::smp::PerCpuMeta);
    }
    // SAFETY: this CPU was released, bound its CPU-local area and installed
    // its runtime page table and boot IRQs while local IRQs remained masked.
    unsafe { __somehal_secondary(meta) };
}

#[cfg(test)]
mod host_sync;

#[cfg(test)]
mod host_link_symbols {
    // somehal host tests never execute the someboot entry path. These symbols
    // only satisfy linker-script references retained through the platform API.
    #[unsafe(no_mangle)]
    static STACK_SIZE: usize = 0;
    #[unsafe(no_mangle)]
    static PAGE_SIZE: usize = 0;
    #[unsafe(no_mangle)]
    static __PERCPU_TEMPLATE_ALIGN_START: usize = 0;
    #[unsafe(no_mangle)]
    static __PERCPU_TEMPLATE_ALIGN_END: usize = 0;
}
