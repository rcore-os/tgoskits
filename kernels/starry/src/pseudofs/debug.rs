use alloc::sync::Arc;

use super::{DirMaker, DirSchema, SimpleDir, SimpleFile, SimpleFs};

const DEBUGFS_MAGIC: u32 = 0x64626720;

/// Create a new debugfs filesystem.
pub fn new_debugfs() -> axfs_ng_vfs::Filesystem {
    // TODO: update fs_type
    SimpleFs::new_with(
        ax_fs_ng::filesystem_domain(),
        "debugfs".into(),
        DEBUGFS_MAGIC,
        debugfs_builder,
    )
}

fn debugfs_builder(fs: Arc<SimpleFs>) -> DirMaker {
    let mut root = DirSchema::new();
    root.add(
        "serial_irq",
        SimpleFile::new_regular(fs.clone(), || Ok(render_serial_irq())),
    );
    let tracing = crate::tracepoint::init_tracing_dir(fs.clone());
    root.add("tracing", tracing);
    root.add(
        "net_queue",
        SimpleFile::new_regular(fs.clone(), || Ok(render_net_queue())),
    );
    #[cfg(feature = "ax210-pcap")]
    if let Some(capture) = ax_driver::net::ax210_pcap::current() {
        pcap::install(&mut root, &fs, capture);
    }
    #[cfg(feature = "uaccess-lock-regression")]
    root.add(
        "uaccess_lock_regression",
        SimpleFile::new_regular(
            fs.clone(),
            super::RwFile::new(
                |operation| -> axfs_ng_vfs::VfsResult<Option<alloc::vec::Vec<u8>>> {
                    match operation {
                        super::SimpleFileOperation::Read => Ok(Some(alloc::vec![
                            0;
                            crate::mm::observe_user_copy_test_state()
                        ])),
                        super::SimpleFileOperation::Write(b"hold") => {
                            if crate::mm::hold_address_space_until_user_copy() {
                                Ok(None)
                            } else {
                                Err(axfs_ng_vfs::VfsError::InvalidInput)
                            }
                        }
                        super::SimpleFileOperation::Write(_) => {
                            Err(axfs_ng_vfs::VfsError::InvalidInput)
                        }
                    }
                },
            ),
        ),
    );
    #[cfg(feature = "qperf-metrics")]
    root.add(
        "scheduler_metrics",
        SimpleFile::new_regular(fs.clone(), || Ok(render_scheduler_metrics())),
    );
    #[cfg(feature = "qperf-metrics")]
    root.add(
        "file_lock_metrics",
        SimpleFile::new_regular(
            fs.clone(),
            || Ok(crate::syscall::render_file_lock_metrics()),
        ),
    );
    SimpleDir::new_maker(fs, Arc::new(root))
}

/// Renders UART callback counters for the runtime ports with a TTY number.
fn render_serial_irq() -> alloc::string::String {
    use core::fmt::Write;

    let mut output = alloc::string::String::from("# tty handled_irqs rx_irqs\n");
    for port in ax_runtime::serial::runtimes() {
        if let Some(number) = ax_runtime::console::tty_number(port) {
            writeln!(
                output,
                "ttyS{number} {} {}",
                port.handled_irq_count(),
                port.rx_irq_count()
            )
            .expect("write to String cannot fail");
        }
    }
    output
}

/// Column order shared by the `net_queue` header and every record.
const NET_QUEUE_COLUMNS: [&str; 16] = [
    "discovery_order",
    "group",
    "interface",
    "owner_cpu",
    "irq",
    "schedule",
    "missed",
    "poll_batches",
    "budget_exhaustion",
    "spurious",
    "probe_deferred",
    "rearm_race",
    "last_irq_cpu",
    "last_poll_cpu",
    "irq_to_poll_remote_wake",
    "rx_drops",
];

/// Renders `/sys/kernel/debug/net_queue`: one header line and one line per poll
/// group, each with the group's stable identity followed by its counters.
///
/// The first column is the device's discovery order, which is not the published
/// interface order shown by the `interface` column.  A field that has no value
/// yet (interface not bound, CPU never recorded) reads as `-`, and a body with
/// nothing but the header means the runtime has not been published.  This is a
/// diagnostic view, not a stable ABI.
fn render_net_queue() -> alloc::string::String {
    render_queue_snapshots(&ax_net::net_queue_snapshots(), |interface| {
        ax_net::interface_by_id(interface).map(|info| info.name)
    })
}

fn render_queue_snapshots(
    snapshots: &[ax_net::NetQueueSnapshot],
    resolve_interface: impl Fn(ax_net::InterfaceId) -> Option<alloc::string::String>,
) -> alloc::string::String {
    use core::fmt::Write;

    let mut output = alloc::string::String::from("#");
    for column in NET_QUEUE_COLUMNS {
        output.push(' ');
        output.push_str(column);
    }
    output.push('\n');

    for snapshot in snapshots {
        let identity = snapshot.identity;
        let stats = snapshot.stats;
        let interface = snapshot
            .interface
            .and_then(&resolve_interface)
            .unwrap_or_else(|| alloc::string::String::from("-"));
        write!(
            output,
            "{} {} {} {} {} {} {} {} {} {} {} {} ",
            identity.discovery_order,
            identity.group_id.get(),
            interface,
            identity.owner_cpu,
            stats.irq,
            stats.schedule,
            stats.missed,
            stats.poll_batches,
            stats.budget_exhaustion,
            stats.spurious,
            stats.probe_deferred,
            stats.rearm_race,
        )
        .expect("write to String cannot fail");
        render_optional_cpu(&mut output, stats.last_irq_cpu);
        output.push(' ');
        render_optional_cpu(&mut output, stats.last_poll_cpu);
        writeln!(
            output,
            " {} {}",
            stats.irq_to_poll_remote_wake, stats.rx_drops
        )
        .expect("write to String cannot fail");
    }
    output
}

fn render_optional_cpu(output: &mut alloc::string::String, cpu: Option<usize>) {
    use core::fmt::Write;

    match cpu {
        Some(cpu) => write!(output, "{cpu}").expect("write to String cannot fail"),
        None => output.push('-'),
    }
}

#[cfg(feature = "qperf-metrics")]
fn render_scheduler_metrics() -> alloc::string::String {
    use core::fmt::Write;

    let metrics = ax_runtime::diagnostics::qperf_runtime_scheduler_metrics_snapshot();
    let task = metrics.task;
    let pipe = crate::file::pipe_qperf_metrics_snapshot();
    let mut output = alloc::string::String::new();
    writeln!(
        output,
        "switch_phase_scheduler_count {}",
        task.switch_phase_scheduler_count
    )
    .unwrap();
    writeln!(
        output,
        "switch_phase_scheduler_total_ns {}",
        task.switch_phase_scheduler_total_ns
    )
    .unwrap();
    writeln!(
        output,
        "switch_phase_prepare_count {}",
        task.switch_phase_prepare_count
    )
    .unwrap();
    writeln!(
        output,
        "switch_phase_prepare_total_ns {}",
        task.switch_phase_prepare_total_ns
    )
    .unwrap();
    writeln!(
        output,
        "switch_phase_runtime_tail_count {}",
        task.switch_phase_runtime_tail_count
    )
    .unwrap();
    writeln!(
        output,
        "switch_phase_runtime_tail_total_ns {}",
        task.switch_phase_runtime_tail_total_ns
    )
    .unwrap();
    writeln!(
        output,
        "switch_phase_owner_tail_count {}",
        task.switch_phase_owner_tail_count
    )
    .unwrap();
    writeln!(
        output,
        "switch_phase_owner_tail_total_ns {}",
        task.switch_phase_owner_tail_total_ns
    )
    .unwrap();
    for (index, name) in [
        "account",
        "put_prev",
        "pick",
        "handoff",
        "rq_commit",
        "dispatch",
        "selection_tail",
        "frame_enter",
        "facade_setup",
        "owner_schedule",
        "owner_drain",
        "rq_begin",
        "rq_preflight",
        "rq_lock",
        "rq_clock",
        "rq_clock_source",
        "rq_irq_time",
        "prepare_entry",
        "prepare_mm",
        "prepare_binding",
        "prepare_arch",
        "raw_switch",
        "incoming_binding",
        "owner_runtime_publish",
        "owner_finish_prev",
        "owner_consume_handoff",
        "switch_validate",
        "switch_trace",
        "switch_out_hook",
        "switch_plan",
    ]
    .into_iter()
    .enumerate()
    {
        writeln!(
            output,
            "switch_scheduler_detail_{name}_count {}",
            task.switch_scheduler_detail_count[index]
        )
        .unwrap();
        writeln!(
            output,
            "switch_scheduler_detail_{name}_total_ns {}",
            task.switch_scheduler_detail_total_ns[index]
        )
        .unwrap();
    }
    writeln!(output, "pipe_read_calls {}", pipe.read_calls).unwrap();
    writeln!(output, "pipe_read_waits {}", pipe.read_waits).unwrap();
    writeln!(output, "pipe_read_bytes {}", pipe.read_bytes).unwrap();
    writeln!(output, "pipe_write_calls {}", pipe.write_calls).unwrap();
    writeln!(output, "pipe_write_waits {}", pipe.write_waits).unwrap();
    writeln!(output, "pipe_write_bytes {}", pipe.write_bytes).unwrap();
    writeln!(
        output,
        "pipe_write_reader_wakes_before_wait {}",
        pipe.write_reader_wakes_before_wait
    )
    .unwrap();
    writeln!(
        output,
        "pipe_write_reader_wakes_final {}",
        pipe.write_reader_wakes_final
    )
    .unwrap();
    writeln!(
        output,
        "pipe_write_writer_wakes_final {}",
        pipe.write_writer_wakes_final
    )
    .unwrap();
    writeln!(
        output,
        "pipe_wait_registrations {}",
        pipe.wait_registrations
    )
    .unwrap();
    writeln!(
        output,
        "pipe_wait_registration_races {}",
        pipe.wait_registration_races
    )
    .unwrap();
    writeln!(output, "pipe_wake_calls {}", pipe.wake_calls).unwrap();
    writeln!(
        output,
        "pipe_wake_shared_matches {}",
        pipe.wake_shared_matches
    )
    .unwrap();
    writeln!(
        output,
        "pipe_wake_no_exclusive_match {}",
        pipe.wake_no_exclusive_match
    )
    .unwrap();
    writeln!(
        output,
        "pipe_wake_direct_attempts {}",
        pipe.wake_direct_attempts
    )
    .unwrap();
    writeln!(
        output,
        "pipe_wake_direct_delivered {}",
        pipe.wake_direct_delivered
    )
    .unwrap();
    writeln!(output, "pipe_wake_direct_retry {}", pipe.wake_direct_retry).unwrap();
    writeln!(output, "pipe_wake_direct_stale {}", pipe.wake_direct_stale).unwrap();
    writeln!(
        output,
        "pipe_wake_poll_delivered {}",
        pipe.wake_poll_delivered
    )
    .unwrap();
    writeln!(
        output,
        "pipe_state_lock_attempts {}",
        pipe.state_lock_attempts
    )
    .unwrap();
    writeln!(
        output,
        "pipe_state_lock_contended {}",
        pipe.state_lock_contended
    )
    .unwrap();
    writeln!(
        output,
        "active_mm_same_activations {}",
        metrics.active_mm_same_activations
    )
    .unwrap();
    writeln!(
        output,
        "active_mm_different_activations {}",
        metrics.active_mm_different_activations
    )
    .unwrap();
    writeln!(
        output,
        "active_mm_kernel_lazy_activations {}",
        metrics.active_mm_kernel_lazy_activations
    )
    .unwrap();
    writeln!(
        output,
        "active_mm_hardware_root_writes {}",
        metrics.active_mm_hardware_root_writes
    )
    .unwrap();
    writeln!(
        output,
        "active_mm_lease_activations {}",
        metrics.active_mm_lease_activations
    )
    .unwrap();
    writeln!(
        output,
        "active_mm_lease_deactivations {}",
        metrics.active_mm_lease_deactivations
    )
    .unwrap();
    writeln!(
        output,
        "active_mm_reclaim_ready {}",
        metrics.active_mm_reclaim_ready
    )
    .unwrap();
    writeln!(
        output,
        "active_mm_reclaim_destroyed {}",
        metrics.active_mm_reclaim_destroyed
    )
    .unwrap();
    writeln!(
        output,
        "current_thread_handle_queries {}",
        task.current_thread_handle_queries
    )
    .unwrap();
    writeln!(
        output,
        "runtime_cpu_owner_claims {}",
        task.runtime_cpu_owner_claims
    )
    .unwrap();
    writeln!(
        output,
        "cpu_placement_publication_acquires {}",
        task.cpu_placement_publication_acquires
    )
    .unwrap();
    writeln!(
        output,
        "cpu_owner_control_publication_acquires {}",
        task.cpu_owner_control_publication_acquires
    )
    .unwrap();
    writeln!(
        output,
        "scheduler_deadline_derivation_entries {}",
        task.scheduler_deadline_derivation_entries
    )
    .unwrap();
    writeln!(
        output,
        "scheduler_deadline_derivation_clock_event_entries {}",
        task.scheduler_deadline_derivation_clock_event_entries
    )
    .unwrap();
    writeln!(
        output,
        "scheduler_deadline_derivation_park_arm_entries {}",
        task.scheduler_deadline_derivation_park_arm_entries
    )
    .unwrap();
    writeln!(
        output,
        "scheduler_deadline_derivation_park_cancel_entries {}",
        task.scheduler_deadline_derivation_park_cancel_entries
    )
    .unwrap();
    writeln!(
        output,
        "scheduler_deadline_derivation_kernel_timer_entries {}",
        task.scheduler_deadline_derivation_kernel_timer_entries
    )
    .unwrap();
    writeln!(
        output,
        "scheduler_deadline_derivation_ktimer_service_entries {}",
        task.scheduler_deadline_derivation_ktimer_service_entries
    )
    .unwrap();
    writeln!(
        output,
        "scheduler_deadline_derivation_enqueue_entries {}",
        task.scheduler_deadline_derivation_enqueue_entries
    )
    .unwrap();
    writeln!(
        output,
        "scheduler_deadline_derivation_placement_entries {}",
        task.scheduler_deadline_derivation_placement_entries
    )
    .unwrap();
    writeln!(
        output,
        "scheduler_deadline_derivation_schedule_selection_entries {}",
        task.scheduler_deadline_derivation_schedule_selection_entries
    )
    .unwrap();
    writeln!(
        output,
        "scheduler_deadline_derivation_schedule_no_switch_entries {}",
        task.scheduler_deadline_derivation_schedule_no_switch_entries
    )
    .unwrap();
    writeln!(
        output,
        "runtime_preempt_guard_entries {}",
        task.runtime_preempt_guard_entries
    )
    .unwrap();
    writeln!(
        output,
        "runtime_preempt_guard_none {}",
        task.runtime_preempt_guard_none
    )
    .unwrap();
    writeln!(
        output,
        "preempt_guard_ticket_entries {}",
        task.preempt_guard_ticket_entries
    )
    .unwrap();
    writeln!(
        output,
        "preempt_guard_ticket_none {}",
        task.preempt_guard_ticket_none
    )
    .unwrap();
    writeln!(
        output,
        "preempt_guard_explicit_entries {}",
        task.preempt_guard_explicit_entries
    )
    .unwrap();
    writeln!(
        output,
        "preempt_guard_explicit_none {}",
        task.preempt_guard_explicit_none
    )
    .unwrap();
    writeln!(
        output,
        "preempt_guard_sync_entries {}",
        task.preempt_guard_sync_entries
    )
    .unwrap();
    writeln!(
        output,
        "preempt_guard_sync_none {}",
        task.preempt_guard_sync_none
    )
    .unwrap();
    writeln!(
        output,
        "preempt_guard_activity_entries {}",
        task.preempt_guard_activity_entries
    )
    .unwrap();
    writeln!(
        output,
        "preempt_guard_activity_none {}",
        task.preempt_guard_activity_none
    )
    .unwrap();
    writeln!(
        output,
        "preempt_guard_irq_return_entries {}",
        task.preempt_guard_irq_return_entries
    )
    .unwrap();
    writeln!(
        output,
        "preempt_guard_irq_return_none {}",
        task.preempt_guard_irq_return_none
    )
    .unwrap();
    writeln!(
        output,
        "runtime_irq_guard_entries {}",
        task.runtime_irq_guard_entries
    )
    .unwrap();
    writeln!(
        output,
        "runtime_irq_guard_none {}",
        task.runtime_irq_guard_none
    )
    .unwrap();
    writeln!(
        output,
        "irq_guard_ticket_entries {}",
        task.irq_guard_ticket_entries
    )
    .unwrap();
    writeln!(
        output,
        "irq_guard_ticket_none {}",
        task.irq_guard_ticket_none
    )
    .unwrap();
    writeln!(
        output,
        "irq_ticket_thread_sched_entries {}",
        task.irq_ticket_thread_sched_entries
    )
    .unwrap();
    writeln!(
        output,
        "irq_ticket_deadline_server_entries {}",
        task.irq_ticket_deadline_server_entries
    )
    .unwrap();
    writeln!(
        output,
        "irq_ticket_cpu_run_queue_entries {}",
        task.irq_ticket_cpu_run_queue_entries
    )
    .unwrap();
    writeln!(
        output,
        "irq_ticket_cpu_run_queue_transaction_entries {}",
        task.irq_ticket_cpu_run_queue_transaction_entries
    )
    .unwrap();
    writeln!(
        output,
        "irq_ticket_cpu_run_queue_owner_observation_entries {}",
        task.irq_ticket_cpu_run_queue_owner_observation_entries
    )
    .unwrap();
    writeln!(
        output,
        "irq_ticket_cpu_run_queue_owner_current_thread_observation_entries {}",
        task.irq_ticket_cpu_run_queue_owner_current_thread_observation_entries
    )
    .unwrap();
    writeln!(
        output,
        "irq_ticket_cpu_run_queue_owner_current_core_observation_entries {}",
        task.irq_ticket_cpu_run_queue_owner_current_core_observation_entries
    )
    .unwrap();
    writeln!(
        output,
        "irq_ticket_cpu_run_queue_owner_runnable_observation_entries {}",
        task.irq_ticket_cpu_run_queue_owner_runnable_observation_entries
    )
    .unwrap();
    writeln!(
        output,
        "irq_ticket_cpu_run_queue_timer_observation_entries {}",
        task.irq_ticket_cpu_run_queue_timer_observation_entries
    )
    .unwrap();
    writeln!(
        output,
        "irq_ticket_cpu_run_queue_timer_deadline_derivation_observation_entries {}",
        task.irq_ticket_cpu_run_queue_timer_deadline_derivation_observation_entries
    )
    .unwrap();
    writeln!(
        output,
        "irq_ticket_cpu_run_queue_rt_accounting_entries {}",
        task.irq_ticket_cpu_run_queue_rt_accounting_entries
    )
    .unwrap();
    writeln!(
        output,
        "irq_ticket_cpu_run_queue_deadline_accounting_entries {}",
        task.irq_ticket_cpu_run_queue_deadline_accounting_entries
    )
    .unwrap();
    writeln!(
        output,
        "irq_ticket_cpu_run_queue_membarrier_entries {}",
        task.irq_ticket_cpu_run_queue_membarrier_entries
    )
    .unwrap();
    writeln!(
        output,
        "irq_ticket_cpu_run_queue_lifecycle_entries {}",
        task.irq_ticket_cpu_run_queue_lifecycle_entries
    )
    .unwrap();
    writeln!(
        output,
        "irq_ticket_cpu_rt_bandwidth_entries {}",
        task.irq_ticket_cpu_rt_bandwidth_entries
    )
    .unwrap();
    writeln!(
        output,
        "irq_ticket_cpu_deadline_entries {}",
        task.irq_ticket_cpu_deadline_entries
    )
    .unwrap();
    writeln!(
        output,
        "irq_ticket_cpu_deadline_observation_entries {}",
        task.irq_ticket_cpu_deadline_observation_entries
    )
    .unwrap();
    writeln!(
        output,
        "irq_ticket_cpu_deadline_publication_entries {}",
        task.irq_ticket_cpu_deadline_publication_entries
    )
    .unwrap();
    writeln!(
        output,
        "irq_ticket_cpu_deadline_registration_entries {}",
        task.irq_ticket_cpu_deadline_registration_entries
    )
    .unwrap();
    writeln!(
        output,
        "irq_ticket_cpu_deadline_hard_expiry_entries {}",
        task.irq_ticket_cpu_deadline_hard_expiry_entries
    )
    .unwrap();
    writeln!(
        output,
        "irq_ticket_cpu_deadline_soft_expiry_entries {}",
        task.irq_ticket_cpu_deadline_soft_expiry_entries
    )
    .unwrap();
    writeln!(
        output,
        "irq_ticket_cpu_deadline_lifecycle_entries {}",
        task.irq_ticket_cpu_deadline_lifecycle_entries
    )
    .unwrap();
    writeln!(
        output,
        "irq_ticket_root_rt_runtime_entries {}",
        task.irq_ticket_root_rt_runtime_entries
    )
    .unwrap();
    writeln!(
        output,
        "irq_ticket_root_rt_period_entries {}",
        task.irq_ticket_root_rt_period_entries
    )
    .unwrap();
    writeln!(
        output,
        "irq_ticket_root_deadline_index_entries {}",
        task.irq_ticket_root_deadline_index_entries
    )
    .unwrap();
    writeln!(
        output,
        "irq_guard_explicit_entries {}",
        task.irq_guard_explicit_entries
    )
    .unwrap();
    writeln!(
        output,
        "irq_guard_explicit_none {}",
        task.irq_guard_explicit_none
    )
    .unwrap();
    writeln!(
        output,
        "irq_guard_runtime_cpu_entries {}",
        task.irq_guard_runtime_cpu_entries
    )
    .unwrap();
    writeln!(
        output,
        "irq_guard_runtime_cpu_none {}",
        task.irq_guard_runtime_cpu_none
    )
    .unwrap();
    writeln!(
        output,
        "irq_guard_executor_entries {}",
        task.irq_guard_executor_entries
    )
    .unwrap();
    writeln!(
        output,
        "irq_guard_executor_none {}",
        task.irq_guard_executor_none
    )
    .unwrap();
    writeln!(
        output,
        "owner_rq_irqsave_transactions {}",
        task.owner_rq_irqsave_transactions
    )
    .unwrap();
    writeln!(
        output,
        "owner_rq_scheduler_transactions {}",
        task.owner_rq_scheduler_transactions
    )
    .unwrap();
    writeln!(
        output,
        "owner_rq_bootstrap_transactions {}",
        task.owner_rq_bootstrap_transactions
    )
    .unwrap();
    writeln!(output, "direct_wake_attempts {}", task.direct_wake_attempts).unwrap();
    writeln!(
        output,
        "direct_wake_activations {}",
        task.direct_wake_activations
    )
    .unwrap();
    writeln!(output, "direct_wake_enqueues {}", task.direct_wake_enqueues).unwrap();
    writeln!(
        output,
        "direct_wake_preemptions {}",
        task.direct_wake_preemptions
    )
    .unwrap();
    writeln!(
        output,
        "direct_wake_current_kept {}",
        task.direct_wake_current_kept
    )
    .unwrap();
    writeln!(
        output,
        "direct_wake_queued_candidate_selected {}",
        task.direct_wake_queued_candidate_selected
    )
    .unwrap();
    writeln!(
        output,
        "fair_pick_protected_current {}",
        task.fair_pick_protected_current
    )
    .unwrap();
    writeln!(
        output,
        "fair_wake_wakee_ineligible {}",
        task.fair_wake_wakee_ineligible
    )
    .unwrap();
    writeln!(
        output,
        "fair_wake_current_ineligible {}",
        task.fair_wake_current_ineligible
    )
    .unwrap();
    writeln!(
        output,
        "fair_wake_current_protected {}",
        task.fair_wake_current_protected
    )
    .unwrap();
    writeln!(
        output,
        "fair_wake_deadline_precedes {}",
        task.fair_wake_deadline_precedes
    )
    .unwrap();
    writeln!(
        output,
        "fair_wake_deadline_loses {}",
        task.fair_wake_deadline_loses
    )
    .unwrap();
    writeln!(
        output,
        "fair_sleep_lag_positive {}",
        task.fair_sleep_lag_positive
    )
    .unwrap();
    writeln!(output, "fair_sleep_lag_zero {}", task.fair_sleep_lag_zero).unwrap();
    writeln!(
        output,
        "fair_sleep_lag_negative {}",
        task.fair_sleep_lag_negative
    )
    .unwrap();
    writeln!(
        output,
        "fair_sleep_wake_lag_positive {}",
        task.fair_sleep_wake_lag_positive
    )
    .unwrap();
    writeln!(
        output,
        "fair_sleep_wake_lag_zero {}",
        task.fair_sleep_wake_lag_zero
    )
    .unwrap();
    writeln!(
        output,
        "fair_sleep_wake_lag_negative {}",
        task.fair_sleep_wake_lag_negative
    )
    .unwrap();
    writeln!(
        output,
        "fair_delayed_wake_lag_zero {}",
        task.fair_delayed_wake_lag_zero
    )
    .unwrap();
    writeln!(
        output,
        "fair_delayed_wake_lag_negative {}",
        task.fair_delayed_wake_lag_negative
    )
    .unwrap();
    writeln!(
        output,
        "fair_wake_wakee_debt_total_ns {}",
        task.fair_wake_wakee_debt_total_ns
    )
    .unwrap();
    writeln!(
        output,
        "fair_wake_current_debt_total_ns {}",
        task.fair_wake_current_debt_total_ns
    )
    .unwrap();
    writeln!(
        output,
        "fair_wake_current_credit_total_ns {}",
        task.fair_wake_current_credit_total_ns
    )
    .unwrap();
    writeln!(output, "fair_yield_eligible {}", task.fair_yield_eligible).unwrap();
    writeln!(
        output,
        "fair_yield_ineligible {}",
        task.fair_yield_ineligible
    )
    .unwrap();
    writeln!(
        output,
        "fair_yield_forfeit_total_ns {}",
        task.fair_yield_forfeit_total_ns
    )
    .unwrap();
    writeln!(
        output,
        "fair_yield_debt_total_ns {}",
        task.fair_yield_debt_total_ns
    )
    .unwrap();
    writeln!(
        output,
        "fair_delayed_begin_count {}",
        task.fair_delayed_begin_count
    )
    .unwrap();
    writeln!(
        output,
        "fair_delayed_begin_debt_total_ns {}",
        task.fair_delayed_begin_debt_total_ns
    )
    .unwrap();
    writeln!(
        output,
        "fair_delayed_wake_saved_debt_total_ns {}",
        task.fair_delayed_wake_saved_debt_total_ns
    )
    .unwrap();
    writeln!(
        output,
        "fair_delayed_wake_actual_debt_total_ns {}",
        task.fair_delayed_wake_actual_debt_total_ns
    )
    .unwrap();
    writeln!(
        output,
        "fair_delayed_wake_saved_clamp_count {}",
        task.fair_delayed_wake_saved_clamp_count
    )
    .unwrap();
    writeln!(
        output,
        "task_work_publish_calls {}",
        task.task_work_publish_calls
    )
    .unwrap();
    writeln!(
        output,
        "task_work_publish_edges {}",
        task.task_work_publish_edges
    )
    .unwrap();
    writeln!(
        output,
        "task_work_pending_consumed {}",
        task.task_work_pending_consumed
    )
    .unwrap();
    writeln!(
        output,
        "task_work_reassertions {}",
        task.task_work_reassertions
    )
    .unwrap();
    writeln!(
        output,
        "task_work_worker_passes {}",
        task.task_work_worker_passes
    )
    .unwrap();
    writeln!(
        output,
        "task_work_worker_processed {}",
        task.task_work_worker_processed
    )
    .unwrap();
    writeln!(
        output,
        "task_work_worker_yields {}",
        task.task_work_worker_yields
    )
    .unwrap();
    writeln!(
        output,
        "task_work_worker_waits {}",
        task.task_work_worker_waits
    )
    .unwrap();
    writeln!(
        output,
        "task_work_deadline_events {}",
        task.task_work_deadline_events
    )
    .unwrap();
    writeln!(
        output,
        "task_work_scheduler_tick_events {}",
        task.task_work_scheduler_tick_events
    )
    .unwrap();
    writeln!(
        output,
        "task_work_exit_callbacks {}",
        task.task_work_exit_callbacks
    )
    .unwrap();
    writeln!(
        output,
        "task_work_reaped_threads {}",
        task.task_work_reaped_threads
    )
    .unwrap();
    writeln!(
        output,
        "task_work_coroutine_reclaims {}",
        task.task_work_coroutine_reclaims
    )
    .unwrap();
    writeln!(
        output,
        "task_work_address_space_reclaims {}",
        task.task_work_address_space_reclaims
    )
    .unwrap();
    writeln!(
        output,
        "pi_mutex_lock_attempts {}",
        task.pi_mutex_lock_attempts
    )
    .unwrap();
    writeln!(
        output,
        "pi_mutex_fast_acquisitions {}",
        task.pi_mutex_fast_acquisitions
    )
    .unwrap();
    writeln!(
        output,
        "pi_mutex_slow_entries {}",
        task.pi_mutex_slow_entries
    )
    .unwrap();
    writeln!(
        output,
        "pi_mutex_slow_race_acquisitions {}",
        task.pi_mutex_slow_race_acquisitions
    )
    .unwrap();
    writeln!(
        output,
        "pi_mutex_waiter_registrations {}",
        task.pi_mutex_waiter_registrations
    )
    .unwrap();
    writeln!(
        output,
        "pi_mutex_waiter_parks {}",
        task.pi_mutex_waiter_parks
    )
    .unwrap();
    writeln!(
        output,
        "pi_mutex_contended_releases {}",
        task.pi_mutex_contended_releases
    )
    .unwrap();
    writeln!(
        output,
        "pi_schedule_recompute_attempts {}",
        task.pi_schedule_recompute_attempts
    )
    .unwrap();
    writeln!(
        output,
        "pi_schedule_no_rq_fast_returns {}",
        task.pi_schedule_no_rq_fast_returns
    )
    .unwrap();
    writeln!(
        output,
        "pi_schedule_owner_rq_transactions {}",
        task.pi_schedule_owner_rq_transactions
    )
    .unwrap();
    writeln!(
        output,
        "pi_schedule_unchanged_after_rq {}",
        task.pi_schedule_unchanged_after_rq
    )
    .unwrap();
    writeln!(
        output,
        "scheduler_ipi_sends {}",
        metrics.scheduler_ipi_sends
    )
    .unwrap();
    writeln!(
        output,
        "scheduler_ipi_consumes {}",
        metrics.scheduler_ipi_consumes
    )
    .unwrap();
    writeln!(output, "clockevent_irqs {}", metrics.clockevent_irqs).unwrap();
    writeln!(
        output,
        "irq_return_scheduler_continuations {}",
        metrics.irq_return_scheduler_continuations
    )
    .unwrap();
    writeln!(
        output,
        "irq_return_scheduler_windows {}",
        metrics.irq_return_scheduler_windows
    )
    .unwrap();
    writeln!(output, "context_switches {}", task.context_switches).unwrap();
    writeln!(
        output,
        "context_switches_preempted {}",
        task.context_switches_preempted
    )
    .unwrap();
    writeln!(
        output,
        "context_switches_yield {}",
        task.context_switches_yield
    )
    .unwrap();
    writeln!(
        output,
        "context_switches_blocked {}",
        task.context_switches_blocked
    )
    .unwrap();
    writeln!(
        output,
        "context_switches_exited {}",
        task.context_switches_exited
    )
    .unwrap();
    writeln!(
        output,
        "context_switches_migrated {}",
        task.context_switches_migrated
    )
    .unwrap();
    output
}

#[cfg(all(test, feature = "qperf-metrics"))]
mod tests {
    #[test]
    fn scheduler_metrics_are_machine_readable() {
        let output = super::render_scheduler_metrics();
        let keys = output
            .lines()
            .map(|line| line.split_once(' ').unwrap().0)
            .collect::<alloc::vec::Vec<_>>();

        assert_eq!(
            keys,
            [
                "pipe_read_calls",
                "pipe_read_waits",
                "pipe_read_bytes",
                "pipe_write_calls",
                "pipe_write_waits",
                "pipe_write_bytes",
                "pipe_write_reader_wakes_before_wait",
                "pipe_write_reader_wakes_final",
                "pipe_write_writer_wakes_final",
                "pipe_wait_registrations",
                "pipe_wait_registration_races",
                "pipe_wake_calls",
                "pipe_wake_shared_matches",
                "pipe_wake_no_exclusive_match",
                "pipe_wake_direct_attempts",
                "pipe_wake_direct_delivered",
                "pipe_wake_direct_retry",
                "pipe_wake_direct_stale",
                "pipe_wake_poll_delivered",
                "pipe_state_lock_attempts",
                "pipe_state_lock_contended",
                "active_mm_same_activations",
                "active_mm_different_activations",
                "active_mm_kernel_lazy_activations",
                "active_mm_hardware_root_writes",
                "active_mm_lease_activations",
                "active_mm_lease_deactivations",
                "active_mm_reclaim_ready",
                "active_mm_reclaim_destroyed",
                "current_thread_handle_queries",
                "runtime_cpu_owner_claims",
                "scheduler_deadline_derivation_entries",
                "scheduler_deadline_derivation_clock_event_entries",
                "scheduler_deadline_derivation_park_arm_entries",
                "scheduler_deadline_derivation_park_cancel_entries",
                "scheduler_deadline_derivation_kernel_timer_entries",
                "scheduler_deadline_derivation_ktimer_service_entries",
                "scheduler_deadline_derivation_enqueue_entries",
                "scheduler_deadline_derivation_placement_entries",
                "scheduler_deadline_derivation_schedule_selection_entries",
                "scheduler_deadline_derivation_schedule_no_switch_entries",
                "runtime_preempt_guard_entries",
                "runtime_preempt_guard_none",
                "preempt_guard_ticket_entries",
                "preempt_guard_ticket_none",
                "preempt_guard_explicit_entries",
                "preempt_guard_explicit_none",
                "preempt_guard_sync_entries",
                "preempt_guard_sync_none",
                "preempt_guard_activity_entries",
                "preempt_guard_activity_none",
                "preempt_guard_irq_return_entries",
                "preempt_guard_irq_return_none",
                "runtime_irq_guard_entries",
                "runtime_irq_guard_none",
                "irq_guard_ticket_entries",
                "irq_guard_ticket_none",
                "irq_ticket_thread_sched_entries",
                "irq_ticket_deadline_server_entries",
                "irq_ticket_cpu_run_queue_entries",
                "irq_ticket_cpu_run_queue_transaction_entries",
                "irq_ticket_cpu_run_queue_owner_observation_entries",
                "irq_ticket_cpu_run_queue_owner_current_thread_observation_entries",
                "irq_ticket_cpu_run_queue_owner_current_core_observation_entries",
                "irq_ticket_cpu_run_queue_owner_runnable_observation_entries",
                "irq_ticket_cpu_run_queue_timer_observation_entries",
                "irq_ticket_cpu_run_queue_timer_deadline_derivation_observation_entries",
                "irq_ticket_cpu_run_queue_rt_accounting_entries",
                "irq_ticket_cpu_run_queue_deadline_accounting_entries",
                "irq_ticket_cpu_run_queue_membarrier_entries",
                "irq_ticket_cpu_run_queue_lifecycle_entries",
                "irq_ticket_cpu_rt_bandwidth_entries",
                "irq_ticket_cpu_deadline_entries",
                "irq_ticket_cpu_deadline_observation_entries",
                "irq_ticket_cpu_deadline_publication_entries",
                "irq_ticket_cpu_deadline_registration_entries",
                "irq_ticket_cpu_deadline_hard_expiry_entries",
                "irq_ticket_cpu_deadline_soft_expiry_entries",
                "irq_ticket_cpu_deadline_lifecycle_entries",
                "irq_ticket_root_rt_runtime_entries",
                "irq_ticket_root_rt_period_entries",
                "irq_ticket_root_deadline_index_entries",
                "irq_guard_explicit_entries",
                "irq_guard_explicit_none",
                "irq_guard_runtime_cpu_entries",
                "irq_guard_runtime_cpu_none",
                "irq_guard_executor_entries",
                "irq_guard_executor_none",
                "owner_rq_irqsave_transactions",
                "owner_rq_scheduler_transactions",
                "owner_rq_bootstrap_transactions",
                "cpu_placement_publication_acquires",
                "cpu_owner_control_publication_acquires",
                "direct_wake_attempts",
                "direct_wake_activations",
                "direct_wake_enqueues",
                "direct_wake_preemptions",
                "direct_wake_current_kept",
                "direct_wake_queued_candidate_selected",
                "fair_pick_protected_current",
                "fair_wake_wakee_ineligible",
                "fair_wake_current_ineligible",
                "fair_wake_current_protected",
                "fair_wake_deadline_precedes",
                "fair_wake_deadline_loses",
                "fair_sleep_lag_positive",
                "fair_sleep_lag_zero",
                "fair_sleep_lag_negative",
                "fair_sleep_wake_lag_positive",
                "fair_sleep_wake_lag_zero",
                "fair_sleep_wake_lag_negative",
                "fair_delayed_wake_lag_zero",
                "fair_delayed_wake_lag_negative",
                "fair_wake_wakee_debt_total_ns",
                "fair_wake_current_debt_total_ns",
                "fair_wake_current_credit_total_ns",
                "fair_yield_eligible",
                "fair_yield_ineligible",
                "fair_yield_forfeit_total_ns",
                "fair_yield_debt_total_ns",
                "fair_delayed_begin_count",
                "fair_delayed_begin_debt_total_ns",
                "fair_delayed_wake_saved_debt_total_ns",
                "fair_delayed_wake_actual_debt_total_ns",
                "fair_delayed_wake_saved_clamp_count",
                "task_work_publish_calls",
                "task_work_publish_edges",
                "task_work_pending_consumed",
                "task_work_reassertions",
                "task_work_worker_passes",
                "task_work_worker_processed",
                "task_work_worker_yields",
                "task_work_worker_waits",
                "task_work_deadline_events",
                "task_work_scheduler_tick_events",
                "task_work_exit_callbacks",
                "task_work_reaped_threads",
                "task_work_coroutine_reclaims",
                "task_work_address_space_reclaims",
                "pi_mutex_lock_attempts",
                "pi_mutex_fast_acquisitions",
                "pi_mutex_slow_entries",
                "pi_mutex_slow_race_acquisitions",
                "pi_mutex_waiter_registrations",
                "pi_mutex_waiter_parks",
                "pi_mutex_contended_releases",
                "pi_schedule_recompute_attempts",
                "pi_schedule_no_rq_fast_returns",
                "pi_schedule_owner_rq_transactions",
                "pi_schedule_unchanged_after_rq",
                "scheduler_ipi_sends",
                "scheduler_ipi_consumes",
                "clockevent_irqs",
                "context_switches",
                "context_switches_preempted",
                "context_switches_yield",
                "context_switches_blocked",
                "context_switches_exited",
                "context_switches_migrated",
            ]
        );
    }
}

#[cfg(all(test, not(axtest)))]
mod net_queue_tests {
    use alloc::{string::String, vec::Vec};

    use ax_net::{InterfaceId, NetPollGroupId, NetQueueIdentity, NetQueueSnapshot, NetQueueStats};

    use super::render_queue_snapshots;

    fn counters() -> NetQueueStats {
        NetQueueStats {
            irq: 1,
            schedule: 2,
            missed: 3,
            poll_batches: 4,
            budget_exhaustion: 5,
            spurious: 6,
            probe_deferred: 7,
            rearm_race: 8,
            last_irq_cpu: Some(9),
            last_poll_cpu: Some(10),
            irq_to_poll_remote_wake: 11,
            rx_drops: 12,
        }
    }

    fn snapshot(interface: Option<InterfaceId>, stats: NetQueueStats) -> NetQueueSnapshot {
        NetQueueSnapshot {
            identity: NetQueueIdentity {
                discovery_order: 100,
                group_id: NetPollGroupId::new(101),
                owner_cpu: 102,
            },
            interface,
            stats,
        }
    }

    #[test]
    fn net_queue_columns_match_the_header_and_every_counter_keeps_its_column() {
        let rendered = render_queue_snapshots(
            &[snapshot(Some(InterfaceId::new(2)), counters())],
            |interface| (interface == InterfaceId::new(2)).then(|| String::from("eth0")),
        );

        let mut lines = rendered.lines();
        let header = lines.next().expect("header line");
        // Spelled out instead of comparing against NET_QUEUE_COLUMNS, so that
        // renaming or reordering a label in that constant fails here too.
        assert_eq!(
            header
                .trim_start_matches('#')
                .split_whitespace()
                .collect::<Vec<_>>(),
            [
                "discovery_order",
                "group",
                "interface",
                "owner_cpu",
                "irq",
                "schedule",
                "missed",
                "poll_batches",
                "budget_exhaustion",
                "spurious",
                "probe_deferred",
                "rearm_race",
                "last_irq_cpu",
                "last_poll_cpu",
                "irq_to_poll_remote_wake",
                "rx_drops",
            ]
        );

        let record = lines.next().expect("record line");
        assert!(lines.next().is_none(), "one line per snapshot");
        // Every column carries a distinct value, so swapping two counters or
        // replacing an identity column with a constant fails here.
        assert_eq!(
            record.split_whitespace().collect::<Vec<_>>(),
            [
                "100", "101", "eth0", "102", "1", "2", "3", "4", "5", "6", "7", "8", "9", "10",
                "11", "12",
            ]
        );
    }

    #[test]
    fn net_queue_renders_missing_values_as_dashes() {
        let mut stats = counters();
        stats.last_irq_cpu = None;
        stats.last_poll_cpu = None;
        let rendered = render_queue_snapshots(&[snapshot(None, stats)], |_| None);

        let record = rendered.lines().nth(1).expect("record line");
        let fields = record.split_whitespace().collect::<Vec<_>>();
        assert_eq!(fields[2], "-", "unbound interface");
        assert_eq!(fields[12], "-", "no IRQ CPU recorded");
        assert_eq!(fields[13], "-", "no poll CPU recorded");
    }
}


#[cfg(feature = "ax210-pcap")]
mod pcap {
    use alloc::{format, string::String, sync::Arc};

    use ax_driver::net::ax210_pcap::{Capture, Snapshot};
    use axfs_ng_vfs::{NodePermission, OpenAccess, VfsError, VfsResult};

    use crate::pseudofs::{DirSchema, DirectRwFsFileOps, SimpleFs, SpecialFsFile};

    pub(super) fn install(root: &mut DirSchema, fs: &Arc<SimpleFs>, capture: &'static Capture) {
        root.add(
            "ax210.pcap",
            SpecialFsFile::new_regular_with_perm(
                fs.clone(),
                Data { capture, snapshot: None },
                NodePermission::from_bits_truncate(0o400),
            ),
        );
        root.add(
            "ax210.pcap_ctl",
            SpecialFsFile::new_regular_with_perm(
                fs.clone(),
                Control { capture, status: String::new() },
                NodePermission::from_bits_truncate(0o600),
            ),
        );
    }

    struct Data {
        capture: &'static Capture,
        snapshot: Option<Snapshot<'static>>,
    }

    impl DirectRwFsFileOps for Data {
        fn open(&self, _: OpenAccess) -> VfsResult<Option<Self>> {
            Ok(Some(Self { capture: self.capture, snapshot: Some(self.capture.snapshot()) }))
        }

        fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
            let snapshot = self.snapshot.as_ref().ok_or(VfsError::BadFileDescriptor)?;
            Ok(snapshot.read_at(offset, buf))
        }
    }

    struct Control {
        capture: &'static Capture,
        status: String,
    }

    impl DirectRwFsFileOps for Control {
        fn open(&self, _: OpenAccess) -> VfsResult<Option<Self>> {
            let s = self.capture.status();
            let status = format!(
                "paused={} bytes={} records={} readers={} full={} oversized={} busy={}\n",
                u8::from(s.paused), s.bytes, s.records, s.readers, s.full, s.oversized, s.busy,
            );
            Ok(Some(Self { capture: self.capture, status }))
        }

        fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
            let Ok(start) = usize::try_from(offset) else { return Ok(0) };
            let data = self.status.as_bytes().get(start..).unwrap_or_default();
            let count = data.len().min(buf.len());
            buf[..count].copy_from_slice(&data[..count]);
            Ok(count)
        }

        fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
            if offset != 0 {
                return Err(VfsError::InvalidInput);
            }
            match buf.strip_suffix(b"\n").unwrap_or(buf) {
                b"pause" => self.capture.set_paused(true),
                b"resume" => self.capture.set_paused(false),
                b"clear" => {
                    if !self.capture.try_clear() {
                        return Err(VfsError::ResourceBusy);
                    }
                }
                _ => return Err(VfsError::InvalidInput),
            }
            Ok(buf.len())
        }
    }
}
