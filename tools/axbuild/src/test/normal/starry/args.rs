use std::path::PathBuf;

use clap::{Args, Subcommand};

#[derive(Args)]
pub struct ArgsTest {
    #[command(subcommand)]
    pub command: TestCommand,
}

#[derive(Subcommand)]
pub enum TestCommand {
    /// Run Starry QEMU test suite
    Qemu(ArgsTestQemu),
    /// Run Starry remote board test suite
    Board(ArgsTestBoard),
    /// Run Starry-backed NixOS tests
    Nixos(ArgsTestNixos),
}

#[derive(Args, Debug, Clone)]
pub struct ArgsTestQemu {
    #[arg(
        long,
        value_name = "ARCH",
        required_unless_present_any = ["target", "list", "build_config"],
        conflicts_with = "build_config",
        help = "Starry architecture to test"
    )]
    pub arch: Option<String>,
    #[arg(
        short = 't',
        long,
        value_name = "TARGET",
        required_unless_present_any = ["arch", "list", "build_config"],
        conflicts_with = "build_config",
        help = "Starry target triple to test"
    )]
    pub target: Option<String>,
    #[arg(
        short = 'c',
        long = "test-case",
        value_name = "CASE",
        help = "Run only one Starry QEMU test case"
    )]
    pub test_case: Option<String>,
    #[arg(short = 'l', long, help = "List discovered Starry QEMU test cases")]
    pub list: bool,

    #[arg(
        long,
        value_name = "PATH",
        requires_all = ["qemu_config", "rootfs"],
        conflicts_with_all = ["test_case", "list"],
        help = "Run once with an external Starry build config"
    )]
    pub build_config: Option<PathBuf>,

    #[arg(
        long,
        value_name = "PATH",
        requires_all = ["build_config", "rootfs"],
        conflicts_with_all = ["test_case", "list"],
        help = "External QEMU config for a one-shot run"
    )]
    pub qemu_config: Option<PathBuf>,

    #[arg(
        long,
        value_name = "IMAGE",
        requires_all = ["build_config", "qemu_config"],
        conflicts_with_all = ["test_case", "list"],
        help = "Prepared rootfs image for a one-shot run"
    )]
    pub rootfs: Option<PathBuf>,

    #[arg(
        long,
        value_name = "ELF",
        requires = "build_config",
        help = "Boot this validated, byte-preserved ELF instead of the fresh build"
    )]
    pub fixed_elf: Option<PathBuf>,
}

#[derive(Args, Debug, Clone, Default)]
pub struct ArgsTestBoard {
    #[arg(
        short = 'c',
        long = "test-case",
        value_name = "CASE",
        value_delimiter = ',',
        help = "Run one or more Starry board test cases"
    )]
    pub test_case: Vec<String>,

    #[arg(
        long,
        value_name = "BOARD",
        help = "Run all Starry board test cases for one board"
    )]
    pub board: Option<String>,

    #[arg(short = 'b', long = "board-type", value_name = "BOARD_TYPE")]
    pub board_type: Option<String>,

    #[arg(long)]
    pub server: Option<String>,

    #[arg(long)]
    pub port: Option<u16>,

    #[arg(
        long,
        value_name = "PATH",
        help = "Override dtb_file consistently for all selected board test cases"
    )]
    pub dtb_file: Option<PathBuf>,

    #[arg(
        long = "case-param",
        value_name = "KEY=VALUE",
        help = "Override a declared board test case parameter (repeatable)"
    )]
    pub case_param: Vec<String>,

    #[arg(short = 'l', long, help = "List discovered Starry board test cases")]
    pub list: bool,
}

#[derive(Args, Debug, Clone, Default)]
pub struct ArgsTestNixos {
    #[arg(
        long,
        value_name = "ARCH",
        value_parser = ["x86_64"],
        required_unless_present = "list",
        requires = "test_case",
        conflicts_with = "list",
        help = "Starry architecture to test"
    )]
    pub arch: Option<String>,

    #[arg(
        short = 'c',
        long = "test-case",
        value_name = "CASE",
        required_unless_present = "list",
        requires = "arch",
        conflicts_with = "list",
        help = "Run one Starry-backed NixOS test case"
    )]
    pub test_case: Option<String>,

    #[arg(short = 'l', long, help = "List Starry-backed NixOS test cases")]
    pub list: bool,
}
