use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
};

use anyhow::{Context, ensure};
use ostool::board::RunBoardOptions;

use super::{
    ArgsTestBoard, StarryBoardTestGroup,
    board_assets::{BoardSessionAssetRequest, prepare_board_session_assets},
    discover_board_test_groups,
};
use crate::{
    context::{
        RequestEnvironment, SnapshotPersistence, StarryCliArgs, arch_for_target_checked,
        board_run_request, new_board_run_request,
    },
    execution::{board as board_test, qemu as qemu_test},
    starry::{Starry, build},
    test::suite::{Case, Target, environment::EnvEvidence, policy::Policies},
};

pub(super) struct BoardSelection {
    pub(super) batch: String,
    pub(super) params: super::board_params::PreparedBoardConfigInput,
}

struct PreparedBoardBuild {
    cargo: ostool::build::config::Cargo,
    elf_path: PathBuf,
}

struct PreparedBoardBuildGroup {
    cargo: ostool::build::config::Cargo,
    result: Result<PreparedBoardBuild, String>,
}

pub(crate) fn collect_board_test_groups(
    workspace_root: &Path,
    test_suite_dir: &Path,
) -> anyhow::Result<Vec<StarryBoardTestGroup>> {
    let mut groups = Vec::new();
    let mut policies = Policies::default();
    for info in board_test::discover_board_case_build_infos(test_suite_dir, "Starry")? {
        info.validate_board_selector(test_suite_dir)?;
        let build_input = crate::build::load_config_input::<crate::starry::config::StarryConfig>(
            workspace_root,
            Some(&info.build_config_path),
            None,
        )
        .with_context(|| {
            format!(
                "failed to load Starry board build config `{}`",
                info.build_config_path.display()
            )
        })?;
        let target = build_input
            .config
            .common
            .target
            .as_ref()
            .with_context(|| {
                format!(
                    "Starry board build config `{}` must set `target`",
                    info.build_config_path.display(),
                )
            })?
            .clone();
        let arch = arch_for_target_checked(&target)?.to_string();
        let name = super::layout::board_case_id(&info.name);
        let mut case = Case {
            id: name.clone(),
            run: Some(info.board_test_config_path.clone()),
            ..Case::default()
        };
        let suite_target = Target {
            os: "starry".into(),
            env: "board".into(),
            name: info.board_name.clone(),
        };
        // Older wrappers live directly below the Starry suite. Keep their public
        // IDs and policy inputs without inheriting a sibling board's permissions.
        let board_root = suite_target.dir(workspace_root);
        let base = if info.board_test_config_path.starts_with(&board_root) {
            board_root.as_path()
        } else {
            test_suite_dir
        };
        let policy = policies.resolve_from(base, &suite_target, &mut case, false)?;
        groups.push(StarryBoardTestGroup {
            shared_boot: policy.shared_boot,
            name,
            board_name: info.board_name,
            arch,
            target,
            build_config_path: info.build_config_path,
            build_input,
            board_test_config_path: info.board_test_config_path,
            policy: Some(policy),
            policy_inputs: case.inputs,
        });
    }

    Ok(groups)
}

impl Starry {
    pub(crate) async fn test_board(&mut self, args: ArgsTestBoard) -> anyhow::Result<()> {
        let environment = RequestEnvironment::capture()?;
        let evidence = EnvEvidence::capture();
        let groups = discover_board_test_groups(
            self.app.workspace_root(),
            &args.test_case,
            args.board.as_deref(),
        )?;
        if args.list {
            let case_names = board_test::labeled_board_cases(groups);
            println!(
                "{}",
                qemu_test::render_labeled_case_forest("starry", [("board", case_names)])
            );
            return Ok(());
        }

        let selected = groups.into_iter().map(|group| (group, None)).collect();
        self.run_board_groups(args, environment, Some(&evidence), selected)
            .await
    }

    pub(super) async fn run_board_groups(
        &mut self,
        args: ArgsTestBoard,
        environment: RequestEnvironment,
        legacy_evidence: Option<&EnvEvidence>,
        selected: Vec<(StarryBoardTestGroup, Option<BoardSelection>)>,
    ) -> anyhow::Result<()> {
        if let Some(evidence) = legacy_evidence {
            for (group, _) in &selected {
                if let Some(policy) = &group.policy {
                    let missing = evidence.missing(&policy.required_env);
                    ensure!(
                        missing.is_empty(),
                        "{} blocked: missing required environment: {}",
                        group.name,
                        missing.join(", ")
                    );
                }
            }
        }
        let cli_params = super::board_params::parse_cli_params(&args.case_param)?;
        let dtb_override = args
            .dtb_file
            .as_deref()
            .map(|path| {
                let invocation_dir =
                    std::env::current_dir().context("failed to determine invocation directory")?;
                super::board_params::resolve_dtb_override(path, &invocation_dir)
            })
            .transpose()?;
        if let Some(dtb) = &dtb_override {
            println!(
                "[axbuild] board dtb override: path={} size={} sha256={}",
                dtb.canonical_path.display(),
                dtb.size,
                dtb.sha256
            );
        }

        let mut run_state = board_test::BoardTestRunState::new("starry", selected.len());
        let mut runnable = Vec::new();
        for (index, (group, selection)) in selected.into_iter().enumerate() {
            let group_label = run_state.start_group(index, &group);
            let board_test_config = group.board_test_config_path.clone();
            let board_test_config_summary = board_test_config.display().to_string();
            if !board_test_config.exists() {
                run_state.fail_group(
                    group_label,
                    anyhow::anyhow!("missing board test config `{board_test_config_summary}`"),
                );
                continue;
            }
            if let (Some(evidence), Some(policy)) = (legacy_evidence, &group.policy) {
                let missing_env = evidence.missing(&policy.optional_env);
                if !missing_env.is_empty() {
                    run_state.skip_group(group_label, &missing_env);
                    continue;
                }
            }

            runnable.push((group_label, group, selection));
        }

        if runnable.is_empty() {
            anyhow::ensure!(
                cli_params.is_empty(),
                "--case-param provided but no runnable board test cases were selected"
            );
            return run_state.finish();
        }
        let mut param_inputs = Vec::with_capacity(runnable.len());
        let mut groups = Vec::with_capacity(runnable.len());
        for (group_label, group, selection) in runnable {
            let (params, batch) = match selection {
                Some(selection) => (selection.params, Some(selection.batch)),
                None => (read_board_params(&group.board_test_config_path)?.1, None),
            };
            param_inputs.push(params);
            groups.push((group_label, group, batch));
        }
        let declared_across_batch: Vec<_> = param_inputs
            .iter()
            .map(|input| &input.declared_params)
            .collect();
        super::board_params::validate_batch_cli_params(&cli_params, &declared_across_batch)?;
        let mut build_groups = BTreeMap::<PathBuf, Vec<usize>>::new();
        let mut resolved_build_configs = HashMap::<usize, PathBuf>::new();
        let mut build_config_errors = HashMap::<usize, String>::new();
        for (position, (_, group, _)) in groups.iter().enumerate() {
            match group.build_config_path.canonicalize() {
                Ok(build_config) => {
                    resolved_build_configs.insert(position, build_config.clone());
                    build_groups.entry(build_config).or_default().push(position);
                }
                Err(error) => {
                    build_config_errors.insert(
                        position,
                        format!(
                            "failed to resolve Starry board build config `{}`: {error}",
                            group.build_config_path.display()
                        ),
                    );
                }
            }
        }

        // Board TOMLs only select runtime checks and session files. Build each
        // unique kernel configuration once, preserving its ELF before another
        // configuration can overwrite Cargo's common artifact path.
        let artifact_parent = self.app.target_dir().join("axbuild");
        std::fs::create_dir_all(&artifact_parent).with_context(|| {
            format!(
                "failed to create Starry board artifact parent {}",
                artifact_parent.display()
            )
        })?;
        let artifact_directory = tempfile::Builder::new()
            .prefix("starry-board-artifacts-")
            .tempdir_in(&artifact_parent)
            .context("failed to create temporary Starry board artifact directory")?;
        let mut prepared_builds = Vec::<PreparedBoardBuildGroup>::new();
        let mut config_to_build = HashMap::<PathBuf, usize>::new();
        for (build_config, positions) in build_groups {
            let group = &groups[positions[0]].1;
            let prepared = async {
                let request = self.prepare_request_from_input(
                    Self::test_board_build_args(group),
                    group.build_input.clone(),
                    environment.clone(),
                    None,
                    None,
                    SnapshotPersistence::Discard,
                )?;
                let cargo = build::load_cargo_config(&request, self.app.workspace_context())?;
                Ok::<_, anyhow::Error>((request, cargo))
            }
            .await;

            let (request, cargo) = match prepared {
                Ok(prepared) => prepared,
                Err(error) => {
                    let index = prepared_builds.len();
                    prepared_builds.push(PreparedBoardBuildGroup {
                        cargo: Default::default(),
                        result: Err(format!("{error:#}")),
                    });
                    config_to_build.insert(build_config, index);
                    continue;
                }
            };
            if let Some(index) = prepared_builds
                .iter()
                .position(|existing| existing.result.is_ok() && existing.cargo == cargo)
            {
                config_to_build.insert(build_config, index);
                continue;
            }

            let result = async {
                let output = self.build_artifact(&request, cargo.clone()).await?;
                let elf_path = qemu_test::preserve_build_artifact(
                    output.elf_path(),
                    artifact_directory.path(),
                    prepared_builds.len(),
                )?;
                Ok::<_, anyhow::Error>(PreparedBoardBuild {
                    cargo: cargo.clone(),
                    elf_path,
                })
            }
            .await;
            let index = prepared_builds.len();
            prepared_builds.push(PreparedBoardBuildGroup {
                cargo,
                result: result.map_err(|error| format!("{error:#}")),
            });
            config_to_build.insert(build_config, index);
        }

        let mut planned_batches = Vec::<(Option<String>, Vec<_>)>::new();
        for (position, ((group_label, group, batch), param_input)) in
            groups.into_iter().zip(param_inputs).enumerate()
        {
            let board_test_config = group.board_test_config_path.clone();
            let board_test_config_summary = board_test_config.display().to_string();
            if let Some(error) = build_config_errors.get(&position) {
                run_state.fail_group(group_label, anyhow::anyhow!("{error}"));
                continue;
            }
            let Some(build_config) = resolved_build_configs.get(&position) else {
                run_state.fail_group(
                    group_label,
                    anyhow::anyhow!(
                        "missing resolved build config for `{}`",
                        group.build_config_path.display()
                    ),
                );
                continue;
            };
            let Some(build_index) = config_to_build.get(build_config) else {
                run_state.fail_group(
                    group_label,
                    anyhow::anyhow!("missing prepared build for `{}`", build_config.display()),
                );
                continue;
            };
            let prepared = match &prepared_builds[*build_index].result {
                Ok(prepared) => prepared,
                Err(error) => {
                    run_state.fail_group(
                        group_label,
                        anyhow::anyhow!("shared build failed for case: {error}"),
                    );
                    continue;
                }
            };

            let result = async {
                let resolved_params = super::board_params::resolve_case_params(
                    &param_input.declared_params,
                    &cli_params,
                );
                let load_path = if let Some(stripped) = param_input.stripped_toml {
                    let temp_path = artifact_directory
                        .path()
                        .join(format!("board-config-{position}.toml"));
                    std::fs::write(&temp_path, stripped).with_context(|| {
                        format!(
                            "failed to write materialized board config `{}`",
                            temp_path.display()
                        )
                    })?;
                    temp_path
                } else {
                    board_test_config.clone()
                };
                let (mut config, _) = self
                    .load_board_config(&prepared.cargo, Some(load_path.as_path()))
                    .await?;
                let config_path = board_test_config.clone();
                let case_dir = config_path.parent().context("board config has no parent")?;
                super::board_params::apply_case_params(&mut config, &resolved_params)?;
                if let Some(dtb) = &dtb_override {
                    super::board_params::apply_dtb_override(&mut config, dtb);
                } else {
                    config.dtb_file = super::board_params::resolve_board_test_dtb_path(
                        config.dtb_file.as_deref(),
                        &config_path,
                    )?
                    .map(|path| path.to_string_lossy().into_owned());
                }
                let assets = prepare_board_session_assets(BoardSessionAssetRequest {
                    workspace_root: self.app.workspace_root(),
                    target_dir: self.app.target_dir(),
                    arch: &group.arch,
                    target: &group.target,
                    case_name: &group.name,
                    case_dir,
                    board_config_path: &config_path,
                    declared_session_files: &config.session_files,
                })
                .await?;
                Ok::<_, anyhow::Error>(super::board_batch::PreparedBoardCase {
                    label: group_label.clone(),
                    group,
                    config,
                    config_path,
                    assets,
                })
            }
            .await;
            match result {
                Ok(case) => {
                    let index = match planned_batches.iter().position(|(id, _)| *id == batch) {
                        Some(index) => index,
                        None => {
                            planned_batches.push((batch, Vec::new()));
                            planned_batches.len() - 1
                        }
                    };
                    super::board_batch::append_case(
                        &mut planned_batches[index].1,
                        *build_index,
                        case,
                    );
                }
                Err(error) => run_state.fail_group(
                    group_label,
                    error.context(format!(
                        "failed to prepare board case {board_test_config_summary}"
                    )),
                ),
            }
        }

        let batch_count: usize = planned_batches
            .iter()
            .map(|(_, batches)| batches.len())
            .sum();
        let batches = planned_batches.into_iter().flat_map(|(_, batches)| batches);
        for (index, batch) in batches.into_iter().enumerate() {
            let labels = batch
                .members
                .iter()
                .map(|member| member.label.clone())
                .collect::<Vec<_>>();
            println!(
                "[axbuild] board boot {}/{batch_count}: {} member(s): {}",
                index + 1,
                batch.members.len(),
                labels.join(", ")
            );
            let prepared = prepared_builds[batch.build_index]
                .result
                .as_ref()
                .map_err(|message| anyhow::anyhow!("{message}"))?;
            let result = async {
                let first = batch.members.first().context("empty board batch")?;
                let mut config = super::board_batch::combined_config(&batch)?;
                let _boot_entropy =
                    crate::starry::boot_entropy::prepare_for_secure_wifi(&mut config)?;
                let options = RunBoardOptions {
                    board_type: args.board_type.clone(),
                    server: args.server.clone(),
                    port: args.port,
                };
                let board_request = if batch.members.len() == 1 {
                    match &first.assets {
                        Some(assets) => new_board_run_request(config, options)
                            .with_session_files(&assets.root, &assets.relative_paths)?,
                        None => board_run_request(&first.config_path, config, options)?,
                    }
                } else {
                    let upload_root = artifact_directory.path().join(format!("upload-{index}"));
                    std::fs::create_dir(&upload_root)?;
                    let paths = super::board_batch::prepare_uploads(&batch, &upload_root)?;
                    new_board_run_request(config, options)
                        .with_session_files(&upload_root, &paths)?
                };
                self.app
                    .board_prepared_elf_with_request(
                        prepared.elf_path.clone(),
                        Some(first.group.build_config_path.clone()),
                        board_request,
                    )
                    .await
            }
            .await;
            match result {
                Ok(()) => {
                    for label in labels {
                        run_state.pass_group(&label);
                    }
                }
                Err(error) => {
                    // A failed boot proves no complete batch result. Never report
                    // unobserved later members as passed.
                    for label in labels {
                        run_state.fail_group(
                            label,
                            anyhow::anyhow!("shared board boot failed: {error:#}"),
                        );
                    }
                }
            }
        }
        run_state.finish()
    }

    pub(crate) fn test_build_args(target: &str, config: Option<PathBuf>) -> StarryCliArgs {
        StarryCliArgs {
            preset: None,
            config,
            arch: None,
            target: Some(target.to_string()),
            smp: None,
            debug: false,
        }
    }

    fn test_board_build_args(group: &StarryBoardTestGroup) -> StarryCliArgs {
        StarryCliArgs {
            preset: None,
            config: None,
            arch: Some(group.arch.clone()),
            target: Some(group.target.clone()),
            smp: None,
            debug: false,
        }
    }
}

pub(super) fn read_board_params(
    path: &Path,
) -> anyhow::Result<(String, super::board_params::PreparedBoardConfigInput)> {
    let raw_toml = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read board test config `{}`", path.display()))?;
    let parsed = super::board_params::extract_params_table(&raw_toml).with_context(|| {
        format!(
            "failed to parse board test parameters in `{}`",
            path.display()
        )
    })?;
    Ok((raw_toml, parsed))
}
