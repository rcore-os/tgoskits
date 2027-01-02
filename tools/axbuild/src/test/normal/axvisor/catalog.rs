//! Project the existing AxVisor runtime configurations into the system suite.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, bail};
use ostool::board::RunBoardOptions;

use super::{
    boot_group, checks,
    discovery::{CaseSource, discover_catalog_board_groups, discover_qemu_cases},
    types::{AxvisorHttpProbeConfig, AxvisorQemuCase, BoardTestGroup},
};
use crate::{
    axvisor::{Axvisor, bundle, config::AxvisorConfig},
    build::load_config_input,
    context::{AppContext, resolve_axvisor_arch_and_target},
    execution::suite::suite_root,
    test::suite::{Case, Entry, Target},
};

pub(crate) struct Payload {
    runtime: Runtime,
    member: Option<String>,
    member_count: usize,
}

#[derive(Clone)]
enum Runtime {
    Qemu(Arc<AxvisorQemuCase>),
    Board(Arc<BoardTestGroup>),
}

struct SelectedBatch {
    runtime: Runtime,
    members: Vec<String>,
    member_count: usize,
}

/// Read the catalog without initializing a build or a runtime session.
pub(crate) fn discover(root: &Path, target: &Target) -> anyhow::Result<Vec<Entry<Payload>>> {
    let root = root.canonicalize()?;
    let source = CaseSource::Tests;
    let runtimes = match target.env.as_str() {
        "qemu" => {
            if !suite_root(&root, "axvisor").is_dir() {
                return Ok(Vec::new());
            }
            let (arch, triple) = resolve_qemu_target(target)?;
            discover_qemu_cases(source, &root, source.default_group(), &arch, &triple, None)?
                .into_iter()
                .map(|case| Runtime::Qemu(Arc::new(case)))
                .collect::<Vec<_>>()
        }
        "board" => discover_catalog_board_groups(&root, &target.name)?
            .into_iter()
            .map(|case| Runtime::Board(Arc::new(case)))
            .collect(),
        env => bail!("unsupported AxVisor test environment `{env}`"),
    };
    let mut entries = Vec::new();
    for runtime in runtimes {
        entries.extend(catalog_entries(&root, target, runtime)?);
    }
    Ok(entries)
}

/// Execute selected members once per boot, in first-selection order.
pub(crate) async fn run(
    root: &Path,
    target: &Target,
    selected: Vec<Entry<Payload>>,
) -> anyhow::Result<()> {
    let batches = selected_batches(selected);
    if batches.is_empty() {
        return Ok(());
    }
    let mut axvisor = Axvisor {
        app: AppContext::from_workspace_root(root, None)?,
    };
    match target.env.as_str() {
        "qemu" => {
            let (arch, triple) = resolve_qemu_target(target)?;
            let cases = batches
                .into_iter()
                .map(|runtime| match runtime {
                    Runtime::Qemu(case) => Ok(Arc::unwrap_or_clone(case)),
                    Runtime::Board(_) => bail!("board case selected for AxVisor QEMU"),
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            axvisor
                .execute_qemu_cases("axvisor", &arch, &triple, cases, true)
                .await
        }
        "board" => {
            let cases = batches
                .into_iter()
                .map(|runtime| match runtime {
                    Runtime::Board(case) => Ok(Arc::unwrap_or_clone(case)),
                    Runtime::Qemu(_) => bail!("QEMU case selected for an AxVisor board"),
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            axvisor
                .execute_board_groups(
                    "axvisor",
                    cases,
                    // The original runtime selects the board type, including
                    // specialized resources such as the robot UART6 fixture.
                    RunBoardOptions {
                        board_type: None,
                        server: None,
                        port: None,
                    },
                )
                .await
        }
        env => bail!("unsupported AxVisor test environment `{env}`"),
    }
}

fn resolve_qemu_target(target: &Target) -> anyhow::Result<(String, String)> {
    resolve_axvisor_arch_and_target(Some(target.name.clone()), None)
}

fn catalog_entries(
    root: &Path,
    target: &Target,
    runtime: Runtime,
) -> anyhow::Result<Vec<Entry<Payload>>> {
    let (name, build, run) = runtime.paths();
    let refs = checks::runtime_check_references(run)?;
    let id = refs
        .id
        .unwrap_or_else(|| default_id(root, target, name, run));
    let batch = run.strip_prefix(root)?.to_string_lossy().into_owned();
    let names = checks::runtime_check_names(run)?;
    let group = boot_group::is_manifest(run)
        .then(|| boot_group::read(run))
        .transpose()?;
    let directory = run
        .parent()
        .context("runtime configuration has no parent")?;
    let variant_path = group.as_ref().map_or(run, |group| group.cases[0].as_path());
    let variant = qemu_variant(target, variant_path);
    let mut inputs = shared_runtime_inputs(root, build, run)?;
    if group.is_some() {
        inputs.insert(run.to_path_buf());
    }
    let template = Case {
        id,
        variant,
        batch,
        build: Some(build.to_path_buf()),
        inputs: inputs.into_iter().collect(),
        ..Case::default()
    };
    let member_count = names.len();
    if member_count == 0 {
        let entry = entry_for_runtime(&template, &runtime, run, None, member_count)?;
        return Ok(vec![entry]);
    }
    names
        .into_iter()
        .enumerate()
        .map(|(index, name)| {
            // Policy belongs to each complete original runtime, not to the
            // group manifest nor to a materialized temporary TOML.
            let member_run = group.as_ref().map_or_else(
                || run.to_path_buf(),
                |group| directory.join(&group.cases[index]),
            );
            entry_for_runtime(&template, &runtime, &member_run, Some(name), member_count)
        })
        .collect()
}

fn entry_for_runtime(
    template: &Case,
    runtime: &Runtime,
    original_run: &Path,
    member: Option<String>,
    member_count: usize,
) -> anyhow::Result<Entry<Payload>> {
    let (_, _, run) = runtime.paths();
    let selected = member.as_ref().map(std::slice::from_ref);
    let plan = checks::load_selected_runtime_checks(run, selected)?;
    let mut case = template.clone();
    case.run = Some(original_run.to_path_buf());
    let has_automated_verdict = if plan.checks.is_empty() {
        has_verdict(&plan.runtime)
    } else {
        plan.checks
            .iter()
            .any(|check| !check.prerequisite && has_verdict(&check.document))
    };
    case.adapter_verdict = has_automated_verdict;
    if !has_automated_verdict {
        case.missing_verdict = true;
        case.skip = Some("runtime has no automated success check".into());
    }
    if plan.checks.is_empty() {
        case.inputs.extend(probe_inputs(run, &plan.runtime)?);
    } else {
        for check in &plan.checks {
            case.inputs
                .extend(probe_inputs(&check.path, &check.document)?);
        }
    }
    case.inputs.extend(
        plan.checks
            .into_iter()
            .map(|check| canonical_input(check.path)),
    );
    case.inputs
        .extend(original_run.parent().map(Path::to_path_buf));
    case.inputs.retain(|path| path != original_run);
    case.inputs.sort_unstable();
    case.inputs.dedup();
    if let Some(name) = &member {
        case.id = format!("{}/{name}", template.id);
        case.members = vec![name.clone()];
    }
    let payload = Payload {
        runtime: runtime.clone(),
        member,
        member_count,
    };
    Ok(Entry { case, payload })
}

fn has_verdict(runtime: &toml::Table) -> bool {
    let patterns_present = |value: Option<&toml::Value>| {
        value
            .and_then(toml::Value::as_array)
            .is_some_and(|patterns| !patterns.is_empty())
    };
    runtime.contains_key("host_http_probe")
        || patterns_present(runtime.get("success_regex"))
        || runtime
            .get("shell_check_steps")
            .and_then(toml::Value::as_array)
            .is_some_and(|steps| {
                steps
                    .iter()
                    .any(|step| patterns_present(step.get("success_regex")))
            })
}

fn probe_inputs(path: &Path, document: &toml::Table) -> anyhow::Result<Vec<PathBuf>> {
    let Some(probe) = document.get("host_http_probe") else {
        return Ok(Vec::new());
    };
    let probe: AxvisorHttpProbeConfig = probe
        .clone()
        .try_into()
        .with_context(|| format!("invalid host HTTP probe in {}", path.display()))?;
    let directory = path.parent().context("HTTP check has no parent")?;
    Ok(std::iter::once(probe.probe_script)
        .chain(probe.asset_dir)
        .map(|relative| canonical_input(directory.join(relative)))
        .collect())
}

fn canonical_input(path: PathBuf) -> PathBuf {
    path.canonicalize().unwrap_or(path)
}

fn default_id(root: &Path, target: &Target, name: &str, run: &Path) -> String {
    let prefix = format!("{}/{}", target.env, target.name);
    let suite = suite_root(root, "axvisor");
    let target_dir = suite.join(&prefix);
    if let Ok(path) = run.parent().unwrap_or(run).strip_prefix(target_dir) {
        if path.as_os_str().is_empty() {
            return prefix;
        }
        return format!("{prefix}/{}", path.display());
    }
    let legacy_board = format!("board-{}/", target.name);
    let name = name.strip_prefix(&legacy_board).unwrap_or(name);
    format!("{prefix}/{name}")
}

fn qemu_variant(target: &Target, run: &Path) -> String {
    if target.env != "qemu" {
        return "default".into();
    }
    run.file_stem()
        .and_then(|name| name.to_str())
        .and_then(|stem| stem.strip_prefix(&format!("qemu-{}-", target.name)))
        .unwrap_or("default")
        .to_string()
}

fn shared_runtime_inputs(
    root: &Path,
    build: &Path,
    run: &Path,
) -> anyhow::Result<BTreeSet<PathBuf>> {
    let directory = run
        .parent()
        .context("runtime configuration has no parent")?;
    let build_vmconfigs = load_config_input::<AxvisorConfig>(root, Some(build), None)?
        .config
        .vm_configs;
    let prepares_guests = crate::axvisor::guest_build::has_host_prepare(run)?;
    let mut inputs = bundle::case_inputs(directory)?
        .vm_configs
        .unwrap_or(build_vmconfigs)
        .into_iter()
        .filter(|path| !prepares_guests || !Path::new(path).starts_with("target"))
        .map(|path| root.join(path))
        .collect::<BTreeSet<_>>();
    // The runtime owns local assets; the build and batch directories can
    // additionally supply sidecars shared by cases under separate directories.
    for directory in [build.parent(), run.parent()].into_iter().flatten() {
        for asset in [
            "configs",
            "guest",
            "guests",
            "guest-builds.toml",
            "host-initramfs.toml",
            "prepare.toml",
        ] {
            let path = directory.join(asset);
            if path.exists() {
                inputs.insert(path);
            }
        }
    }
    Ok(inputs.into_iter().collect())
}

fn selected_batches(selected: Vec<Entry<Payload>>) -> Vec<Runtime> {
    let mut positions = BTreeMap::new();
    let mut batches = Vec::<SelectedBatch>::new();
    for Entry { case, payload } in selected {
        if let Some(reason) = case.skip {
            println!("skip: {} ({reason})", case.id);
            continue;
        }
        let position = *positions.entry(case.batch).or_insert_with(|| {
            let index = batches.len();
            batches.push(SelectedBatch {
                runtime: payload.runtime,
                members: Vec::new(),
                member_count: payload.member_count,
            });
            index
        });
        let batch = &mut batches[position];
        if let Some(member) = payload.member
            && !batch.members.contains(&member)
        {
            batch.members.push(member);
        }
    }
    batches
        .into_iter()
        .map(|batch| {
            let members = (batch.members.len() < batch.member_count).then_some(batch.members);
            batch.runtime.with_selection(members)
        })
        .collect()
}

impl Runtime {
    fn paths(&self) -> (&str, &Path, &Path) {
        match self {
            Self::Qemu(case) => (
                &case.case.name,
                &case.build_config_path,
                &case.case.qemu_config_path,
            ),
            Self::Board(case) => (&case.name, &case.build_config, &case.board_test_config_path),
        }
    }

    fn with_selection(mut self, members: Option<Vec<String>>) -> Self {
        match &mut self {
            Self::Qemu(case) => Arc::make_mut(case).selected_checks = members,
            Self::Board(case) => Arc::make_mut(case).selected_checks = members,
        }
        self
    }
}

#[cfg(test)]
pub(super) fn verify_catalog_boot_group(root: &Path, manifest: &Path) {
    let target = Target {
        os: "axvisor".into(),
        env: "qemu".into(),
        name: "aarch64".into(),
    };
    let entries = discover(root, &target).unwrap();
    assert_eq!(entries.len(), 2);
    for (name, entry) in ["first", "second"].into_iter().zip(&entries) {
        assert_eq!(entry.case.id, format!("qemu/aarch64/fixture/{name}"));
        assert_eq!(
            entry.case.run,
            Some(
                manifest
                    .parent()
                    .unwrap()
                    .join(name)
                    .join("qemu-aarch64.toml")
            )
        );
        assert!(entry.case.inputs.contains(&manifest.to_path_buf()));
        assert!(
            entry
                .case
                .inputs
                .contains(&manifest.with_file_name("prerequisite.toml"))
        );
    }
    assert_eq!(entries[0].case.batch, entries[1].case.batch);
    let batches = selected_batches(entries);
    let [Runtime::Qemu(batch)] = batches.as_slice() else {
        panic!("expected exactly one QEMU batch");
    };
    assert_eq!(batch.case.qemu_config_path, manifest);
    assert_eq!(batch.selected_checks, None);

    let second = discover(root, &target).unwrap().pop().unwrap();
    let batches = selected_batches(vec![second]);
    let [Runtime::Qemu(batch)] = batches.as_slice() else {
        panic!("expected exactly one selected QEMU batch");
    };
    assert_eq!(batch.selected_checks, Some(vec!["second".to_string()]));
    assert!(!root.join("target").exists());
}
