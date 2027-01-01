//! Wrapper functions for assembly instructions.

use ax_memory_addr::{PhysAddr, VirtAddr};

#[cfg(kernel_tls)]
use crate::KernelTlsBase;
#[cfg(feature = "uspace")]
use crate::mmu::HardwareAddressSpace;

/// Probes the implemented SATP ASID width and returns its capacity, including
/// reserved ASID 0.
///
/// The write/readback probe is restored immediately
/// and followed by a complete fence because probing itself can create tagged
/// TLB state.
pub fn address_space_tag_capacity() -> u32 {
    let irq = crate::interrupt::irqs_enabled();
    crate::interrupt::disable_irqs();
    let original = super::privilege::read_satp();
    #[cfg(target_pointer_width = "32")]
    const ASID_PROBE: usize = 0x1ff;
    #[cfg(target_pointer_width = "64")]
    const ASID_PROBE: usize = u16::MAX as usize;
    // SAFETY: the original root and mode remain installed; only the ASID field
    // is probed and the complete register is restored below.
    unsafe { super::privilege::write_satp(original.mode(), ASID_PROBE, original.ppn()) };
    let mask = super::privilege::read_satp().asid();
    // SAFETY: restore the exact architectural mode, ASID, and root preimage.
    unsafe { super::privilege::write_satp(original.mode(), original.asid(), original.ppn()) };
    super::privilege::flush_tlb_all();

    if irq {
        crate::interrupt::enable_irqs();
    }
    mask.checked_add(1)
        .and_then(|value| u32::try_from(value).ok())
        .unwrap_or(1)
}

/// Installs one complete userspace identity into SATP.
///
/// Tagged installation writes the root and then invalidates the incoming ASID.
/// Unsupported or explicitly full-flush identities use ASID 0 and a complete
/// `SFENCE.VMA`.
///
/// # Safety
///
/// The caller must own the current CPU with interrupts disabled and the root
/// must remain alive for the complete activation lease.
#[cfg(feature = "uspace")]
pub unsafe fn install_user_address_space(address_space: HardwareAddressSpace) {
    // The allocator issues `Tagged` only after the BSP SATP write/readback
    // probe passes Linux's ASID-count threshold. RISC-V requires secondary
    // harts to expose a compatible SATP format.
    let tagged = address_space.hardware_tag() != 0;
    let asid = if tagged {
        usize::from(address_space.hardware_tag())
    } else {
        0
    };
    // Preserve the boot-selected translation mode. Linux likewise replaces
    // only ASID and PPN when switching an MM; assuming Sv39 would corrupt an
    // Sv48/Sv57 kernel context.
    let mode = super::privilege::read_satp().mode();
    // SAFETY: the root is page-aligned and the typed tag fits SATP.ASID.
    unsafe { super::privilege::write_satp(mode, asid, address_space.root().as_usize() >> 12) };
    if tagged {
        super::privilege::flush_tlb_asid(address_space.hardware_tag());
    } else {
        super::privilege::flush_tlb_all();
    }
}

/// Allows the current CPU to respond to interrupts.
#[inline]
pub fn enable_irqs() {
    super::privilege::enable_irqs();
}

/// Makes the current CPU ignore interrupts.
#[inline]
pub fn disable_irqs() {
    super::privilege::disable_irqs();
}

/// Returns whether the current CPU is allowed to respond to interrupts.
#[inline]
pub fn irqs_enabled() -> bool {
    super::privilege::irqs_enabled()
}

/// Relaxes the current CPU and waits for interrupts.
///
/// It must be called with interrupts enabled, otherwise it will never return.
#[inline]
pub fn wait_for_irqs() {
    super::privilege::wait_for_irqs();
}

/// Waits for an interrupt after the caller masks local IRQ delivery.
///
/// RISC-V `WFI` may resume for a locally enabled pending interrupt regardless
/// of global interrupt enable. Keeping global delivery clear through `WFI`
/// closes the scheduler wake-loss window. The function returns with local IRQs
/// enabled.
#[inline]
pub fn wait_for_irqs_disabled() {
    super::privilege::wait_for_irqs_disabled();
}

/// Halt the current CPU.
#[inline]
pub fn halt() {
    super::privilege::halt();
}

/// Reads the current page table root register for user space (`satp`).
///
/// RISC-V does not have a separate page table root register for user and
/// kernel space, so this operation is the same as [`read_kernel_page_table`].
///
/// Returns the physical address of the page table root.
#[inline]
pub fn read_user_page_table() -> PhysAddr {
    let ppn = super::privilege::read_satp().ppn();
    let root = ppn
        .checked_mul(ax_memory_addr::PAGE_SIZE_4K)
        .expect("satp root PPN exceeds PhysAddr");
    pa!(root)
}

/// Reads the current page table root register for kernel space (`satp`).
///
/// RISC-V does not have a separate page table root register for user and
/// kernel space, so this operation is the same as [`read_user_page_table`].
///
/// Returns the physical address of the page table root.
#[inline]
pub fn read_kernel_page_table() -> PhysAddr {
    read_user_page_table()
}

/// Writes the register to update the current page table root for user space
/// (`satp`).
///
/// RISC-V does not have a separate page table root register for user
/// and kernel space, so this operation is the same as [`write_kernel_page_table`].
///
/// Note that the TLB is **NOT** flushed after this operation.
///
/// # Safety
///
/// This function is unsafe as it changes the virtual memory address space.
#[inline]
pub unsafe fn write_user_page_table(root_paddr: PhysAddr) {
    let mode = super::privilege::read_satp().mode();
    // SAFETY: the caller owns the address-space transition.
    unsafe { super::privilege::write_satp(mode, 0, root_paddr.as_usize() >> 12) };
}

/// Writes the register to update the current page table root for user space
/// (`satp`).
///
/// RISC-V does not have a separate page table root register for user
/// and kernel space, so this operation is the same as [`write_user_page_table`].
///
/// Note that the TLB is **NOT** flushed after this operation.
///
/// # Safety
///
/// This function is unsafe as it changes the virtual memory address space.
#[inline]
pub unsafe fn write_kernel_page_table(root_paddr: PhysAddr) {
    unsafe { write_user_page_table(root_paddr) };
}

/// Flushes the entire instruction cache.
#[inline]
pub fn flush_icache_all() {
    riscv::asm::fence_i();
}

/// Flushes the TLB.
///
/// If `vaddr` is [`None`], flushes the entire TLB. Otherwise, flushes the TLB
/// entry that maps the given virtual address.
#[inline]
pub fn flush_tlb(vaddr: Option<VirtAddr>) {
    if let Some(vaddr) = vaddr {
        super::privilege::flush_tlb_address(vaddr.as_usize());
    } else {
        super::privilege::flush_tlb_all();
    }
}

/// Makes a page-table entry installed by the local page-fault handler visible
/// before retrying the faulting instruction.
///
/// RISC-V permits implementations to cache invalid entries, so an `SFENCE.VMA`
/// is required after turning an invalid entry into a valid one.
#[inline]
pub fn update_mmu_cache(vaddr: VirtAddr) {
    flush_tlb(Some(vaddr));
}

/// Reads the current task's kernel thread pointer (`tp`).
///
/// The value is task-owned kernel TLS. CPU-local state is anchored by
/// `sscratch` and must not be inferred from this register.
#[inline]
#[cfg(kernel_tls)]
pub fn read_thread_pointer() -> KernelTlsBase {
    KernelTlsBase::new(super::registers::read_tp())
}

/// Writes the current task's kernel thread pointer (`tp`).
///
/// The value is task-owned kernel TLS. CPU-local state is anchored by
/// `sscratch` and must not be installed through this API.
///
/// # Safety
///
/// The caller must ensure that `tls_base` belongs to the execution context
/// currently being installed and remains valid while that context can run.
#[inline]
#[cfg(kernel_tls)]
pub unsafe fn write_thread_pointer(tls_base: KernelTlsBase) {
    // SAFETY: this TLS boundary owns the raw register transition.
    unsafe { super::registers::write_tp(tls_base.as_usize()) }
}

#[cfg(feature = "uspace")]
core::arch::global_asm!(
    include_asm_macros!(),
    include_str!("user_copy.S"),
    include_str!("user_atomic.S"),
);

#[cfg(feature = "exception-table")]
core::arch::global_asm!(include_str!("kernel_copy.S"));

#[cfg(feature = "uspace")]
unsafe extern "C" {
    /// Copies data from source to destination, where addresses may be in user
    /// space. Equivalent to memcpy.
    ///
    /// # Safety
    /// This function is unsafe because it performs raw memory operations.
    ///
    /// # Returns
    /// Returns the number of bytes not copied. This means 0 indicates success,
    /// while a value > 0 indicates failure.
    pub fn user_copy(dst: *mut u8, src: *const u8, size: usize) -> usize;
}

/// Lock-free EL0/user access probe. No hardware address-translation probe is
/// wired up on this architecture yet, so always report a present-page probe miss
/// and let the caller take the locked slow path (correctness preserved).
///
/// # Safety
///
/// No precondition — this stub reads nothing and always returns `false`. It is
/// `unsafe` only to share the signature of the aarch64 EL1 probe (which requires
/// IRQs-off), so callers can use one `unsafe` block across all targets.
#[cfg(feature = "uspace")]
#[inline]
pub unsafe fn user_access_ok_page(_vaddr: usize, _access: crate::UserAccessType) -> bool {
    false
}
