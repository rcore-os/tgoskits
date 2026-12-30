use anyhow::Context;
use clap::{Args, CommandFactory, Parser, Subcommand};

use crate::{
    arceos,
    arceos::ArceOS,
    axloader,
    axloader::Axloader,
    axvisor,
    axvisor::Axvisor,
    checks::{ci, clippy, sync_lint},
    image, starry,
    starry::Starry,
    support,
    test::{self, ktest},
    tools::{agent_review_bench, axbt, board},
};

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Args, Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClippyArgs {
    /// Audit every workspace package
    #[arg(long)]
    pub(crate) all: bool,
    /// Run clippy only for the named workspace package(s)
    #[arg(long = "package", value_name = "PACKAGE")]
    pub(crate) packages: Vec<String>,
    /// Run clippy for workspace packages affected since the git ref
    #[arg(long, value_name = "REF")]
    pub(crate) since: Option<String>,
    /// Fall back to full workspace clippy when `--since` is empty or unavailable
    #[arg(long)]
    pub(crate) fallback_full: bool,
    /// Number of independent Cargo workers (default: serial execution)
    #[arg(long, default_value_t = 1)]
    pub(crate) jobs: usize,
}

#[derive(Args, Clone, Debug, PartialEq, Eq)]
pub(crate) struct SyncLintArgs {
    /// Run sync-lint only for Rust files changed since the git ref
    #[arg(long, value_name = "REF")]
    pub(crate) since: Option<String>,
}

#[derive(Subcommand)]
enum Commands {
    /// Run offline Codex review benchmarks from historical PR snapshots
    AgentReviewBench {
        #[command(subcommand)]
        command: agent_review_bench::Command,
    },
    /// Generate a target-side AXBT map from a final ELF
    Axbt(axbt::AxbtArgs),
    /// Run std tests for the configured workspace package whitelist
    Test(test::std::StdTestArgs),
    /// Run statically linked workspace crate tests through qemu-user
    CrossTest(test::cross::CrossTestArgs),
    /// Run kernel axtest targets through QEMU or a remote board
    Ktest(ktest::ArgsKtest),
    /// Run clippy for workspace packages
    Clippy(ClippyArgs),
    /// Run high-confidence atomic ordering checks for suspicious `Relaxed` synchronization
    SyncLint(SyncLintArgs),
    /// Run repository CI checks locally
    Ci {
        #[command(subcommand)]
        command: ci::Command,
    },
    /// Remote board management via ostool-server
    Board {
        #[command(subcommand)]
        command: board::Command,
    },
    /// TGOS image management
    Image(image::ImageArgs),
    /// Fetch verified OVMF firmware and print its paths as JSON
    Ovmf(support::ovmf::OvmfArgs),
    /// Axvisor host-side commands
    Axvisor {
        #[command(subcommand)]
        command: axvisor::Command,
    },
    /// Axloader host-side commands
    Axloader {
        #[command(subcommand)]
        command: axloader::Command,
    },
    /// ArceOS build commands
    Arceos {
        #[command(subcommand)]
        command: arceos::Command,
    },
    /// Starry build commands
    Starry {
        #[command(subcommand)]
        command: starry::Command,
    },
}

/// Return the root command tree for host tools that compose or display this CLI.
pub fn command() -> clap::Command {
    Cli::command()
}

pub async fn run() -> anyhow::Result<()> {
    if support::local_service::is_service_child() {
        return support::local_service::serve_child().await;
    }
    let cli = Cli::parse();
    run_interruptible(run_root_cli(cli)).await
}

/// Like [`run`], but parses from an explicit argument list instead of
/// [`std::env::args_os`].  Used by external tools (e.g. the axvisor
/// xtask) that dispatch a sub‑command through axbuild's own CLI.
pub async fn run_from<I, T>(args: I) -> anyhow::Result<()>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    if support::local_service::is_service_child() {
        return support::local_service::serve_child().await;
    }
    let cli = Cli::parse_from(args);
    run_interruptible(run_root_cli(cli)).await
}

async fn run_interruptible(
    command: impl Future<Output = anyhow::Result<()>>,
) -> anyhow::Result<()> {
    match select_interrupt(command, tokio::signal::ctrl_c()).await? {
        Some(result) => result,
        None => std::process::exit(130),
    }
}

async fn select_interrupt<F, S>(command: F, signal: S) -> anyhow::Result<Option<anyhow::Result<()>>>
where
    F: Future<Output = anyhow::Result<()>>,
    S: Future<Output = std::io::Result<()>>,
{
    tokio::select! {
        result = command => Ok(Some(result)),
        signal = signal => match signal {
            Ok(()) => Ok(None),
            Err(error) => Err(error).context("failed to listen for SIGINT"),
        },
    }
}

async fn run_root_cli(cli: Cli) -> anyhow::Result<()> {
    match cli.command {
        Commands::AgentReviewBench { command } => agent_review_bench::execute(command).await,
        Commands::Axbt(args) => axbt::run(args),
        Commands::Test(args) => test::std::run_std_test_command(&args),
        Commands::CrossTest(args) => test::cross::run(args),
        Commands::Ktest(args) => ktest::run(args).await,
        Commands::Clippy(args) => clippy::run_workspace_clippy_command(&args),
        Commands::SyncLint(args) => sync_lint::run_sync_lint_command(&args),
        Commands::Ci { command } => ci::run(command),
        Commands::Board { command } => board::execute(command).await,
        Commands::Image(args) => image::run(args).await,
        Commands::Ovmf(args) => support::ovmf::execute(args).await,
        Commands::Axvisor { command } => Axvisor::new()?.execute(command).await,
        Commands::Axloader { command } => Axloader::new()?.execute(command).await,
        Commands::Arceos { command } => ArceOS::new()?.execute(command).await,
        Commands::Starry { command } => Starry::new()?.execute(command).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starry_qemu_requires_one_complete_run_mode() {
        use clap::error::ErrorKind;

        let parse = |args: &[&str]| {
            Cli::try_parse_from(
                ["xtask", "starry", "test", "qemu"]
                    .into_iter()
                    .chain(args.iter().copied()),
            )
        };
        let external = [
            "--build-config",
            "build.toml",
            "--qemu-config",
            "qemu.toml",
            "--rootfs",
            "rootfs.img",
            "--fixed-elf",
            "kernel.elf",
        ];

        assert!(parse(&["--arch", "x86_64", "--list"]).is_ok());
        assert!(parse(&external).is_ok());
        assert_eq!(
            parse(&["--build-config", "build.toml", "--rootfs", "rootfs.img"])
                .err()
                .expect("a run with an incomplete set of external inputs must fail")
                .kind(),
            ErrorKind::MissingRequiredArgument,
        );
        for discovery in [
            &["--arch", "x86_64"][..],
            &["--target", "x86_64-unknown-none"],
            &["--test-case", "qemu/system"],
            &["--list"],
        ] {
            let mixed: Vec<_> = external
                .into_iter()
                .chain(discovery.iter().copied())
                .collect();
            assert_eq!(
                parse(&mixed)
                    .err()
                    .expect("mixed run modes must conflict")
                    .kind(),
                ErrorKind::ArgumentConflict,
                "{mixed:?}",
            );
        }
    }

    #[tokio::test]
    async fn sigint_drops_active_command_before_returning_interrupt() {
        use std::{cell::Cell, rc::Rc};

        struct DropFlag(Rc<Cell<bool>>);

        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.set(true);
            }
        }

        let dropped = Rc::new(Cell::new(false));
        let flag = dropped.clone();
        let command = async move {
            let _guard = DropFlag(flag);
            std::future::pending::<anyhow::Result<()>>().await
        };
        let signal = async {
            tokio::task::yield_now().await;
            Ok(())
        };
        let outcome = select_interrupt(command, signal).await.unwrap();
        assert!(outcome.is_none());
        assert!(
            dropped.get(),
            "active command future must be dropped on SIGINT"
        );
    }

    #[tokio::test]
    async fn completed_command_ignores_pending_sigint() {
        let outcome = select_interrupt(
            async { Ok(()) },
            std::future::pending::<std::io::Result<()>>(),
        )
        .await
        .unwrap();
        assert!(matches!(outcome, Some(Ok(()))));
    }

    #[tokio::test]
    async fn sigint_listener_error_is_propagated() {
        let error = select_interrupt(std::future::pending::<anyhow::Result<()>>(), async {
            Err(std::io::Error::other("signal channel closed"))
        })
        .await
        .unwrap_err();
        assert!(format!("{error:#}").contains("failed to listen for SIGINT"));
    }
}
