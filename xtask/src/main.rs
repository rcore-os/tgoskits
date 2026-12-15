#![cfg_attr(not(any(windows, unix)), no_main)]
#![cfg_attr(not(any(windows, unix)), no_std)]

#[cfg(any(windows, unix))]
mod agent_review_bench;
#[cfg(any(windows, unix))]
mod sync_lint;

#[cfg(any(windows, unix))]
#[derive(clap::Parser)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[cfg(any(windows, unix))]
#[derive(clap::Subcommand)]
enum Commands {
    /// Run offline review benchmarks from historical PR snapshots
    AgentReviewBench {
        #[command(subcommand)]
        command: agent_review_bench::Command,
    },
    /// Run high-confidence atomic ordering checks for suspicious `Relaxed` synchronization
    SyncLint(sync_lint::SyncLintArgs),
    #[command(flatten)]
    Axbuild(Box<axbuild::Command>),
}

#[cfg(any(windows, unix))]
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    use clap::Parser;

    let cli = Cli::parse();
    match cli.command {
        Commands::AgentReviewBench { command } => agent_review_bench::execute(command).await,
        Commands::SyncLint(args) => sync_lint::run_sync_lint_command(&args),
        Commands::Axbuild(command) => axbuild::run_command(*command).await,
    }
}

#[cfg(not(any(windows, unix)))]
#[unsafe(no_mangle)]
pub extern "C" fn _start() {}

#[cfg(not(any(windows, unix)))]
#[panic_handler]
fn panic(_info: &core::panic::PanicInfo<'_>) -> ! {
    loop {}
}
