//! Terminal handoff into a loaded kexec image.
//!
//! Everything before the first irreversible step runs in a task context. Once
//! `ax_runtime::handoff::enter_uspace` takes the commit guard the old runtime is
//! never resumed: any failure resets the machine instead of returning a
//! half-shutdown scheduler.

use alloc::sync::Arc;

#[cfg(all(not(test), target_os = "none"))]
use someboot::boot_resources::PhysicalRange;

use super::KexecImage;

#[cfg(all(
    not(test),
    target_os = "none",
    any(target_arch = "aarch64", target_arch = "riscv64")
))]
pub(crate) fn commit(mut image: Arc<KexecImage>) -> crate::StarryResult<isize> {
    let kimage = someboot::kexec::current_image_range();
    let old_image = PhysicalRange::new(kimage.start as u64, kimage.len() as u64);

    // SAFETY: the caller holds the kexec transaction, verified CAP_SYS_BOOT and
    // magic, and the runtime admission gate is single-CPU. `enter_uspace`
    // masks IRQs and preemption and never returns.
    unsafe {
        ax_runtime::handoff::enter_uspace(move |snapshot| {
            // No allocation after the commit guard. Overflow stays reserved
            // rather than being incorrectly reclaimed.
            let mut reclaim =
                [PhysicalRange::new(0, 0); someboot::kexec::MAX_RECLAIM_RANGES];
            let mut count = 0;
            let mut push = |range: PhysicalRange| {
                if count < reclaim.len() {
                    reclaim[count] = range;
                    count += 1;
                }
            };
            push(old_image);
            push(PhysicalRange::new(
                image.trampoline_paddr,
                image.trampoline.size() as u64,
            ));
            for range in snapshot.ranges() {
                push(*range);
            }
            #[cfg(target_arch = "aarch64")]
            {
                image
                    .identity
                    .as_ref()
                    .expect("AArch64 kexec identity table")
                    .visit_table_frames(|paddr, len| {
                        push(PhysicalRange::new(
                            paddr.as_usize() as u64,
                            len as u64,
                        ));
                        Ok::<(), ()>(())
                    })
                    .expect("identity table frame visit");
            }
            let reclaim = &reclaim[..count];

            let boot_info = Arc::get_mut(&mut image)
                .expect("kexec slot must be the only image owner at commit")
                .encode_boot_info(reclaim);
            let entry = image.entry;
            let trampoline = image.trampoline_paddr;

            clean_handoff_state(&image);
            crate::kexec::announce_commit(entry, boot_info);
            // The trampoline runs at its physical address through the kernel
            // page table's identity mapping, then disables MMU in place.
            ax_mm::install_kernel_page_table();
            #[cfg(target_arch = "aarch64")]
            {
                // TTBR0 gets only the dedicated identity page; the kernel
                // address space stays in TTBR1.
                ax_cpu::mmu::write_user_page_table(
                    image
                        .identity
                        .as_ref()
                        .expect("AArch64 kexec identity table")
                        .root(),
                );
            }
            ax_cpu::mmu::flush_tlb(None);
            #[cfg(target_arch = "riscv64")]
            {
                // The platform binder replaces the early boot record, so the
                // old `sscratch`-based accessor is no longer valid here. The
                // logical CPU index maps back to the hardware hart ID.
                let cpu = ax_runtime::hal::percpu::this_cpu_id();
                let hart = someboot::smp::cpu_idx_to_id(cpu).unwrap_or(cpu);
                trampoline_entry(trampoline)(entry as usize, boot_info as usize, hart);
            }
            #[cfg(target_arch = "aarch64")]
            {
                trampoline_entry(trampoline)(entry as usize, boot_info as usize);
            }
            #[cfg(not(any(target_arch = "aarch64", target_arch = "riscv64")))]
            unreachable!("kexec is not built for this architecture");
        })
    }
}

#[cfg(any(
    test,
    not(target_os = "none"),
    not(any(target_arch = "aarch64", target_arch = "riscv64"))
))]
pub(crate) fn commit(_image: Arc<KexecImage>) -> crate::StarryResult<isize> {
    // The host test build has no runtime handoff module; parser and ABI tests
    // never reach a real commit.
    Err(crate::StarryError::OperationNotSupported)
}

#[cfg(all(not(test), target_os = "none"))]
fn clean_handoff_state(image: &KexecImage) {
    // All payloads are consumed by the receiver through physical addresses and
    // the MMU is disabled in the new entry. Publish clean data/instruction
    // bytes before the old mappings disappear.
    let image_range = ax_cpu::cache::CacheRange::new(image._image.start_vaddr(), image._image.size())
        .expect("validated image range");
    // SAFETY: the outgoing runtime owns these allocations exclusively.
    unsafe { ax_cpu::cache::clean_dcache_range_to_pou(image_range) };
    if let Some(initrd) = &image.initrd {
        let range =
            ax_cpu::cache::CacheRange::new(initrd.start_vaddr(), initrd.size())
                .expect("validated initrd range");
        // SAFETY: the initrd allocation is exclusive to this image candidate.
        unsafe { ax_cpu::cache::clean_dcache_range_to_pou(range) };
    }
    let window = ax_cpu::cache::CacheRange::new(
        image.boot_window.start_vaddr(),
        image.boot_window.size(),
    )
    .expect("validated handoff window");
    // SAFETY: the handoff window is exclusive to this image candidate.
    unsafe { ax_cpu::cache::clean_dcache_range_to_pou(window) };
    let trampoline =
        ax_cpu::cache::CacheRange::new(image.trampoline.start_vaddr(), image.trampoline.size())
            .expect("validated trampoline range");
    // SAFETY: the trampoline page is exclusive to this image candidate.
    unsafe { ax_cpu::cache::clean_dcache_range_to_pou(trampoline) };
    ax_cpu::cache::flush_icache_all();
}

#[cfg(all(not(test), target_os = "none", target_arch = "riscv64"))]
#[unsafe(naked)]
unsafe extern "C" fn kexec_trampoline(_entry: usize, _boot_info: usize, _hart: usize) -> ! {
    core::arch::naked_asm!(
        // Runs at its identity address with the old kernel page table still
        // active, then drops translation in place and enters the physical
        // target. a0 = entry, a1 = boot info, a2 = hart ID.
        "csrci sstatus, 2",
        "csrw sie, zero",
        "mv t0, a0",
        "mv a0, a2",
        "csrw satp, zero",
        "sfence.vma zero, zero",
        "jr t0",
        ".global __kexec_trampoline_end",
        "__kexec_trampoline_end:",
    )
}

#[cfg(all(not(test), target_os = "none", target_arch = "aarch64"))]
#[unsafe(naked)]
unsafe extern "C" fn kexec_trampoline(_entry: usize, _boot_info: usize) -> ! {
    core::arch::naked_asm!(
        // x0 = entry, x1 = boot info. Disable translation in place at the
        // identity address, then branch to the physical target.
        "msr daifset, #0xf",
        "mov x9, x0",
        "mov x0, x1",
        "mrs x10, sctlr_el1",
        "bic x10, x10, #(1 << 0)",
        "bic x10, x10, #(1 << 2)",
        "bic x10, x10, #(1 << 12)",
        "msr sctlr_el1, x10",
        "isb",
        "ic iallu",
        "dsb sy",
        "br x9",
        ".global __kexec_trampoline_end",
        "__kexec_trampoline_end:",
    )
}

#[cfg(all(not(test), target_os = "none"))]
unsafe extern "C" {
    fn __kexec_trampoline_end();
}

#[cfg(any(
    test,
    not(target_os = "none"),
    not(any(target_arch = "aarch64", target_arch = "riscv64"))
))]
pub(super) fn trampoline_bytes() -> (&'static [u8], u64) {
    (&[], 0)
}

#[cfg(all(
    not(test),
    target_os = "none",
    any(target_arch = "aarch64", target_arch = "riscv64")
))]
pub(super) fn trampoline_bytes() -> (&'static [u8], u64) {
    let start = kexec_trampoline as *const () as usize;
    // SAFETY: the end marker is emitted directly after the trampoline body in
    // the same code section, and the function is never modified at runtime.
    let end = __kexec_trampoline_end as *const () as usize;
    let len = end.checked_sub(start).expect("trampoline end precedes start");
    // SAFETY: the range is the immutable machine code of this function.
    let bytes = unsafe { core::slice::from_raw_parts(start as *const u8, len) };
    (bytes, len as u64)
}

#[cfg(all(not(test), target_os = "none", target_arch = "riscv64"))]
fn trampoline_entry(paddr: u64) -> extern "C" fn(usize, usize, usize) -> ! {
    // SAFETY: the caller mapped this exact physical page executable and
    // identity-mapped it in the kernel page table.
    unsafe { core::mem::transmute(paddr as usize) }
}

#[cfg(all(not(test), target_os = "none", target_arch = "aarch64"))]
fn trampoline_entry(paddr: u64) -> extern "C" fn(usize, usize) -> ! {
    // SAFETY: the caller mapped this exact physical page executable and
    // identity-mapped it in the kernel page table.
    unsafe { core::mem::transmute(paddr as usize) }
}
