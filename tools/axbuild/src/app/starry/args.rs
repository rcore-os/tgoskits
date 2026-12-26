use std::path::PathBuf;

use clap::{Args, Subcommand};

use super::StarryAppKind;

#[derive(Args, Debug, Clone)]
pub struct ArgsApp {
    #[command(subcommand)]
    pub command: AppCommand,
}

#[derive(Subcommand, Debug, Clone)]
pub enum AppCommand {
    /// List discovered Starry apps
    List(ArgsAppList),
    /// Build and run a Starry QEMU app
    Qemu(ArgsAppQemu),
    /// Build and run a Starry app on a remote board
    Board(ArgsAppBoard),
}

#[derive(Args, Debug, Clone)]
pub struct ArgsAppList {
    #[arg(long, value_enum)]
    pub kind: Option<StarryAppKind>,
}

#[derive(Args, Debug, Clone, Default)]
pub struct ArgsAppQemu {
    /// Run all discovered QEMU apps after capability filtering
    #[arg(long, conflicts_with_all = ["test_case", "nixos_case", "all_nixos_cases", "list_nixos_cases"])]
    pub all: bool,

    /// Select apps/starry/<CASE> or tests/benchmarks/starry/<CASE> as benchmark/<CASE>
    #[arg(short = 't', long = "test-case", value_name = "CASE")]
    pub test_case: Option<String>,

    /// Select a case from the Starry-backed NixOS test app
    #[arg(long = "case", value_name = "CASE", conflicts_with_all = ["all_nixos_cases", "list_nixos_cases"])]
    pub nixos_case: Option<String>,

    /// Run all cases from the Starry-backed NixOS test app
    #[arg(long = "all-cases", conflicts_with_all = ["nixos_case", "list_nixos_cases"])]
    pub all_nixos_cases: bool,

    /// List cases from the Starry-backed NixOS test app
    #[arg(long = "list-cases", conflicts_with_all = ["nixos_case", "all_nixos_cases"])]
    pub list_nixos_cases: bool,

    /// Declare an available capability, e.g. board:OrangePi-5-Plus
    #[arg(long = "cap", value_name = "CAP")]
    pub caps: Vec<String>,

    #[arg(long)]
    pub arch: Option<String>,

    #[arg(long = "qemu-config")]
    pub qemu_config: Option<PathBuf>,

    /// Submit a prepared, self-contained QEMU app to the local Studio service.
    #[arg(long, requires_all = ["test_case", "qemu_config"], conflicts_with = "debug")]
    pub studio_request: Option<PathBuf>,

    #[arg(long)]
    pub debug: bool,
}

#[derive(Args, Debug, Clone)]
pub struct ArgsAppBoard {
    /// Select apps/starry/<CASE> or tests/benchmarks/starry/<CASE> as benchmark/<CASE>
    #[arg(short = 't', long = "test-case", value_name = "CASE")]
    pub test_case: String,

    #[arg(long = "board-config")]
    pub board_config: Option<PathBuf>,

    #[arg(short = 'b', long)]
    pub board_type: Option<String>,

    #[arg(long)]
    pub server: Option<String>,

    #[arg(long)]
    pub port: Option<u16>,

    #[arg(long)]
    pub debug: bool,

    /// Build and upload app files while connecting to the board's default Linux
    #[arg(long)]
    pub linux_stage: bool,
}
