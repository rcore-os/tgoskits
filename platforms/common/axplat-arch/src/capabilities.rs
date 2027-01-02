use ax_cpu::{barrier, interrupt};

struct OfficialProcessor;

ax_plat::arch::interrupt::local_interrupts::impl_trait! {
    impl LocalInterrupts for OfficialProcessor {
        fn enable_irqs() {
            interrupt::enable_irqs();
        }

        fn disable_irqs() {
            interrupt::disable_irqs();
        }

        fn irqs_enabled() -> bool {
            interrupt::irqs_enabled()
        }

        fn wait_for_irqs() {
            interrupt::wait_for_irqs();
        }

        fn wait_for_irqs_disabled() {
            interrupt::wait_for_irqs_disabled();
        }

        fn halt() {
            interrupt::halt();
        }
    }
}

ax_plat::arch::barrier::processor_barriers::impl_trait! {
    impl ProcessorBarriers for OfficialProcessor {
        fn synchronize_page_table_writes() {
            barrier::synchronize_page_table_writes();
        }

        fn data_fence() {
            #[cfg(target_arch = "aarch64")]
            barrier::data_sync_system();
            #[cfg(not(target_arch = "aarch64"))]
            barrier::data_fence();
        }
    }
}
