use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use ostool::{
    board::{RunBoardOptions, config::BoardRunConfig},
    build::config::Cargo,
};

pub use crate::app::axvisor as app;
use crate::context::{AppContext, AxvisorCliArgs, ResolvedAxvisorRequest, SnapshotPersistence};
pub mod build;
pub(crate) mod bundle;
pub mod config;
pub(crate) mod guest_build;
mod native_export;
pub mod rootfs;
pub use crate::test::normal::axvisor as test;
pub(crate) mod web_ui;

/// Axvisor host-side commands
#[derive(Subcommand)]
pub enum Command {
    /// Build Axvisor
    Build(ArgsBuild),
    /// Build and run Axvisor in QEMU
    Qemu(ArgsQemu),
    /// Build and run Axvisor on a remote board
    Board(ArgsBoard),
    /// List, build and run AxVisor applications
    App(app::ArgsApp),
    /// Run Axvisor test suites
    Test(ArgsTest),
    /// Build and run Axvisor with U-Boot
    Uboot(ArgsUboot),
    /// Export a built-in compilation preset to a TOML config file
    Defconfig(ArgsDefconfig),
    /// Compilation preset and config helpers
    Config(ArgsConfig),
}

#[derive(Args, Clone)]
pub struct ArgsBuild {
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

    #[arg(long = "vmconfig", alias = "vmconfigs")]
    pub vmconfigs: Vec<PathBuf>,
}

#[derive(Args)]
pub struct ArgsQemu {
    #[command(flatten)]
    pub build: ArgsBuild,

    #[arg(long)]
    pub qemu_config: Option<PathBuf>,

    /// Override the rootfs disk image path (skips auto-download).
    #[arg(long, value_name = "IMAGE")]
    pub rootfs: Option<PathBuf>,
}

#[derive(Args)]
pub struct ArgsUboot {
    #[command(flatten)]
    pub build: ArgsBuild,

    #[arg(long)]
    pub uboot_config: Option<PathBuf>,
}

#[derive(Args)]
pub struct ArgsBoard {
    #[command(flatten)]
    pub build: ArgsBuild,

    #[arg(long = "board-config")]
    pub board_config: Option<PathBuf>,

    #[arg(short = 'b', long)]
    pub board_type: Option<String>,

    #[arg(long)]
    pub server: Option<String>,

    #[arg(long)]
    pub port: Option<u16>,
}

#[derive(Args)]
pub struct ArgsDefconfig {
    #[arg(value_name = "PRESET")]
    pub preset: String,
}

#[derive(Args)]
pub struct ArgsConfig {
    #[command(subcommand)]
    pub command: ConfigCommand,
}

#[derive(Args)]
pub struct ArgsTest {
    #[command(subcommand)]
    pub command: TestCommand,
}

#[derive(Subcommand)]
pub enum TestCommand {
    /// Run Axvisor QEMU test suite
    Qemu(ArgsTestQemu),
    /// Run Axvisor U-Boot board test suite
    Uboot(ArgsTestUboot),
    /// Run Axvisor remote board test suite
    Board(ArgsTestBoard),
}

#[derive(Args, Debug, Clone)]
pub struct ArgsTestQemu {
    /// Explicit caller-owned suite root, containing the selected test group.
    #[arg(long)]
    pub test_root: Option<PathBuf>,

    #[arg(
        long,
        value_name = "ARCH",
        required_unless_present_any = ["target", "list"],
        help = "Axvisor architecture to test"
    )]
    pub arch: Option<String>,
    #[arg(
        short = 't',
        long,
        value_name = "TARGET",
        required_unless_present_any = ["arch", "list"],
        help = "Axvisor target triple to test"
    )]
    pub target: Option<String>,
    #[arg(
        short = 'g',
        long = "test-group",
        value_name = "GROUP",
        help = "Select a QEMU configuration group; repository tests default to the suite root"
    )]
    pub test_group: Option<String>,
    #[arg(
        short = 'c',
        long = "test-case",
        value_name = "CASE",
        value_delimiter = ',',
        help = "Run selected Axvisor QEMU cases; repeat or separate with commas"
    )]
    pub test_case: Vec<String>,
    #[arg(short = 'l', long, help = "List discovered Axvisor QEMU test cases")]
    pub list: bool,
}

#[derive(Args, Debug, Clone)]
pub struct ArgsTestUboot {
    #[arg(short = 'b', long, value_name = "BOARD")]
    pub board: String,

    #[arg(long, default_value = "linux", value_name = "GUEST")]
    pub guest: String,

    #[arg(long)]
    pub uboot_config: Option<PathBuf>,
}

#[derive(Args, Debug, Clone, Default)]
pub struct ArgsTestBoard {
    /// Explicit caller-owned suite root, containing the selected test group.
    #[arg(long)]
    pub test_root: Option<PathBuf>,

    #[arg(
        short = 'g',
        long = "test-group",
        value_name = "GROUP",
        help = "Select a board configuration group; repository tests default to the suite root"
    )]
    pub test_group: Option<String>,

    #[arg(
        short = 'c',
        long = "test-case",
        value_name = "CASE",
        value_delimiter = ',',
        help = "Run one or more Axvisor board test cases"
    )]
    pub test_case: Vec<String>,

    #[arg(
        long,
        value_name = "BOARD",
        value_delimiter = ',',
        help = "Run all Axvisor board test cases for one or more boards"
    )]
    pub board: Vec<String>,

    #[arg(short = 'b', long = "board-type", value_name = "BOARD_TYPE")]
    pub board_type: Option<String>,

    #[arg(long)]
    pub server: Option<String>,

    #[arg(long)]
    pub port: Option<u16>,

    #[arg(short = 'l', long, help = "List discovered Axvisor board test cases")]
    pub list: bool,
}

#[derive(Subcommand)]
pub enum ConfigCommand {
    /// List available board names
    Ls,
    /// Show the resolved build input without building or updating snapshots
    Show(ArgsBuild),
    /// Edit one guest configuration with menuconfig
    Vm {
        /// Guest configuration file to edit
        guest_config: PathBuf,
    },
}

pub struct Axvisor {
    pub(crate) app: AppContext,
}

impl From<&ArgsBuild> for AxvisorCliArgs {
    fn from(args: &ArgsBuild) -> Self {
        Self {
            preset: args.preset.clone(),
            config: args.config.clone(),
            arch: args.arch.clone(),
            target: args.target.clone(),
            smp: args.smp,
            debug: args.debug,
            vmconfigs: args.vmconfigs.clone(),
        }
    }
}

impl Axvisor {
    pub fn new() -> anyhow::Result<Self> {
        let app = AppContext::new()?;
        Ok(Self { app })
    }

    pub async fn execute(&mut self, command: Command) -> anyhow::Result<()> {
        match command {
            Command::Build(args) => self.build(args).await,
            Command::Qemu(args) => self.qemu(args).await,
            Command::Uboot(args) => self.uboot(args).await,
            Command::Board(args) => self.board(args).await,
            Command::Defconfig(args) => self.defconfig(args),
            Command::Config(args) => self.config(args).await,
            Command::Test(args) => self.test(args).await,
            Command::App(args) => self.app_command(args).await,
        }
    }

    async fn build(&mut self, args: ArgsBuild) -> anyhow::Result<()> {
        let request =
            self.prepare_request((&args).into(), None, None, SnapshotPersistence::Store)?;
        self.run_build_request(request).await
    }

    async fn qemu(&mut self, args: ArgsQemu) -> anyhow::Result<()> {
        rootfs::qemu(self, args).await
    }

    async fn uboot(&mut self, args: ArgsUboot) -> anyhow::Result<()> {
        let request = self.prepare_request(
            (&args.build).into(),
            None,
            args.uboot_config,
            SnapshotPersistence::Store,
        )?;
        self.run_uboot_request(request).await
    }

    async fn board(&mut self, args: ArgsBoard) -> anyhow::Result<()> {
        let mut request =
            self.prepare_request((&args.build).into(), None, None, SnapshotPersistence::Store)?;
        self.app.set_debug_mode(request.debug)?;
        let cargo = build::load_cargo_config(&request, self.app.workspace_context())?;
        let mut board_config = self
            .load_board_config(&cargo, args.board_config.as_deref())
            .await?;
        // Board-only handoffs may resolve guest images to paths published by
        // the board root filesystem (for example `/linux/...`).
        self.prepare_guest_payload(&mut request, &mut board_config.boot, &cargo, true)
            .await?;
        self.app
            .board(
                cargo,
                request.config_path().map(Path::to_path_buf),
                board_config,
                RunBoardOptions {
                    board_type: args.board_type,
                    server: args.server,
                    port: args.port,
                },
            )
            .await
    }

    fn defconfig(&mut self, args: ArgsDefconfig) -> anyhow::Result<()> {
        let workspace_root = self.app.workspace_root().to_path_buf();
        let path = config::write_defconfig(&workspace_root, &args.preset)?;
        println!("Generated {} from preset {}", path.display(), args.preset);
        Ok(())
    }

    async fn config(&mut self, args: ArgsConfig) -> anyhow::Result<()> {
        match args.command {
            ConfigCommand::Ls => {
                if std::env::var_os("TG_CATALOG_JSON").is_some() {
                    let presets=config::presets::PRESETS.iter().map(|p|serde_json::json!({
                        "name": p.name,"board":p.common.board.id,"target":p.common.board.target
                    })).collect::<Vec<_>>();
                    println!("{}", serde_json::to_string(&presets)?);
                    return Ok(());
                }
                for preset in config::presets::PRESETS {
                    println!(
                        "{}\t{}\t{}",
                        preset.name, preset.common.board.id, preset.common.board.target
                    );
                }
            }
            ConfigCommand::Show(args) => {
                let request =
                    self.prepare_request((&args).into(), None, None, SnapshotPersistence::Discard)?;
                crate::build::show_config(
                    &request.config,
                    &request.source,
                    request.runtime,
                    &request.environment_features,
                )?;
            }
            ConfigCommand::Vm { guest_config } => {
                let _ = jkconfig::run::<axvmconfig::GuestConfig>(guest_config, true, &[]).await?;
            }
        }
        Ok(())
    }

    async fn test(&mut self, args: ArgsTest) -> anyhow::Result<()> {
        test::test(self, args).await
    }

    pub(super) fn prepare_request(
        &mut self,
        args: AxvisorCliArgs,
        qemu_config: Option<PathBuf>,
        uboot_config: Option<PathBuf>,
        persistence: SnapshotPersistence,
    ) -> anyhow::Result<ResolvedAxvisorRequest> {
        let (request, snapshot) =
            self.app
                .prepare_axvisor_request(args, qemu_config, uboot_config)?;
        if persistence.should_store() {
            self.app.store_axvisor_snapshot(&snapshot)?;
        }
        Ok(request)
    }

    pub(crate) async fn load_uboot_config(
        &mut self,
        request: &ResolvedAxvisorRequest,
        cargo: &Cargo,
    ) -> anyhow::Result<Option<ostool::run::uboot::UbootConfig>> {
        match request.uboot_config.as_deref() {
            Some(path) => self
                .app
                .read_uboot_config_from_path_for_cargo(cargo, path)
                .await
                .map(Some),
            None => Ok(None),
        }
    }

    pub(crate) async fn load_board_config(
        &mut self,
        cargo: &Cargo,
        board_config_path: Option<&Path>,
    ) -> anyhow::Result<BoardRunConfig> {
        self.load_selected_board_config(cargo, board_config_path, None)
            .await
    }

    pub(crate) async fn load_selected_board_config(
        &mut self,
        cargo: &Cargo,
        board_config_path: Option<&Path>,
        selected: Option<&[String]>,
    ) -> anyhow::Result<BoardRunConfig> {
        match board_config_path {
            Some(path) => {
                let plan =
                    crate::axvisor::test::checks::load_selected_runtime_checks(path, selected)?;
                crate::axvisor::test::checks::require_outer_deadline_contract(&plan)?;
                let expanded = crate::axvisor::test::checks::materialize_selected_runtime_checks(
                    path,
                    &self.app.target_dir().join("axbuild/runtime-configs"),
                    selected,
                )?;
                let runtime_path = expanded.as_ref().map_or(path, |file| file.path());
                self.app
                    .read_board_run_config_from_path_for_cargo(cargo, runtime_path)
                    .await
            }
            None => {
                let workspace_root = self.app.workspace_root().to_path_buf();
                self.app
                    .ensure_board_run_config_in_dir_for_cargo(cargo, &workspace_root)
                    .await
            }
        }
    }

    async fn run_build_request(
        &mut self,
        mut request: ResolvedAxvisorRequest,
    ) -> anyhow::Result<()> {
        self.app.set_debug_mode(request.debug)?;
        let mut cargo = build::load_cargo_config(&request, self.app.workspace_context())?;
        let native_export = request
            .source
            .preset()
            .and_then(config::presets::native_export_for);
        if native_export.is_some() {
            cargo.to_bin = true;
        }
        let output = self
            .app
            .build(cargo.clone(), request.config_path().map(Path::to_path_buf))
            .await?;
        let mut boot = ostool::BootPayloadConfig::default();
        self.prepare_guest_payload(&mut request, &mut boot, &cargo, false)
            .await?;
        if let Some((preset_name, efi_file_name)) = native_export {
            self.publish_native_export(
                preset_name,
                efi_file_name,
                output.elf_path(),
                boot.initramfs.as_deref().map(Path::new),
            )?;
        }
        Ok(())
    }

    fn publish_native_export(
        &self,
        preset_name: &str,
        efi_file_name: &str,
        elf_path: &Path,
        initramfs: Option<&Path>,
    ) -> anyhow::Result<()> {
        let (efi_path, initramfs_path) = native_export::publish(
            self.app.target_dir(),
            preset_name,
            efi_file_name,
            elf_path,
            initramfs,
        )?;
        println!("AxVisor native EFI {}", efi_path.display());
        println!("AxVisor native initramfs {}", initramfs_path.display());
        Ok(())
    }

    async fn run_uboot_request(
        &mut self,
        mut request: ResolvedAxvisorRequest,
    ) -> anyhow::Result<()> {
        self.app.set_debug_mode(request.debug)?;
        let cargo = build::load_cargo_config(&request, self.app.workspace_context())?;
        let mut uboot = match self.load_uboot_config(&request, &cargo).await? {
            Some(config) => config,
            None => self.app.ensure_uboot_config_for_cargo(&cargo).await?,
        };
        self.prepare_guest_payload(&mut request, &mut uboot.boot, &cargo, true)
            .await?;
        self.app
            .uboot(
                cargo,
                request.config_path().map(Path::to_path_buf),
                Some(uboot),
            )
            .await
    }

    pub(super) async fn prepare_guest_payload(
        &mut self,
        request: &mut ResolvedAxvisorRequest,
        boot: &mut ostool::BootPayloadConfig,
        cargo: &Cargo,
        allow_external_assets: bool,
    ) -> anyhow::Result<()> {
        request.vmconfigs = build::load_vmconfigs(request, self.app.workspace_context())?;
        attach_guest_payload(
            &mut self.app,
            request,
            boot,
            cargo,
            false,
            allow_external_assets,
        )
        .await
    }
}

/// Prepares the AxVisor guest payload for one explicit axtest execution unit.
///
/// The ktest runner owns its Cargo target selection, so it cannot reuse the
/// [`Axvisor`] command object. The resource pipeline stays the same: an optional
/// `host-initramfs.toml` sidecar next to the run configuration may select guest
/// configurations and publishes the package even when the build configuration
/// lists none; without that sidecar the build configuration's `vm_configs` are
/// used, so a case that owns no sidecar still boots the guests its build
/// declares.
pub(crate) async fn prepare_ktest_guest_payload(
    app: &mut AppContext,
    request: &mut ResolvedAxvisorRequest,
    boot: &mut ostool::BootPayloadConfig,
    cargo: &Cargo,
    sidecar_dir: &Path,
    allow_external_assets: bool,
) -> anyhow::Result<()> {
    let inputs = bundle::case_inputs(sidecar_dir)?;
    request.vmconfigs = match &inputs.vm_configs {
        Some(configs) => build::resolve_vmconfigs(configs, app.workspace_context())?,
        None => build::load_vmconfigs(request, app.workspace_context())?,
    };
    attach_guest_payload(
        app,
        request,
        boot,
        cargo,
        inputs.vm_configs.is_some(),
        allow_external_assets,
    )
    .await
}

/// Packs the selected guest configurations and their boot images into the host
/// archive already carried by `boot`.
async fn attach_guest_payload(
    app: &mut AppContext,
    request: &ResolvedAxvisorRequest,
    boot: &mut ostool::BootPayloadConfig,
    cargo: &Cargo,
    empty_package: bool,
    allow_external_assets: bool,
) -> anyhow::Result<()> {
    rootfs::ensure_guest_image_bundles(request, app.workspace_root(), app.target_dir()).await?;
    let web_ui_dist = web_ui::build_dist(&cargo.features, &request.axvisor_dir, app.target_dir())?;
    let output = app
        .target_dir()
        .join("axbuild/axvisor/host-initramfs")
        .join(format!("{}.cpio", request.arch));
    bundle::attach_with_external_assets(
        &request.vmconfigs,
        empty_package,
        web_ui_dist.as_deref(),
        &output,
        &mut boot.initramfs,
        allow_external_assets,
    )
}

fn default_qemu_config_template_path(workspace_root: &Path, arch: &str) -> PathBuf {
    crate::context::qemu_template_path(workspace_root, "axvisor", arch)
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[derive(Parser)]
    struct BoardCli {
        #[command(flatten)]
        board: ArgsTestBoard,
    }

    #[test]
    fn board_case_selector_accepts_repeated_and_comma_separated_values() {
        let cli =
            BoardCli::try_parse_from(["test", "--test-case", "smoke,direct", "--test-case", "pci"])
                .unwrap();

        assert_eq!(cli.board.test_case, ["smoke", "direct", "pci"]);
    }
}
