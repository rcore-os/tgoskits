// Copyright 2025 The Axvisor Team
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use core::sync::atomic::{AtomicUsize, Ordering};

static ENTERED_CPUS: AtomicUsize = AtomicUsize::new(1);

const fn secondary_cpu_is_usable(cpu_id: usize, runtime_cpu_count: usize) -> bool {
    cpu_id < runtime_cpu_count
}

pub fn start_secondary_cpus(primary_cpu_id: usize) {
    let cpu_num = ax_percpu::cpu_num();
    assert_eq!(
        ax_plat::mem::cpu_shared_memory_model(),
        ax_plat::mem::CpuSharedMemoryModel::Coherent,
        "SMP requires coherent cacheable memory shared by all CPUs"
    );
    let secondaries = (0..cpu_num).filter(|&id| id != primary_cpu_id);
    for (started, id) in secondaries.enumerate() {
        debug!("starting CPU {id}...");
        ax_plat::power::cpu_boot(id);

        // ENTERED_CPUS includes the primary and all earlier secondaries.
        while ENTERED_CPUS.load(Ordering::Acquire) == started + 1 {
            core::hint::spin_loop();
        }
    }
}

/// Enters the shared runtime on a secondary CPU released by the platform.
pub fn start_secondary(boot: ax_plat::boot::SecondaryBoot) -> ! {
    let cpu_id = boot.cpu_id();
    // The platform may enter more harts than the runtime topology selected.
    // ax_percpu::cpu_num() is already min(platform_cpu_count, CPU_CAPACITY); use
    // that same limit for secondary admission and the BSP completion count.
    // This must precede per-CPU initialization, which indexes the final area.
    if !secondary_cpu_is_usable(cpu_id, ax_percpu::cpu_num()) {
        // This secondary CPU never joined the OS runtime and entered with
        // local IRQs masked; return it to platform firmware when supported
        // instead of parking it indefinitely in WFI.
        // SAFETY: `cpu_id` is a secondary CPU with local IRQs masked that has
        // not registered with the scheduler, IRQ, timer, or TLB subsystems.
        let _ = unsafe { ax_plat::power::cpu_off_current() };
        loop {
            ax_plat::arch::interrupt::wait_for_irqs();
        }
    }
    super::bootstrap::initialize_current_cpu(super::bootstrap::BootCpu::Secondary(boot));

    #[cfg(kernel_tls)]
    crate::thread::initialize_early_bootstrap_tls()
        .expect("failed to initialize secondary bootstrap TLS");

    ENTERED_CPUS.fetch_add(1, Ordering::Release);
    info!("Secondary CPU {cpu_id} started.");

    #[cfg(feature = "paging")]
    ax_mm::init_memory_management_secondary();
    super::bootstrap::initialize_scheduler_before_platform(
        || crate::thread::initialize_secondary(cpu_id),
        || ax_plat::init::init_later_secondary(cpu_id),
    )
    .expect("failed to initialize secondary task scheduler");

    #[cfg(any(feature = "ipi", feature = "wake-ipi"))]
    ax_irq::ipi::init();

    // Bring up local IRQ/IPI delivery before publishing INITED_CPUS so the
    // primary cannot enter user-visible init while remote CPUs still lack SGI
    // handlers or pending per-CPU IRQ enables.
    super::interrupt_bootstrap::init_cpu(cpu_id);

    #[cfg(feature = "paging")]
    let tlb_preparation = ax_mm::cache::prepare_current_cpu_tlb()
        .expect("secondary CPU failed to prepare TLB capability");

    // Complete architecture-local IPI readiness before the scheduler exposes
    // this CPU as a target. A scheduler safe point after publication may rearm
    // a physical self-doorbell even while bootstrap preemption is still held.
    #[cfg(any(feature = "ipi", feature = "wake-ipi"))]
    {
        ax_irq::ipi::mark_current_cpu_ready();
    }
    let online_cpu = crate::thread::publish_current_cpu_online()
        .expect("failed to publish secondary scheduler CPU");
    crate::thread::start_current_ktimer_service()
        .expect("failed to create secondary ktimer service");
    super::clock_event_runtime::enable_irqs_after_scheduler_online(online_cpu);
    #[cfg(feature = "paging")]
    ax_mm::cache::publish_current_cpu_tlb_ready(tlb_preparation)
        .expect("secondary CPU failed to publish TLB readiness");
    crate::guard::release_bootstrap_preemption();

    // Publishing a log record is safe as soon as the per-CPU area exists, but
    // waking the owner worker may select a run queue or send an IPI. Publish
    // that separate capability only after this CPU has completed every
    // scheduler, IRQ, and IPI prerequisite compiled into this runtime.
    #[cfg(feature = "drivers")]
    super::serial::mark_log_wake_ready(cpu_id);

    info!("Secondary CPU {cpu_id:x} init OK.");
    super::INITED_CPUS.fetch_add(1, Ordering::Release);

    while !super::is_init_ok() {
        core::hint::spin_loop();
    }
    crate::thread::run_idle();
}

#[cfg(test)]
mod tests {
    use super::secondary_cpu_is_usable;

    #[test]
    fn secondary_admission_uses_the_runtime_cpu_limit() {
        assert!(secondary_cpu_is_usable(0, 2));
        assert!(secondary_cpu_is_usable(1, 2));
        assert!(!secondary_cpu_is_usable(2, 2));
        assert!(!secondary_cpu_is_usable(7, 2));
    }
}
