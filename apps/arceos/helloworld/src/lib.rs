#[cfg(feature = "arceos")]
use ax_std as _;

#[cfg(feature = "boot-resources-smoke")]
mod resources;

#[cfg(all(feature = "loong-efi-smoke", target_arch = "loongarch64"))]
mod reclaimed;

#[cfg(all(
    feature = "warm-loader",
    any(target_arch = "aarch64", target_arch = "riscv64")
))]
mod warm;

pub fn run() {
    #[cfg(all(
        feature = "warm-loader",
        any(target_arch = "aarch64", target_arch = "riscv64")
    ))]
    warm::run();
    #[cfg(feature = "boot-resources-smoke")]
    resources::exercise();
    #[cfg(any(feature = "cmdline-smoke", feature = "initramfs-smoke"))]
    println!("HOST_CMDLINE: {}", ax_plat::boot::bootargs().unwrap_or(""));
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
