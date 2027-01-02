//! The existing PMU/GPIO board workload, with a per-VM FIFO host policy.

#![cfg_attr(target_os = "none", no_std)]
#![no_main]

use ax_driver as _;
use ax_runtime as _;
use ax_std as _;

#[path = "../../../../../components/virtualization/axvm/tests/support/mod.rs"]
mod support;

#[axtest::tests]
mod tests {
    #[test]
    fn fifo_guest_task_switch_measurement() -> axtest::AxTestResult {
        super::support::case(super::run())
    }
}

const SWITCH_ROUNDS: u64 = if cfg!(feature = "task-switch-latency") {
    3
} else {
    30
};

fn run() -> anyhow::Result<()> {
    use std::time::Duration;

    use anyhow::Context;

    let policy =
        axvm::SchedulePolicy::fifo(axvm::RtPriority::new(80).context("valid FIFO priority")?);
    support::with_vm("/guest/builtin/configs/vm-1.toml", policy, |fixture| {
        let uses_passthrough = fixture.vm.snapshot().description.guest_profile
            == axvm::config::GuestProfile::Passthrough;
        if uses_passthrough {
            #[cfg(feature = "host-fs")]
            {
                axvm::host::shutdown_filesystems()
                    .context("release host filesystem for passthrough")?;
                axvm::host::prepare_block_passthrough_device();
            }
            #[cfg(not(feature = "host-fs"))]
            {
                anyhow::bail!("passthrough task-switch guest requires the axvm host-fs feature");
            }
        }
        fixture.vm.start()?.wait()?;
        fixture.wait(Duration::from_secs(30), |snapshot, _| {
            snapshot.cpu.running_vcpu_count == 1
        })?;
        fixture.check_policy(policy, 1)?;
        fixture.wait(Duration::from_secs(3500), |_, output| {
            output.lines().any(|line| line.trim() == "Bencher end")
        })?;
        fixture.validate_console(|output| validate_console(output, uses_passthrough))?;
        fixture.stop()
    })
}

fn validate_console(output: &str, uses_passthrough: bool) -> anyhow::Result<()> {
    use anyhow::{Context, ensure};

    let mut profile_line = None;
    let mut first_group_line = None;
    for (line_index, line) in output.lines().enumerate() {
        if line.trim() == "TASK_SWITCH_PROFILE=pmu" {
            ensure!(
                profile_line.is_none(),
                "repeated TASK_SWITCH_PROFILE=pmu output"
            );
            profile_line = Some(line_index);
        }
        if first_group_line.is_none() && line.starts_with("AXVISOR_TASK_SWITCH_GROUP_SUMMARY ") {
            first_group_line = Some(line_index);
        }
    }

    let first_group_line = first_group_line.context("guest omitted every switch group summary")?;
    if uses_passthrough {
        ensure!(
            profile_line.is_none(),
            "passthrough profile emitted TASK_SWITCH_PROFILE=pmu"
        );
    } else {
        let profile_line =
            profile_line.context("virtualized profile omitted TASK_SWITCH_PROFILE=pmu")?;
        ensure!(
            profile_line < first_group_line,
            "TASK_SWITCH_PROFILE=pmu must precede the first group summary"
        );
    }

    for index in 0..SWITCH_ROUNDS {
        ensure!(
            output
                .lines()
                .filter(|line| line.starts_with(&format!(
                    "AXVISOR_TASK_SWITCH_GROUP_SUMMARY index={index} \
                     samples_per_direction=5000000 "
                )))
                .count()
                == 1,
            "missing or repeated switch round {index}"
        );
    }
    let summary = output
        .lines()
        .find(|line| line.starts_with("TASK_SWITCH_SUMMARY "))
        .context("guest omitted the aggregate measurement")?;
    for (field, expected) in [
        ("rounds", Some(SWITCH_ROUNDS)),
        ("samples_per_round", Some(10_000_000)),
        ("avg_ns", None),
        ("avg_cycles", None),
    ] {
        let value = summary
            .split_whitespace()
            .find_map(|entry| {
                let (key, value) = entry.split_once('=')?;
                (key == field).then(|| value.parse::<u64>().ok()).flatten()
            })
            .with_context(|| format!("missing measurement field {field}"))?;
        ensure!(
            expected.map_or(value > 0, |expected| value == expected),
            "invalid measurement field {field}={value}"
        );
    }
    Ok(())
}

axplat_dyn::default_platform!(Machine);

#[axplat_dyn::primary_cpu]
fn start_primary(boot: ax_plat::boot::PrimaryBoot) -> ! {
    ax_runtime::start(
        boot,
        ax_runtime::RootPolicy::Deferred,
        ax_std::os::libc_compat::run_main,
    )
}

#[axplat_dyn::secondary_cpu]
fn start_secondary(boot: ax_plat::boot::SecondaryBoot) -> ! {
    ax_runtime::start_secondary(boot)
}
