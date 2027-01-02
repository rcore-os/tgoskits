#![cfg_attr(
    any(target_os = "uefi", axloader_arceos_efi, axloader_arceos_direct),
    no_std
)]
#![cfg_attr(target_os = "uefi", no_main)]

#[cfg(any(target_os = "uefi", axloader_arceos_efi, axloader_arceos_direct))]
extern crate alloc;

#[cfg(any(target_os = "uefi", axloader_arceos_efi))]
mod handoff_lease;

#[cfg(any(axloader_arceos_efi, axloader_arceos_direct))]
extern crate ax_std as std;

#[cfg(any(axloader_arceos_efi, axloader_arceos_direct))]
mod axstd_loader;

#[cfg(any(test, all(target_arch = "riscv64", target_os = "uefi")))]
mod fdt_image;
#[cfg(any(test, all(target_arch = "riscv64", target_os = "uefi")))]
mod fdt_scratch;
#[cfg(any(test, target_os = "uefi"))]
#[path = "loader/snp/listener.rs"]
mod tcp_listener;
#[cfg(any(test, target_os = "uefi"))]
#[path = "loader/snp/receive.rs"]
mod tcp_receive;

#[cfg(target_os = "uefi")]
mod loader;
#[cfg(target_os = "uefi")]
mod uefi_runtime;
#[cfg(target_os = "uefi")]
pub use loader::{console, elf_loader};

cfg_select! {
    target_os = "uefi" => {
        cfg_select! {
            target_arch = "loongarch64" => {
                #[path = "arch/loongarch64/mod.rs"]
                mod arch;
            }
            target_arch = "riscv64" => {
                #[path = "arch/riscv64/mod.rs"]
                mod arch;
            }
            target_arch = "x86_64" => {}
            _ => {
                compile_error!(
                    "axloader UEFI backend is only implemented for x86_64, LoongArch64 and \
                     RISC-V64"
                );
            }
        }
    }
    axloader_arceos_efi => {
        mod arceos_entry {
            axplat_dyn::default_platform!(Machine);

            #[axplat_dyn::primary_cpu]
            fn start_primary(boot: arceos::platform::boot::PrimaryBoot) -> ! {
                arceos::Kernel::<Machine>::new(boot).run_rust_main()
            }

            #[axplat_dyn::secondary_cpu]
            fn start_secondary(boot: arceos::platform::boot::SecondaryBoot) -> ! {
                arceos::Kernel::<Machine>::start_secondary(boot)
            }
        }

        fn main() {
            axstd_loader::run();
        }
    }
    axloader_arceos_direct => {
        mod arm64;
        mod storage;

        mod arceos_entry {
            axplat_dyn::default_platform!(Machine);

            // Defer automatic root mounting so `storage::inspect` can open the disk strictly
            // read-only without journal replay.
            #[axplat_dyn::primary_cpu]
            fn start_primary(boot: ax_plat::boot::PrimaryBoot) -> ! {
                ax_runtime::start(
                    boot,
                    ax_runtime::RootPolicy::Deferred,
                    ax_std::os::libc_compat::run_main,
                )
            }

            #[axplat_dyn::secondary_cpu]
            fn start_secondary(boot: ax_plat::boot::SecondaryBoot) -> ! {
                ax_runtime::start_secondary(boot)
            }
        }

        fn main() {
            storage::inspect();
            axstd_loader::run();
        }
    }
    any(windows, unix) => {
        fn main() {}
    }
    _ => {
        compile_error!(
            "axloader supports x86_64/LoongArch/RISC-V UEFI, LoongArch arceos-efi, or AArch64 \
             arceos-direct; select a supported backend"
        );
    }
}
