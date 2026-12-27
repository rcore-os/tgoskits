#![cfg_attr(target_os = "none", no_std, no_main)]

#[cfg(target_os = "none")]
#[macro_use]
extern crate ax_std;

#[cfg(all(feature = "arceos", not(target_os = "none")))]
use ax_std as _;

#[cfg(feature = "boot-resources-smoke")]
mod resources;

#[cfg(all(feature = "loong-efi-smoke", target_arch = "loongarch64"))]
mod reclaimed;

fn app_main() {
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
    #[cfg(all(feature = "debugcon-smoke", target_arch = "x86_64"))]
    // SAFETY: The debugcon smoke profile runs privileged on one QEMU CPU
    // with port 0xe9 reserved for this sole ISA debug console writer.
    unsafe {
        some_serial::debugcon::write(b"ArceOS debugcon\n")
    };
    println!("Hello, world!");
}

#[cfg(not(target_os = "none"))]
fn main() {
    app_main();
}

#[cfg(target_os = "none")]
#[unsafe(no_mangle)]
pub extern "C" fn main() {
    app_main();
}
