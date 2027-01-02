//! Application selection, preparation and run orchestration.
use ostool::board::RunBoardOptions;

use super::{
    discovery::{case_directory, owner_prepare_source, to_case},
    preparation::{BOARD_ASSETS, CASE_ASSETS, DECLARED_PREPARE, HOST_PREBUILD, check_entry_inputs},
    qemu::prepare_selected_qemu_case,
    selection::{missing_caps, require_caps, select_board, select_qemu},
};
use crate::{
    app::catalog::AppEntry,
    context::{RequestEnvironment, SnapshotPersistence, StarryCliArgs, arch_for_target_checked},
    execution::{case as qemu_case, host_http::HostHttpServerGuard, qemu},
    starry::{Starry, app, build, rootfs, test},
};

pub(crate) async fn execute_entry(
    entry: &AppEntry,
    caps: &[String],
    linux_stage: bool,
) -> anyhow::Result<()> {
    require_caps(entry, caps)?;
    let mut starry = Starry::new()?;
    let workspace = starry.app.workspace_root();
    anyhow::ensure!(
        entry.run.starts_with(case_directory(workspace, &entry.id)),
        "Starry app `{}` does not belong to the current workspace",
        entry.id
    );
    match entry.env.as_str() {
        "qemu" => {
            anyhow::ensure!(!linux_stage, "--linux-stage requires a board app");
            let args = app::ArgsAppQemu {
                test_case: Some(entry.id.clone()),
                arch: Some(entry.target.clone()),
                caps: caps.to_vec(),
                ..Default::default()
            };
            if entry.id == "nixos" {
                return starry.app_qemu_run(args).await;
            }
            starry.app_qemu(entry, &args).await
        }
        "board" => {
            let args = app::ArgsAppBoard {
                test_case: entry.id.clone(),
                board_config: None,
                board_type: None,
                server: None,
                port: None,
                debug: false,
                linux_stage,
            };
            starry.run_board_entry(entry, args).await
        }
        other => anyhow::bail!("unsupported Starry app environment `{other}`"),
    }
}

impl Starry {
    pub(crate) async fn app_command(&mut self, args: app::ArgsApp) -> anyhow::Result<()> {
        eprintln!("`starry app` is deprecated; use `cargo xtask app … --os starry`");
        match args.command {
            app::AppCommand::List(args) => app::print_apps(self.app.workspace_root(), args.kind),
            app::AppCommand::Qemu(args) => self.app_qemu_run(args).await,
            app::AppCommand::Board(args) => self.app_board(args).await,
        }
    }

    async fn app_qemu_run(&mut self, args: app::ArgsAppQemu) -> anyhow::Result<()> {
        if (args.nixos_case.is_some() || args.all_nixos_cases || args.list_nixos_cases)
            && args.test_case.as_deref() != Some("nixos")
        {
            anyhow::bail!("NixOS case options require `-t nixos`");
        }
        if args.test_case.as_deref() == Some("nixos") {
            let workspace = self.app.workspace_root().to_path_buf();
            return app::run_nixos_app(&workspace, &args, async |request| {
                test::run_nixos(self, request).await
            })
            .await;
        }
        let apps = select_qemu(self.app.workspace_root(), &args)?;
        let mut summary = crate::execution::qemu::QemuTestSummary::default();
        let mut skipped = 0;
        for (index, app) in apps.iter().enumerate() {
            let missing = missing_caps(app, &args.caps);
            if !missing.is_empty() {
                if args.test_case.is_some() {
                    anyhow::bail!(
                        "Starry app `{}` is missing required capabilities: {}",
                        app.id,
                        missing.join(", ")
                    );
                }
                println!("SKIP\t{}\tmissing {}", app.id, missing.join(","));
                skipped += 1;
                continue;
            }
            println!(
                "{}",
                format_app_run_progress(index + 1, apps.len(), &app.id, args.arch.as_deref())
            );
            let result = self.app_qemu(app, &args).await;
            if !args.all {
                return result;
            }
            match result {
                Ok(()) => summary.pass_with_detail(
                    &app.id,
                    args.arch
                        .as_deref()
                        .unwrap_or(crate::context::DEFAULT_STARRY_ARCH),
                ),
                Err(error) => {
                    eprintln!("failed: {}: {error:#}", app.id);
                    summary.fail_with_detail(&app.id, format!("{error:#}"));
                }
            }
        }
        anyhow::ensure!(apps.len() > skipped, "no Starry QEMU apps ran");
        summary.finish_with_total_detail(
            "Starry apps",
            "app",
            Some(&format!("selected={} skipped={skipped}", apps.len())),
        )
    }

    async fn app_qemu(&mut self, entry: &AppEntry, args: &app::ArgsAppQemu) -> anyhow::Result<()> {
        let PreparedAppQemuContext {
            case,
            request,
            test_case,
        } = self.prepare_app_qemu_context(entry, args).await?;

        if let Some(path) = &args.studio_request {
            anyhow::ensure!(
                owner_prepare_source(entry, HOST_PREBUILD).is_some()
                    && test_case.host_http_server.is_none()
                    && test_case.test_commands.is_empty()
                    && test_case.subcases.is_empty(),
                "Studio requires a self-contained prebuilt app"
            );
            anyhow::ensure!(path.is_file(), "missing Studio request");
        }

        let prepared = self
            .prepare_qemu_app_run(entry, case, request, test_case)
            .await?;
        if let Some(path) = &args.studio_request {
            return self.submit_studio_qemu_app(path, prepared).await;
        }

        let PreparedQemuAppRun {
            request,
            cargo,
            qemu,
            rootfs_path: _,
            cleanup,
        } = prepared;
        let result = self.run_qemu_artifact(&request, cargo, qemu).await;
        combine_run_and_cleanup(result, cleanup.finish())
    }

    /// Run one workload on the selected kernel with a fresh, disposable rootfs.
    pub async fn benchmark_qemu(
        &mut self,
        args: app::ArgsAppQemu,
        target: app::QemuBenchmark,
    ) -> anyhow::Result<()> {
        super::qemu::linux_qemu::validate_benchmark_args(&args)?;
        let apps = select_qemu(self.app.workspace_root(), &args)?;
        anyhow::ensure!(
            apps.len() == 1,
            "Starry benchmark requires exactly one selected case, got {}",
            apps.len()
        );
        let app = &apps[0];
        anyhow::ensure!(
            app.id.starts_with("benchmark/"),
            "Starry benchmark selection did not resolve to a benchmark case"
        );
        let missing = missing_caps(app, &args.caps);
        anyhow::ensure!(
            missing.is_empty(),
            "Starry benchmark `{}` is missing required capabilities: {}",
            app.id,
            missing.join(", ")
        );

        let PreparedAppQemuContext {
            case,
            request,
            test_case,
        } = self.prepare_app_qemu_context(app, &args).await?;
        anyhow::ensure!(
            case.rootfs_write_policy == rootfs::RootfsWritePolicy::Discard,
            "Starry benchmark `{}` must use the discard rootfs write policy",
            app.id
        );
        anyhow::ensure!(
            test_case.test_commands.is_empty() && test_case.subcases.is_empty(),
            "Starry benchmark `{}` must define one shell workload, not grouped test_commands or \
             subcases",
            app.id
        );

        let prepared = self
            .prepare_qemu_app_run(app, case, request, test_case)
            .await?;
        let PreparedQemuAppRun {
            request,
            cargo,
            qemu,
            rootfs_path,
            cleanup,
        } = prepared;

        let os = match target {
            app::QemuBenchmark::Starry => "starry",
            app::QemuBenchmark::Linux { .. } => "linux",
        };
        let result = async {
            app::print_benchmark_boundary("BEGIN", os, &app.id)?;
            let app::QemuBenchmark::Linux { kernel } = target else {
                return self.run_qemu_artifact(&request, cargo, qemu).await;
            };
            anyhow::ensure!(
                cleanup.owns_rootfs(&rootfs_path),
                "Starry benchmark `{}` requires a disposable rootfs copy for the Linux init script",
                app.id
            );
            super::qemu::linux_qemu::install_linux_init(&rootfs_path)?;
            let linux_kernel = super::qemu::linux_qemu::ensure_linux_kernel(
                self.app.workspace_root(),
                self.app.target_dir(),
                &request.arch,
                kernel,
            )
            .await?;
            let linux_qemu = super::qemu::linux_qemu::linux_benchmark_config(
                &request.arch,
                qemu,
                &rootfs_path,
                &linux_kernel,
            )?;
            self.app
                .run_qemu_external_kernel(&cargo, &request.arch, linux_qemu)
                .await
        }
        .await;
        combine_run_and_cleanup(result, cleanup.finish())?;
        app::print_benchmark_boundary("END", os, &app.id)
    }

    async fn prepare_app_qemu_context(
        &mut self,
        entry: &AppEntry,
        args: &app::ArgsAppQemu,
    ) -> anyhow::Result<PreparedAppQemuContext> {
        let environment = RequestEnvironment::capture()?;
        let workspace = self.app.workspace_root().to_path_buf();
        check_entry_inputs(&workspace, entry)?;
        self.prepare_declared_resources(entry, &entry.target)
            .await?;
        let app = to_case(&workspace, entry);
        let case =
            prepare_selected_qemu_case(&workspace, self.app.target_dir(), &app, entry).await?;
        let build_input = match case.build_input.clone() {
            Some(input) => input,
            None => crate::build::load_config_input(self.app.workspace_root(), None, None)?,
        };
        let request = self.prepare_request_from_input(
            StarryCliArgs {
                preset: None,
                config: None,
                arch: Some(case.arch.clone()),
                target: Some(case.target.clone()),
                smp: None,
                debug: args.debug,
            },
            build_input,
            environment,
            Some(entry.run.clone()),
            None,
            SnapshotPersistence::Store,
        )?;

        let test_case = case.test_case.clone();
        Ok(PreparedAppQemuContext {
            case,
            request,
            test_case,
        })
    }

    async fn prepare_qemu_app_run(
        &mut self,
        entry: &AppEntry,
        case: app::StarryAppQemuCase,
        request: crate::context::ResolvedStarryRequest,
        test_case: qemu_case::TestQemuCase,
    ) -> anyhow::Result<PreparedQemuAppRun> {
        let rootfs_path = crate::image::storage::resolve_explicit_rootfs(
            self.app.workspace_root(),
            self.app.target_dir(),
            &request.arch,
            case.rootfs_path.clone(),
        )?;
        rootfs::ensure_qemu_rootfs_ready(
            &request,
            self.app.workspace_root(),
            self.app.target_dir(),
            Some(&rootfs_path),
        )
        .await?;
        self.app.set_debug_mode(request.debug)?;
        let cargo = build::load_cargo_config(&request, self.app.workspace_context())?;
        let asset_config = test::starry_case_asset_config();
        let mut qemu = self
            .app
            .read_qemu_config_from_path_for_cargo(&cargo, &test_case.qemu_config_path)
            .await?;
        qemu_case::apply_grouped_qemu_config(
            &mut qemu,
            &test_case,
            &asset_config.grouped_execution,
        );
        let prepare_started = std::time::Instant::now();
        let prepared_assets = if entry.prepare.iter().any(|step| step.kind == CASE_ASSETS) {
            Some(
                qemu_case::prepare_case_assets(
                    self.app.target_dir(),
                    &request.arch,
                    &request.target,
                    &test_case,
                    rootfs_path.clone(),
                    asset_config,
                )
                .await?,
            )
        } else {
            None
        };
        let (rootfs_path, pipeline, cache) =
            prepared_assets
                .as_ref()
                .map_or((rootfs_path, "plain", "miss"), |assets| {
                    (
                        assets.rootfs_path.clone(),
                        assets.pipeline.as_str(),
                        if assets.cache_hit { "hit" } else { "miss" },
                    )
                });
        rootfs::patch_rootfs(
            &mut qemu,
            &rootfs_path,
            rootfs::RootfsPatchOptions {
                mode: rootfs::RootfsPatchMode::EnsureDiskBootNet,
                write_policy: case.rootfs_write_policy,
            },
        )?;
        qemu::apply_timeout_scale(&mut qemu);
        println!(
            "  prepare assets: {:.2?} (pipeline={pipeline}, cache={cache})",
            prepare_started.elapsed()
        );
        println!(
            "  qemu config: {} (timeout={})",
            test_case.qemu_config_path.display(),
            qemu::qemu_timeout_summary(&qemu)
        );
        println!("  rootfs: {}", rootfs_path.display());

        let _host_http_server = test_case
            .host_http_server
            .as_ref()
            .map(|config| HostHttpServerGuard::start(config, &test_case.name))
            .transpose()?;

        Ok(PreparedQemuAppRun {
            request,
            cargo,
            qemu,
            rootfs_path,
            cleanup: QemuAppCleanup {
                _case: case,
                _prepared_assets: prepared_assets,
                _host_http_server,
            },
        })
    }

    async fn submit_studio_qemu_app(
        &mut self,
        path: &std::path::Path,
        prepared: PreparedQemuAppRun,
    ) -> anyhow::Result<()> {
        let PreparedQemuAppRun {
            request,
            cargo,
            mut qemu,
            rootfs_path,
            cleanup,
        } = prepared;
        let result: anyhow::Result<()> = async {
            let output = self.build_artifact(&request, cargo).await?;
            let project: serde_json::Value = serde_json::from_slice(&std::fs::read(path)?)?;
            let directory = path
                .parent()
                .ok_or_else(|| anyhow::anyhow!("missing run directory"))?;
            let disk = directory.join("rootfs.img");
            let elf = directory.join("kernel.elf");
            std::fs::copy(output.elf_path(), &elf)?;
            if std::fs::hard_link(&rootfs_path, &disk).is_err() {
                std::fs::copy(&rootfs_path, &disk)?;
            }
            for arg in &mut qemu.args {
                *arg = arg.replace(
                    rootfs_path
                        .to_str()
                        .ok_or_else(|| anyhow::anyhow!("non-UTF8 disk"))?,
                    disk.to_str()
                        .ok_or_else(|| anyhow::anyhow!("non-UTF8 run directory"))?,
                );
            }
            let input = serde_json::json!({"version":1,"elf":elf,"config":qemu,"project":project});
            let launch = path.with_extension("launch.json");
            std::fs::write(&launch, serde_json::to_vec(&input)?)?;
            let status = tokio::process::Command::new("ostool")
                .args(["studio", "--submit"])
                .arg(&launch)
                .status()
                .await?;
            anyhow::ensure!(status.success(), "Studio submission failed ({status})");
            Ok(())
        }
        .await;
        drop(cleanup);
        result
    }

    async fn app_board(&mut self, args: app::ArgsAppBoard) -> anyhow::Result<()> {
        let entry = select_board(self.app.workspace_root(), &args)?;
        self.run_board_entry(&entry, args).await
    }

    async fn run_board_entry(
        &mut self,
        entry: &AppEntry,
        args: app::ArgsAppBoard,
    ) -> anyhow::Result<()> {
        let PreparedBoardApp {
            case,
            request,
            cargo,
            mut board_config,
            board_config_path,
        } = self.prepare_board_app(entry, &args).await?;
        app::configure_board_init_step(&mut board_config, &case.init_cmd)?;
        let session_assets = self
            .prepare_board_app_assets(entry, &case, &board_config)
            .await?;
        if args.linux_stage {
            let assets = session_assets.as_ref().ok_or_else(|| {
                anyhow::anyhow!(
                    "Starry app `{}` has no Rust or declared session files to stage",
                    args.test_case
                )
            })?;
            return app::stage_in_default_linux(&args, &board_config, assets).await;
        }
        self.run_board_artifact(
            &request,
            cargo,
            board_config,
            board_config_path,
            session_assets,
            RunBoardOptions {
                board_type: args.board_type,
                server: args.server,
                port: args.port,
            },
        )
        .await
    }

    async fn prepare_benchmark_board(
        &mut self,
        args: &app::ArgsAppBoard,
    ) -> anyhow::Result<(
        PreparedBoardApp,
        super::board_assets::AppBoardSessionUploads,
    )> {
        let valid_case = args
            .test_case
            .strip_prefix("benchmark/")
            .is_some_and(|relative| {
                !relative.trim().is_empty()
                    && relative.split('/').all(|segment| {
                        !segment.trim().is_empty() && segment != "." && segment != ".."
                    })
            });
        if !valid_case {
            anyhow::bail!(
                "benchmark board execution requires one explicit `benchmark/<case>` selection"
            );
        }
        if args.linux_stage {
            anyhow::bail!(
                "benchmark board execution does not accept `--linux-stage`; use `--os` to select \
                 the Linux baseline"
            );
        }

        let entry = select_board(self.app.workspace_root(), args)?;
        let prepared = self.prepare_board_app(&entry, args).await?;
        let case = &prepared.case;
        anyhow::ensure!(
            case.name.starts_with("benchmark/") && case.name.len() > "benchmark/".len(),
            "benchmark board execution resolved unexpected case `{}`",
            case.name
        );
        let assets = self
            .prepare_board_app_assets(&entry, case, &prepared.board_config)
            .await?;
        let uploads = super::board_assets::app_board_session_uploads(
            &prepared.board_config_path,
            &prepared.board_config,
            assets.as_ref(),
        )?;
        Ok((prepared, uploads))
    }

    /// Run only the default Linux workload and return the released board's ID.
    pub async fn benchmark_linux_board(
        &mut self,
        args: app::ArgsAppBoard,
    ) -> anyhow::Result<String> {
        let (prepared, uploads) = self.prepare_benchmark_board(&args).await?;
        let PreparedBoardApp {
            case,
            request,
            board_config,
            ..
        } = prepared;
        let linux_script =
            super::board::benchmark_board_script(&board_config, &case.init_cmd, "linux")?;
        let cpu_budget = super::linux_stage::shared_cpu_budget(&request.runtime)?;
        app::print_benchmark_boundary("BEGIN", "linux", &case.name)?;
        let board_id = super::linux_stage::run_benchmark_linux(
            &args,
            &board_config,
            &uploads,
            &linux_script,
            &cpu_budget,
        )
        .await?;
        app::print_benchmark_boundary("END", "linux", &case.name)?;

        Ok(board_id)
    }

    /// Run only StarryOS, optionally requiring the physical board used by Linux.
    pub async fn benchmark_starry_board(
        &mut self,
        args: app::ArgsAppBoard,
        board_id: Option<String>,
    ) -> anyhow::Result<()> {
        let (prepared, uploads) = self.prepare_benchmark_board(&args).await?;
        let PreparedBoardApp {
            case,
            request,
            cargo,
            board_config,
            board_config_path,
        } = prepared;
        let starry_plan = super::board::prepare_starry_benchmark_board(
            &board_config,
            &case.init_cmd,
            &uploads.relative_paths,
        )?;
        let (staging_dir, staged_assets) = super::board_assets::stage_board_session_uploads(
            &uploads,
            &starry_plan.generated_uploads,
        )?;
        app::print_benchmark_boundary("BEGIN", "starry", &case.name)?;
        let run_result = self
            .run_board_artifact_with_allocation(
                &request,
                cargo,
                starry_plan.board_config,
                board_config_path,
                Some(staged_assets),
                crate::starry::BoardRunSelection {
                    options: RunBoardOptions {
                        board_type: args.board_type,
                        server: args.server,
                        port: args.port,
                    },
                    board_id,
                },
            )
            .await;
        drop(staging_dir);
        run_result?;
        app::print_benchmark_boundary("END", "starry", &case.name)?;
        Ok(())
    }

    async fn prepare_board_app(
        &mut self,
        entry: &AppEntry,
        args: &app::ArgsAppBoard,
    ) -> anyhow::Result<PreparedBoardApp> {
        let environment = RequestEnvironment::capture()?;
        let workspace = self.app.workspace_root();
        check_entry_inputs(workspace, entry)?;
        let case = super::board::resolve_board_entry(workspace, entry)?;
        let arch = arch_for_target_checked(&case.target)?;
        self.prepare_declared_resources(entry, arch).await?;
        let request = self.prepare_request_from_input(
            StarryCliArgs {
                preset: None,
                config: None,
                arch: Some(arch.to_owned()),
                target: Some(case.target.clone()),
                smp: None,
                debug: args.debug,
            },
            case.build_input.clone(),
            environment,
            None,
            None,
            SnapshotPersistence::Store,
        )?;
        self.app.set_debug_mode(request.debug)?;
        let cargo = build::load_cargo_config(&request, self.app.workspace_context())?;
        let (board_config, board_config_path) = self
            .load_board_config(&cargo, Some(case.board_config_path.as_path()))
            .await?;
        Ok(PreparedBoardApp {
            case,
            request,
            cargo,
            board_config,
            board_config_path,
        })
    }

    async fn prepare_board_app_assets(
        &mut self,
        entry: &AppEntry,
        case: &app::StarryAppBoardCase,
        board_config: &ostool::board::config::BoardRunConfig,
    ) -> anyhow::Result<Option<test::PreparedBoardSessionAssets>> {
        if !entry.prepare.iter().any(|step| step.kind == BOARD_ASSETS) {
            return Ok(None);
        }
        let arch = arch_for_target_checked(&case.target)?;
        app::prepare_app_board_session_assets(
            self.app.workspace_root(),
            self.app.target_dir(),
            arch,
            &case.target,
            case,
            &board_config.session_files,
        )
        .await
    }
    async fn prepare_declared_resources(
        &mut self,
        entry: &AppEntry,
        arch: &str,
    ) -> anyhow::Result<()> {
        if let Some(declaration) = owner_prepare_source(entry, DECLARED_PREPARE) {
            crate::axvisor::guest_build::prepare_with_env(
                &mut self.app,
                declaration,
                &[("AXBUILD_ARCH", arch.to_owned())],
            )
            .await?;
        }
        Ok(())
    }
}

struct PreparedAppQemuContext {
    case: app::StarryAppQemuCase,
    request: crate::context::ResolvedStarryRequest,
    test_case: qemu_case::TestQemuCase,
}

struct PreparedQemuAppRun {
    request: crate::context::ResolvedStarryRequest,
    cargo: ostool::build::config::Cargo,
    qemu: ostool::run::qemu::QemuConfig,
    rootfs_path: std::path::PathBuf,
    cleanup: QemuAppCleanup,
}

struct QemuAppCleanup {
    _host_http_server: Option<HostHttpServerGuard>,
    _prepared_assets: Option<qemu_case::PreparedCaseAssets>,
    _case: app::StarryAppQemuCase,
}

impl QemuAppCleanup {
    fn owns_rootfs(&self, rootfs_path: &std::path::Path) -> bool {
        self._prepared_assets
            .as_ref()
            .and_then(|assets| assets.disposable_rootfs_path())
            .is_some_and(|path| path == rootfs_path)
            || self
                ._case
                .rootfs_cleanup_dir
                .as_deref()
                .is_some_and(|dir| rootfs_path.starts_with(dir))
    }

    fn finish(mut self) -> anyhow::Result<()> {
        drop(self._host_http_server.take());
        drop(self._prepared_assets.take());
        let cleanup_dir = self._case.rootfs_cleanup_dir.take();
        let result = match cleanup_dir {
            Some(path) => match std::fs::remove_dir_all(&path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(anyhow::anyhow!(
                    "failed to remove Starry app rootfs run directory {}: {error}",
                    path.display()
                )),
            },
            None => Ok(()),
        };
        drop(self);
        result
    }
}

fn combine_run_and_cleanup(
    run: anyhow::Result<()>,
    cleanup: anyhow::Result<()>,
) -> anyhow::Result<()> {
    match (run, cleanup) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
        (Err(run_error), Err(cleanup_error)) => Err(anyhow::anyhow!(
            "{run_error:#}; benchmark cleanup also failed: {cleanup_error:#}"
        )),
    }
}

struct PreparedBoardApp {
    case: app::StarryAppBoardCase,
    request: crate::context::ResolvedStarryRequest,
    cargo: ostool::build::config::Cargo,
    board_config: ostool::board::config::BoardRunConfig,
    board_config_path: std::path::PathBuf,
}

fn format_app_run_progress(
    index: usize,
    total: usize,
    app_name: &str,
    arch: Option<&str>,
) -> String {
    match arch {
        Some(arch) => format!("RUN\t{index}/{total}\t{app_name}\tarch={arch}"),
        None => format!("RUN\t{index}/{total}\t{app_name}"),
    }
}
