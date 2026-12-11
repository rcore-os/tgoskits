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
pub mod handoff;

cfg_select! {
    not(target_os = "uefi") => {
        #[macro_use]
        pub mod console;

        #[cfg(target_arch = "loongarch64")]
        #[path = "arch/loongarch64/mod.rs"]
        pub mod arch;

        #[cfg(target_arch = "aarch64")]
        #[path = "arch/aarch64/mod.rs"]
        pub mod arch;

        #[cfg(target_arch = "x86_64")]
        #[path = "arch/x86_64/mod.rs"]
        pub mod arch;

        #[cfg(target_arch = "riscv64")]
        #[path = "arch/riscv64/mod.rs"]
        pub mod arch;

        mod acpi;
        mod boot_cell;
        mod boot_payload;
        mod cmdline;
        pub(crate) mod consts;
        #[cfg(efi)]
        mod efi_stub;
        mod elf;
        mod entropy;
        mod entry;
        mod err;
        pub(crate) mod fdt;
        pub mod irq;
        pub mod mem;
        pub mod power;

        pub mod smp;
        pub mod timer;

        pub use acpi::rsdp_addr_phys;
        pub use boot_payload::{Initramfs, InitramfsPages, InitramfsRange, take_boot_initramfs};
        pub use cmdline::cmdline;
        pub use entropy::boot_entropy;
        pub use entry::initialize_primary_runtime;
        pub use fdt::{fdt_addr, fdt_addr_phys, platform_name};

        /// Firmware system table retained for use with the final kernel mapping.
        #[doc(hidden)]
        pub fn firmware_system_table() -> Option<core::ptr::NonNull<core::ffi::c_void>> {
            #[cfg(efi)]
            {
                efi_stub::system_table().map(core::ptr::NonNull::cast)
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
        pub trait ArchTrait {
            type P: TableMeta;
            type Console: console::ArchConsoleOps;

            fn _va(paddr: usize) -> *mut u8;
            fn _io(paddr: usize) -> *mut u8 {
                Self::_va(paddr)
            }
            fn ioremap_device(_addr: usize, _size: usize) -> Option<*mut u8> {
                None
            }
            fn cpu_area_phys_to_virt(paddr: usize) -> *mut u8 {
                Self::_va(paddr)
            }

            fn cpu_current_hartid() -> usize;

            fn jump_to(entry: usize, sp: usize) -> !;

            fn init_boot_tls() {}

            fn per_cpu_trap_init(is_primary: bool);
            fn trap_addr() -> usize;

            fn virt_to_phys(vaddr: *const u8) -> usize;

            fn canonicalize_paddr(addr: usize) -> usize {
                addr
            }
            fn user_aspace_needs_kernel_mappings() -> bool {
                true
            }

            fn virtual_address_space()
            -> Result<mem::VirtualAddressSpaceLayout, mem::VirtualAddressSpaceError>;
            fn is_kernel_relocated_at(addr: usize) -> bool {
                (crate::consts::VM_LOAD_ADDRESS..usize::MAX).contains(&addr)
            }

            fn is_mmu_enabled() -> bool;

            fn kernel_page_table() -> PageTableInfo;
            fn set_kernel_page_table(val: PageTableInfo);
            #[cfg(uspace)]
            fn user_page_table() -> PageTableInfo;
            #[cfg(uspace)]
            fn set_user_page_table(val: PageTableInfo);

            fn shutdown() -> !;
            fn reset() -> ! {
                Self::shutdown()
            }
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
            /// The default returns the boot root, which is the root every
            /// architecture currently hands to a secondary CPU. An architecture
            /// that keeps a smaller permanent root for the transition window
            /// returns that root instead; a build without an independent final
            /// page table keeps the boot root and publishes no transition
            /// eligibility.
            fn secondary_boot_table_paddr(boot_table: usize, final_table: usize) -> usize {
                let _ = final_table;
                boot_table
            }

            /// Publishes the architecture facts implied by the finalized records.
            ///
            /// The default publishes nothing: a build without a minimal
            /// transition root keeps starting secondaries on the boot root.
            fn publish_secondary_boot_metadata(boot_table: usize, final_table: usize) {
                let _ = (boot_table, final_table);
            }

            /// Reports whether this architecture retired its initial wide boot
            /// root as the root for later CPU startup.
            fn initial_wb_root_retired() -> bool {
                false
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

            fn dcache_range(op: DCacheOp, addr: usize, size: usize);

            /// Prepare cached pages before creating an uncached DMA alias.
            fn dma_coherent_before_map_uncached(addr: usize, size: usize) {
                Self::dcache_range(DCacheOp::CleanInvalidate, addr, size);
            }

            /// Order accesses before removing an uncached DMA alias.
            fn dma_coherent_before_unmap_uncached(_addr: usize, _size: usize) {}

            /// Complete ordering after a DMA coherent alias update.
            fn dma_coherent_after_mapping_update() {}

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
            fn systimer_enable();
            fn systimer_irq_enable();
            fn systimer_irq_disable();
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

        #[derive(Debug, Clone, Copy)]
        pub enum DCacheOp {
            Clean,
            Invalidate,
            CleanInvalidate,
        }

        /// Finalizes secondary page-table metadata on the primary CPU.
        ///
        /// # Safety
        /// Call once with local IRQs masked, after installing the primary page
        /// table and before any secondary can access its boot metadata.
        pub unsafe fn post_allocator() {
            smp::finalize_secondary_boot_metadata();
        }

        /// Returns boot arguments captured from FDT, UEFI load options, or built into the image.
        pub fn bootargs() -> Option<&'static str> {
            cmdline::cmdline()
        }

        /// Reports whether the boot CPU retired the initial wide boot page table
        /// as the root for later CPU startup.
        ///
        /// Only the AArch64 boot path carries this fact. It becomes `true` once
        /// the primary installed a final root that differs from the boot root and
        /// every reachable secondary boot record names the minimal transition
        /// root. A build without an independent final page table keeps starting
        /// secondaries on the boot root and stays `false`.
        ///
        /// The value proves that no later CPU startup loads the wide boot root.
        /// It says nothing about TLB invalidation on CPUs that already run.
        pub fn initial_wb_root_retired() -> bool {
            arch::Arch::initial_wb_root_retired()
        }

        /// Get the current kernel page table physical address and ASID
        pub fn kernel_page_table_paddr() -> usize {
            arch::Arch::kernel_page_table().addr
        }

        pub fn set_kernel_page_table_paddr(paddr: usize) {
            arch::Arch::set_kernel_page_table(PageTableInfo {
                asid: 0,
                addr: paddr,
            });
        }

        #[cfg(uspace)]
        pub fn user_page_table() -> PageTableInfo {
            arch::Arch::user_page_table()
        }

        #[cfg(uspace)]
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

            // mem::init_after_mmu();
            mem::memory_map_setup();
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
