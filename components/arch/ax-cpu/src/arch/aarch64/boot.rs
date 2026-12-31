// SPDX-License-Identifier: Apache-2.0 AND MPL-2.0
// Exception-level handoff migrated from someboot; original author:
// 周睿 <zrufo747@outlook.com>. Native trap initialization retains its Apache origin.
//! Helper functions to initialize the CPU states on systems bootstrapping.

use aarch64_cpu::{asm::barrier, registers::*};

/// Transfers execution to a mapped entry on a new stack without returning.
///
/// # Safety
/// The target must be valid executable code accepting a fresh boot handoff.
/// The stack must be aligned to 16 bytes, writable and exclusively owned.
/// IRQ state, translation, CPU anchor and TLS must satisfy the target contract;
/// no live stack-owned resource may require destruction after this transfer.
#[unsafe(naked)]
pub unsafe extern "C" fn jump_to(_entry: crate::VirtAddr, _stack: crate::VirtAddr) -> ! {
    core::arch::naked_asm!("mov sp, x1", "br x0");
}

impl super::mmu::El1 {
    /// Installs native EL1 vectors and leaves the active address space alone.
    ///
    /// The caller owns the active roots. A boot handoff keeps its dedicated
    /// empty lower root until the runtime installs a user address space, so
    /// this must neither retire nor replace either root.
    ///
    /// # Safety
    /// Execute at EL1 with IRQs masked, a valid kernel stack and kernel CPU
    /// anchor installed. The caller must own an address space that keeps the
    /// CPU-local anchor, the active stack and the vector text mapped; this only
    /// publishes the runtime vector.
    pub unsafe fn init_trap() {
        #[cfg(feature = "uspace")]
        CNTKCTL_EL1.modify(CNTKCTL_EL1::EL0VCTEN::TrappedNone + CNTKCTL_EL1::EL0PCTEN::TrappedNone);
        unsafe extern "C" {
            fn __ax_cpu_vector_el1();
        }
        VBAR_EL1.set(__ax_cpu_vector_el1 as *const () as u64);
        // A vector-base write needs a context synchronization event before the
        // next exception can use the new base.
        barrier::isb(barrier::SY);
    }
}

impl super::mmu::El2 {
    /// Installs native non-VHE EL2 vectors without modifying a guest EL1 bank.
    ///
    /// # Safety
    /// Execute at non-VHE EL2 with IRQs masked and a valid kernel stack and CPU
    /// anchor installed. The mapped CPU vector text must remain executable.
    pub unsafe fn init_trap() {
        unsafe extern "C" {
            fn __ax_cpu_vector_el2();
        }
        VBAR_EL2.set(__ax_cpu_vector_el2 as *const () as u64);
        barrier::isb(barrier::SY);
    }
}

impl super::mmu::El1 {
    /// Installs the early vector using the boot owner's exception policy.
    ///
    /// # Safety
    /// Execute at the corresponding EL with a valid stack and IRQs masked.
    /// The vector and boot handler must remain mapped and callable; runtime
    /// TLS and CPU-local services need not be initialized.
    pub unsafe fn init_boot_trap() {
        unsafe extern "C" {
            fn __ax_cpu_boot_vector_el1();
        }
        VBAR_EL1.set(__ax_cpu_boot_vector_el1 as *const () as u64);
        barrier::isb(barrier::SY);
    }
    /// Reads the currently installed vector base for this exception level.
    pub fn vector_base() -> crate::VirtAddr {
        crate::VirtAddr::from_usize(VBAR_EL1.get() as usize)
    }
}

impl super::mmu::El2 {
    /// Installs the early vector using the boot owner's exception policy.
    ///
    /// # Safety
    /// Execute at the corresponding EL with a valid stack and IRQs masked.
    /// The vector and boot handler must remain mapped and callable; runtime
    /// TLS and CPU-local services need not be initialized.
    pub unsafe fn init_boot_trap() {
        unsafe extern "C" {
            fn __ax_cpu_boot_vector_el2();
        }
        VBAR_EL2.set(__ax_cpu_boot_vector_el2 as *const () as u64);
        barrier::isb(barrier::SY);
    }
    /// Reads the currently installed vector base for this exception level.
    pub fn vector_base() -> crate::VirtAddr {
        crate::VirtAddr::from_usize(VBAR_EL2.get() as usize)
    }
}

/// Selects the current exception level's dedicated stack and clears SP_EL0.
///
/// # Safety
/// The current EL stack must already be valid; no live owner may rely on SP_EL0.
pub unsafe fn select_privileged_stack() {
    SPSel.write(SPSel::SP::ELx);
    SP_EL0.set(0);
}

// The argument is assigned to x0 in the final machine window. In particular,
// no compiler-generated call may clobber a secondary CPU's handoff pointer.
unsafe fn exception_return(argument: usize) -> ! {
    // SAFETY: the mode-specific caller installed the return PC, stack and PSTATE.
    unsafe {
        core::arch::asm!("isb", "eret", in("x0") argument, options(noreturn, nostack));
    }
}

impl super::mmu::El1 {
    /// Transfers from EL2 or EL3 to a non-secure AArch64 EL1 boot entry.
    /// Physical timer access is enabled and the virtual counter offset is zero.
    ///
    /// # Safety
    /// Execute at EL2/EL3 before admitting other owners of the lower register
    /// banks. Entry and its 16-byte-aligned exclusive stack must be accessible
    /// at EL1 with the currently installed translation state. Entry accepts its
    /// sole argument in x0. No live resource may need destruction on this stack.
    pub unsafe fn enter(entry: crate::VirtAddr, stack: crate::VirtAddr, argument: usize) -> ! {
        CNTHCTL_EL2.modify(CNTHCTL_EL2::EL1PCEN::SET + CNTHCTL_EL2::EL1PCTEN::SET);
        CNTVOFF_EL2.set(0);
        HCR_EL2.write(HCR_EL2::RW::EL1IsAarch64);
        SP_EL1.set(stack.as_usize() as u64);
        if CurrentEL.read(CurrentEL::EL) == 3 {
            SCR_EL3.write(
                SCR_EL3::NS::NonSecure + SCR_EL3::HCE::HvcEnabled + SCR_EL3::RW::NextELIsAarch64,
            );
            SPSR_EL3.write(
                SPSR_EL3::M::EL1h
                    + SPSR_EL3::D::Masked
                    + SPSR_EL3::A::Masked
                    + SPSR_EL3::I::Masked
                    + SPSR_EL3::F::Masked,
            );
            ELR_EL3.set(entry.as_usize() as u64);
        } else {
            SPSR_EL2.write(
                SPSR_EL2::M::EL1h
                    + SPSR_EL2::D::Masked
                    + SPSR_EL2::A::Masked
                    + SPSR_EL2::I::Masked
                    + SPSR_EL2::F::Masked,
            );
            ELR_EL2.set(entry.as_usize() as u64);
        }
        // SAFETY: the selected return bank retains the target, stack and masked PSTATE.
        unsafe { exception_return(argument) }
    }
}

impl super::mmu::El2 {
    /// Transfers from EL3 to a non-secure AArch64 EL2 boot entry with IRQs masked.
    ///
    /// # Safety
    /// Execute at EL3 with exclusive ownership of the lower exception registers.
    /// Entry and its 16-byte-aligned exclusive stack must be accessible at EL2;
    /// entry accepts its argument in x0. No live stack resource needs destruction.
    pub unsafe fn enter(entry: crate::VirtAddr, stack: crate::VirtAddr, argument: usize) -> ! {
        SCR_EL3.write(
            SCR_EL3::NS::NonSecure + SCR_EL3::HCE::HvcEnabled + SCR_EL3::RW::NextELIsAarch64,
        );
        SPSR_EL3.write(
            SPSR_EL3::M::EL2h
                + SPSR_EL3::D::Masked
                + SPSR_EL3::A::Masked
                + SPSR_EL3::I::Masked
                + SPSR_EL3::F::Masked,
        );
        ELR_EL3.set(entry.as_usize() as u64);
        SP_EL2.set(stack.as_usize() as u64);
        // SAFETY: all exception-return state is installed for the owned EL2 entry.
        unsafe { exception_return(argument) }
    }
}

core::arch::global_asm!(
    // Clean and invalidate all data/unified cache levels up to CLIDR_EL1.LoC
    // by set/way using registers only (no stack, no loads/stores, no calls).
    // Preserves x0 (DTB PA) and x1 (target kernel physical entry); clobbers x2..x14.
    ".macro ax_cpu_cisw_dcache_to_loc",
    "    mrs x2, clidr_el1",
    "    ubfx x3, x2, #24, #3", // x3 = LoC (levels 0..x3)
    "    cbz x3, 5f",
    // s3_0_c0_c7_2 is ID_AA64MMFR2_EL1 (RAZ on pre-ARMv8.2 cores).
    "    mrs x5, s3_0_c0_c7_2",
    "    ubfx x5, x5, #20, #4", // x5 = ID_AA64MMFR2_EL1.CCIDX
    "    mov x4, xzr",          // x4 = cache level index (0..x3)
    "1:",
    "    add x6, x4, x4, lsl #1", // x6 = level * 3 (Ctype field bit offset)
    "    lsr x7, x2, x6",
    "    and x7, x7, #0x7", // x7 = Ctype for this level
    "    cmp w7, #2",       // 0: none, 1: I-cache only
    "    b.lt 4f",
    "    cmp w7, #4", // 2: D-cache, 3: separate I+D, 4: unified
    "    b.gt 4f",
    "    lsl x6, x4, #1", // x6 = CSSELR_EL1 (InD=0, Level=level)
    "    msr csselr_el1, x6",
    "    isb",
    "    mrs x7, ccsidr_el1",
    "    and x8, x7, #0x7",
    "    add x8, x8, #4",         // x8 = line_shift = LineSize + 4
    "    cbnz x5, 2f",            // FEAT_CCIDX extended 64-bit CCSIDR_EL1 layout
    "    ubfx x9, x7, #3, #10",   // x9 = max_way (bits [12:3])
    "    ubfx x10, x7, #13, #15", // x10 = max_set (bits [27:13])
    "    b 6f",
    "2:",
    "    ubfx x9, x7, #3, #21",   // x9 = max_way (bits [23:3])
    "    ubfx x10, x7, #32, #24", // x10 = max_set (bits [55:32])
    "6:",
    "    clz w11, w9", // 32-bit CLZ: way_shift (32 if direct-mapped)
    "7:",
    "    lsl x13, x10, x8", // x13 = set << line_shift
    "    orr x13, x13, x6", // x13 |= level << 1
    "    mov x12, x9",      // x12 = way (max_way..=0)
    "3:",
    "    lsl x14, x12, x11", // 64-bit shift: 0 << 32 = 0 if direct-mapped
    "    orr x14, x13, x14", // x14 = level | (set << L) | (way << A_shift)
    "    dc cisw, x14",
    "    subs x12, x12, #1",
    "    b.hs 3b",
    "    subs x10, x10, #1",
    "    b.hs 7b",
    // Ensure this level finishes before maintaining the next level toward PoC.
    "    dsb sy",
    "4:",
    "    add x4, x4, #1",
    "    cmp x4, x3",
    "    b.lt 1b",
    "5:",
    ".endm",
    ".pushsection .text.ax_cpu_el1_trampoline, \"ax\"",
    ".balign 16",
    ".global __ax_cpu_el1_trampoline_start",
    ".hidden __ax_cpu_el1_trampoline_start",
    ".global __ax_cpu_el1_trampoline_end",
    ".hidden __ax_cpu_el1_trampoline_end",
    "__ax_cpu_el1_trampoline_start:",
    // Entry ABI at VA == PA inside an identity-mapped EL1 page:
    //   x0 = opaque argument forwarded unchanged to the target entry (DTB PA)
    //   x1 = target kernel physical entry address
    "    msr daifset, #0xf",
    // Do not let a stale comparator assert an interrupt in the next kernel.
    "    mov x2, #2",
    "    msr cntp_ctl_el0, x2",
    "    msr cntv_ctl_el0, x2",
    "    isb",
    "    mrs x2, sctlr_el1",
    "    movz x3, #0x1005", // M (bit 0) | C (bit 2) | I (bit 12)
    "    bic x2, x2, x3",
    "    msr sctlr_el1, x2",
    "    isb",
    "    dsb sy",
    "    ax_cpu_cisw_dcache_to_loc",
    "    msr csselr_el1, xzr",
    "    dsb sy",
    "    ic iallu",
    "    dsb sy",
    "    tlbi vmalle1",
    "    dsb sy",
    "    isb",
    "    mov x4, x1",
    "    mov x1, xzr",
    "    mov x2, xzr",
    "    mov x3, xzr",
    "    br x4",
    "__ax_cpu_el1_trampoline_end:",
    ".popsection",
    ".pushsection .text.ax_cpu_el2_switch, \"ax\"",
    ".balign 16",
    ".global __ax_cpu_el2_switch_start",
    ".hidden __ax_cpu_el2_switch_start",
    ".global __ax_cpu_el2_switch_end",
    ".hidden __ax_cpu_el2_switch_end",
    "__ax_cpu_el2_switch_start:",
    // Entry ABI at live EL2 VA (mapped VA -> PA in both the active TTBR0_EL2
    // and the PoC-cleaned transition root in x3):
    //   x0 = opaque argument forwarded unchanged to the target entry (DTB PA)
    //   x1 = target kernel physical entry address
    //   x2 = identity-mapped trampoline physical address
    //   x3 = transition TTBR0_EL2 root physical address
    "    msr daifset, #0xf",
    "    dsb nshst",
    "    msr ttbr0_el2, x3",
    "    isb",
    "    tlbi alle2",
    "    dsb sy",
    "    isb",
    "    br x2",
    "__ax_cpu_el2_switch_end:",
    ".popsection",
    ".pushsection .text.ax_cpu_el2_trampoline, \"ax\"",
    ".balign 16",
    ".global __ax_cpu_el2_trampoline_start",
    ".hidden __ax_cpu_el2_trampoline_start",
    ".global __ax_cpu_el2_trampoline_end",
    ".hidden __ax_cpu_el2_trampoline_end",
    "__ax_cpu_el2_trampoline_start:",
    // Entry ABI at VA == PA inside an identity-mapped non-VHE EL2 page:
    //   x0 = opaque argument forwarded unchanged to the target entry (DTB PA)
    //   x1 = target kernel physical entry address
    "    msr daifset, #0xf",
    // Disable stage-2 translation and EL2 hypervisor traps while keeping
    // EL1 AArch64 (RW=1) and non-VHE EL2 (E2H=0).
    "    movz x2, #0x8000, lsl #16",
    "    msr hcr_el2, x2",
    "    msr vttbr_el2, xzr",
    "    msr hstr_el2, xzr",
    // Non-VHE CPTR_EL2 RES1 bits [7:0], [9], [13:12]; clear all trap bits.
    "    movz x2, #0x33ff",
    "    msr cptr_el2, x2",
    // Preserve MDCR_EL2.HPMN ([4:0]) while clearing debug/PMU/trace traps.
    "    mrs x2, mdcr_el2",
    "    and x2, x2, #0x1f",
    "    msr mdcr_el2, x2",
    // Disable and mask the EL2 hypervisor physical timer; enable EL1 timer
    // and counter access and clear the virtual counter offset.
    "    movz x2, #0x2",
    "    msr cnthp_ctl_el2, x2",
    "    movz x2, #0x3",
    "    msr cnthctl_el2, x2",
    "    msr cntvoff_el2, xzr",
    "    isb",
    "    mov x2, #2",
    "    msr cntp_ctl_el0, x2",
    "    msr cntv_ctl_el0, x2",
    "    isb",
    // Disable EL2 MMU (M), data cache (C), and instruction cache (I).
    "    mrs x2, sctlr_el2",
    "    movz x3, #0x1005", // M (bit 0) | C (bit 2) | I (bit 12)
    "    bic x2, x2, x3",
    "    msr sctlr_el2, x2",
    "    isb",
    "    dsb sy",
    "    ax_cpu_cisw_dcache_to_loc",
    "    msr csselr_el1, xzr",
    "    dsb sy",
    "    ic iallu",
    "    dsb sy",
    "    tlbi alle2",
    "    tlbi alle1",
    "    dsb sy",
    "    isb",
    "    mov x4, x1",
    "    mov x1, xzr",
    "    mov x2, xzr",
    "    mov x3, xzr",
    "    br x4",
    "__ax_cpu_el2_trampoline_end:",
    ".popsection",
    ".purgem ax_cpu_cisw_dcache_to_loc",
);

unsafe extern "C" {
    static __ax_cpu_el1_trampoline_start: u8;
    static __ax_cpu_el1_trampoline_end: u8;
    static __ax_cpu_el2_switch_start: u8;
    static __ax_cpu_el2_switch_end: u8;
    static __ax_cpu_el2_trampoline_start: u8;
    static __ax_cpu_el2_trampoline_end: u8;
}

/// Active EL1 stage-one translation parameters governing a `TTBR0_EL1` identity walk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct El1IdentityGeometry {
    /// Virtual-address width decoded from `TCR_EL1.T0SZ`.
    pub va_bits: u32,
    /// Effective physical-address width, bounded by `ID_AA64MMFR0_EL1.PARange`,
    /// `TCR_EL1.IPS`, and 48 bits for four-level 4 KiB translation.
    pub pa_bits: u32,
    /// Whether `TCR_EL1.EPD0` disables `TTBR0_EL1` translation walks.
    pub ttbr0_disabled: bool,
    /// Whether `TCR_EL1.TG0` selects the 4 KiB translation granule.
    pub tg0_is_4k: bool,
    /// Whether `TCR_EL1.A1` selects `TTBR1_EL1.ASID` instead of `TTBR0_EL1.ASID`.
    pub a1_uses_ttbr1_asid: bool,
    /// Raw `MAIR_EL1` attribute-indirection register value.
    pub mair: u64,
}

impl super::mmu::El1 {
    /// Reads the active EL1 stage-one parameters needed to place and encode a
    /// `TTBR0_EL1` identity-mapped trampoline table.
    ///
    /// Returns `None` if `ID_AA64MMFR0_EL1.PARange` or `TCR_EL1.IPS` carries a
    /// reserved encoding.
    pub fn identity_geometry() -> Option<El1IdentityGeometry> {
        let va_bits = 64u32.checked_sub(TCR_EL1.read(TCR_EL1::T0SZ) as u32)?;
        let mmfr0_pa_bits = decode_pa_range_bits(ID_AA64MMFR0_EL1.read(ID_AA64MMFR0_EL1::PARange))?;
        let tcr_ips_bits = decode_pa_range_bits(TCR_EL1.read(TCR_EL1::IPS))?;
        Some(El1IdentityGeometry {
            va_bits,
            pa_bits: mmfr0_pa_bits.min(tcr_ips_bits),
            ttbr0_disabled: TCR_EL1.is_set(TCR_EL1::EPD0),
            tg0_is_4k: TCR_EL1.matches_all(TCR_EL1::TG0::KiB_4),
            a1_uses_ttbr1_asid: TCR_EL1.is_set(TCR_EL1::A1),
            mair: MAIR_EL1.get(),
        })
    }

    /// Returns the position-independent AArch64 EL1 terminal trampoline stub.
    ///
    /// Entry ABI (at `VA == PA` in an identity-mapped 4 KiB EL1 page):
    /// - `x0`: opaque argument forwarded unchanged to the target entry (DTB PA).
    /// - `x1`: target kernel physical entry address.
    /// - Masks DAIF, disables `SCTLR_EL1.{M, C, I}`, cleans and invalidates
    ///   all data/unified cache levels up to `CLIDR_EL1.LoC` by set/way using
    ///   registers only (no stack, loads, stores, or calls), resets
    ///   `CSSELR_EL1`, executes `dsb sy`, invalidates local I-cache and TLB,
    ///   clears `x1..=x3`, and branches to `x1`.
    /// - Supports both standard 32-bit `CCSIDR_EL1` and `FEAT_CCIDX` 64-bit
    ///   `CCSIDR_EL1` encodings (selected via `ID_AA64MMFR2_EL1.CCIDX`) as well
    ///   as direct-mapped caches.
    /// - Intended strictly for a bare-metal single-CPU loader handoff that
    ///   holds exclusive ownership of the cache hierarchy, with EL1 set/way
    ///   maintenance permitted by higher exception levels.
    pub fn kernel_trampoline_bytes() -> &'static [u8] {
        let start = (&raw const __ax_cpu_el1_trampoline_start).addr();
        let end = (&raw const __ax_cpu_el1_trampoline_end).addr();
        let len = end
            .checked_sub(start)
            .expect("EL1 trampoline end precedes start");
        // SAFETY: `__ax_cpu_el1_trampoline_start..end` bounds the immutable,
        // position-independent machine-code stub emitted in this module.
        unsafe { core::slice::from_raw_parts(start as *const u8, len) }
    }

    /// Installs an owned `TTBR0_EL1` identity table and transfers execution
    /// through the copied trampoline stub to `entry_pa` with MMU and caches
    /// disabled, `x0 = arg0`, and `x1..=x3 = 0`.
    ///
    /// # Safety
    /// - Execute at EL1 as a bare-metal single-CPU loader with exclusive
    ///   ownership of the cache hierarchy, all competing CPUs, interrupts, and
    ///   DMA producers quiesced, and EL1 set/way cache maintenance permitted by
    ///   higher exception levels (for example, `HCR_EL2.TSW` clear); this
    ///   function never returns.
    /// - `identity_root` must be a valid 4 KiB-aligned stage-1 root whose
    ///   tables remain live, cleaned to PoC, and map `trampoline_pa` 1:1 with
    ///   global read-only executable Normal attributes matching `MAIR_EL1` and
    ///   `TCR_EL1` (ensuring safety even when `TCR_EL1.A1` selects
    ///   `TTBR1_EL1.ASID` or `SCTLR_EL1.WXN` is set).
    /// - `trampoline_pa` must hold a PoC-cleaned copy of
    ///   [`Self::kernel_trampoline_bytes`].
    /// - `entry_pa` and any data referenced via `arg0` must already be cleaned
    ///   and invalidated to PoC.
    pub unsafe fn enter_kernel_via_trampoline(
        identity_root: crate::PhysAddr,
        trampoline_pa: crate::PhysAddr,
        entry_pa: crate::PhysAddr,
        arg0: usize,
    ) -> ! {
        let space = crate::mmu::HardwareAddressSpace::new(identity_root, 0);
        // SAFETY: the caller quiesced competing CPUs, IRQs, and DMA, and
        // retains the PoC-cleaned identity tables, trampoline, and payload.
        unsafe {
            core::arch::asm!("msr daifset, #0xf", options(nostack));
            Self::write_user_address_space(space);
            Self::flush_tlb(None);
            super::asm::flush_icache_all();
            barrier::dsb(barrier::SY);
            barrier::isb(barrier::SY);
            core::arch::asm!(
                "br {trampoline}",
                trampoline = in(reg) trampoline_pa.as_usize(),
                in("x0") arg0,
                in("x1") entry_pa.as_usize(),
                options(noreturn, nostack),
            );
        }
    }
}

/// Active non-VHE EL2 stage-one translation parameters governing a
/// `TTBR0_EL2` transition table walk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct El2IdentityGeometry {
    /// Virtual-address width decoded from `TCR_EL2.T0SZ`.
    pub va_bits: u32,
    /// Effective physical-address width, bounded by `ID_AA64MMFR0_EL1.PARange`,
    /// `TCR_EL2.PS`, and 48 bits for four-level 4 KiB translation.
    pub pa_bits: u32,
    /// Whether `TCR_EL2.TG0` selects the 4 KiB translation granule.
    pub tg0_is_4k: bool,
    /// Whether `HCR_EL2.E2H` is set (Virtualization Host Extensions enabled).
    pub vhe_enabled: bool,
    /// Raw `MAIR_EL2` attribute-indirection register value.
    pub mair: u64,
}

impl super::mmu::El2 {
    /// Reads the active non-VHE EL2 stage-one parameters needed to place and
    /// encode a `TTBR0_EL2` transition table.
    ///
    /// Returns `None` if called outside EL2 or if `ID_AA64MMFR0_EL1.PARange` or
    /// `TCR_EL2.PS` carries a reserved encoding.
    pub fn identity_geometry() -> Option<El2IdentityGeometry> {
        if crate::registers::current_exception_level() != 2 {
            return None;
        }
        let va_bits = 64u32.checked_sub(TCR_EL2.read(TCR_EL2::T0SZ) as u32)?;
        let mmfr0_pa_bits = decode_pa_range_bits(ID_AA64MMFR0_EL1.read(ID_AA64MMFR0_EL1::PARange))?;
        let tcr_ps_bits = decode_pa_range_bits(TCR_EL2.read(TCR_EL2::PS))?;
        // HCR_EL2.E2H (bit 34) selects VHE register layouts.
        let vhe_enabled = (HCR_EL2.get() & (1 << 34)) != 0;
        Some(El2IdentityGeometry {
            va_bits,
            pa_bits: mmfr0_pa_bits.min(tcr_ps_bits),
            tg0_is_4k: TCR_EL2.matches_all(TCR_EL2::TG0::KiB_4),
            vhe_enabled,
            mair: MAIR_EL2.get(),
        })
    }

    /// Translates `va` through the active non-VHE EL2 stage-1 tables via
    /// `AT S1E2R`, returning the page-aligned physical address on success.
    ///
    /// Returns `None` if called outside EL2 or if the translation faults.
    pub fn translate_va(va: usize) -> Option<crate::PhysAddr> {
        if crate::registers::current_exception_level() != 2 {
            return None;
        }
        let par: u64;
        // SAFETY: `CurrentEL == 2` is verified above. Masking DAIF prevents an
        // exception handler from clobbering `PAR_EL1` between `at s1e2r` and
        // `mrs par_el1`; the previous DAIF state is restored immediately.
        unsafe {
            core::arch::asm!(
                "mrs {daif}, daif",
                "msr daifset, #0xf",
                "at s1e2r, {va}",
                "isb",
                "mrs {par}, par_el1",
                "msr daif, {daif}",
                daif = out(reg) _,
                va = in(reg) va,
                par = out(reg) par,
                options(nostack),
            );
        }
        if par & 1 != 0 {
            return None;
        }
        let pa = (par & 0x000f_ffff_ffff_f000) as usize;
        Some(crate::PhysAddr::from_usize(pa))
    }

    /// Returns the virtual address span `(start, end)` of the EL2 table-switch
    /// stub that must remain mapped at its live virtual address while
    /// `TTBR0_EL2` is replaced during terminal handoff.
    pub fn switch_stub_range() -> (usize, usize) {
        let start = (&raw const __ax_cpu_el2_switch_start).addr();
        let end = (&raw const __ax_cpu_el2_switch_end).addr();
        assert!(end > start, "EL2 switch stub range must be non-empty");
        (start, end)
    }

    /// Returns the position-independent non-VHE EL2 terminal trampoline stub.
    ///
    /// Entry ABI (at `VA == PA` in an identity-mapped 4 KiB EL2 page):
    /// - `x0`: opaque argument forwarded unchanged to the target entry (DTB PA).
    /// - `x1`: target kernel physical entry address.
    /// - Masks DAIF, clears stage-2 translation and EL2 traps (`HCR_EL2 = RW`,
    ///   `VTTBR_EL2 = 0`, `HSTR_EL2 = 0`, `CPTR_EL2 = 0x33ff`,
    ///   `MDCR_EL2 &= 0x1f`), disables and masks `CNTHP_CTL_EL2`, enables EL1
    ///   physical timer/counter access with zero `CNTVOFF_EL2`, disables
    ///   `SCTLR_EL2.{M, C, I}`, reuses the shared set/way cache maintenance to
    ///   LoC, invalidates I-cache plus EL2 and EL1&0 TLBs, clears `x1..=x3`,
    ///   and branches to `x1` while remaining at EL2.
    pub fn kernel_trampoline_bytes() -> &'static [u8] {
        let start = (&raw const __ax_cpu_el2_trampoline_start).addr();
        let end = (&raw const __ax_cpu_el2_trampoline_end).addr();
        let len = end
            .checked_sub(start)
            .expect("EL2 trampoline end precedes start");
        // SAFETY: `__ax_cpu_el2_trampoline_start..end` bounds the immutable,
        // position-independent machine-code stub emitted in this module.
        unsafe { core::slice::from_raw_parts(start as *const u8, len) }
    }

    /// Installs an owned `TTBR0_EL2` transition table and transfers execution
    /// through the live switch stub and copied trampoline to `entry_pa` at EL2
    /// with stage-2, HV traps, MMU, and caches disabled, `x0 = arg0`, and
    /// `x1..=x3 = 0`.
    ///
    /// # Safety
    /// - Execute at non-VHE EL2 (`HCR_EL2.E2H == 0`) as a bare-metal single-CPU
    ///   loader with exclusive ownership of the cache hierarchy and all
    ///   competing CPUs, interrupts, and DMA producers quiesced; this function
    ///   never returns.
    /// - `transition_root` must be a valid 4 KiB-aligned EL2 stage-1 root whose
    ///   tables remain live, cleaned to PoC, and map both every page covering
    ///   [`Self::switch_stub_range`] (at its live `VA -> PA`) and
    ///   `trampoline_pa` (at `VA == PA`) with read-only executable Normal
    ///   attributes matching `MAIR_EL2` and `TCR_EL2`.
    /// - `trampoline_pa` must hold a PoC-cleaned copy of
    ///   [`Self::kernel_trampoline_bytes`].
    /// - `entry_pa` and any data referenced via `arg0` must already be cleaned
    ///   and invalidated to PoC.
    pub unsafe fn enter_kernel_via_trampoline(
        transition_root: crate::PhysAddr,
        trampoline_pa: crate::PhysAddr,
        entry_pa: crate::PhysAddr,
        arg0: usize,
    ) -> ! {
        let (switch_va, _) = Self::switch_stub_range();
        // SAFETY: the caller quiesced competing CPUs, IRQs, and DMA, and
        // retains the PoC-cleaned transition tables (mapping both `switch_va`
        // and `trampoline_pa`), trampoline, and payload.
        unsafe {
            core::arch::asm!("msr daifset, #0xf", options(nostack));
            core::arch::asm!(
                "br {switch}",
                switch = in(reg) switch_va,
                in("x0") arg0,
                in("x1") entry_pa.as_usize(),
                in("x2") trampoline_pa.as_usize(),
                in("x3") transition_root.as_usize(),
                options(noreturn, nostack),
            );
        }
    }
}

const fn decode_pa_range_bits(encoded: u64) -> Option<u32> {
    match encoded {
        0 => Some(32),
        1 => Some(36),
        2 => Some(40),
        3 => Some(42),
        4 => Some(44),
        5 => Some(48),
        // Clamp 52-bit hardware to 48 bits to match four-level 4 KiB paging.
        6 => Some(48),
        _ => None,
    }
}
