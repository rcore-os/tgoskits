pub(crate) mod catalog;
pub(crate) mod selection;

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};

use anyhow::Context;
use ostool::{board::RunBoardOptions, build::config::Cargo};

use super::{
    ArgsTestBoard,
    assets::{arceos_test_root, legacy_test_group},
    types::ArceosBoardTestGroup,
};
use crate::{
    arceos::{ArceOS, build},
    context::{BuildCliArgs, RequestEnvironment, arch_for_target_checked},
    execution::{board as board_test, qemu as qemu_test, suite as test_suite},
};

pub(crate) fn discover_board_test_groups(
    workspace_root: &Path,
    selected_cases: &[String],
    selected_board: Option<&str>,
) -> anyhow::Result<Vec<ArceosBoardTestGroup>> {
    let suite_root = arceos_test_root(workspace_root);
    let board_root = suite_root.join("board");
    let boards = test_suite::discover_group_names_in_root(&board_root)?;
    let mut groups = Vec::new();
    for board in &boards {
        groups.extend(collect_board_test_groups(
            workspace_root,
            &board_root.join(board),
            true,
        )?);
    }
    for group in test_suite::discover_group_names_in_root(&suite_root)? {
        if !legacy_test_group(&group) {
            continue;
        }
        let legacy_board = group.strip_prefix("board-");
        if legacy_board.is_some_and(|name| boards.iter().any(|board| board == name)) {
            continue;
        }
        groups.extend(collect_board_test_groups(
            workspace_root,
            &suite_root.join(&group),
            legacy_board.is_some(),
        )?);
    }

    // Preserve exact configured board names before interpreting the legacy prefix.
    let selected_board = selected_board.map(|name| {
        if !groups.iter().any(|group| group.board_name == name)
            && let Some(alias) = name.strip_prefix("board-")
            && groups.iter().any(|group| group.board_name == alias)
        {
            alias
        } else {
            name
        }
    });
    let groups = board_test::filter_board_test_groups_by_names(
        groups,
        &[],
        selected_board,
        "ArceOS",
        || {
            format!(
                "no ArceOS board test groups found under {}",
                suite_root.display()
            )
        },
    )?;
    selection::select(groups, selected_cases)
}

fn collect_board_test_groups(
    workspace_root: &Path,
    test_suite_dir: &Path,
    declared_board_dir: bool,
) -> anyhow::Result<Vec<ArceosBoardTestGroup>> {
    if declared_board_dir && test_suite_dir.join("suite.toml").is_file() {
        return selection::collect(workspace_root, test_suite_dir);
    }
    let mut groups = Vec::new();
    for info in board_test::discover_board_case_build_infos(test_suite_dir, "ArceOS")? {
        let build_input = crate::build::load_config_input::<crate::arceos::config::ArceosConfig>(
            workspace_root,
            Some(&info.build_config_path),
            None,
        )
        .with_context(|| {
            format!(
                "failed to load ArceOS board build config `{}`",
                info.build_config_path.display()
            )
        })?;
        let package = build_input.config.package.clone().with_context(|| {
            format!(
                "ArceOS board build config `{}` must set `package`",
                info.build_config_path.display()
            )
        })?;
        let target = build_input.config.common.target.clone().with_context(|| {
            format!(
                "ArceOS board build config `{}` must set `target`",
                info.build_config_path.display()
            )
        })?;
        let arch = arch_for_target_checked(&target)?.to_string();
        groups.push(ArceosBoardTestGroup {
            name: info.name,
            board_name: info.board_name,
            package,
            arch,
            target,
            build_config_path: info.build_config_path,
            build_input,
            board_test_config_path: info.board_test_config_path,
            declaration: None,
        });
    }

    Ok(groups)
}

struct PreparedBoardBuild {
    cargo: Cargo,
    request: crate::context::ResolvedBuildRequest,
    elf_path: PathBuf,
}

struct PreparedBoardBuildGroup {
    cargo: Option<Cargo>,
    mode: Option<build::ArceosBuildMode>,
    result: Result<PreparedBoardBuild, String>,
}

impl ArceOS {
    pub(crate) async fn test_board(&mut self, args: ArgsTestBoard) -> anyhow::Result<()> {
        let environment = RequestEnvironment::capture()?;
        let groups = discover_board_test_groups(
            self.app.workspace_root(),
            &args.test_case,
            args.board.as_deref(),
        )?;
        if args.list {
            if std::env::var_os("TG_CATALOG_JSON").is_none()
                && groups.iter().any(|group| group.declaration.is_some())
            {
                println!("arceos board tests: boots={}", groups.len());
                for group in &groups {
                    if let Some(declaration) = &group.declaration {
                        println!(
                            "  {}/{}: tests={} boots=1",
                            group.board_name,
                            group.name,
                            declaration.selected.len()
                        );
                        for member in &declaration.selected {
                            println!("    {member}");
                        }
                    } else {
                        println!("  {}/{}: boots=1", group.board_name, group.name);
                    }
                }
            } else {
                let case_names = board_test::labeled_board_cases(groups);
                println!(
                    "{}",
                    qemu_test::render_labeled_case_forest("arceos", [("board", case_names)])
                );
            }
            return Ok(());
        }

        self.run_board_groups(
            groups,
            &environment,
            RunBoardOptions {
                board_type: args.board_type,
                server: args.server,
                port: args.port,
            },
        )
        .await
    }

    pub(super) async fn run_board_groups(
        &mut self,
        groups: Vec<ArceosBoardTestGroup>,
        environment: &RequestEnvironment,
        options: RunBoardOptions,
    ) -> anyhow::Result<()> {
        let mut run_state = board_test::BoardTestRunState::new("arceos", groups.len());
        let mut runnable = Vec::new();
        for (index, group) in groups.into_iter().enumerate() {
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

            runnable.push((group_label, group));
        }

        let mut build_configs = Vec::<(PathBuf, Vec<usize>)>::new();
        for (position, (_, group)) in runnable.iter().enumerate() {
            let build_config = group
                .build_input
                .source
                .path()
                .context("ArceOS board group has no build input source")?
                .to_path_buf();
            if let Some((_, positions)) = build_configs
                .iter_mut()
                .find(|(config, _)| *config == build_config)
            {
                positions.push(position);
            } else {
                build_configs.push((build_config, vec![position]));
            }
        }

        // Board test TOMLs only select runtime checks. Preserve each unique
        // kernel ELF before the next Cargo build reuses the common artifact.
        let artifact_parent = self.app.target_dir().join("axbuild");
        fs::create_dir_all(&artifact_parent).with_context(|| {
            format!(
                "failed to create ArceOS board artifact parent {}",
                artifact_parent.display()
            )
        })?;
        let artifact_directory = tempfile::Builder::new()
            .prefix("arceos-board-artifacts-")
            .tempdir_in(&artifact_parent)
            .context("failed to create temporary ArceOS board artifact directory")?;
        let mut prepared_builds = Vec::<PreparedBoardBuildGroup>::new();
        let mut config_to_build = HashMap::<PathBuf, usize>::new();
        for (build_config, positions) in build_configs {
            let group = &runnable[positions[0]].1;
            let prepared = async {
                let (request, _) = self.app.prepare_arceos_request_from_input(
                    BuildCliArgs::default(),
                    group.build_input.clone(),
                    environment.clone(),
                    None,
                    None,
                )?;
                self.app.set_debug_mode(request.debug)?;
                let mode = build::arceos_build_mode(&request.config)?;
                let mut cargo = match &mode {
                    build::ArceosBuildMode::Rust => {
                        build::load_cargo_config(&request, self.app.workspace_context())?
                    }
                    build::ArceosBuildMode::AppC { .. } => {
                        build::load_c_app_cargo_config(&request, self.app.workspace_context())?
                    }
                };
                selection::configure(group, &request, &mut cargo)?;
                Ok::<_, anyhow::Error>((request, mode, cargo))
            }
            .await;
            let (request, mode, cargo) = match prepared {
                Ok(prepared) => prepared,
                Err(error) => {
                    let index = prepared_builds.len();
                    prepared_builds.push(PreparedBoardBuildGroup {
                        cargo: None,
                        mode: None,
                        result: Err(format!("{error:#}")),
                    });
                    config_to_build.insert(build_config, index);
                    continue;
                }
            };
            if let Some(index) = prepared_builds.iter().position(|existing| {
                existing.cargo.as_ref() == Some(&cargo)
                    && existing.mode.as_ref() == Some(&mode)
                    && existing.result.is_ok()
            }) {
                config_to_build.insert(build_config, index);
                continue;
            }
            let result = async {
                let elf_path = match &mode {
                    build::ArceosBuildMode::Rust => {
                        let output = self
                            .app
                            .build(cargo.clone(), request.config_path().map(Path::to_path_buf))
                            .await?;
                        output.elf_path().to_path_buf()
                    }
                    build::ArceosBuildMode::AppC { app_dir, app_name } => {
                        let output =
                            self.build_c_app_request(&request, app_dir.clone(), app_name.clone())?;
                        output.elf_path
                    }
                };
                let elf_path = qemu_test::preserve_build_artifact(
                    &elf_path,
                    artifact_directory.path(),
                    prepared_builds.len(),
                )?;
                Ok::<_, anyhow::Error>(PreparedBoardBuild {
                    cargo: cargo.clone(),
                    request,
                    elf_path,
                })
            }
            .await;
            let index = prepared_builds.len();
            prepared_builds.push(PreparedBoardBuildGroup {
                cargo: Some(cargo),
                mode: Some(mode),
                result: result.map_err(|error| format!("{error:#}")),
            });
            config_to_build.insert(build_config, index);
        }

        for (group_label, group) in runnable {
            let board_test_config = group.board_test_config_path.clone();
            let board_test_config_summary = board_test_config.display().to_string();
            let build_config = match group.build_input.source.path() {
                Some(path) => path.to_path_buf(),
                None => {
                    run_state.fail_group(
                        group_label,
                        anyhow::anyhow!(
                            "ArceOS board group has no saved input source for `{}`",
                            group.build_config_path.display()
                        ),
                    );
                    continue;
                }
            };
            let Some(build_index) = config_to_build.get(&build_config) else {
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
                let mut board_config = self
                    .load_board_config(&prepared.cargo, Some(board_test_config.as_path()))
                    .await?;
                selection::configure_completion(&group, &mut board_config)?;
                self.app
                    .board_prepared_elf(
                        prepared.elf_path.clone(),
                        prepared.request.config_path().map(Path::to_path_buf),
                        board_config,
                        RunBoardOptions {
                            board_type: options.board_type.clone(),
                            server: options.server.clone(),
                            port: options.port,
                        },
                    )
                    .await
                    .with_context(|| {
                        format!(
                            "arceos board test failed for group `{}` (build_config={}, \
                             board_test_config={})",
                            group_label,
                            group.build_config_path.display(),
                            board_test_config_summary
                        )
                    })
            }
            .await;

            match result {
                Ok(()) => run_state.pass_group(&group_label),
                Err(err) => run_state.fail_group(group_label, err),
            }
        }
        run_state.finish()
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use tempfile::tempdir;

    use super::*;

    fn write_board_group(group: &Path) {
        let boot = group.join("boot");
        fs::create_dir_all(&boot).unwrap();
        fs::write(
            group.join("build-aarch64-unknown-none-softfloat.toml"),
            r#"
package = "arceos-helloworld"
target = "aarch64-unknown-none-softfloat"
features = []
log = "Info"
max_cpu_num = 1
"#,
        )
        .unwrap();
        fs::write(
            boot.join("board-orangepi-5-plus.toml"),
            r#"
board_type = "OrangePi-5-Plus"
success_regex = ["Hello, world!"]
fail_regex = ["(?i)panic"]
"#,
        )
        .unwrap();
    }

    #[test]
    fn board_discovery_preserves_input_for_request_preparation() {
        let root = tempdir().unwrap();
        let group_dir = root
            .path()
            .join("tests/system/arceos/board/orangepi-5-plus");
        write_board_group(&group_dir);

        let groups = collect_board_test_groups(root.path(), &group_dir, true).unwrap();

        let group = &groups[0];
        assert_eq!(group.name, "boot");
        assert_eq!(group.board_name, "orangepi-5-plus");
        assert_eq!(group.package, "arceos-helloworld");
        assert_eq!(group.arch, "aarch64");
        assert_eq!(group.target, "aarch64-unknown-none-softfloat");
        assert_eq!(
            group.build_config_path,
            group_dir.join("build-aarch64-unknown-none-softfloat.toml")
        );
        assert_eq!(
            group.board_test_config_path,
            group_dir.join("boot/board-orangepi-5-plus.toml")
        );

        let environment = RequestEnvironment {
            runtime: ax_config::RuntimeEnv {
                task_stack_size: Some("0x50000".into()),
                scheduler_tick_ms: Some("5".into()),
                ..Default::default()
            },
            features: vec!["ax-driver/nvme".into()],
        };
        fs::remove_file(&group.build_config_path).unwrap();
        let app = crate::context::AppContext::new().unwrap();
        let (request, _) = app
            .prepare_arceos_request_from_input(
                BuildCliArgs::default(),
                group.build_input.clone(),
                environment,
                None,
                None,
            )
            .unwrap();
        let cargo = build::load_cargo_config(&request, app.workspace_context()).unwrap();
        assert_eq!(request.package, "arceos-helloworld");
        assert_eq!(request.target, "aarch64-unknown-none-softfloat");
        assert!(
            request
                .config
                .common
                .features
                .iter()
                .any(|feature| feature == "ax-driver/nvme")
        );
        assert_eq!(cargo.env["SMP"], "1");
        assert_eq!(cargo.env["AX_TASK_STACK_SIZE"], "327680");
        assert_eq!(cargo.env["AX_SCHEDULER_TICK_MS"], "5");
    }

    #[test]
    fn discover_board_test_groups_filters_by_case_and_board() {
        let root = tempdir().unwrap();
        let suite = arceos_test_root(root.path());
        let board = suite.join("board/orangepi-5-plus");
        write_board_group(&board);
        write_board_group(&suite.join("board-orangepi-5-plus"));
        write_board_group(&suite.join("qemu/ignored"));
        write_board_group(&suite.join("common/ignored"));
        fs::write(
            board.join("suite.toml"),
            r#"
schema_version = 1
board = "orangepi-5-plus"
run_order = ["boot"]

[batches.boot]
arch = "aarch64"
image = "std"
executor = "rust"
package = "arceos-helloworld"
build_config = "build-aarch64-unknown-none-softfloat.toml"
board_config = "boot/board-orangepi-5-plus.toml"

[[batches.boot.tests]]
id = "probe"
name = "Fixture startup probe"
entry = "crate::probe"
returns = "result"
features = []
"#,
        )
        .unwrap();

        for selector in ["orangepi-5-plus", "board-orangepi-5-plus"] {
            let groups =
                discover_board_test_groups(root.path(), &["boot".to_owned()], Some(selector))
                    .unwrap();
            let [group] = groups.as_slice() else {
                panic!("expected one selected board boot, got {}", groups.len());
            };
            assert_eq!(group.name, "boot");
            assert_eq!(group.board_name, "orangepi-5-plus");
            assert!(group.board_test_config_path.starts_with(&board));
            let declaration = group.declaration.as_ref().unwrap();
            assert_eq!(declaration.selected, ["probe"]);
        }
    }
}
