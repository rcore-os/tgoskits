//! Per-CPU runtime IRQ registration.

pub(crate) fn init_current_cpu() {
    init_cpu(ax_percpu::this_cpu_id());
}

pub(crate) fn init_cpu(cpu_id: usize) {
    ax_irq::cpu_online(cpu_id).expect("failed to mark CPU online for IRQ framework");
    ax_irq::init_common_irq_handler();

    if ax_percpu::this_cpu_is_bsp() {
        let cpus = ax_irq::CpuMask::first_n(ax_percpu::cpu_num());
        ax_irq::request_percpu_irq(
            ax_time::irq_num(),
            cpus,
            crate::clock_event_runtime::timer_irq_handler,
        )
        .expect("failed to register timer IRQ handler");

        #[cfg(any(feature = "ipi", feature = "wake-ipi"))]
        ax_irq::request_percpu_irq(ax_irq::ipi_irq(), cpus, crate::ipi_delivery::irq_handler)
            .expect("failed to register IPI IRQ handler");
    }
}
