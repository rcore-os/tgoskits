//! Live VirtIO-net diagnostic counters for the AxVisor shell.
//!
//! Usage:
//!   netstat [VM_ID]
//!   netstat on
//!   netstat off
//!
//! Diagnostics are off by default. `netstat on` enables counting for ports
//! created after the command; existing ports keep their creation-time state.
//! `netstat off` disables counting for new ports, while ports created while
//! enabled continue counting until they are recreated (for example by a VM
//! reset/restart).
//!
//! Each `netstat [VM_ID]` invocation prints a cumulative snapshot for every live
//! port created while diagnostics were enabled. When the same device instance
//! was sampled by an earlier invocation, the command also prints the interval
//! delta and packet rate (pps) for TX and RX L2 payloads. A device recreated by
//! reset/restart gets a new instance id, so the command never subtracts counters
//! across lifetimes.
//!
//! Counter scopes:
//! - `mmio_exit` counts guest MMIO reads/writes routed to this device, not all
//!   VM exits. Interrupts, WFI, and other devices are excluded.
//! - `l2` bytes count complete L2 frames (Ethernet header plus payload) and
//!   exclude the `virtio_net_hdr`.
//! - `guest_copy_bytes` counts successful `DeviceContext` guest-memory bytes,
//!   including rings, descriptors, the VirtIO header, and payload.
//! - `work_wake` counts calls accepted or rejected by the run work port;
//!   `poll_runs` counts actual DMA poll callbacks executed for the port.
//! - `timing_*` values are cumulative inclusive wall-clock nanoseconds from the
//!   host monotonic clock. Nested stages overlap and are not exclusive CPU
//!   time; call counts include failed stage attempts.
//! - `switch_lock` and `ingress_alloc/copy` are guest TX switch observer
//!   samples attributed to the source port. Undersize frames do not acquire
//!   the registry lock, and rejected target deliveries contribute no buffer
//!   allocation or copy.

use std::{
    collections::{BTreeMap, BTreeSet},
    string::{String, ToString},
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
    vec::Vec,
};

use axvm::{
    VirtioNetPortStats, set_virtio_net_diagnostics_enabled, virtio_net_diagnostics_enabled,
    virtio_net_stats,
};

use crate::shell::command::{CommandNode, ParsedCommand};

const NETSTAT_USAGE: &str = "netstat [VM_ID] | netstat on | netstat off";

struct CachedSample {
    sampled_at: Instant,
    snapshot: VirtioNetPortStats,
}

static PREVIOUS_SAMPLES: Mutex<BTreeMap<u64, CachedSample>> = Mutex::new(BTreeMap::new());

/// Builds the top-level `netstat` shell command.
pub(super) fn netstat_command() -> CommandNode {
    CommandNode::new("Show and control live VirtIO-net per-VM and per-port diagnostic counters")
        .with_handler(netstat)
        .with_usage(NETSTAT_USAGE)
        .add_subcommand(
            "on",
            CommandNode::new("Enable diagnostics for newly created VirtIO-net ports")
                .with_handler(netstat_on)
                .with_usage("netstat on"),
        )
        .add_subcommand(
            "off",
            CommandNode::new("Disable diagnostics for newly created VirtIO-net ports")
                .with_handler(netstat_off)
                .with_usage("netstat off"),
        )
}

fn netstat_on(cmd: &ParsedCommand) {
    if !cmd.positional_args.is_empty() {
        println!("netstat on: unexpected arguments");
        println!("Usage: netstat on");
        return;
    }
    set_virtio_net_diagnostics_enabled(true);
    println!("VirtIO-net diagnostics enabled for new ports.");
}

fn netstat_off(cmd: &ParsedCommand) {
    if !cmd.positional_args.is_empty() {
        println!("netstat off: unexpected arguments");
        println!("Usage: netstat off");
        return;
    }
    set_virtio_net_diagnostics_enabled(false);
    println!("VirtIO-net diagnostics disabled for new ports.");
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct IntervalRates {
    elapsed_ns: u128,
    tx_frames: u64,
    tx_bytes: u64,
    rx_frames: u64,
    rx_bytes: u64,
    tx_pps: f64,
    rx_pps: f64,
}

fn netstat(cmd: &ParsedCommand) {
    let vm_filter = match parse_vm_filter(cmd) {
        Ok(filter) => filter,
        Err(error) => {
            println!("netstat: {error}");
            println!("Usage: {NETSTAT_USAGE}");
            return;
        }
    };

    let now = Instant::now();
    let snapshots = virtio_net_stats();
    if snapshots.is_empty() {
        if virtio_net_diagnostics_enabled() {
            println!("No live VirtIO-net diagnostic ports.");
        } else {
            println!(
                "VirtIO-net diagnostics are disabled for new ports; use 'netstat on' before \
                 creating or resetting ports."
            );
        }
        return;
    }

    let live_instances: BTreeSet<u64> =
        snapshots.iter().map(|snapshot| snapshot.instance).collect();
    let mut cache = PREVIOUS_SAMPLES
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    cache.retain(|instance, _| live_instances.contains(instance));

    let mut reports = Vec::new();
    for snapshot in snapshots {
        let interval = cache.get(&snapshot.instance).and_then(|previous| {
            interval_rates(
                &previous.snapshot,
                &snapshot,
                now.duration_since(previous.sampled_at),
            )
        });
        cache.insert(
            snapshot.instance,
            CachedSample {
                sampled_at: now,
                snapshot: snapshot.clone(),
            },
        );
        if vm_filter.is_none_or(|vm_id| snapshot.vm_id == Some(vm_id)) {
            reports.push((snapshot, interval));
        }
    }
    drop(cache);

    if reports.is_empty() {
        match vm_filter {
            Some(vm_id) => println!("No live VirtIO-net diagnostic ports for VM[{vm_id}]."),
            None => println!("No live VirtIO-net diagnostic ports."),
        }
        return;
    }

    print_legend();
    for (snapshot, interval) in reports {
        print_port(&snapshot, interval);
    }
}

fn parse_vm_filter(cmd: &ParsedCommand) -> Result<Option<usize>, String> {
    match cmd.positional_args.as_slice() {
        [] => Ok(None),
        [value] => value
            .parse::<usize>()
            .map(Some)
            .map_err(|_| format!("invalid VM ID `{value}`")),
        _ => Err("expected at most one VM_ID".to_string()),
    }
}

fn print_legend() {
    println!(
        "virtio-net counters: tx=complete L2 frames reaching the backend after guest TX checks; \
         rx.delivered=complete L2 frames written to guest buffers; l2 excludes virtio_net_hdr; \
         guest_copy_bytes=successful DeviceContext bytes including ring/descriptor/header+payload; \
         mmio_exit=accesses routed to this device"
    );
    println!(
        "virtio-net timing: cumulative inclusive wall time in ns; nested stages overlap and are \
         not exclusive CPU time; tx_notify=TX queue-notify MMIO write through IRQ pulse; \
         rx_poll=one poll_dma callback; switch_forward=switch_from_port; switch_lock=guest TX \
         registry lock wait/hold; ingress_alloc/copy=source-attributed target ingress buffer \
         allocations/copied bytes; guest_mem=attempted DeviceContext reads/writes; \
         irq_pulse=MMIO+RX pulse attempts; work_wake=wake-target notification attempts"
    );
}

fn print_port(snapshot: &VirtioNetPortStats, interval: Option<IntervalRates>) {
    let vm_id = snapshot
        .vm_id
        .map_or_else(|| "unassigned".to_string(), |id| id.to_string());
    println!(
        "virtio-net vm={} port_instance={} switch_port={}:{}/{} device={} mac={}",
        vm_id,
        snapshot.instance,
        snapshot.switch_port_vm_id,
        snapshot.switch_port_generation,
        snapshot.switch_port_device_index,
        snapshot.device_id,
        format_mac(&snapshot.guest_mac),
    );

    let mmio = snapshot.mmio;
    println!(
        "  mmio_exit: read={} write={} read_errors={} write_errors={} queue_notify(rx={}, tx={})",
        mmio.read_exits,
        mmio.write_exits,
        mmio.read_errors,
        mmio.write_errors,
        mmio.guest_queue_notify_rx,
        mmio.guest_queue_notify_tx,
    );

    let tx = snapshot.tx;
    println!(
        "  tx: l2={}f/{}B forwarded={}f/{}B drop(undersize={}f/{}B source_mac={}f/{}B inactive={}f/{}B other={}f/{}B)",
        tx.l2.frames,
        tx.l2.bytes,
        tx.switch_forwarded.frames,
        tx.switch_forwarded.bytes,
        tx.switch_drop_undersize.frames,
        tx.switch_drop_undersize.bytes,
        tx.switch_drop_source_mac.frames,
        tx.switch_drop_source_mac.bytes,
        tx.switch_drop_inactive.frames,
        tx.switch_drop_inactive.bytes,
        tx.switch_drop_other.frames,
        tx.switch_drop_other.bytes,
    );
    println!(
        "  tx_uplink: requested={}f/{}B submitted={}f/{}B missing={}f/{}B backpressure={}f/{}B invalid={}f/{}B",
        tx.uplink_requested.frames,
        tx.uplink_requested.bytes,
        tx.uplink_submitted.frames,
        tx.uplink_submitted.bytes,
        tx.uplink_missing.frames,
        tx.uplink_missing.bytes,
        tx.uplink_backpressure.frames,
        tx.uplink_backpressure.bytes,
        tx.uplink_invalid.frames,
        tx.uplink_invalid.bytes,
    );

    let rx = snapshot.rx;
    println!(
        "  rx: delivered={}f/{}B ingress_accepted={}f/{}B ingress_drop(inactive={}f/{}B frame_limit={}f/{}B byte_limit={}f/{}B) reflected_host_rx={}f/{}B",
        rx.delivered.frames,
        rx.delivered.bytes,
        rx.ingress_accepted.frames,
        rx.ingress_accepted.bytes,
        rx.ingress_inactive_drop.frames,
        rx.ingress_inactive_drop.bytes,
        rx.ingress_frame_limit_drop.frames,
        rx.ingress_frame_limit_drop.bytes,
        rx.ingress_byte_limit_drop.frames,
        rx.ingress_byte_limit_drop.bytes,
        rx.host_reflected_drop.frames,
        rx.host_reflected_drop.bytes,
    );
    println!(
        "  rx_poll: no_guest_buffer={}f/{}B drop(device_unavailable={}f/{}B invalid_frame={}f/{}B guest_memory={}f/{}B queue={}f/{}B other={}f/{}B)",
        rx.no_guest_buffer.frames,
        rx.no_guest_buffer.bytes,
        rx.drop_device_unavailable.frames,
        rx.drop_device_unavailable.bytes,
        rx.drop_invalid_frame.frames,
        rx.drop_invalid_frame.bytes,
        rx.drop_guest_memory.frames,
        rx.drop_guest_memory.bytes,
        rx.drop_queue.frames,
        rx.drop_queue.bytes,
        rx.drop_other.frames,
        rx.drop_other.bytes,
    );

    let wake = snapshot.wake;
    println!(
        "  queue_wake: rx_queue_notifies={} wake={} deferred={} coalesced={} idle={} work_wake(notifications={}, ok={}, err={}) poll_runs={}",
        wake.rx_queue_notify_calls,
        wake.rx_kick_wake,
        wake.rx_kick_deferred,
        wake.rx_kick_coalesced,
        wake.rx_kick_idle,
        wake.wake_notifications,
        wake.wake_notify_ok,
        wake.wake_notify_errors,
        wake.poll_runs,
    );

    let copies = snapshot.copies;
    println!(
        "  guest_copy_bytes: mmio_read={} mmio_write={} poll_read={} poll_write={}",
        copies.mmio_read_bytes,
        copies.mmio_write_bytes,
        copies.poll_read_bytes,
        copies.poll_write_bytes,
    );

    let irq = snapshot.irq;
    println!(
        "  irq: mmio(requested={} pulses={} errors={}) rx(requested={} pulses={} errors={})",
        irq.mmio_requested,
        irq.mmio_pulses,
        irq.mmio_errors,
        irq.rx_requested,
        irq.rx_pulses,
        irq.rx_errors,
    );

    let irq_pulse_calls = irq.mmio_requested.saturating_add(irq.rx_requested);
    println!(
        "  timing_paths: tx_notify={}ns/{}calls/{}avg rx_poll={}ns/{}calls/{}avg switch_forward={}ns/{}calls/{}avg",
        mmio.tx_notify_ns,
        mmio.tx_notify_calls,
        average_ns(mmio.tx_notify_ns, mmio.tx_notify_calls),
        wake.poll_ns,
        wake.poll_runs,
        average_ns(wake.poll_ns, wake.poll_runs),
        tx.switch_forward_ns,
        tx.switch_forward_calls,
        average_ns(tx.switch_forward_ns, tx.switch_forward_calls),
    );
    println!(
        "  timing_switch: lock_wait={}ns/{}samples/{}avg lock_hold={}ns/{}avg ingress_alloc={} ingress_copy={}B",
        tx.switch_lock_wait_ns,
        tx.switch_lock_samples,
        average_ns(tx.switch_lock_wait_ns, tx.switch_lock_samples),
        tx.switch_lock_hold_ns,
        average_ns(tx.switch_lock_hold_ns, tx.switch_lock_samples),
        tx.switch_ingress_allocations,
        tx.switch_ingress_copied_bytes,
    );
    println!(
        "  timing_guest_mem: read={}ns/{}calls/{}avg write={}ns/{}calls/{}avg",
        copies.read_ns,
        copies.read_calls,
        average_ns(copies.read_ns, copies.read_calls),
        copies.write_ns,
        copies.write_calls,
        average_ns(copies.write_ns, copies.write_calls),
    );
    println!(
        "  timing_irq_wake: irq_pulse={}ns/{}calls/{}avg work_wake={}ns/{}calls/{}avg",
        irq.pulse_ns,
        irq_pulse_calls,
        average_ns(irq.pulse_ns, irq_pulse_calls),
        wake.work_wake_ns,
        wake.wake_notifications,
        average_ns(wake.work_wake_ns, wake.wake_notifications),
    );

    match interval {
        Some(rates) => println!(
            "  interval: {:.3}s tx_delta={}f/{}B tx_pps={:.1} rx_delta={}f/{}B rx_pps={:.1}",
            rates.elapsed_ns as f64 / 1_000_000_000.0,
            rates.tx_frames,
            rates.tx_bytes,
            rates.tx_pps,
            rates.rx_frames,
            rates.rx_bytes,
            rates.rx_pps,
        ),
        None => println!("  interval: baseline only; run netstat again for delta and pps"),
    }
}

fn average_ns(total_ns: u64, calls: u64) -> u64 {
    if calls == 0 { 0 } else { total_ns / calls }
}

fn interval_rates(
    previous: &VirtioNetPortStats,
    current: &VirtioNetPortStats,
    elapsed: Duration,
) -> Option<IntervalRates> {
    if previous.instance != current.instance {
        return None;
    }
    let elapsed_ns = elapsed.as_nanos();
    if elapsed_ns == 0 {
        return None;
    }
    let tx_frames = current.tx.l2.frames.checked_sub(previous.tx.l2.frames)?;
    let tx_bytes = current.tx.l2.bytes.checked_sub(previous.tx.l2.bytes)?;
    let rx_frames = current
        .rx
        .delivered
        .frames
        .checked_sub(previous.rx.delivered.frames)?;
    let rx_bytes = current
        .rx
        .delivered
        .bytes
        .checked_sub(previous.rx.delivered.bytes)?;
    let elapsed_secs = elapsed_ns as f64 / 1_000_000_000.0;
    Some(IntervalRates {
        elapsed_ns,
        tx_frames,
        tx_bytes,
        rx_frames,
        rx_bytes,
        tx_pps: tx_frames as f64 / elapsed_secs,
        rx_pps: rx_frames as f64 / elapsed_secs,
    })
}

fn format_mac(mac: &[u8; 6]) -> String {
    format!(
        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axvm::VirtioNetFrameCounters;

    fn sample(
        instance: u64,
        tx_frames: u64,
        tx_bytes: u64,
        rx_frames: u64,
        rx_bytes: u64,
    ) -> VirtioNetPortStats {
        let mut snapshot = VirtioNetPortStats {
            instance,
            ..VirtioNetPortStats::default()
        };
        snapshot.tx.l2 = VirtioNetFrameCounters {
            frames: tx_frames,
            bytes: tx_bytes,
        };
        snapshot.rx.delivered = VirtioNetFrameCounters {
            frames: rx_frames,
            bytes: rx_bytes,
        };
        snapshot
    }

    #[test]
    fn interval_rates_require_same_instance_and_monotonic_counters() {
        let previous = sample(7, 10, 1_000, 20, 2_000);
        let current = sample(7, 30, 3_000, 25, 2_500);

        let rates = interval_rates(&previous, &current, Duration::from_secs(2))
            .expect("same instance and increasing counters produce a rate");
        assert_eq!(rates.tx_frames, 20);
        assert_eq!(rates.tx_bytes, 2_000);
        assert_eq!(rates.rx_frames, 5);
        assert_eq!(rates.rx_bytes, 500);
        assert_eq!(rates.tx_pps, 10.0);
        assert_eq!(rates.rx_pps, 2.5);

        assert!(interval_rates(&previous, &current, Duration::ZERO).is_none());
        assert!(
            interval_rates(
                &previous,
                &sample(8, 30, 3_000, 25, 2_500),
                Duration::from_secs(2)
            )
            .is_none(),
            "counters must not be subtracted across device lifetimes"
        );
        assert!(
            interval_rates(&current, &previous, Duration::from_secs(2)).is_none(),
            "a counter regression must not be reported as a guessed delta"
        );
    }
}
