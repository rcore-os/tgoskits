//! Shared composable CLI argument groups reused across OS subcommands.

use std::path::PathBuf;

use clap::Args;
use ostool::board::RunBoardOptions;

/// Common build selection flags shared by ArceOS, StarryOS, and Axvisor.
#[derive(Args, Debug, Clone, Default, PartialEq, Eq)]
pub struct CommonBuildArgs {
    /// Built-in Rust compilation recipe; may be combined with a sparse TOML.
    #[arg(long, value_name = "NAME")]
    pub preset: Option<String>,

    #[arg(short, long)]
    pub config: Option<PathBuf>,

    #[arg(long)]
    pub arch: Option<String>,

    #[arg(short, long)]
    pub target: Option<String>,

    #[arg(long, value_name = "CPUS")]
    pub smp: Option<usize>,

    #[arg(long)]
    pub debug: bool,
}

/// Remote board connection overrides (`ostool-server`).
#[derive(Args, Debug, Clone, Default, PartialEq, Eq)]
pub struct BoardEndpointArgs {
    #[arg(short = 'b', long = "board-type", value_name = "BOARD_TYPE")]
    pub board_type: Option<String>,

    #[arg(long)]
    pub server: Option<String>,

    #[arg(long)]
    pub port: Option<u16>,
}

impl BoardEndpointArgs {
    pub fn into_run_options(self) -> RunBoardOptions {
        RunBoardOptions {
            board_type: self.board_type,
            server: self.server,
            port: self.port,
        }
    }
}

/// Shared `defconfig` positional preset selector.
#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct ArgsDefconfig {
    #[arg(value_name = "PRESET")]
    pub preset: String,
}
