use anyhow::bail;
use ax_config::CommonConfig;

use crate::starry::{ArgsPerf, PerfCallchain, PerfFormat};

pub(crate) fn apply_perf_config(config: &mut CommonConfig, args: &ArgsPerf) {
    // `starry perf` is an explicit command selection. The package owns the complete feature
    // preset so axbuild only selects that declared command capability.
    config.features.push("qperf".to_string());
    if args.qperf_metrics {
        config.features.push("qperf-metrics".to_string());
    }
    if perf_needs_debuginfo(args) {
        config.env.insert("DWARF".to_string(), "y".to_string());
    }
    if perf_needs_frame_pointers(args) {
        config.env.insert("BACKTRACE".to_string(), "y".to_string());
    }
}

pub(crate) fn validate_args(args: &ArgsPerf) -> anyhow::Result<()> {
    if args.freq == 0 {
        bail!("--freq must be greater than 0");
    }
    if args.max_depth == 0 {
        bail!("--max-depth must be greater than 0");
    }
    if args.min_percent < 0.0 {
        bail!("--min-percent must be non-negative");
    }
    if matches!(args.format, PerfFormat::Pprof) {
        bail!("--format pprof is not supported yet; use --format folded, svg, or all");
    }
    if args
        .shell_init_cmd
        .as_deref()
        .is_some_and(|cmd| cmd.trim().is_empty())
    {
        bail!("--shell-init-cmd must not be empty");
    }
    if args
        .shell_prefix
        .as_deref()
        .is_some_and(|prefix| prefix.is_empty())
    {
        bail!("--shell-prefix must not be empty");
    }
    if args.host_perf && args.host_perf_events.trim().is_empty() {
        bail!("--host-perf-events must not be empty when --host-perf is set");
    }
    if matches!(effective_callchain(args), PerfCallchain::Logical) {
        bail!(
            "--perf-callchain logical is not implemented yet; use --perf-callchain fp or \
             --full-stack for frame-pointer unwinding"
        );
    }
    if args.include_user_symbols {
        eprintln!(
            "qperf: --include-user-symbols requested, but current analyzer resolves only the \
             StarryOS kernel ELF; user symbols will remain unresolved unless they are present in \
             the kernel image"
        );
    }
    if args
        .start_marker
        .as_deref()
        .is_some_and(|marker| marker.trim().is_empty())
    {
        bail!("--start-marker must not be empty");
    }
    if args
        .stop_marker
        .as_deref()
        .is_some_and(|marker| marker.trim().is_empty())
    {
        bail!("--stop-marker must not be empty");
    }
    if args.workload_timeout == Some(0) {
        bail!("--workload-timeout must be greater than 0");
    }
    Ok(())
}

pub(crate) fn host_time_enabled(args: &ArgsPerf) -> bool {
    args.host_time || !args.no_host_time
}

pub(crate) fn flamegraph_min_percent(args: &ArgsPerf) -> f64 {
    if args.no_truncate {
        0.0
    } else {
        args.min_percent
    }
}

pub(crate) fn effective_max_depth(args: &ArgsPerf) -> usize {
    if args.full_stack {
        args.max_depth.max(256)
    } else {
        args.max_depth
    }
}

pub(crate) fn effective_callchain(args: &ArgsPerf) -> PerfCallchain {
    if args.full_stack {
        PerfCallchain::Fp
    } else {
        args.callchain.unwrap_or(PerfCallchain::Leaf)
    }
}

pub(crate) fn perf_needs_debuginfo(args: &ArgsPerf) -> bool {
    args.full_stack || args.debuginfo
}

pub(crate) fn perf_needs_frame_pointers(args: &ArgsPerf) -> bool {
    args.full_stack
        || args.force_frame_pointers
        || matches!(effective_callchain(args), PerfCallchain::Fp)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use clap::Parser;

    use super::{ArgsPerf, apply_perf_config};
    use crate::{context::WorkspaceContext, starry};

    #[derive(Parser)]
    struct PerfTestCli {
        #[command(flatten)]
        perf: ArgsPerf,
    }

    #[test]
    fn perf_rustflags_preserve_inline_target_linker_contract() {
        let workspace = WorkspaceContext::discover(None).unwrap();
        for (option, expected) in [
            (None, "-Cdebuginfo=limited"),
            (Some("--perf-debuginfo"), "-Cdebuginfo=2"),
            (Some("--full-stack"), "-Cdebuginfo=2"),
        ] {
            let args = PerfTestCli::parse_from(["perf-test"].into_iter().chain(option)).perf;
            let mut request =
                starry::test_request(Path::new("unused.toml"), "x86_64", "x86_64-unknown-none");
            apply_perf_config(&mut request.config.common, &args);
            let cargo = starry::build::load_cargo_config(&request, &workspace).unwrap();
            let rendered = cargo.args.join("\n");
            assert!(rendered.contains("-Clink-args=-Tlinker.x"));
            assert!(rendered.contains(expected), "{rendered}");
            assert_eq!(rendered.matches("-Cdebuginfo=").count(), 1);
            assert!(rendered.contains("-Cforce-frame-pointers=yes"));
            assert_eq!(rendered.matches("rustflags=").count(), 1);
            assert!(!cargo.env.contains_key("CARGO_ENCODED_RUSTFLAGS"));
        }
    }
}
