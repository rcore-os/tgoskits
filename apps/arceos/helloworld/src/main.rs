#![cfg_attr(all(target_arch = "riscv32", target_os = "none"), no_std, no_main)]

core::cfg_select! {
    all(target_arch = "riscv32", target_os = "none") => {
        use ax_alloc as _;
        use ax_log::ax_println as println;
        use ax_runtime as _;
        use axplat_dyn as _;

        #[unsafe(export_name = "main")]
        extern "C" fn freestanding_main() {
            main();
        }
    }
    feature = "arceos" => {
        use ax_std as _;
    }
    _ => {}
}

#[cfg(feature = "boot-resources-smoke")]
mod resources;

#[cfg(all(feature = "loong-efi-smoke", target_arch = "loongarch64"))]
mod reclaimed;

fn main() {
    #[cfg(feature = "boot-resources-smoke")]
    resources::exercise();
    #[cfg(any(feature = "cmdline-smoke", feature = "initramfs-smoke"))]
    println!("HOST_CMDLINE: {}", ax_hal::boot::bootargs().unwrap_or(""));
    #[cfg(feature = "initramfs-smoke")]
    {
        match ax_fs_ng::root::root_kind().expect("root filesystem selected") {
            ax_fs_ng::root::RootKind::Memory => {
                let issue =
                    std::fs::read_to_string("/etc/issue").expect("initramfs file is unreadable");
                assert_eq!(issue, "TGOS host initramfs\n");
                println!("HOST_INITRAMFS_PASSED");
            }
            ax_fs_ng::root::RootKind::Block => {
                assert!(
                    !std::fs::read_to_string("/etc/alpine-release")
                        .unwrap()
                        .is_empty()
                );
                assert_ne!(
                    std::fs::read_to_string("/etc/issue").unwrap_or_default(),
                    "TGOS host initramfs\n"
                );
                println!("HOST_DISK_ROOT_PASSED");
            }
        }
    }
    #[cfg(all(feature = "loong-efi-smoke", target_arch = "loongarch64"))]
    reclaimed::exercise();
    println!("Hello, world!");
}
