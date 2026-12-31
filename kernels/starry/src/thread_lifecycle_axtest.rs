//! Real user-capable resource preparation without entering an untrusted ABI.
use alloc::sync::Arc;
use core::sync::atomic::{AtomicUsize, Ordering};

use ax_runtime::thread::{
    TaskAddressSpace, UserContextOptions, builder,
    creation_probe::{CreationEvent as E, CreationStage as S, ThreadCreationProbe},
    prepare_user_thread,
};
use ax_std::os::arceos::task as ax_task;
use ax_task::{runtime::RuntimeStatus, thread::TaskError};

struct MmOwner(Arc<AtomicUsize>);
impl Drop for MmOwner {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::Release);
    }
}

#[axtest::axtest]
fn user_context_resource_failure_rollback() {
    // The bootstrap owns the kernel table for the whole test. Failed contexts
    // never install this root or enter user mode; no fake runtime is involved.
    let root = ax_mm::kernel_page_table_root();
    let cases: &[(S, &[E])] = &[
        (S::Mm, &[E::Mm]),
        (S::Stack, &[E::Mm, E::Stack]),
        (S::Tls, &[E::Mm, E::Stack, E::Tls, E::DropStack]),
        (
            S::Context,
            &[E::Mm, E::Stack, E::Tls, E::Context, E::DropStack],
        ),
        (
            S::Fp,
            &[
                E::Mm,
                E::Stack,
                E::Tls,
                E::Context,
                E::Fp,
                E::DropContext,
                E::DropStack,
            ],
        ),
        (
            S::Bind,
            &[
                E::Mm,
                E::Stack,
                E::Tls,
                E::Context,
                E::Fp,
                E::Bind,
                E::DropContext,
                E::DropStack,
            ],
        ),
    ];
    for &(stage, expected) in cases {
        let drops = Arc::new(AtomicUsize::new(0));
        let probe = ThreadCreationProbe::fail_at(stage).unwrap();
        let result = TaskAddressSpace::new(root, MmOwner(Arc::clone(&drops))).and_then(|mm| {
            // SAFETY: every configured fault precedes publication. Even if
            // construction unexpectedly succeeds, the closure cannot enter
            // user mode and dropping its token cancels first activation.
            unsafe {
                prepare_user_thread(
                    builder("user-rollback".into()),
                    || panic!("failed user context became runnable"),
                    UserContextOptions::new(mm),
                )
            }
        });
        assert!(
            matches!(result, Err(TaskError::RuntimeFailure(code))
            if code == RuntimeStatus::NoMemory as u32),
            "failure at {stage:?}"
        );
        assert_eq!(probe.events(), expected, "user rollback order at {stage:?}");
        assert_eq!(
            drops.load(Ordering::Acquire),
            1,
            "MM owner leaked at {stage:?}"
        );
    }
}

#[axtest::axtest]
fn user_context_heap_failure_rollback() {
    use ax_task::thread::ThreadAllocationProbe;
    let root = ax_mm::kernel_page_table_root();
    let prepare = |drops: Arc<AtomicUsize>| {
        TaskAddressSpace::new(root, MmOwner(drops)).and_then(|mm| {
            // SAFETY: the kernel root is permanent, and the entry never enters
            // user mode. Every failed allocation remains before publication.
            unsafe {
                prepare_user_thread(
                    builder("user-heap-rollback".into()),
                    || {},
                    UserContextOptions::new(mm),
                )
            }
        })
    };
    let probe = ThreadAllocationProbe::fail_at(usize::MAX).unwrap();
    let prepared = prepare(Arc::new(AtomicUsize::new(0))).unwrap();
    let attempts = probe.attempts();
    assert!(attempts > 0);
    drop(probe);
    let handle = prepared.thread_handle();
    drop(prepared);
    handle.join().unwrap();
    for fail_at in 0..attempts {
        let drops = Arc::new(AtomicUsize::new(0));
        let probe = ThreadAllocationProbe::fail_at(fail_at).unwrap();
        let result = prepare(Arc::clone(&drops));
        assert!(
            matches!(result, Err(TaskError::RuntimeFailure(code))
            if code == RuntimeStatus::NoMemory as u32),
            "user heap allocation {fail_at}"
        );
        let error = match result {
            Err(error) => error,
            Ok(_) => unreachable!("allocation fault must fail preparation"),
        };
        let api_error: ax_io::IoError = ax_std::os::arceos::api::ApiError::Task(error).into();
        assert_eq!(
            (api_error, crate::StarryError::from(error).linux_errno()),
            (ax_io::IoError::NoMemory, syscalls::Errno::ENOMEM),
            "allocation failure must preserve ENOMEM across public error boundaries"
        );
        assert_eq!(probe.attempts(), fail_at + 1);
        drop(probe);
        assert_eq!(
            drops.load(Ordering::Acquire),
            1,
            "MM owner leaked at allocation {fail_at}"
        );
    }
}

#[axtest::axtest]
fn user_kernel_mm_switch_matrix() {
    use ax_task::{
        sched::{CpuSet, RtPriority, SchedulePolicy},
        sync::Semaphore,
        thread::current,
    };
    let cpu = ax_percpu::this_cpu_id();
    let mut affinity = CpuSet::empty(ax_percpu::cpu_num());
    assert!(affinity.insert(ax_task::sched::CpuId::new(cpu as u32)));
    let original_affinity = current::current_thread_handle()
        .unwrap()
        .affinity()
        .unwrap();
    current::set_current_thread_affinity(affinity.clone()).unwrap();
    let (lazy_mm, lazy_backing, lazy_root) = seed_managed_lazy_mm(&affinity, cpu);
    let root = ax_mm::kernel_page_table_root();
    let before = ax_runtime::thread::creation_probe::mm_switch_counts();
    let gate = Arc::new(Semaphore::new(0));
    let entered = Arc::new(AtomicUsize::new(0));
    let mut handles = alloc::vec::Vec::new();
    let mut mm_drops = alloc::vec::Vec::new();
    // Equal-priority FIFO yields form U -> U -> K -> K -> U. Pinning
    // prevents the four contexts from running concurrently on different CPUs.
    for user in [true, true, false, false] {
        let gate = Arc::clone(&gate);
        let entered = Arc::clone(&entered);
        let entry = move || {
            assert!(
                ax_cpu::interrupt::irqs_enabled(),
                "first switch tail retained IRQ ownership"
            );
            current::validate_blocking_context().unwrap();
            gate.down().unwrap();
            for _ in 0..3 {
                if user {
                    assert_eq!(ax_cpu::mmu::read_user_page_table(), root);
                }
                entered.fetch_add(1, Ordering::Release);
                current::yield_current_cpu().unwrap();
                assert!(
                    ax_cpu::interrupt::irqs_enabled(),
                    "resumed switch retained IRQ ownership"
                );
                current::validate_blocking_context().unwrap();
            }
        };
        let builder = builder("mm-switch-matrix".into())
            .affinity(affinity.clone())
            .policy(SchedulePolicy::fifo(RtPriority::new(80).unwrap()));
        let prepared = if user {
            let drops = Arc::new(AtomicUsize::new(0));
            let mm = TaskAddressSpace::new(root, MmOwner(Arc::clone(&drops))).unwrap();
            mm_drops.push(drops);
            // SAFETY: the permanently owned kernel root remains valid through
            // every active-MM lease. These test contexts never enter user mode.
            unsafe { prepare_user_thread(builder, entry, UserContextOptions::new(mm)) }.unwrap()
        } else {
            builder.prepare(entry).unwrap()
        };
        handles.push(prepared.publish().unwrap());
    }
    {
        let _guard = ax_std::os::arceos::guard::PreemptIrqSaveGuard::new();
        for _ in 0..4 {
            gate.up().unwrap();
        }
    }
    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(entered.load(Ordering::Acquire), 12);
    wait_for_mm_drop(&mm_drops[0]);
    assert_eq!(
        mm_drops[1].load(Ordering::Acquire),
        0,
        "kernel lazy-MM must retain the last user MM after its thread exits"
    );
    let replacement = TaskAddressSpace::new(root, ()).unwrap();
    // SAFETY: the kernel table remains permanently owned, and this closure
    // never enters user mode. A different MM identity ends the previous lease.
    let replacement = unsafe {
        prepare_user_thread(
            builder("replace-lazy-mm".into()).affinity(affinity),
            || {},
            UserContextOptions::new(replacement),
        )
    }
    .unwrap()
    .publish()
    .unwrap();
    replacement.join().unwrap();
    wait_for_mm_drop(&mm_drops[1]);
    verify_and_reclaim_managed_lazy_mm(lazy_mm, lazy_backing, lazy_root, cpu);
    current::set_current_thread_affinity(original_affinity).unwrap();
    let after = ax_runtime::thread::creation_probe::mm_switch_counts();
    for (index, label) in ["KK", "KU", "UK", "UU"].iter().enumerate() {
        assert!(
            after[index] > before[index],
            "missing MM transition {label}"
        );
    }
}

fn seed_managed_lazy_mm(
    affinity: &ax_task::sched::CpuSet,
    cpu: usize,
) -> (
    crate::MmHandle,
    alloc::sync::Weak<crate::sync::Mutex<crate::mm::AddrSpace>>,
    ax_memory_addr::PhysAddr,
) {
    let mut aspace = crate::mm::AddrSpace::new_empty(
        ax_memory_addr::VirtAddr::from_usize(0x1000),
        0x1000,
    )
    .unwrap();
    crate::mm::copy_from_kernel(&mut aspace).unwrap();
    let aspace = Arc::new(crate::sync::Mutex::new(aspace));
    let backing = Arc::downgrade(&aspace);
    let mm = crate::MmHandle::from_arc(aspace).unwrap();
    let user_mm = mm.scheduler_address_space().unwrap();
    let lazy_root = mm.installed().root();
    // SAFETY: `user_mm` holds a real managed address space whose kernel half is
    // mapped. The thread stays in kernel mode and only installs and detaches the MM.
    let handle = unsafe {
        prepare_user_thread(
            builder("seed-lazy-mm".into()).affinity(affinity.clone()),
            move || {
                assert_eq!(ax_cpu::mmu::read_user_page_table(), lazy_root);
                ax_runtime::thread::detach_current_address_space().unwrap();
            },
            UserContextOptions::new(user_mm),
        )
    }
    .unwrap()
    .publish()
    .unwrap();
    handle.join().unwrap();
    assert_ne!(
        mm.active_cpu_mask() & (1usize << cpu),
        0,
        "CPU must retain the managed lazy MM before switch matrix"
    );
    (mm, backing, lazy_root)
}

fn verify_and_reclaim_managed_lazy_mm(
    lazy_mm: crate::MmHandle,
    lazy_backing: alloc::sync::Weak<crate::sync::Mutex<crate::mm::AddrSpace>>,
    lazy_root: ax_memory_addr::PhysAddr,
    cpu: usize,
) {
    assert_eq!(
        lazy_mm.active_cpu_mask() & (1usize << cpu),
        0,
        "switch matrix must deactivate the preceding managed lazy MM"
    );
    assert_ne!(
        ax_cpu::mmu::read_user_page_table(),
        lazy_root,
        "CPU must leave a deactivated managed MM hardware root before retirement"
    );
    drop(lazy_mm);
    let start = ax_task::runtime::task_runtime::monotonic_now().as_nanos();
    while lazy_backing.upgrade().is_some() {
        let _ = crate::mm::reap_retired(usize::MAX);
        assert!(
            ax_task::runtime::task_runtime::monotonic_now().as_nanos() - start < 2_000_000_000,
            "preceding managed lazy MM did not reclaim cleanly"
        );
        ax_task::thread::current::yield_current_cpu().unwrap();
    }
}

fn wait_for_mm_drop(drops: &AtomicUsize) {
    let start = ax_task::runtime::task_runtime::monotonic_now().as_nanos();
    while drops.load(Ordering::Acquire) == 0 {
        assert!(
            ax_task::runtime::task_runtime::monotonic_now().as_nanos() - start < 2_000_000_000,
            "inactive MM did not reach task-context reclamation"
        );
        ax_task::thread::current::yield_current_cpu().unwrap();
    }
    assert_eq!(
        drops.load(Ordering::Acquire),
        1,
        "MM owner released more than once"
    );
}

#[axtest::axtest]
fn idle_cpu_cycle_rejection_retains_active_mm() {
    use ax_runtime::thread::creation_probe::{
        request_idle_cpu_round_trip, take_idle_cpu_round_trip_result,
    };
    use ax_task::{
        sched::{CpuId, CpuSet},
        thread::current,
    };
    assert!(ax_percpu::cpu_num() > 1, "idle MM cycle requires SMP");
    let original = current::current_thread_handle()
        .unwrap()
        .affinity()
        .unwrap();
    let mut coordinator = CpuSet::empty(ax_percpu::cpu_num());
    coordinator.insert(CpuId::new(0));
    current::set_current_thread_affinity(coordinator).unwrap();
    let mut target = CpuSet::empty(ax_percpu::cpu_num());
    target.insert(CpuId::new(1));
    let drops = Arc::new(AtomicUsize::new(0));
    let mm = TaskAddressSpace::new(
        ax_mm::kernel_page_table_root(),
        MmOwner(Arc::clone(&drops)),
    )
    .unwrap();
    // SAFETY: the permanent kernel root remains live, and the closure never
    // enters user mode. The runtime owns the real per-CPU active-MM lease.
    let handle = unsafe {
        prepare_user_thread(
            builder("offline-active-mm".into()).affinity(target),
            || {},
            UserContextOptions::new(mm),
        )
    }
    .unwrap()
    .publish()
    .unwrap();
    handle.wait().unwrap();
    let start = ax_task::runtime::task_runtime::monotonic_now().as_nanos();
    while !handle.execution_reclaimed() {
        assert!(ax_task::runtime::task_runtime::monotonic_now().as_nanos() - start < 2_000_000_000);
        current::yield_current_cpu().unwrap();
    }
    handle.join().unwrap();
    assert_eq!(
        drops.load(Ordering::Acquire),
        0,
        "idle must retain active MM before offline"
    );
    request_idle_cpu_round_trip(1).unwrap();
    loop {
        if let Some(result) = take_idle_cpu_round_trip_result() {
            assert!(
                !result,
                "Starry pinned stopper workers must prevent CPU offline"
            );
            assert_eq!(
                drops.load(Ordering::Acquire),
                0,
                "rejected offline released active MM"
            );
            break;
        }
        assert!(ax_task::runtime::task_runtime::monotonic_now().as_nanos() - start < 2_000_000_000);
        current::yield_current_cpu().unwrap();
    }
    let mut target = CpuSet::empty(ax_percpu::cpu_num());
    target.insert(CpuId::new(1));
    let mm = TaskAddressSpace::new(ax_mm::kernel_page_table_root(), ()).unwrap();
    // SAFETY: the permanent kernel root is live and this closure stays in kernel mode.
    unsafe {
        prepare_user_thread(
            builder("after-offline-rejection".into()).affinity(target),
            || {},
            UserContextOptions::new(mm),
        )
    }
    .unwrap()
    .publish()
    .unwrap()
    .join()
    .unwrap();
    wait_for_mm_drop(&drops);
    current::set_current_thread_affinity(original).unwrap();
}
