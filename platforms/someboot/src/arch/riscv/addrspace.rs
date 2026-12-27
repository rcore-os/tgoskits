include!(concat!(env!("OUT_DIR"), "/defines.rs"));
include!(concat!(env!("OUT_DIR"), "/builtin_dtb.rs"));
#[cfg(target_arch = "riscv32")]
include!(concat!(env!("OUT_DIR"), "/builtin_initramfs.rs"));

#[cfg(all(any(uspace, hv), target_arch = "riscv32"))]
pub const PAGE_OFFSET: usize = KERNEL_PAGE_OFFSET;
#[cfg(all(any(uspace, hv), target_arch = "riscv64"))]
pub const PAGE_OFFSET: usize = 0xffff_ffc0_0000_0000;
#[cfg(not(any(uspace, hv)))]
pub const PAGE_OFFSET: usize = 0;

#[cfg(all(any(uspace, hv), target_arch = "riscv32"))]
pub const PERCPU_BASE: usize = PAGE_OFFSET;
#[cfg(all(any(uspace, hv), target_arch = "riscv64"))]
pub const PERCPU_BASE: usize = 0xffff_ffe0_0000_0000;
#[cfg(not(any(uspace, hv)))]
pub const PERCPU_BASE: usize = PAGE_OFFSET;
