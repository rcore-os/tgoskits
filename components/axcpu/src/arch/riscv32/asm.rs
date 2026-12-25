//! RV32 machine-mode local instructions.

/// Enables machine interrupts on the current hart.
#[inline]
pub fn enable_irqs() {
    // SAFETY: MIE is the current hart's machine interrupt-enable bit.
    unsafe { core::arch::asm!("csrsi mstatus, 8", options(nostack)) }
}

/// Disables machine interrupts on the current hart.
#[inline]
pub fn disable_irqs() {
    // SAFETY: MIE is the current hart's machine interrupt-enable bit.
    unsafe { core::arch::asm!("csrci mstatus, 8", options(nostack)) }
}

/// Returns the current hart's machine interrupt-enable state.
#[inline]
pub fn irqs_enabled() -> bool {
    let status: usize;
    // SAFETY: reading mstatus does not change processor state.
    unsafe { core::arch::asm!("csrr {}, mstatus", out(reg) status, options(nomem, nostack)) }
    status & 8 != 0
}

/// Waits for a machine interrupt while delivery is enabled.
#[inline]
pub fn wait_for_irqs() {
    // SAFETY: WFI affects only the current hart's wait state.
    unsafe { core::arch::asm!("wfi", options(nomem, nostack)) }
}

/// Waits with MIE clear, then reenables machine interrupt delivery.
#[inline]
pub fn wait_for_irqs_disabled() {
    debug_assert!(!irqs_enabled());
    wait_for_irqs();
    enable_irqs();
}

/// Stops this hart with machine interrupts masked.
pub fn halt() -> ! {
    disable_irqs();
    loop {
        wait_for_irqs();
    }
}

/// Synchronizes instruction fetch with locally written code.
#[inline]
pub fn flush_icache_all() {
    // SAFETY: FENCE.I orders this hart's instruction fetch after prior writes.
    unsafe { core::arch::asm!("fence.i", options(nostack)) }
}

/// No hardware address-space tags exist in the RV32 M-mode no-MMU profile.
pub const fn address_space_tag_capacity() -> u32 {
    1
}

/// Returns the absent user page-table root.
pub fn read_user_page_table() -> crate::PhysAddr {
    crate::PhysAddr::from_usize(0)
}

/// Returns the absent kernel page-table root.
pub fn read_kernel_page_table() -> crate::PhysAddr {
    crate::PhysAddr::from_usize(0)
}

/// Rejects attempts to install translation in the no-MMU profile.
///
/// # Safety
/// The caller must not rely on a nonzero root being installed.
pub unsafe fn write_user_page_table(root: crate::PhysAddr) {
    assert_eq!(
        root.as_usize(),
        0,
        "RV32 M-mode no-MMU cannot install a page table"
    );
}

/// Rejects attempts to install kernel translation in the no-MMU profile.
///
/// # Safety
/// The caller must not rely on a nonzero root being installed.
pub unsafe fn write_kernel_page_table(root: crate::PhysAddr) {
    assert_eq!(
        root.as_usize(),
        0,
        "RV32 M-mode no-MMU cannot install a page table"
    );
}

/// Completes local ordering; no translations exist to invalidate.
pub fn flush_tlb(_address: Option<crate::VirtAddr>) {
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
}

/// Publishes a software mapping before retrying access in the no-MMU profile.
pub fn update_mmu_cache(_address: crate::VirtAddr) {
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
}
