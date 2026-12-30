mod args;
mod board;
mod board_assets;
mod build_config;
mod discovery;
mod linux_stage;
mod nixos;
mod qemu;
mod rootfs;
mod selection;
mod types;

pub use args::{AppCommand, ArgsApp, ArgsAppBoard, ArgsAppList, ArgsAppQemu};
pub(crate) use board::{configure_board_init_step, resolve_board_case};
pub(crate) use board_assets::prepare_app_board_session_assets;
pub(crate) use discovery::discover_apps;
pub(crate) use linux_stage::stage_in_default_linux;
pub(crate) use nixos::run_nixos_app;
pub(crate) use qemu::{app_qemu_test_case, prepare_qemu_app_case};
pub(crate) use selection::{missing_caps, print_apps, selected_apps};
pub use types::StarryAppKind;
pub(crate) use types::{StarryAppBoardCase, StarryAppCase, StarryAppQemuCase};

/// The single kernel to boot for a QEMU benchmark.
#[derive(Debug, PartialEq, Eq)]
pub enum QemuBenchmark {
    /// Build and boot StarryOS.
    Starry,
    /// Boot the specified Linux image or resolve the default for this architecture.
    Linux { kernel: Option<std::path::PathBuf> },
}

#[cfg(test)]
#[path = "tests/support.rs"]
mod test_support;

mod runner;

/// Prints and flushes one ordered benchmark boundary line.
pub(crate) fn print_benchmark_boundary(event: &str, os: &str, case: &str) -> anyhow::Result<()> {
    use std::io::Write;

    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "\nTG_BENCH_{event} os={os} case={case}")?;
    stdout.flush()?;
    Ok(())
}
