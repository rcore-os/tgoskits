//! Application selection, preparation and run orchestration.
use ostool::board::RunBoardOptions;

use crate::{
    context::{RequestEnvironment, SnapshotPersistence, StarryCliArgs, arch_for_target_checked},
    execution::{case as qemu_case, host_http::HostHttpServerGuard, qemu},
    starry::{Starry, app, build, rootfs, test},
};

impl Starry {
    pub(crate) async fn app_command(&mut self, args: app::ArgsApp) -> anyhow::Result<()> {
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
        let apps = app::selected_apps(self.app.workspace_root(), &args, app::StarryAppKind::Qemu)?;
        let mut summary = crate::execution::qemu::QemuTestSummary::default();
        let mut skipped = 0;
        for (index, app) in apps.iter().enumerate() {
            let missing = app::missing_caps(app, &args.caps);
            if !missing.is_empty() {
                if args.test_case.is_some() {
                    anyhow::bail!(
                        "Starry app `{}` is missing required capabilities: {}",
                        app.name,
                        missing.join(", ")
                    );
                }
                println!("SKIP\t{}\tmissing {}", app.name, missing.join(","));
                skipped += 1;
                continue;
            }
            println!(
                "{}",
                format_app_run_progress(index + 1, apps.len(), &app.name, args.arch.as_deref())
            );
            let result = self.app_qemu(app, &args).await;
            if !args.all {
                return result;
            }
            match result {
                Ok(()) => summary.pass_with_detail(
                    &app.name,
                    args.arch
                        .as_deref()
                        .unwrap_or(crate::context::DEFAULT_STARRY_ARCH),
                ),
                Err(error) => {
                    eprintln!("failed: {}: {error:#}", app.name);
                    summary.fail_with_detail(&app.name, format!("{error:#}"));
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

    async fn app_qemu(
        &mut self,
        app: &app::StarryAppCase,
        args: &app::ArgsAppQemu,
    ) -> anyhow::Result<()> {
        let PreparedAppQemuContext {
            case,
            request,
            test_case,
        } = self.prepare_app_qemu_context(app, args).await?;

        let Some(test_case) = test_case else {
            return rootfs::qemu_with_explicit_rootfs(
                self,
                request,
                case.rootfs_path.clone(),
                case.rootfs_write_policy,
            )
            .await;
        };
        if let Some(path) = &args.studio_request {
            anyhow::ensure!(
                app.prebuild_path.is_some()
                    && test_case.host_http_server.is_none()
                    && test_case.test_commands.is_empty()
                    && test_case.subcases.is_empty(),
                "Studio requires a self-contained prebuilt app"
            );
            anyhow::ensure!(path.is_file(), "missing Studio request");
        }

        let prepared = self
            .prepare_qemu_app_run(app, case, request, test_case)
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
        drop(cleanup);
        result
    }

    /// Run one workload on the selected kernel with a fresh, disposable rootfs.
    pub async fn benchmark_qemu(
        &mut self,
        args: app::ArgsAppQemu,
        target: app::QemuBenchmark,
    ) -> anyhow::Result<()> {
        super::qemu::linux_qemu::validate_benchmark_args(&args)?;
        let apps = app::selected_apps(self.app.workspace_root(), &args, app::StarryAppKind::Qemu)?;
        anyhow::ensure!(
            apps.len() == 1,
            "Starry benchmark requires exactly one selected case, got {}",
            apps.len()
        );
        let app = &apps[0];
        anyhow::ensure!(
            app.benchmark,
            "Starry benchmark selection did not resolve to a benchmark case"
        );
        let missing = app::missing_caps(app, &args.caps);
        anyhow::ensure!(
            missing.is_empty(),
            "Starry benchmark `{}` is missing required capabilities: {}",
            app.name,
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
            app.name
        );
        let test_case = test_case.ok_or_else(|| {
            anyhow::anyhow!(
                "Starry benchmark `{}` has no QEMU run configuration",
                app.name
            )
        })?;
        anyhow::ensure!(
            test_case.test_commands.is_empty() && test_case.subcases.is_empty(),
            "Starry benchmark `{}` must define one shell workload, not grouped test_commands or \
             subcases",
            app.name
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
            app::print_benchmark_boundary("BEGIN", os, &app.name)?;
            let app::QemuBenchmark::Linux { kernel } = target else {
                return self.run_qemu_artifact(&request, cargo, qemu).await;
            };
            anyhow::ensure!(
                cleanup.owns_rootfs(&rootfs_path),
                "Starry benchmark `{}` requires a disposable rootfs copy for the Linux init script",
                app.name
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
        combine_benchmark_results(result, cleanup.finish())?;
        app::print_benchmark_boundary("END", os, &app.name)
    }

    async fn prepare_app_qemu_context(
        &mut self,
        app: &app::StarryAppCase,
        args: &app::ArgsAppQemu,
    ) -> anyhow::Result<PreparedAppQemuContext> {
        let environment = RequestEnvironment::capture()?;
        let case = app::prepare_qemu_app_case(
            self.app.workspace_root(),
            self.app.target_dir(),
            app,
            args.arch.as_deref(),
            args.qemu_config.as_deref(),
        )
        .await?;
        crate::axvisor::guest_build::prepare_with_env(
            &mut self.app,
            &app.case_dir.join("prepare-anchor"),
            &[("AXBUILD_ARCH", case.arch.clone())],
        )
        .await?;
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
            case.qemu_config_path.clone(),
            None,
            SnapshotPersistence::Store,
        )?;

        let test_case = app::app_qemu_test_case(&case, app.case_dir.clone());
        Ok(PreparedAppQemuContext {
            case,
            request,
            test_case,
        })
    }

    async fn prepare_qemu_app_run(
        &mut self,
        app: &app::StarryAppCase,
        case: app::StarryAppQemuCase,
        request: crate::context::ResolvedStarryRequest,
        test_case: qemu_case::TestQemuCase,
    ) -> anyhow::Result<PreparedQemuAppRun> {
        if app.prebuild_path.is_some()
            && test_case.test_commands.is_empty()
            && test_case.subcases.is_empty()
        {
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
            let mut qemu = self
                .app
                .read_qemu_config_from_path_for_cargo(&cargo, &test_case.qemu_config_path)
                .await?;
            rootfs::patch_rootfs(
                &mut qemu,
                &rootfs_path,
                rootfs::RootfsPatchOptions {
                    mode: rootfs::RootfsPatchMode::EnsureDiskBootNet,
                    write_policy: case.rootfs_write_policy,
                },
            )?;
            qemu::apply_timeout_scale(&mut qemu);
            println!("  prepare assets: 0ns (pipeline=plain, cache=miss)");
            println!(
                "  qemu config: {} (timeout={})",
                test_case.qemu_config_path.display(),
                qemu::qemu_timeout_summary(&qemu)
            );
            println!("  rootfs: {}", rootfs_path.display());
            // Start a [host_http_server] (if configured) before booting; keep the
            // guard alive across the run so e.g. an online pip/uv install can hit
            // a local wheel index at 10.0.2.2:PORT over real TCP.
            let _host_http_server = test_case
                .host_http_server
                .as_ref()
                .map(|config| {
                    crate::execution::host_http::HostHttpServerGuard::start(config, &test_case.name)
                })
                .transpose()?;
            return Ok(PreparedQemuAppRun {
                request,
                cargo,
                qemu,
                rootfs_path,
                cleanup: QemuAppCleanup {
                    _case: case,
                    _prepared_assets: None,
                    _host_http_server,
                },
            });
        }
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
        let prepared_assets = qemu_case::prepare_case_assets(
            self.app.target_dir(),
            &request.arch,
            &request.target,
            &test_case,
            rootfs_path,
            asset_config,
        )
        .await?;
        rootfs::patch_rootfs(
            &mut qemu,
            &prepared_assets.rootfs_path,
            rootfs::RootfsPatchOptions {
                mode: rootfs::RootfsPatchMode::EnsureDiskBootNet,
                write_policy: case.rootfs_write_policy,
            },
        )?;
        qemu::apply_timeout_scale(&mut qemu);
        println!(
            "  prepare assets: {:.2?} (pipeline={}, cache={})",
            prepare_started.elapsed(),
            prepared_assets.pipeline.as_str(),
            if prepared_assets.cache_hit {
                "hit"
            } else {
                "miss"
            }
        );
        println!(
            "  qemu config: {} (timeout={})",
            test_case.qemu_config_path.display(),
            qemu::qemu_timeout_summary(&qemu)
        );
        println!("  rootfs: {}", prepared_assets.rootfs_path.display());

        let _host_http_server = test_case
            .host_http_server
            .as_ref()
            .map(|config| HostHttpServerGuard::start(config, &test_case.name))
            .transpose()?;

        let rootfs_path = prepared_assets.rootfs_path.clone();
        Ok(PreparedQemuAppRun {
            request,
            cargo,
            qemu,
            rootfs_path,
            cleanup: QemuAppCleanup {
                _case: case,
                _prepared_assets: Some(prepared_assets),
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
        let PreparedBoardApp {
            case,
            request,
            cargo,
            mut board_config,
            board_config_path,
        } = self.prepare_board_app(&args).await?;
        app::configure_board_init_step(&mut board_config, &case.init_cmd)?;
        let session_assets = self.prepare_board_app_assets(&case, &board_config).await?;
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

        let prepared = self.prepare_board_app(args).await?;
        let case = &prepared.case;
        anyhow::ensure!(
            case.name.starts_with("benchmark/") && case.name.len() > "benchmark/".len(),
            "benchmark board execution resolved unexpected case `{}`",
            case.name
        );
        let assets = self
            .prepare_board_app_assets(case, &prepared.board_config)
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
        args: &app::ArgsAppBoard,
    ) -> anyhow::Result<PreparedBoardApp> {
        let environment = RequestEnvironment::capture()?;
        let case = app::resolve_board_case(
            self.app.workspace_root(),
            &args.test_case,
            args.board_config.as_deref(),
        )?;
        let request = self.prepare_request_from_input(
            StarryCliArgs {
                preset: None,
                config: None,
                arch: Some(arch_for_target_checked(&case.target)?.to_owned()),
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
        case: &app::StarryAppBoardCase,
        board_config: &ostool::board::config::BoardRunConfig,
    ) -> anyhow::Result<Option<test::PreparedBoardSessionAssets>> {
        let arch = arch_for_target_checked(&case.target)?;
        crate::axvisor::guest_build::prepare_with_env(
            &mut self.app,
            &case.case_dir.join("prepare-anchor"),
            &[("AXBUILD_ARCH", arch.to_string())],
        )
        .await?;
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
}

struct PreparedAppQemuContext {
    case: app::StarryAppQemuCase,
    request: crate::context::ResolvedStarryRequest,
    test_case: Option<qemu_case::TestQemuCase>,
}

struct PreparedQemuAppRun {
    request: crate::context::ResolvedStarryRequest,
    cargo: ostool::build::config::Cargo,
    qemu: ostool::run::qemu::QemuConfig,
    rootfs_path: std::path::PathBuf,
    cleanup: QemuAppCleanup,
}

struct QemuAppCleanup {
    _case: app::StarryAppQemuCase,
    _prepared_assets: Option<qemu_case::PreparedCaseAssets>,
    _host_http_server: Option<HostHttpServerGuard>,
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
        let cleanup_dir = self._case.rootfs_cleanup_dir.take();
        let result = match cleanup_dir {
            Some(path) => match std::fs::remove_dir_all(&path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(anyhow::anyhow!(
                    "failed to remove Starry benchmark rootfs run directory {}: {error}",
                    path.display()
                )),
            },
            None => Ok(()),
        };
        drop(self);
        result
    }
}

fn combine_benchmark_results(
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
