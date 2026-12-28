//! Boot-time platform runtime for TGOSKits.
//!
//! Discovers firmware-provided boot state, prepares memory and CPU-local
//! state, provides early interrupt and timer control, and transfers execution
//! to the kernel entry point.

#![no_std]
#![cfg_attr(not(test), no_main)]
#![cfg_attr(axtest_coverage, feature(coverage_attribute))]
#![deny(clippy::disallowed_methods, clippy::disallowed_types)]

#[allow(unused_imports)]
#[macro_use]
extern crate alloc;

#[macro_use]
extern crate core;

pub mod boot_resources;
#[cfg(any(not(target_os = "uefi"), feature = "efi-handoff"))]
mod dtb;
pub mod handoff;
#[cfg(not(target_os = "uefi"))]
pub mod kernel_image;

cfg_select! {
    not(target_os = "uefi") => {
        /// Early boot console and UART initialization.
        #[macro_use]
        pub mod console;

        #[cfg(target_arch = "loongarch64")]
        #[path = "arch/loongarch64/mod.rs"]
        /// Architecture-specific boot implementation.
        pub mod arch;

        #[cfg(target_arch = "aarch64")]
        #[path = "arch/aarch64/mod.rs"]
        /// Architecture-specific boot implementation.
        pub mod arch;

        #[cfg(target_arch = "x86_64")]
        #[path = "arch/x86_64/mod.rs"]
        /// Architecture-specific boot implementation.
        pub mod arch;

        #[cfg(target_arch = "riscv64")]
        #[path = "arch/riscv64/mod.rs"]
        /// Architecture-specific boot implementation.
        pub mod arch;

        #[cfg(any(target_arch = "loongarch64", test))]
        #[path = "arch/loongarch64/loongson.rs"]
        mod loongson;

        mod acpi;
        mod boot_cell;
        mod display;
        pub use display::{
            FirmwareScanout, draw_early_display, retire_early_display, take_early_display,
        };
        mod boot_payload;
        mod cmdline;
        pub(crate) mod consts;
        mod elf;
        mod entropy;
        mod entry;
        mod err;
        pub mod kexec;
        pub(crate) mod fdt;
        /// Boot-level interrupt controller and IRQ routing interfaces.
        pub mod irq;
        /// Physical memory discovery and boot page-table management.
        pub mod mem;
        /// CPU power control, secondary CPU startup, and system shutdown helpers.
        pub mod power;

        /// Symmetric multiprocessing startup and per-CPU metadata management.
        pub mod smp;
        mod source;
        /// System timer abstraction and deadline programming.
        pub mod timer;

        pub use acpi::rsdp_addr_phys;
        pub use boot_payload::{Initramfs, InitramfsPages, InitramfsRange, take_boot_initramfs};
        pub use cmdline::cmdline;
        pub use entropy::boot_entropy;
        pub use entry::initialize_primary_runtime;
        pub use fdt::{fdt_addr, fdt_addr_phys, fdt_bytes, platform_name};

        /// Firmware system table retained for use with the final kernel mapping.
        #[doc(hidden)]
        pub fn firmware_system_table() -> Option<core::ptr::NonNull<core::ffi::c_void>> {
            #[cfg(efi)]
            {
                source::efi::system_table().map(core::ptr::NonNull::cast)
            }
            #[cfg(not(efi))]
            {
                None
            }
        }
        pub use page_table_generic::*;
        pub use somehal_macros::entry;
        /// Declares the platform callback for a secondary CPU.
        ///
        /// ```no_run
        /// #[someboot::secondary_entry]
        /// fn secondary() {
        ///     let _cpu_index = meta.cpu_idx;
        /// }
        /// const _: unsafe extern "C" fn(&someboot::smp::PerCpuMeta) = __someboot_secondary;
        /// ```
        ///
        /// A callback declared as diverging must not fall through.
        ///
        /// ```compile_fail,E0308
        /// #[someboot::secondary_entry]
        /// fn secondary() -> ! {}
        /// ```
        pub use somehal_macros::someboot_secondary_entry as secondary_entry;

        use crate::{
            irq::IrqId,
            mem::PageTableInfo,
            power::{CpuOnError, SecondaryBootClock},
        };

        #[allow(unused)]
        /// Architecture-specific operations required by the boot runtime.
        pub trait ArchTrait {
            /// Page-table metadata type used for boot and kernel mappings.
            type P: TableMeta;
            /// Console implementation used during early boot.
            type Console: console::ArchConsoleOps;

            /// Converts a physical address into the architecture's direct-map
            /// virtual address.
            fn _va(paddr: usize) -> *mut u8;
            /// Converts an MMIO physical address into a virtual address.
            ///
            /// Architectures with a separate I/O window override this method;
            /// others reuse the direct map.
            fn _io(paddr: usize) -> *mut u8 {
                Self::_va(paddr)
            }
            /// Maps a device physical range for boot access when the
            /// architecture requires an explicit MMIO mapping.
            ///
            /// Returns `None` to delegate the mapping to the generic
            /// page-table-backed mapper.
            fn ioremap_device(_addr: usize, _size: usize) -> Option<*mut u8> {
                None
            }
            /// Converts an allocated per-CPU physical address into the virtual
            /// address used for that CPU's boot area.
            fn cpu_area_phys_to_virt(paddr: usize) -> *mut u8 {
                Self::_va(paddr)
            }

            /// Returns the hardware identifier of the calling CPU.
            fn cpu_current_hartid() -> usize;

            /// Transfers control to `entry` using `sp` as the stack pointer and
            /// does not return.
            ///
            /// The caller must ensure that the entry point and the complete
            /// stack range are mapped and that no live frames depend on the
            /// abandoned boot stack.
            fn jump_to(entry: usize, sp: usize) -> !;

            /// Initializes architecture-specific boot thread-local storage on
            /// the primary CPU.
            fn init_boot_tls() {}

            /// Initializes per-CPU trap state for a boot CPU.
            ///
            /// `is_primary` is true for the boot CPU and false for secondary
            /// CPUs.
            fn per_cpu_trap_init(is_primary: bool);
            /// Returns the address of the currently installed boot trap
            /// vector or descriptor table.
            fn trap_addr() -> usize;

            /// Translates a valid boot address using [`mem::virt_to_phys`].
            fn virt_to_phys(vaddr: *const u8) -> usize {
                crate::mem::virt_to_phys(vaddr)
            }

            /// Normalizes an address supplied by firmware into a canonical
            /// physical address for the boot memory manager.
            fn canonicalize_paddr(addr: usize) -> usize {
                addr
            }
            /// Reports whether user page tables must also contain kernel
            /// mappings for the current architecture.
            fn user_aspace_needs_kernel_mappings() -> bool {
                true
            }

            /// Returns the architecture's user and kernel virtual-address
            /// ranges.
            ///
            /// Returns an error if the configured hardware address width or
            /// user-space geometry is invalid or produces overlapping ranges.
            fn virtual_address_space()
            -> Result<mem::VirtualAddressSpaceLayout, mem::VirtualAddressSpaceError>;
            /// Reports whether `addr` lies in the kernel image's runtime
            /// virtual mapping.
            fn is_kernel_relocated_at(addr: usize) -> bool {
                // Flat-linked targets need no virtual image transition by default.
                // Architectures with a distinct runtime mapping override this method.
                crate::consts::VM_LOAD_ADDRESS == crate::consts::KERNEL_LOAD_ADDRESS
                    || (crate::consts::VM_LOAD_ADDRESS..usize::MAX).contains(&addr)
            }

            /// Reports whether paging is currently enabled on the calling CPU.
            fn is_mmu_enabled() -> bool;

            /// Returns the active kernel page-table root and ASID.
            fn kernel_page_table() -> PageTableInfo;
            /// Installs a kernel page-table root and ASID.
            fn set_kernel_page_table(val: PageTableInfo);
            #[cfg(uspace)]
            /// Returns the active user page-table root and ASID.
            fn user_page_table() -> PageTableInfo;
            #[cfg(uspace)]
            /// Installs a user page-table root and ASID.
            fn set_user_page_table(val: PageTableInfo);

            /// Powers off the platform and halts forever after the request is
            /// accepted.
            fn shutdown() -> !;
            /// Resets the platform and halts forever if reset is not supported
            /// or has not completed.
            fn reset() -> ! {
                Self::shutdown()
            }
            /// Returns the virtual address of the secondary-CPU entry stub.
            fn secondary_entry_fn_address() -> *const ();

            /// Returns the entry a secondary CPU calls once it runs at its final
            /// virtual address.
            ///
            /// The default is the shared secondary entry. An architecture that
            /// must install its final address-space root before any shared code
            /// runs overrides this with its own transition entry.
            fn secondary_kernel_entry_fn_address() -> *const () {
                crate::entry::secondary_entry as *const ()
            }

            /// Selects the page-table root recorded for secondary CPU startup.
            ///
            /// `None` keeps the boot root, which is what every architecture
            /// hands to a secondary CPU today and what a build without an
            /// independent final page table must keep. An architecture that
            /// keeps a smaller permanent root for the transition window returns
            /// that root; the caller reports that same decision as the boot
            /// root's retirement instead of republishing it elsewhere.
            fn secondary_boot_table_paddr(boot_table: usize, final_table: usize) -> Option<usize> {
                let _ = (boot_table, final_table);
                None
            }

            /// Delivers the architecture-specific wake request to one secondary CPU.
            ///
            /// # Safety
            /// The caller must own the startup transport until the target leaves
            /// the trampoline. `arg` must name the target's finalized physical
            /// boot metadata, and both it and `entry` must remain valid.
            unsafe fn kick_secondary_cpu(
                hartid: usize,
                entry: usize,
                arg: usize,
                clock: SecondaryBootClock,
            ) -> Result<(), CpuOnError>;

            /// Get the current timer tick count
            fn systimer_tick() -> usize;

            /// Applies a data-cache maintenance operation to a mapped range.
            ///
            /// `addr` is the range start and `size` is its length in bytes;
            /// the caller must provide a mapped range that does not wrap.
            fn dcache_range(op: DCacheOp, addr: usize, size: usize);

            /// Continues kernel entry using the firmware boot state.
            ///
            /// Returns `false` on architectures without EFI handoff.
            ///
            /// # Safety
            /// The caller must supply the firmware system table and the boot
            /// state required by the architecture. AArch64 requires the BSP
            /// to complete the firmware handoff in its original execution
            /// context before calling this entry. x86_64 and LoongArch64
            /// finish firmware preparation in their architecture entry path.
            unsafe fn efi_enter_kernel(_system_table: *const ::core::ffi::c_void) -> bool {
                false
            }
        }

        /// System-timer arming capability for architectures whose timer is hardware
        /// independent of the interrupt controller (Arm generic timer, RISC-V SBI
        /// timer, LoongArch TCG).
        ///
        /// The raw tick reader stays on [`ArchTrait`]. On x86_64, somehal owns TSC
        /// calibration and stability, and arms deadlines through the local APIC.
        ///
        /// Primitives are implemented per architecture; the provided methods carry
        /// the common implementations and may be overridden (LoongArch overrides the
        /// per-line IRQ pair for its multi-line ECFG semantics).
        pub trait SystimerArch: ArchTrait {
            /// Returns the system counter frequency in Hz.
            fn systimer_freq() -> usize;
            /// Reports whether the system counter is synchronized across CPUs.
            fn systimer_stability() -> timer::CounterStability;
            /// The boot-level IRQ line of the system timer.
            fn systimer_irq_id() -> IrqId;
            /// Enables the system timer hardware and leaves it ready for a new
            /// deadline.
            fn systimer_enable();
            /// Unmasks the system timer interrupt.
            fn systimer_irq_enable();
            /// Masks the system timer interrupt.
            fn systimer_irq_disable();
            /// Reports whether the system timer interrupt is currently unmasked.
            fn systimer_irq_is_enabled() -> bool;
            /// Programs one absolute deadline in the system-counter domain.
            fn systimer_set_deadline(deadline_ticks: u64);
            /// Returns whether IRQ claim must mask this source before controller EOI.
            fn systimer_requires_irq_quiesce() -> bool;
            /// Masks the source and discards its programmed one-shot event.
            fn systimer_cancel_oneshot();

            /// Restores a cancelled one-shot source and installs its next event.
            ///
            /// The default ordering matches edge-triggered sources. Level-triggered
            /// timers whose expired comparator can repend while unmasked must override
            /// this and install the new comparator first.
            fn systimer_resume_oneshot(deadline_ticks: u64) {
                Self::systimer_irq_enable();
                Self::systimer_set_deadline(deadline_ticks);
            }

            /// Acknowledge and clear the timer interrupt. Timers whose pending state
            /// clears on re-arming keep this default.
            fn systimer_ack() {}

            /// Whether one boot-level IRQ line is enabled. The common implementation
            /// knows only the system-timer line.
            fn irq_is_enabled(irq: IrqId) -> bool {
                irq == Self::systimer_irq_id() && Self::systimer_irq_is_enabled()
            }

            /// Enable or disable one boot-level IRQ line. The common implementation
            /// controls only the system-timer line and ignores others.
            fn irq_set_enable(irq: IrqId, enable: bool) {
                if irq == Self::systimer_irq_id() {
                    if enable {
                        Self::systimer_irq_enable();
                    } else {
                        Self::systimer_irq_disable();
                    }
                }
            }

            /// Arms a one-shot at an absolute system-counter deadline.
            fn set_next_event_at_ticks(deadline_ticks: u64) {
                Self::systimer_set_deadline(deadline_ticks);
            }

            /// Configure the system timer with the desired interval.
            fn set_next_event(interval: core::time::Duration) {
                const NANOS_PER_SEC: u128 = 1_000_000_000;
                let ticks =
                    (interval.as_nanos() * Self::systimer_freq() as u128 / NANOS_PER_SEC) as u64;
                let deadline = (Self::systimer_tick() as u64).saturating_add(ticks.max(1));
                Self::systimer_set_deadline(deadline);
            }
        }

        /// Firmware-backed per-CPU power-off and stopped-state query capability.
        ///
        /// Implemented only by architectures whose platform firmware provides
        /// self-stop and hardware power-state inspection (RISC-V SBI HSM and
        /// AArch64 PSCI). Architectures without this capability do not implement
        /// this trait; [`power::cpu_off_current`] and
        /// [`power::secondary_cpu_power_state`] select it at one compile-time
        /// dispatch point.
        #[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
        pub(crate) trait CpuOffArch: ArchTrait {
            /// Powers off the calling CPU through platform firmware.
            ///
            /// Never returns on success. Returns an error only if firmware
            /// rejects the request.
            ///
            /// # Safety
            /// Local interrupts must be masked on the calling CPU, runtime
            /// participation (scheduler, IRQ, timer, TLB) must have ended, and
            /// no live stack frames may expect execution to continue.
            unsafe fn cpu_off_current() -> power::CpuOffError;

            /// Queries the firmware-reported power state of hardware CPU `hartid`.
            fn cpu_power_state(hartid: usize) -> Result<power::CpuPowerState, power::CpuOffError>;
        }

        #[derive(Debug, Clone, Copy)]
        /// Data-cache maintenance operation applied to a memory range.
        pub enum DCacheOp {
            /// Write back dirty cache lines without invalidating clean lines.
            Clean,
            /// Discard cached copies without writing them back.
            Invalidate,
            /// Write back dirty lines and invalidate the affected cache lines.
            CleanInvalidate,
        }

        /// Finalizes secondary page-table metadata on the primary CPU.
        ///
        /// Returns whether the wide boot root has been retired. The primary
        /// switched roots and no later secondary startup can load the old one.
        ///
        /// # Safety
        /// Call once with local IRQs masked, after installing the primary page
        /// table and before any secondary can access its boot metadata.
        pub unsafe fn post_allocator() -> bool {
            smp::finalize_secondary_boot_metadata()
        }

        /// Returns boot arguments captured from FDT, UEFI load options, or built into the image.
        pub fn bootargs() -> Option<&'static str> {
            cmdline::cmdline()
        }

        /// Get the current kernel page table physical address and ASID
        pub fn kernel_page_table_paddr() -> usize {
            arch::Arch::kernel_page_table().addr
        }

        /// Installs a kernel page-table root at physical address `paddr` with
        /// ASID zero.
        pub fn set_kernel_page_table_paddr(paddr: usize) {
            arch::Arch::set_kernel_page_table(PageTableInfo {
                asid: 0,
                addr: paddr,
            });
        }

        #[cfg(uspace)]
        /// Returns the active user page-table root and ASID.
        pub fn user_page_table() -> PageTableInfo {
            arch::Arch::user_page_table()
        }

        #[cfg(uspace)]
        /// Installs the given user page-table root and ASID.
        pub fn set_user_page_table(pt: PageTableInfo) {
            arch::Arch::set_user_page_table(pt);
        }

        /// Entry point after enabling MMU
        fn prime_entry() -> ! {
            // The runtime entry publishes boot-owned state before enabling IRQs.
            ax_cpu::interrupt::disable_irqs();
            // SAFETY: the primary reached its final stack and mappings, and
            // relocation and the architecture's transition barriers are done.
            unsafe { console::finish_relocation() };
            println!("MMU ok...");
            #[cfg(target_arch = "aarch64")]
            arch::prepare_power();

            println!("Trap vector at {:#x}", arch::Arch::trap_addr());

            mem::print_memory_map();

            unsafe extern "C" {
                fn __someboot_main() -> !;
            }

            let entry = __someboot_main as *const () as usize;
            let sp = smp::primary_stack_top_virtual().expect("the primary boot stack is reserved");
            println!(
                "Jumping to main entry point at {:#x} with SP {:#p}",
                entry, sp as *const u8
            );
            arch::Arch::jump_to(entry, sp)
        }
    }
    _ => {}
}
