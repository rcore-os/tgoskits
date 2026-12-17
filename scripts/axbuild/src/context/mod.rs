use std::{
    env,
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, bail};
use log::info;
use ostool::{
    board::{self as ostool_board, BoardRunRequest, RunBoardOptions, config::BoardRunConfig},
    build::{
        self as ostool_build, CargoQemuRunnerArgs, CargoRunnerKind, RuntimeArtifactInput,
        config::{BuildConfig, BuildSystem, Cargo},
    },
    invocation::{Invocation, InvocationOptions},
    run::{
        qemu::{self as ostool_qemu, QemuConfig, RunQemuOptions},
        uboot::{self as ostool_uboot, UbootConfig},
    },
};

mod arch;
mod board_elf;
mod resolve;
mod snapshot;
#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
mod tests;
mod types;
mod workspace;

pub(crate) use arch::{
    CrossCompileSpec, LinuxQemuSpec, arch_for_target_checked, arch_spec_for_target,
    cross_compile_spec_for_arch_checked, default_rootfs_image_for_arch,
    linux_qemu_spec_for_arch_checked, resolve_arceos_arch_and_target,
    resolve_axvisor_arch_and_target, resolve_starry_arch_and_target,
    starry_arch_for_target_checked, starry_target_for_arch_checked, supported_arches,
    supported_targets, validate_supported_target,
};
pub(crate) use resolve::snapshot_path_value;
pub(crate) use snapshot::{export_config_only, export_config_with_snapshot};
pub(crate) use types::RequestEnvironment;
pub use types::{
    ARCEOS_SNAPSHOT_FILE, AXVISOR_SNAPSHOT_FILE, ArceosCommandSnapshot, ArceosQemuSnapshot,
    ArceosUbootSnapshot, AxvisorCliArgs, AxvisorCommandSnapshot, AxvisorQemuSnapshot,
    AxvisorUbootSnapshot, BuildCliArgs, DEFAULT_ARCEOS_ARCH, DEFAULT_ARCEOS_TARGET,
    DEFAULT_AXVISOR_ARCH, DEFAULT_AXVISOR_TARGET, DEFAULT_STARRY_ARCH, DEFAULT_STARRY_TARGET,
    ResolvedAxvisorRequest, ResolvedBuildRequest, ResolvedStarryRequest, STARRY_KERNEL_PACKAGE,
    STARRY_PACKAGE, STARRY_SNAPSHOT_FILE, StarryCliArgs, StarryCommandSnapshot, StarryQemuSnapshot,
    StarryUbootSnapshot,
};
pub(crate) use workspace::{
    WorkspaceContext, axbuild_tmp_dir, resolve_axbuild_artifact_path, workspace_manifest_path,
    workspace_metadata_root_manifest, workspace_metadata_root_manifest_with_deps,
    workspace_root_path,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SnapshotPersistence {
    Discard,
    Store,
}

const NO_SNAPSHOT_ENV: &str = "AXBUILD_NO_SNAPSHOT";

const DEFAULT_BOARD_WAIT: Duration = Duration::from_secs(30 * 60);

impl SnapshotPersistence {
    pub(crate) fn should_store(self) -> bool {
        matches!(self, Self::Store) && !snapshot_store_disabled()
    }
}

fn snapshot_store_disabled() -> bool {
    std::env::var_os(NO_SNAPSHOT_ENV)
        .as_deref()
        .is_some_and(|value| !value.is_empty() && value != OsStr::new("0"))
}

pub struct AppContext {
    invocation: Invocation,
    build_config_path: Option<PathBuf>,
    workspace: WorkspaceContext,
    original_path: OsString,
    debug: bool,
}

/// Select the frontend only for interactive runs. A recorder can explicitly
/// preserve keyboard input while it owns stdout.
async fn qemu_terminal(config: &QemuConfig) -> anyhow::Result<ostool_qemu::QemuTerminal> {
    use ostool_qemu::QemuTerminal;
    if !config.shell_check_steps.is_empty() {
        return Ok(QemuTerminal::Disabled);
    }
    #[cfg(unix)]
    if let Some(path) = std::env::var_os("AXBUILD_QEMU_SOCKET") {
        let stream = tokio::net::UnixStream::connect(path)
            .await
            .context("connecting QEMU console")?;
        return Ok(QemuTerminal::External(Box::new(stream)));
    }
    if std::env::var_os("AXBUILD_QEMU_KEYBOARD").as_deref() == Some(std::ffi::OsStr::new("1")) {
        return Ok(QemuTerminal::Local);
    }
    Ok(QemuTerminal::Auto)
}

impl AppContext {
    pub(crate) fn new() -> anyhow::Result<Self> {
        Self::new_with_target_dir(None)
    }

    pub(crate) fn new_with_target_dir(target_dir: Option<&Path>) -> anyhow::Result<Self> {
        let workspace = WorkspaceContext::discover(target_dir)?;
        Self::from_workspace_context(workspace)
    }

    pub(crate) fn from_workspace_root(
        workspace_root: &Path,
        target_dir: Option<&Path>,
    ) -> anyhow::Result<Self> {
        let workspace = WorkspaceContext::from_root(workspace_root, target_dir)?;
        Self::from_workspace_context(workspace)
    }

    fn from_workspace_context(workspace: WorkspaceContext) -> anyhow::Result<Self> {
        crate::support::logging::init_logging(workspace.root())?;

        info!("Workspace root: {}", workspace.root().display());
        info!(
            "Cargo target directory: {}",
            workspace.target_dir().display()
        );

        let invocation = Self::new_invocation(&workspace, false)
            .context("failed to initialize ostool invocation")?;
        Ok(Self {
            invocation,
            build_config_path: None,
            workspace,
            original_path: env::var_os("PATH").unwrap_or_default(),
            debug: false,
        })
    }

    pub(crate) fn workspace_root(&self) -> &Path {
        self.workspace.root()
    }

    pub(crate) fn workspace_metadata(&self) -> &cargo_metadata::Metadata {
        self.workspace.metadata()
    }

    pub(crate) fn target_dir(&self) -> &Path {
        self.workspace.target_dir()
    }

    pub(crate) fn workspace_context(&self) -> &WorkspaceContext {
        &self.workspace
    }

    pub(crate) async fn build(
        &mut self,
        cargo: Cargo,
        build_config_path: impl Into<Option<PathBuf>>,
    ) -> anyhow::Result<ostool_build::CargoBuildOutput> {
        reject_raw_target_dir_args(&cargo)?;
        self.set_build_config_path(build_config_path);
        let build_config_path = self.build_config_path.clone();
        let stage = StageLog::start(format!(
            "cargo build package={} target={} config={}",
            cargo.package,
            cargo.target,
            display_optional_path(build_config_path.as_deref())
        ));
        let output =
            ostool_build::cargo_build(&mut self.invocation, &cargo, build_config_path.as_deref())
                .await?;
        stage.done();
        let map_path = output.elf_path().with_extension("axbt");
        crate::build::symbol_map::generate_axbt_map(output.elf_path(), &map_path)?;
        crate::build::post_build::run_for_cargo(
            &cargo,
            self.workspace.root(),
            output.elf_path(),
            &cargo.package,
            self.workspace.target_dir(),
        )?;
        println!("[axbuild] cargo build elf={}", output.elf_path().display());
        if cargo.to_bin {
            println!(
                "[axbuild] cargo build bin={}",
                cargo_bin_path_for_elf(output.elf_path()).display()
            );
        }
        println!(
            "[axbuild] cargo build artifact_dir={}",
            output.cargo_artifact_dir().display()
        );
        Ok(output)
    }

    pub(crate) async fn prepare_elf_artifact(
        &mut self,
        elf_path: PathBuf,
        to_bin: bool,
    ) -> anyhow::Result<()> {
        self.invocation.prepare_elf_artifact(elf_path, to_bin).await
    }

    pub(crate) async fn qemu(
        &mut self,
        cargo: Cargo,
        build_config_path: impl Into<Option<PathBuf>>,
        qemu: Option<QemuConfig>,
    ) -> anyhow::Result<()> {
        reject_raw_target_dir_args(&cargo)?;
        let _path_guard = self.scoped_qemu_path(&cargo)?;
        self.set_build_config_path(build_config_path);
        let build_config_path = self.build_config_path.clone();
        let Some(mut qemu) = qemu else {
            return ostool_build::cargo_run(
                &mut self.invocation,
                &cargo,
                build_config_path.as_deref(),
                &CargoRunnerKind::Qemu(Box::new(CargoQemuRunnerArgs {
                    qemu: None,
                    debug: self.debug,
                    dtb_dump: false,
                })),
            )
            .await;
        };
        let stage = StageLog::start(format!(
            "qemu build+run package={} target={} config={}",
            cargo.package,
            cargo.target,
            display_optional_path(build_config_path.as_deref())
        ));
        let output = self.build(cargo.clone(), build_config_path).await?;
        self.prepare_elf_artifact(output.elf_path().to_path_buf(), qemu.to_bin)
            .await?;
        let symbol_initramfs = crate::execution::qemu::prepare_qemu_initramfs_with_symbols(
            &qemu,
            &output.elf_path().with_extension("axbt"),
            &cargo.target,
        )?;
        if let Some(archive) = &symbol_initramfs {
            qemu.boot.initramfs = Some(archive.path().to_string_lossy().into_owned());
        }
        let result = self.run_qemu(&cargo, qemu).await;
        if result.is_ok() {
            stage.done();
        }
        result
    }

    pub(crate) async fn run_qemu(&mut self, cargo: &Cargo, qemu: QemuConfig) -> anyhow::Result<()> {
        let success_regex = crate::support::qemu_success::configured_success_regex(&qemu);
        let success_output =
            crate::support::qemu_success::capture_required_success_output(&success_regex);
        let stage = StageLog::start(format!(
            "qemu run package={} target={}",
            cargo.package, cargo.target
        ));
        let result = self
            .run_qemu_captured(cargo, qemu, success_output.clone())
            .await;
        let result = crate::support::qemu_success::verify_qemu_success_contract(
            result,
            success_output.as_ref(),
        );
        if result.is_ok() {
            stage.done();
        }
        result
    }

    /// Runs a QEMU configuration that supplies its own `-kernel` argument
    /// (for example a Linux image that kexecs into a built guest) while still
    /// using the managed QEMU service for timeouts and serial checks.
    pub(crate) async fn run_qemu_external_kernel(
        &mut self,
        cargo: &Cargo,
        arch: &str,
        qemu: QemuConfig,
    ) -> anyhow::Result<()> {
        let success_regex = crate::support::qemu_success::configured_success_regex(&qemu);
        let success_output =
            crate::support::qemu_success::capture_required_success_output(&success_regex);
        let stage = StageLog::start(format!(
            "qemu run external-kernel package={} target={}",
            cargo.package, cargo.target
        ));
        let _path_guard = self.scoped_qemu_path(cargo)?;
        reject_raw_target_dir_args(cargo)?;
        let output_capture = success_output
            .as_ref()
            .map(|output| {
                crate::support::qemu_output_capture::QemuOutputCaptureGuard::install(Some(
                    output.clone(),
                ))
            })
            .transpose()
            .context("failed to install QEMU output capture")?;
        crate::support::local_service::ensure_running().await?;
        let result = external_qemu::run(self.workspace_root(), arch, qemu).await;
        drop(output_capture);
        let result = crate::support::qemu_success::verify_qemu_success_contract(
            result,
            success_output.as_ref(),
        );
        if result.is_ok() {
            stage.done();
        }
        result
    }

    async fn run_qemu_captured(
        &mut self,
        cargo: &Cargo,
        qemu: QemuConfig,
        success_output: Option<crate::support::qemu_success::QemuSuccessOutput>,
    ) -> anyhow::Result<()> {
        let _path_guard = self.scoped_qemu_path(cargo)?;
        let output_capture = success_output
            .as_ref()
            .map(|output| {
                crate::support::qemu_output_capture::QemuOutputCaptureGuard::install(Some(
                    output.clone(),
                ))
            })
            .transpose()
            .context("failed to install QEMU output capture")?;
        self.activate_cargo_build_context(cargo)?;
        crate::support::local_service::ensure_running().await?;
        let result = ostool_qemu::run_qemu_with_terminal(
            &mut self.invocation,
            &qemu,
            RunQemuOptions { dtb_dump: false },
            qemu_terminal(&qemu).await?,
        )
        .await;
        drop(output_capture);
        result
    }

    pub(crate) async fn run_qemu_with_axtest_coverage(
        &mut self,
        cargo: &Cargo,
        mut qemu: QemuConfig,
    ) -> anyhow::Result<()> {
        if !crate::support::axtest_coverage::enabled(cargo) {
            return self.run_qemu(cargo, qemu).await;
        }

        let paths = crate::support::axtest_coverage::AxtestCoveragePaths::new(
            self.workspace_root(),
            &cargo.package,
            cargo
                .test
                .as_deref()
                .or(cargo.bin.as_deref())
                .unwrap_or(&cargo.package),
            &cargo.target,
        )?;
        crate::support::axtest_coverage::apply_qemu_monitor(&mut qemu, &paths)?;
        crate::support::axtest_coverage::update_success_regex(&mut qemu);
        let success_regex = crate::support::qemu_success::configured_success_regex(&qemu);
        let success_output =
            crate::support::qemu_success::capture_required_success_output(&success_regex);
        let success_output = success_output
            .context("axtest coverage requires a host completion success contract")?;
        let capture = crate::support::axtest_coverage::AxtestCoverageCaptureGuard::install(
            &paths,
            success_output.clone(),
        )
        .context("failed to install axtest coverage capture")?;
        let stage = StageLog::start(format!(
            "qemu run package={} target={}",
            cargo.package, cargo.target
        ));
        let host_completion_step = qemu.shell_check_steps.len().checked_sub(1);
        let result = self
            .run_qemu_captured(cargo, qemu, Some(success_output.clone()))
            .await;
        let coverage_result = capture.finish();
        let qemu_result = crate::support::qemu_success::verify_qemu_host_completion_contract(
            result,
            Some(&success_output),
            coverage_result.as_ref().ok().and(host_completion_step),
        );
        let result = crate::support::qemu_success::combine_qemu_and_coverage_results(
            qemu_result,
            coverage_result,
        );
        if result.is_ok() {
            stage.done();
        }
        result
    }

    pub(crate) async fn run_prepared_qemu(&mut self, qemu: QemuConfig) -> anyhow::Result<()> {
        let success_regex = crate::support::qemu_success::configured_success_regex(&qemu);
        let success_output =
            crate::support::qemu_success::capture_required_success_output(&success_regex);
        let output_capture = success_output
            .as_ref()
            .map(|output| {
                crate::support::qemu_output_capture::QemuOutputCaptureGuard::install(Some(
                    output.clone(),
                ))
            })
            .transpose()
            .context("failed to install QEMU output capture")?;
        crate::support::local_service::ensure_running().await?;
        let stage = StageLog::start("qemu run prepared artifact");
        let result = ostool_qemu::run_qemu_with_terminal(
            &mut self.invocation,
            &qemu,
            RunQemuOptions { dtb_dump: false },
            qemu_terminal(&qemu).await?,
        )
        .await;
        drop(output_capture);
        let result = crate::support::qemu_success::verify_qemu_success_contract(
            result,
            success_output.as_ref(),
        );
        if result.is_ok() {
            stage.done();
        }
        result
    }

    pub(crate) async fn run_prepared_uboot(&mut self, uboot: UbootConfig) -> anyhow::Result<()> {
        crate::support::local_service::ensure_running().await?;
        let stage = StageLog::start("uboot run prepared artifact");
        let result = ostool_uboot::run_uboot(&mut self.invocation, &uboot).await;
        if result.is_ok() {
            stage.done();
        }
        result
    }

    pub(crate) async fn uboot(
        &mut self,
        cargo: Cargo,
        build_config_path: impl Into<Option<PathBuf>>,
        mut uboot: Option<UbootConfig>,
    ) -> anyhow::Result<()> {
        reject_raw_target_dir_args(&cargo)?;
        self.set_build_config_path(build_config_path);
        let build_config_path = self.build_config_path.clone();
        let to_bin = cargo.to_bin;
        let stage = StageLog::start(format!(
            "uboot build+run package={} target={} config={}",
            cargo.package,
            cargo.target,
            display_optional_path(build_config_path.as_deref())
        ));
        let mut uboot = uboot.take().unwrap_or_default();
        let output = self.build(cargo.clone(), build_config_path).await?;
        let symbol_initramfs = crate::execution::qemu::prepare_initramfs_with_symbols(
            uboot.boot.initramfs.as_deref().map(Path::new),
            &output.elf_path().with_extension("axbt"),
        )?;
        if let Some(archive) = &symbol_initramfs {
            uboot.boot.initramfs = Some(archive.path().to_string_lossy().into_owned());
        }
        self.prepare_elf_artifact(output.elf_path().to_path_buf(), to_bin)
            .await?;
        let result = self.run_prepared_uboot(uboot).await;
        if result.is_ok() {
            stage.done();
        }
        result
    }

    pub(crate) async fn board(
        &mut self,
        cargo: Cargo,
        build_config_path: impl Into<Option<PathBuf>>,
        mut board_config: BoardRunConfig,
        options: RunBoardOptions,
    ) -> anyhow::Result<()> {
        reject_raw_target_dir_args(&cargo)?;
        self.set_build_config_path(build_config_path);
        let build_config_path = self.build_config_path.clone();
        let stage = StageLog::start(format!(
            "board build+run package={} target={} config={}",
            cargo.package,
            cargo.target,
            display_optional_path(build_config_path.as_deref())
        ));
        let output = self.build(cargo.clone(), build_config_path).await?;
        let symbol_initramfs = crate::execution::qemu::prepare_initramfs_with_symbols(
            board_config.boot.initramfs.as_deref().map(Path::new),
            &output.elf_path().with_extension("axbt"),
        )?;
        if let Some(archive) = &symbol_initramfs {
            board_config.boot.initramfs = Some(archive.path().to_string_lossy().into_owned());
        }
        let result = self
            .board_prepared_elf(
                output.elf_path().to_path_buf(),
                self.build_config_path.clone(),
                board_config,
                options,
            )
            .await;
        if result.is_ok() {
            stage.done();
        }
        result
    }

    pub(crate) async fn board_prepared_elf(
        &mut self,
        elf_path: PathBuf,
        build_config_path: impl Into<Option<PathBuf>>,
        board_config: BoardRunConfig,
        options: RunBoardOptions,
    ) -> anyhow::Result<()> {
        if !board_config.session_files.is_empty() {
            bail!(
                "board config contains `session_files`; use BoardRunRequest::with_session_files \
                 to provide the configuration directory"
            );
        }
        let board_request = PreparedBoardRequest::new(board_config, options);
        self.board_prepared_elf_with_request(elf_path, build_config_path, board_request)
            .await
    }

    pub(crate) async fn board_prepared_elf_with_request(
        &mut self,
        elf_path: PathBuf,
        build_config_path: impl Into<Option<PathBuf>>,
        board_request: PreparedBoardRequest,
    ) -> anyhow::Result<()> {
        self.set_build_config_path(build_config_path);
        let prepare_stage = StageLog::start(format!(
            "prepare runtime artifact elf={}",
            elf_path.display()
        ));
        let runtime_elf =
            board_elf::BoardElf::prepare(&elf_path, &self.workspace.axbuild_artifact_dir())?;
        ostool_build::prepare_runtime_artifact(
            &mut self.invocation,
            RuntimeArtifactInput::new(runtime_elf.path(), false),
        )?;
        prepare_stage.done();

        let PreparedBoardRequest {
            request,
            configured_server,
        } = board_request;
        crate::support::local_service::ensure_for_board_server(configured_server.as_deref())
            .await?;
        let run_stage = StageLog::start("board run prepared artifact");
        let result =
            ostool_board::run_prepared_board_with_request(&mut self.invocation, request).await;
        drop(runtime_elf);
        if result.is_ok() {
            run_stage.done();
        }
        result
    }

    pub(crate) fn set_debug_mode(&mut self, debug: bool) -> anyhow::Result<()> {
        if self.debug == debug {
            return Ok(());
        }

        self.invocation = Self::new_invocation(&self.workspace, debug)
            .context("failed to reinitialize ostool invocation")?;
        self.debug = debug;

        Ok(())
    }

    pub(crate) async fn read_qemu_config_from_path_for_cargo(
        &self,
        cargo: &Cargo,
        path: &Path,
    ) -> anyhow::Result<QemuConfig> {
        reject_raw_target_dir_args(cargo)?;
        ostool_qemu::read_config_from_path_for_cargo(&self.invocation, cargo, path).await
    }

    pub(crate) async fn read_uboot_config_from_path_for_cargo(
        &self,
        cargo: &Cargo,
        path: &Path,
    ) -> anyhow::Result<UbootConfig> {
        reject_raw_target_dir_args(cargo)?;
        ostool_uboot::read_config_from_path_for_cargo(&self.invocation, cargo, path).await
    }

    pub(crate) async fn ensure_uboot_config_for_cargo(
        &self,
        cargo: &Cargo,
    ) -> anyhow::Result<UbootConfig> {
        reject_raw_target_dir_args(cargo)?;
        ostool_uboot::ensure_config_for_cargo(&self.invocation, cargo).await
    }

    pub(crate) async fn read_board_run_config_from_path_for_cargo(
        &self,
        cargo: &Cargo,
        path: &Path,
    ) -> anyhow::Result<BoardRunConfig> {
        reject_raw_target_dir_args(cargo)?;
        ostool_board::read_run_config_from_path_for_cargo(&self.invocation, cargo, path).await
    }

    pub(crate) async fn ensure_board_run_config_in_dir_for_cargo(
        &self,
        cargo: &Cargo,
        dir: &Path,
    ) -> anyhow::Result<BoardRunConfig> {
        reject_raw_target_dir_args(cargo)?;
        ostool_board::ensure_run_config_in_dir_for_cargo(&self.invocation, cargo, dir).await
    }

    fn set_build_config_path(&mut self, path: impl Into<Option<PathBuf>>) {
        self.build_config_path = path.into();
    }

    fn activate_cargo_build_context(&mut self, cargo: &Cargo) -> anyhow::Result<()> {
        reject_raw_target_dir_args(cargo)?;
        let build_config_path = self.build_config_path.clone();
        ostool_build::activate_build_config(
            &mut self.invocation,
            &BuildConfig {
                system: BuildSystem::Cargo(Box::new(cargo.clone())),
                ..Default::default()
            },
            build_config_path.as_deref(),
        )
    }

    fn new_invocation(workspace: &WorkspaceContext, debug: bool) -> anyhow::Result<Invocation> {
        Invocation::new(InvocationOptions::new(
            Some(workspace.root().join("Cargo.toml")),
            Some(workspace.target_dir().to_path_buf()),
            None,
            debug,
        ))
    }

    fn scoped_qemu_path(&self, cargo: &Cargo) -> anyhow::Result<PathRestoreGuard> {
        let guard = PathRestoreGuard::new(self.original_path.clone());
        guard.restore();
        if should_use_loongarch_lvz_for(&cargo.package, &cargo.target) {
            configure_loongarch_qemu_path()?;
        }
        Ok(guard)
    }
}

/// Verifies the QEMU system emulator required by `arch` is executable before a
/// suite spends time building artifacts.
pub(crate) fn ensure_qemu_system_available(arch: &str) -> anyhow::Result<()> {
    let binary = linux_qemu_spec_for_arch_checked(arch)?.binary;
    if find_executable_on_path(binary).is_some() {
        return Ok(());
    }
    if arch == "loongarch64"
        && find_loongarch_qemu_dir().is_some_and(|dir| is_executable_file(&dir.join(binary)))
    {
        return Ok(());
    }
    bail!(
        "missing QEMU system emulator `{binary}` for architecture `{arch}`; install it and ensure \
         it is on PATH (the prepared CI container image must include every qemu-system executable \
         required by the test suites)"
    );
}

fn find_executable_on_path(binary: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    env::split_paths(&path)
        .map(|dir| dir.join(binary))
        .find(|candidate| is_executable_file(candidate))
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub(crate) fn reject_raw_target_dir_args(cargo: &Cargo) -> anyhow::Result<()> {
    if cargo
        .args
        .iter()
        .take_while(|argument| argument.as_str() != "--")
        .any(|argument| argument == "--target-dir" || argument.starts_with("--target-dir="))
    {
        bail!(
            "Cargo arguments for package `{}` contain a raw `--target-dir`; use the typed command \
             option when available or configure Cargo's target directory instead",
            cargo.package
        );
    }
    Ok(())
}

pub(crate) struct PreparedBoardRequest {
    request: BoardRunRequest,
    configured_server: Option<String>,
}

impl PreparedBoardRequest {
    pub(crate) fn new(board_config: BoardRunConfig, options: RunBoardOptions) -> Self {
        let configured_server =
            crate::support::local_service::configured_board_server(&board_config, Some(&options))
                .map(str::to_owned);
        Self {
            request: new_board_run_request(board_config, options),
            configured_server,
        }
    }

    pub(crate) fn with_session_files(
        mut self,
        root: &Path,
        relative_paths: &[PathBuf],
    ) -> anyhow::Result<Self> {
        self.request = self.request.with_session_files(root, relative_paths)?;
        Ok(self)
    }
}

pub(crate) fn new_board_run_request(
    board_config: BoardRunConfig,
    options: RunBoardOptions,
) -> BoardRunRequest {
    BoardRunRequest::new(board_config, options).with_allocation(None, DEFAULT_BOARD_WAIT)
}

pub(crate) fn board_run_request(
    board_config_path: &Path,
    board_config: BoardRunConfig,
    options: RunBoardOptions,
) -> anyhow::Result<PreparedBoardRequest> {
    let session_files = board_config.session_files.clone();
    let config_dir = board_config_path.parent().with_context(|| {
        format!(
            "board configuration path `{}` has no parent directory",
            board_config_path.display()
        )
    })?;
    PreparedBoardRequest::new(board_config, options).with_session_files(config_dir, &session_files)
}

struct StageLog {
    name: String,
    started: Instant,
}

impl StageLog {
    fn start(name: impl Into<String>) -> Self {
        let name = name.into();
        println!("[axbuild] {name} ...");
        Self {
            name,
            started: Instant::now(),
        }
    }

    fn done(self) {
        println!(
            "[axbuild] {} ... done ({:.2?})",
            self.name,
            self.started.elapsed()
        );
    }
}

fn display_optional_path(path: Option<&Path>) -> String {
    path.map(|path| path.display().to_string())
        .unwrap_or_else(|| "<default>".to_string())
}

pub(crate) fn cargo_bin_path_for_elf(elf_path: &Path) -> PathBuf {
    elf_path.with_extension("bin")
}

struct PathRestoreGuard {
    original_path: OsString,
}

impl PathRestoreGuard {
    fn new(original_path: OsString) -> Self {
        Self { original_path }
    }

    fn restore(&self) {
        unsafe {
            env::set_var("PATH", &self.original_path);
        }
    }
}

impl Drop for PathRestoreGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

fn should_use_loongarch_lvz_for(package: &str, target: &str) -> bool {
    package == "axvisor" && target.contains("loongarch64")
}

fn configure_loongarch_qemu_path() -> anyhow::Result<()> {
    let Some(qemu_dir) = find_loongarch_qemu_dir() else {
        return Ok(());
    };

    prepend_dir_to_path(&qemu_dir)?;
    info!(
        "Using LoongArch QEMU from PATH-prepended directory: {}",
        qemu_dir.display()
    );
    Ok(())
}

fn find_loongarch_qemu_dir() -> Option<PathBuf> {
    let env_executable = env::var_os("AXBUILD_QEMU_SYSTEM_LOONGARCH64")
        .map(PathBuf::from)
        .filter(|path| path.is_file())
        .and_then(|path| path.parent().map(Path::to_path_buf));
    if let Some(dir) = env_executable.filter(|dir| is_loongarch_qemu_dir(dir)) {
        return Some(dir);
    }

    let env_dir = env::var_os("AXBUILD_QEMU_DIR")
        .map(PathBuf::from)
        .filter(|dir| is_loongarch_qemu_dir(dir));
    if let Some(dir) = env_dir {
        return Some(dir);
    }

    loongarch_qemu_dir_candidates()
        .into_iter()
        .find(|dir| is_loongarch_qemu_dir(dir))
}

fn loongarch_qemu_dir_candidates() -> Vec<PathBuf> {
    let mut candidates = Vec::new();

    let cache_root = env::var_os("AXVISOR_QEMU_LVZ_CACHE")
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache/axvisor/qemu-lvz"))
        });
    if let Some(cache_root) = cache_root {
        candidates.push(cache_root.join("latest").join("bin"));
        candidates.extend(cached_loongarch_qemu_dirs(&cache_root));
    }

    candidates
}

fn cached_loongarch_qemu_dirs(cache_root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(cache_root) else {
        return Vec::new();
    };

    let mut dirs: Vec<_> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            if path.file_name().is_some_and(|name| name == "src") {
                return None;
            }
            let bin_dir = path.join("bin");
            is_loongarch_qemu_dir(&bin_dir).then_some(bin_dir)
        })
        .collect();
    dirs.sort();
    dirs
}

fn is_loongarch_qemu_dir(dir: &Path) -> bool {
    dir.join("qemu-system-loongarch64").exists()
}

fn prepend_dir_to_path(dir: &Path) -> anyhow::Result<()> {
    let current = env::var_os("PATH").unwrap_or_default();
    let mut paths: Vec<PathBuf> = env::split_paths(&current).collect();
    if paths.iter().any(|path| path == dir) {
        return Ok(());
    }

    paths.insert(0, dir.to_path_buf());
    let joined = env::join_paths(paths.iter())
        .map_err(|err| anyhow::anyhow!("failed to update PATH with {}: {err}", dir.display()))?;

    unsafe {
        env::set_var("PATH", joined);
    }
    Ok(())
}

mod external_qemu;
