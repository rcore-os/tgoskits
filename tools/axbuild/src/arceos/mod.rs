use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use clap::{Args, Subcommand};
use ostool::{
    board::{RunBoardOptions, config::BoardRunConfig},
    build::config::Cargo,
};

use crate::{
    context::{AppContext, BuildCliArgs, ResolvedBuildRequest, SnapshotPersistence},
    execution::host_http::HostHttpServerGuard,
};

pub mod build;
pub mod cbuild;
pub mod config;
pub mod rootfs;
pub use crate::test::normal::arceos as test;

fn start_qemu_host_http_server(
    request: &ResolvedBuildRequest,
) -> anyhow::Result<Option<HostHttpServerGuard>> {
    request
        .qemu_config
        .as_deref()
        .map(crate::execution::qemu::load_qemu_case_host_http_server)
        .transpose()?
        .flatten()
        .map(|config| HostHttpServerGuard::start(&config, &request.package))
        .transpose()
}

// ---------------------------------------------------------------------------
// CLI types
// ---------------------------------------------------------------------------

/// ArceOS subcommands
#[derive(Subcommand)]
pub enum Command {
    /// Build ArceOS application
    Build(ArgsBuild),
    /// Build and run ArceOS application in QEMU
    Qemu(ArgsQemu),
    /// Export an expanded ArceOS preset as a build config file
    Defconfig(ArgsDefconfig),
    /// Inspect ArceOS build presets and resolved config inputs
    Config(ArgsConfig),
    /// Run ArceOS test suites
    Test(test::ArgsTest),
    /// Build and run ArceOS application with U-Boot
    Uboot(ArgsUboot),
    /// Build and run ArceOS application on a remote board
    Board(ArgsBoard),
}

#[derive(Args)]
pub struct ArgsBuild {
    /// Built-in Rust compilation recipe; may be combined with a sparse TOML.
    #[arg(long, value_name = "NAME")]
    pub preset: Option<String>,
    #[arg(short, long)]
    pub config: Option<PathBuf>,
    #[arg(short, long)]
    pub package: Option<String>,
    #[arg(long)]
    pub arch: Option<String>,
    #[arg(short, long)]
    pub target: Option<String>,

    #[arg(long, value_name = "CPUS")]
    pub smp: Option<usize>,

    #[arg(long)]
    pub debug: bool,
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

    #[arg(short = 'b', long = "board-type")]
    pub board_type: Option<String>,

    #[arg(long)]
    pub server: Option<String>,

    #[arg(long)]
    pub port: Option<u16>,
}

#[derive(Args)]
pub struct ArgsDefconfig {
    pub preset: String,
}

#[derive(Args)]
pub struct ArgsConfig {
    #[command(subcommand)]
    pub command: ConfigCommand,
}

#[derive(Subcommand)]
pub enum ConfigCommand {
    /// List available preset names, board IDs, and targets
    Ls,
    /// Show the resolved build input without building or updating snapshots
    Show(ArgsBuild),
}

// ---------------------------------------------------------------------------
// ArceOS executor
// ---------------------------------------------------------------------------

pub struct ArceOS {
    pub(super) app: AppContext,
}

impl From<&ArgsBuild> for BuildCliArgs {
    fn from(args: &ArgsBuild) -> Self {
        Self {
            preset: args.preset.clone(),
            config: args.config.clone(),
            package: args.package.clone(),
            arch: args.arch.clone(),
            target: args.target.clone(),
            smp: args.smp,
            debug: args.debug,
        }
    }
}

impl ArceOS {
    pub fn new() -> anyhow::Result<Self> {
        let app = AppContext::new()?;
        Ok(Self { app })
    }

    pub async fn execute(&mut self, command: Command) -> anyhow::Result<()> {
        match command {
            Command::Build(args) => self.build(args).await,
            Command::Qemu(args) => self.qemu(args).await,
            Command::Defconfig(args) => self.defconfig(args),
            Command::Config(args) => self.config(args),
            Command::Uboot(args) => self.uboot(args).await,
            Command::Board(args) => self.board(args).await,
            Command::Test(args) => self.test(args).await,
        }
    }

    async fn build(&mut self, args: ArgsBuild) -> anyhow::Result<()> {
        let request =
            self.prepare_request((&args).into(), None, None, SnapshotPersistence::Store)?;
        self.run_build_request(request).await
    }

    async fn qemu(&mut self, args: ArgsQemu) -> anyhow::Result<()> {
        let request = self.prepare_qemu_request(
            (&args.build).into(),
            args.qemu_config,
            SnapshotPersistence::Store,
        )?;
        if let Some(rootfs) = args.rootfs {
            rootfs::qemu_with_explicit_rootfs(self, request, rootfs).await
        } else {
            self.run_qemu_request(request).await
        }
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

    fn defconfig(&mut self, args: ArgsDefconfig) -> anyhow::Result<()> {
        let path = config::write_defconfig(self.app.workspace_root(), &args.preset)?;
        println!("Generated {} for preset {}", path.display(), args.preset);
        Ok(())
    }

    fn config(&mut self, args: ArgsConfig) -> anyhow::Result<()> {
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
                        "{} {} {}",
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
        }
        Ok(())
    }

    async fn board(&mut self, args: ArgsBoard) -> anyhow::Result<()> {
        let request =
            self.prepare_request((&args.build).into(), None, None, SnapshotPersistence::Store)?;
        self.run_board_request(
            request,
            args.board_config,
            RunBoardOptions {
                board_type: args.board_type,
                server: args.server,
                port: args.port,
            },
        )
        .await
    }

    // ---- test dispatch ----

    async fn test(&mut self, args: test::ArgsTest) -> anyhow::Result<()> {
        test::test(self, args).await
    }

    // ---- internal helpers ----

    pub(super) fn prepare_request(
        &self,
        args: BuildCliArgs,
        qemu_config: Option<PathBuf>,
        uboot_config: Option<PathBuf>,
        persistence: SnapshotPersistence,
    ) -> anyhow::Result<ResolvedBuildRequest> {
        let (request, snapshot) =
            self.app
                .prepare_arceos_request(args, qemu_config, uboot_config)?;
        if persistence.should_store() {
            self.app.store_arceos_snapshot(&snapshot)?;
        }
        Ok(request)
    }

    fn prepare_qemu_request(
        &self,
        args: BuildCliArgs,
        qemu_config: Option<PathBuf>,
        persistence: SnapshotPersistence,
    ) -> anyhow::Result<ResolvedBuildRequest> {
        let (request, snapshot) = self.app.prepare_arceos_qemu_request(args, qemu_config)?;
        if persistence.should_store() {
            self.app.store_arceos_snapshot(&snapshot)?;
        }
        Ok(request)
    }

    pub(super) async fn load_qemu_config(
        &mut self,
        request: &ResolvedBuildRequest,
        cargo: &Cargo,
    ) -> anyhow::Result<Option<ostool::run::qemu::QemuConfig>> {
        let qemu = match request.qemu_config.as_deref() {
            Some(path) => self
                .app
                .read_qemu_config_from_path_for_cargo(cargo, path)
                .await
                .map(Some)?,
            None => {
                let path =
                    default_qemu_config_template_path(self.app.workspace_root(), &request.arch);
                self.app
                    .read_qemu_config_from_path_for_cargo(cargo, &path)
                    .await
                    .map(Some)?
            }
        };
        Ok(qemu)
    }

    pub(crate) async fn load_uboot_config(
        &mut self,
        request: &ResolvedBuildRequest,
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
        match board_config_path {
            Some(path) => {
                self.app
                    .read_board_run_config_from_path_for_cargo(cargo, path)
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

    async fn run_qemu_request(&mut self, request: ResolvedBuildRequest) -> anyhow::Result<()> {
        match build::arceos_build_mode(&request.config)? {
            build::ArceosBuildMode::Rust => {
                let cargo = build::load_cargo_config(&request, self.app.workspace_context())?;
                self.run_qemu_request_with_cargo(request, cargo, false)
                    .await
            }
            build::ArceosBuildMode::AppC { app_dir, app_name } => {
                self.run_c_app_qemu_request(request, app_dir, app_name)
                    .await
            }
        }
    }

    pub(crate) async fn run_board_request(
        &mut self,
        request: ResolvedBuildRequest,
        board_config_path: Option<PathBuf>,
        options: RunBoardOptions,
    ) -> anyhow::Result<()> {
        self.run_board_request_with_extra_rustflags(request, board_config_path, options, &[])
            .await
    }

    pub(super) async fn run_board_request_with_extra_rustflags(
        &mut self,
        request: ResolvedBuildRequest,
        board_config_path: Option<PathBuf>,
        options: RunBoardOptions,
        extra_rustflags: &[&str],
    ) -> anyhow::Result<()> {
        self.app.set_debug_mode(request.debug)?;
        match build::arceos_build_mode(&request.config)? {
            build::ArceosBuildMode::Rust => {
                let mut cargo = build::load_cargo_config(&request, self.app.workspace_context())?;
                if !extra_rustflags.is_empty() {
                    crate::build::append_cargo_rustflags(&mut cargo, extra_rustflags);
                }
                let board_config = self
                    .load_board_config(&cargo, board_config_path.as_deref())
                    .await?;
                self.app
                    .board(
                        cargo,
                        request.config_path().map(Path::to_path_buf),
                        board_config,
                        options,
                    )
                    .await
            }
            build::ArceosBuildMode::AppC { app_dir, app_name } => {
                if !extra_rustflags.is_empty() {
                    bail!("ArceOS board extra rustflags are only supported for Rust packages");
                }
                let cargo = build::load_c_app_cargo_config(&request, self.app.workspace_context())?;
                let mut board_config = self
                    .load_board_config(&cargo, board_config_path.as_deref())
                    .await?;
                let output = self.build_c_app_request(&request, app_dir, app_name)?;
                let symbol_initramfs = crate::execution::qemu::prepare_initramfs_with_symbols(
                    board_config.boot.initramfs.as_deref().map(Path::new),
                    &output.elf_path.with_extension("axbt"),
                )?;
                if let Some(archive) = &symbol_initramfs {
                    board_config.boot.initramfs =
                        Some(archive.path().to_string_lossy().into_owned());
                }
                self.app
                    .board_prepared_elf(
                        output.elf_path,
                        request.config_path().map(Path::to_path_buf),
                        board_config,
                        options,
                    )
                    .await
            }
        }
    }

    pub(crate) async fn run_app_qemu_request(
        &mut self,
        request: ResolvedBuildRequest,
    ) -> anyhow::Result<()> {
        let cargo = build::load_cargo_config(&request, self.app.workspace_context())?;
        self.run_qemu_request_with_cargo(request, cargo, true).await
    }

    async fn run_qemu_request_with_cargo(
        &mut self,
        request: ResolvedBuildRequest,
        cargo: Cargo,
        isolate_default_fat32: bool,
    ) -> anyhow::Result<()> {
        self.app.set_debug_mode(request.debug)?;
        let mut qemu = self
            .load_qemu_config(&request, &cargo)
            .await?
            .with_context(|| {
                format!(
                    "missing ArceOS QEMU config for target `{}`; pass --qemu-config or add {}",
                    request.target,
                    default_qemu_config_template_path(self.app.workspace_root(), &request.arch)
                        .display()
                )
            })?;
        // ArceOS currently boots its default QEMU path from a fresh FAT32 image.
        // Keep this distinct from the image-managed rootfs used by Starry and
        // Axvisor until their runtime filesystem contracts are unified.
        crate::execution::qemu::apply_smp_qemu_arg(&mut qemu, request.smp);
        if let Some(case_dir) = request.qemu_config.as_deref().and_then(Path::parent) {
            crate::execution::qemu::prepare_host_initramfs(
                self.app.workspace_root(),
                self.app.target_dir(),
                case_dir,
                &request.arch,
                &mut qemu,
            )?;
        }
        let fat32 = if isolate_default_fat32 {
            rootfs::stage_app_qemu_fat32(self.app.workspace_root(), &mut qemu)?
        } else {
            rootfs::prepare_default_qemu_fat32_rootfs(self.app.workspace_root(), &qemu)?;
            None
        };
        let result = async {
            rootfs::ensure_managed_qemu_rootfs_images(
                self.app.workspace_root(),
                self.app.target_dir(),
                &request.arch,
                &qemu,
            )
            .await?;
            let _host_http_server = start_qemu_host_http_server(&request)?;
            self.app
                .qemu(
                    cargo,
                    request.config_path().map(Path::to_path_buf),
                    Some(qemu),
                )
                .await
        }
        .await;
        if let Some(fat32) = fat32 {
            let cleanup = fat32
                .close()
                .context("remove ArceOS application FAT32 staging");
            if let Err(error) = cleanup {
                return match result {
                    Ok(()) => Err(error),
                    Err(run) => {
                        Err(run.context(format!("FAT32 staging cleanup also failed: {error:#}")))
                    }
                };
            }
        }
        result
    }

    async fn run_build_request(&mut self, request: ResolvedBuildRequest) -> anyhow::Result<()> {
        self.app.set_debug_mode(request.debug)?;
        match build::arceos_build_mode(&request.config)? {
            build::ArceosBuildMode::Rust => {
                let cargo = build::load_cargo_config(&request, self.app.workspace_context())?;
                build::build_application(&mut self.app, &request, cargo).await?;
                Ok(())
            }
            build::ArceosBuildMode::AppC { app_dir, app_name } => {
                let cargo = build::load_c_app_cargo_config(&request, self.app.workspace_context())?;
                let output = self.build_c_app_request(&request, app_dir, app_name)?;
                println!("[axbuild] cargo build elf={}", output.elf_path.display());
                if cargo.to_bin {
                    self.app
                        .prepare_elf_artifact(output.elf_path.clone(), true)
                        .await?;
                    println!(
                        "[axbuild] cargo build bin={}",
                        crate::context::cargo_bin_path_for_elf(&output.elf_path).display()
                    );
                }
                Ok(())
            }
        }
    }

    async fn run_uboot_request(&mut self, request: ResolvedBuildRequest) -> anyhow::Result<()> {
        self.app.set_debug_mode(request.debug)?;
        match build::arceos_build_mode(&request.config)? {
            build::ArceosBuildMode::Rust => {
                let cargo = build::load_cargo_config(&request, self.app.workspace_context())?;
                let uboot = self.load_uboot_config(&request, &cargo).await?;
                self.app
                    .uboot(cargo, request.config_path().map(Path::to_path_buf), uboot)
                    .await
            }
            build::ArceosBuildMode::AppC { app_dir, app_name } => {
                self.run_c_app_uboot_request(request, app_dir, app_name)
                    .await
            }
        }
    }

    pub(crate) fn build_c_app_request(
        &mut self,
        request: &ResolvedBuildRequest,
        app_dir: PathBuf,
        app_name: String,
    ) -> anyhow::Result<cbuild::ArceosCBuildOutput> {
        let config = request.config.clone();
        let paths = cbuild::default_c_app_artifact_paths(self.app.target_dir(), &app_name);
        let input = cbuild::ArceosCBuildInput {
            app_dir,
            app_name,
            target_dir: paths.target_dir,
            out_dir: paths.out_dir,
            features: config.common.features,
            include_dirs: Vec::new(),
            source_flags: Default::default(),
        };

        let output = cbuild::build_c_app(self.app.workspace_context(), request, &input)?;
        let map_path = output.elf_path.with_extension("axbt");
        crate::build::symbol_map::generate_axbt_map(&output.elf_path, &map_path)?;
        Ok(output)
    }

    async fn run_c_app_qemu_request(
        &mut self,
        request: ResolvedBuildRequest,
        app_dir: PathBuf,
        app_name: String,
    ) -> anyhow::Result<()> {
        self.app.set_debug_mode(request.debug)?;
        let cargo = build::load_c_app_cargo_config(&request, self.app.workspace_context())?;
        let mut qemu = self
            .load_qemu_config(&request, &cargo)
            .await?
            .with_context(|| {
                format!(
                    "ArceOS C app source {:?} requires an explicit qemu config",
                    request.source
                )
            })?;
        let output = self.build_c_app_request(&request, app_dir, app_name)?;
        // See `run_qemu_request_with_cargo`: default ArceOS QEMU keeps a FAT32 rootfs.
        crate::execution::qemu::apply_smp_qemu_arg(&mut qemu, request.smp);
        rootfs::prepare_default_qemu_fat32_rootfs(self.app.workspace_root(), &qemu)?;
        let symbol_initramfs = crate::execution::qemu::prepare_qemu_initramfs_with_symbols(
            &qemu,
            &output.elf_path.with_extension("axbt"),
            &request.target,
        )?;
        if let Some(archive) = &symbol_initramfs {
            qemu.boot.initramfs = Some(archive.path().to_string_lossy().into_owned());
        }
        self.app
            .prepare_elf_artifact(output.elf_path, qemu.to_bin)
            .await?;
        let _host_http_server = start_qemu_host_http_server(&request)?;
        self.app.run_prepared_qemu(qemu).await
    }

    async fn run_c_app_uboot_request(
        &mut self,
        request: ResolvedBuildRequest,
        app_dir: PathBuf,
        app_name: String,
    ) -> anyhow::Result<()> {
        self.app.set_debug_mode(request.debug)?;
        let cargo = build::load_c_app_cargo_config(&request, self.app.workspace_context())?;
        let uboot = self
            .load_uboot_config(&request, &cargo)
            .await?
            .with_context(|| {
                format!(
                    "ArceOS C app source {:?} requires an explicit uboot config",
                    request.source
                )
            })?;
        let output = self.build_c_app_request(&request, app_dir, app_name)?;
        let mut uboot = uboot;
        let symbol_initramfs = crate::execution::qemu::prepare_initramfs_with_symbols(
            uboot.boot.initramfs.as_deref().map(Path::new),
            &output.elf_path.with_extension("axbt"),
        )?;
        if let Some(archive) = &symbol_initramfs {
            uboot.boot.initramfs = Some(archive.path().to_string_lossy().into_owned());
        }
        self.app.prepare_elf_artifact(output.elf_path, true).await?;
        self.app.run_prepared_uboot(uboot).await
    }
}

pub(crate) fn default_qemu_config_template_path(workspace_root: &Path, arch: &str) -> PathBuf {
    crate::context::qemu_template_path(workspace_root, "arceos", arch)
}
