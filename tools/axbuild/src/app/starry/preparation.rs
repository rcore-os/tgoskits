use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, ensure};

use super::{discovery::check_source, qemu::qemu_app_rootfs_preparation, types::RootfsPreparation};
use crate::{
    app::catalog::{AppEntry, Preparation},
    execution::{
        build as case_build,
        case::{self, CasePipeline, TestQemuCase, TestQemuSubcaseKind},
        qemu,
    },
};

pub(super) const HOST_PREBUILD: &str = "host-prebuild";
pub(super) const APP_ROOTFS: &str = "app-rootfs";
pub(super) const DECLARED_PREPARE: &str = "declared-prepare";
pub(super) const CASE_ASSETS: &str = "case-assets";
pub(super) const BOARD_INIT: &str = "board-init";
pub(super) const BOARD_ASSETS: &str = "board-session-assets";

pub(super) fn plan_preparation(
    workspace: &Path,
    directory: &Path,
    id: &str,
    env: &str,
    target: &str,
    run: &Path,
    inputs: &mut BTreeSet<PathBuf>,
) -> anyhow::Result<Vec<Preparation>> {
    let mut plan = PreparationPlan {
        workspace,
        inputs,
        steps: Vec::new(),
    };
    plan.add_declared_preparation(directory)?;
    if env == "qemu" {
        plan.add_qemu_preparation(directory, id, target, run)?;
    } else {
        plan.add_board_preparation(directory, run)?;
    }
    Ok(plan.steps)
}

struct PreparationPlan<'a> {
    workspace: &'a Path,
    inputs: &'a mut BTreeSet<PathBuf>,
    steps: Vec<Preparation>,
}

impl PreparationPlan<'_> {
    fn add_declared_preparation(&mut self, directory: &Path) -> anyhow::Result<()> {
        let prepare = directory.join("prepare.toml");
        let builds = directory.join("guest-builds.toml");
        ensure!(
            !(prepare.exists() && builds.exists()),
            "conflicting preparation declarations in {}",
            directory.display()
        );
        for declaration in [prepare, builds] {
            if declaration.exists() || declaration.is_symlink() {
                self.step(DECLARED_PREPARE, "host", declaration, "declared resources")?;
            }
        }
        Ok(())
    }

    fn add_qemu_preparation(
        &mut self,
        directory: &Path,
        id: &str,
        arch: &str,
        run: &Path,
    ) -> anyhow::Result<()> {
        let (case, _) = qemu::load_qemu_case_fields_with_write_policy(
            id.to_owned(),
            id.to_owned(),
            directory.to_path_buf(),
            run.to_path_buf(),
            "Starry app",
            true,
        )?;
        let grouped_c = case.is_grouped()
            && case
                .subcases
                .iter()
                .any(|subcase| subcase.kind == TestQemuSubcaseKind::C);
        let prebuild = directory.join("prebuild.sh");
        let has_prebuild = prebuild.exists() || prebuild.is_symlink();
        let has_host = has_prebuild && !grouped_c;
        match qemu_app_rootfs_preparation(directory, run)? {
            RootfsPreparation::Default(_) if has_prebuild => {
                if has_host {
                    self.step(
                        HOST_PREBUILD,
                        "host",
                        prebuild,
                        "isolated overlay and rootfs copy",
                    )?;
                } else {
                    self.step(
                        "guest-prebuild",
                        "guest",
                        prebuild,
                        "grouped guest build inputs",
                    )?;
                }
            }
            RootfsPreparation::Default(_) => {}
            RootfsPreparation::AppOwned(config) => {
                ensure!(
                    !has_prebuild,
                    "app-owned rootfs conflicts with prebuild in {}",
                    directory.display()
                );
                ensure!(
                    config.target_arch == arch,
                    "app-owned rootfs in {} targets {} instead of {arch}",
                    run.display(),
                    config.target_arch
                );
                self.step(APP_ROOTFS, "host", config.builder_path, "app-owned rootfs")?;
            }
        }
        if has_host && case.test_commands.is_empty() && case.subcases.is_empty() {
            return Ok(());
        }
        let pipeline = case::resolve_case_pipeline(&case)?;
        if pipeline == CasePipeline::Plain {
            return Ok(());
        }
        let source = pipeline_source(&case, pipeline);
        self.add_asset_hooks(&case, pipeline, &source, false)?;
        self.step(CASE_ASSETS, "host", source, "prepared run rootfs")?;
        Ok(())
    }

    fn add_board_preparation(&mut self, directory: &Path, run: &Path) -> anyhow::Result<()> {
        #[derive(serde::Deserialize, Default)]
        struct BoardInputs {
            #[serde(default)]
            session_files: Vec<PathBuf>,
        }
        let board: BoardInputs = toml::from_str(&fs::read_to_string(run)?)
            .with_context(|| format!("failed to parse {}", run.display()))?;
        for path in &board.session_files {
            let relative = super::board_assets::normalize_session_relative_path(path)?;
            let source = directory.join(relative);
            if source.exists() || source.is_symlink() {
                check_source(self.workspace, &source)?;
            }
            // External benchmark payloads are checked when selected, not during listing.
            self.inputs.insert(source);
        }
        let case = TestQemuCase {
            name: directory.display().to_string(),
            display_name: directory.display().to_string(),
            case_dir: directory.to_path_buf(),
            qemu_config_path: run.to_path_buf(),
            test_commands: Vec::new(),
            grouped_command_selection: Default::default(),
            host_http_server: None,
            subcases: Vec::new(),
            grouped_subcase_filter: None,
            ltp_case_id: None,
        };
        let pipeline = case::resolve_case_pipeline(&case)?;
        if pipeline != CasePipeline::Plain {
            ensure!(
                matches!(pipeline, CasePipeline::C | CasePipeline::Rust),
                "board app {} does not support {} assets",
                directory.display(),
                pipeline.as_str()
            );
            let source = pipeline_source(&case, pipeline);
            self.add_asset_hooks(&case, pipeline, &source, true)?;
            self.step(BOARD_ASSETS, "host", source, "board session files")?;
        } else if !board.session_files.is_empty() {
            self.step(
                BOARD_ASSETS,
                "host",
                directory.to_path_buf(),
                "declared board session files",
            )?;
        }
        let init = directory.join("init.sh");
        ensure!(
            init.is_file(),
            "Starry board app {} is missing init.sh",
            directory.display()
        );
        self.step(BOARD_INIT, "board", init, "board workload")
    }

    fn add_asset_hooks(
        &mut self,
        case: &TestQemuCase,
        pipeline: CasePipeline,
        source: &Path,
        board: bool,
    ) -> anyhow::Result<()> {
        if !board && let Some(script) = case_build::host_asset_hook(pipeline, case)? {
            self.step("host-assets", "host", script, "case host assets")?;
        }
        match pipeline {
            CasePipeline::C | CasePipeline::Rust => {
                let guest = source.join("prebuild.sh");
                if guest.exists() || guest.is_symlink() {
                    self.step("guest-prebuild", "guest", guest, "guest build inputs")?;
                }
                let board_hook = source.join("host-prebuild.sh");
                if pipeline == CasePipeline::Rust && board_hook.is_file() {
                    self.step(
                        "rust-host-prebuild",
                        "host",
                        board_hook,
                        "Rust session assets",
                    )?;
                }
            }
            CasePipeline::Grouped => {
                for subcase in &case.subcases {
                    self.inputs
                        .insert(check_source(self.workspace, &subcase.case_dir)?);
                    let guest = case_build::grouped_c_subcase_prebuild_script_path(subcase);
                    if subcase.kind == TestQemuSubcaseKind::C && guest.is_file() {
                        self.step("guest-prebuild", "guest", guest, "guest build inputs")?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn step(
        &mut self,
        kind: &str,
        environment: &str,
        source: PathBuf,
        output: &str,
    ) -> anyhow::Result<()> {
        self.inputs.insert(check_source(self.workspace, &source)?);
        if self.steps.iter().any(|step| {
            step.kind == kind
                && step.environment == environment
                && step.source.as_ref() == Some(&source)
        }) {
            return Ok(());
        }
        self.steps.push(Preparation {
            kind: kind.to_owned(),
            environment: environment.to_owned(),
            source: Some(source),
            output: output.to_owned(),
        });
        Ok(())
    }
}

fn pipeline_source(case: &TestQemuCase, pipeline: CasePipeline) -> PathBuf {
    match pipeline {
        CasePipeline::C => case_build::case_c_source_dir(case),
        CasePipeline::Rust => case_build::case_rust_source_dir(case),
        CasePipeline::Python => case::case_python_source_dir(case),
        CasePipeline::Sh => case::case_sh_source_dir(case),
        _ => case.case_dir.clone(),
    }
}

pub(super) fn check_entry_inputs(workspace: &Path, entry: &AppEntry) -> anyhow::Result<()> {
    for input in &entry.inputs {
        check_source(workspace, input)?;
    }
    Ok(())
}
