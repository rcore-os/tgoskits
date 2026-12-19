//! Terminal handoff into a loaded kexec image.
//!
//! Mount reservation and snapshot preparation are reversible. Closing firmware
//! admission commits the transfer: a subsequent shutdown failure must reset the
//! machine rather than resume users with partially closed filesystems.

#[cfg(target_os = "none")]
use someboot::boot_resources::PhysicalRange;

#[cfg(target_os = "none")]
use super::KexecImage;

#[cfg(all(
    target_os = "none",
    any(target_arch = "aarch64", target_arch = "riscv64")
))]
pub(super) fn commit(trampoline: u64) -> crate::StarryResult<isize> {
    use alloc::sync::Arc;
    use core::sync::atomic::Ordering;

    use crate::StarryError;

    if !ax_runtime::handoff::supported() {
        return Err(super::unsupported());
    }
    // The sole user task is inside this syscall, so it cannot dirty shared
    // mappings while the mount set is reserved. Cache writeback may sleep;
    // keep IRQs enabled and leave Ready in its slot on any preparation error.
    let filesystems = ax_fs_ng::prepare_filesystem_shutdown()?;

    // The transaction pins the ready image. Copy the root and visit the
    // calling task's backing pages without holding the image slot lock.
    let table =
        ax_mm::HandoffPageTable::prepare(ax_memory_addr::PhysAddr::from(trampoline as usize))?;
    let mut snapshot =
        ax_runtime::handoff::prepare_uspace(&table).map_err(|_| StarryError::NoMemory)?;
    let kimage = someboot::kexec::current_image_range();
    let mut protect = |range| snapshot.protect(range).map_err(|_| StarryError::NoMemory);
    protect(PhysicalRange::new(kimage.start as u64, kimage.len() as u64))?;
    let (image, boot_info) = {
        let mut slot = super::IMAGE.lock_irqsave();
        let image = slot
            .as_mut()
            .and_then(Arc::get_mut)
            .expect("the transaction exclusively owns the ready image");
        protect(PhysicalRange::new(
            trampoline,
            image.trampoline.size() as u64,
        ))?;
        protect(PhysicalRange::new(
            image.boot_window_paddr(),
            image.boot_window.size() as u64,
        ))?;
        #[cfg(target_arch = "aarch64")]
        image
            .identity
            .as_ref()
            .expect("AArch64 kexec identity table")
            .visit_table_frames(|paddr, len| {
                protect(PhysicalRange::new(paddr.as_usize() as u64, len as u64))
            })?;
        let boot_info = image
            .encode_boot_info(snapshot.ranges())
            .map_err(|error| match error {
                someboot::kexec::KexecError::Capacity => StarryError::NoMemory,
                _ => StarryError::InvalidInput,
            })?;
        // No fallible preparation remains after closing firmware admission.
        super::FIRMWARE_ACCESS
            .compare_exchange(
                super::FIRMWARE_UNTOUCHED,
                super::FIRMWARE_CLOSED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .map_err(|_| super::unsupported())?;
        (
            slot.take().expect("ready image sealed under lock"),
            boot_info,
        )
    };

    // SAFETY: the transaction excludes other image users, and init is the
    // only user task on the only CPU. The reserved mounts drain before device
    // teardown. The same task, image and sealed table remain live through the
    // callback, which uses the retained stack, kernel image and direct mappings.
    unsafe {
        ax_runtime::handoff::enter_uspace(table, filesystems, move || {
            let entry = image.entry;

            clean_handoff_state(&image);
            crate::kexec::announce_commit(entry, boot_info);
            // The terminal kernel root is already installed. AArch64 also
            // needs the dedicated low-half mapping for the identity PC.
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
        })
    }
}

#[cfg(any(
    not(target_os = "none"),
    not(any(target_arch = "aarch64", target_arch = "riscv64"))
))]
pub(super) fn commit(_trampoline: u64) -> crate::StarryResult<isize> {
    // The host test build has no runtime handoff module; parser and ABI tests
    // never reach a real commit.
    Err(crate::StarryError::OperationNotSupported)
}

#[cfg(target_os = "none")]
fn clean_handoff_state(image: &KexecImage) {
    // All payloads are consumed by the receiver through physical addresses and
    // the MMU is disabled in the new entry. Publish clean data/instruction
    // bytes before the old mappings disappear.
    let image_range =
        ax_cpu::cache::CacheRange::new(image._image.start_vaddr(), image._image.size())
            .expect("validated image range");
    // SAFETY: the outgoing runtime owns these allocations exclusively.
    unsafe { ax_cpu::cache::clean_dcache_range_to_pou(image_range) };
    if let Some(initrd) = &image.initrd {
        let range = ax_cpu::cache::CacheRange::new(initrd.start_vaddr(), initrd.size())
            .expect("validated initrd range");
        // SAFETY: the initrd allocation is exclusive to this image candidate.
        unsafe { ax_cpu::cache::clean_dcache_range_to_pou(range) };
    }
    let window =
        ax_cpu::cache::CacheRange::new(image.boot_window.start_vaddr(), image.boot_window.size())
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

#[cfg(all(target_os = "none", target_arch = "riscv64"))]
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

#[cfg(all(target_os = "none", target_arch = "aarch64"))]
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

#[cfg(target_os = "none")]
unsafe extern "C" {
    fn __kexec_trampoline_end();
}

#[cfg(any(
    not(target_os = "none"),
    not(any(target_arch = "aarch64", target_arch = "riscv64"))
))]
pub(super) fn trampoline_bytes() -> (&'static [u8], u64) {
    (&[], 0)
}

#[cfg(all(
    target_os = "none",
    any(target_arch = "aarch64", target_arch = "riscv64")
))]
pub(super) fn trampoline_bytes() -> (&'static [u8], u64) {
    let start = kexec_trampoline as *const () as usize;
    // SAFETY: the end marker is emitted directly after the trampoline body in
    // the same code section, and the function is never modified at runtime.
    let end = __kexec_trampoline_end as *const () as usize;
    let len = end
        .checked_sub(start)
        .expect("trampoline end precedes start");
    // SAFETY: the range is the immutable machine code of this function.
    let bytes = unsafe { core::slice::from_raw_parts(start as *const u8, len) };
    (bytes, len as u64)
}

#[cfg(all(target_os = "none", target_arch = "riscv64"))]
fn trampoline_entry(paddr: u64) -> extern "C" fn(usize, usize, usize) -> ! {
    // SAFETY: the caller mapped this exact physical page executable and
    // identity-mapped it in the kernel page table.
    unsafe { core::mem::transmute(paddr as usize) }
}

#[cfg(all(target_os = "none", target_arch = "aarch64"))]
fn trampoline_entry(paddr: u64) -> extern "C" fn(usize, usize) -> ! {
    // SAFETY: the caller mapped this exact physical page executable and
    // identity-mapped it in the kernel page table.
    unsafe { core::mem::transmute(paddr as usize) }
}
