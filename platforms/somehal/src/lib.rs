#![no_std]
#![cfg_attr(not(test), no_main)]
#![allow(unused_features)]
#![feature(used_with_arg)]

core::cfg_select! {
    target_arch = "riscv32" => {
        #[cfg(feature = "esp-idf")]
        #[path = "arch/riscv32/mod.rs"]
        pub mod arch;
        #[cfg(feature = "esp-idf")]
        pub use arch::{console, post_paging, timer};
    }
    _ => {
        #[macro_use]
        extern crate alloc;

        #[macro_use]
        extern crate log;

        #[cfg(test)]
        extern crate std;

        mod boot_console;
        #[cfg(not(target_arch = "x86_64"))]
        pub mod boot_timer;
        pub mod cache;
        pub(crate) mod common;
        pub mod cpu;
        mod driver;
        pub mod irq;
        mod irq_routing;
        pub mod platform;
        pub mod rtc;
        pub mod setup;

        pub use boot_console::{ConsoleDeviceIdError, device_id as console_device_id};
        pub use page_table_generic::{PagingError, PagingResult};
        pub use platform::platform_name;
        pub use setup::KernelOp;
        pub use someboot::{
            Initramfs, InitramfsRange, InitramfsReclaim, boot_entropy,
            boot_resources::PhysicalRange,
            bootargs, console, entry, fdt_addr, fdt_addr_phys,
            handoff::{ExecutionSnapshot, HandoffError},
            initramfs_range, mem, power, rsdp_addr_phys, smp, take_initramfs_range,
        };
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
        pub mod arch;

        #[cfg(target_arch = "aarch64")]
        #[path = "arch/aarch64/mod.rs"]
        pub mod arch;

        #[cfg(target_arch = "x86_64")]
        #[path = "arch/x86_64/mod.rs"]
        pub mod arch;

        #[cfg(target_arch = "riscv64")]
        #[path = "arch/riscv64/mod.rs"]
        pub mod arch;

        pub fn init(kernel: &'static dyn KernelOp) {
            setup::set_kernel_op(kernel);
        }

        pub fn post_paging() {
            someboot::post_allocator();
            // note: irq controller should be initialized when probe.
            driver::rdrive_setup();
        }

        #[unsafe(no_mangle)]
        pub fn __somehal_secondary_default() -> ! {
            loop {
                core::hint::spin_loop();
            }
        }

        #[someboot::secondary_entry]
        fn secondary_entry() -> ! {
            let cpu_index = setup::cpu_index(meta.cpu_idx)
                .expect("someboot must publish the secondary CPU-local area");
            setup::kernel()
                .bind_current_cpu(cpu_index)
                .unwrap_or_else(|error| {
                    panic!(
                        "the platform must bind CPU-local state before secondary HAL \
                         initialization: {error}"
                    )
                });

            someboot::set_kernel_page_table_paddr(meta.primary_table_paddr);
            arch::Plat::secondary_init();
            irq::init_secondary_boot_irqs(meta.cpu_idx);

            unsafe extern "Rust" {
                fn __somehal_secondary(meta: &crate::smp::PerCpuMeta);
            }
            unsafe { __somehal_secondary(meta) };
        }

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
    }
}
