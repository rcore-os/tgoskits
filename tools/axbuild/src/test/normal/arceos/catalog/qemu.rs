use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, ensure};
use serde::Deserialize;

use super::{
    super::{
        assets, c_suite, declared, discovery,
        qemu::prepare_qemu_cases,
        runner::run_prepared_qemu_groups,
        rust_suite,
        types::{ArceosQemuCase, QemuTestFlow},
    },
    Case, Entry, Launch, Selection, entry, member_entries,
};
use crate::{arceos::ArceOS, context::RequestEnvironment, execution::qemu::HostCpuAffinityGuard};

pub(super) fn discover(root: &Path, arch: &str) -> anyhow::Result<Vec<Entry<Selection>>> {
    let (arch, target) = resolve_target(arch)?;
    let mut flows = discovery::qemu_test_groups(root, None)?;
    // The boot group precedes the language suites in the existing CI runs.
    flows.sort_by_key(|flow| match flow {
        QemuTestFlow::Generic { name, .. } if name == "boot" => 0,
        QemuTestFlow::Rust => 1,
        QemuTestFlow::C => 2,
        QemuTestFlow::Generic { .. } => 3,
    });
    let mut entries = Vec::new();
    let mut reruns = Vec::new();
    for flow in flows {
        match flow {
            QemuTestFlow::Rust => {
                let dir = assets::qemu_test_group_dir(root, "rust");
                discover_rust(root, &dir, &arch, &target, &mut entries, &mut reruns)?;
            }
            QemuTestFlow::C => {
                let dir = assets::qemu_test_group_dir(root, "c");
                entries.extend(discover_c(&dir, &arch, &target)?);
            }
            QemuTestFlow::Generic { name, dir } => {
                if name != "boot" {
                    entries.append(&mut reruns);
                }
                if let Some(manifest) = declared::manifest_path(&dir)? {
                    entries.extend(discover_declared(root, &dir, &manifest, &name, &arch)?);
                } else {
                    entries.extend(discover_directory(&dir, &name, &arch, &target)?);
                }
            }
        }
    }
    entries.extend(reruns);
    Ok(entries)
}

pub(super) async fn run_batch(
    arceos: &mut ArceOS,
    name: &str,
    launch: &Launch,
    members: Vec<String>,
    environment: &RequestEnvironment,
) -> anyhow::Result<()> {
    let (arch, target) = resolve_target(name)?;
    match launch {
        Launch::Qemu {
            group,
            case,
            profile,
            affinity,
        } => {
            let _affinity = HostCpuAffinityGuard::apply(affinity)?;
            let mut case = case.as_ref().clone();
            if !case.features.is_empty() {
                case.features.retain(|id| members.contains(id));
                ensure!(!case.features.is_empty(), "empty Rust member selection");
            }
            let prepared =
                prepare_qemu_cases(arceos, &target, vec![case], *profile, environment).await?;
            run_prepared_qemu_groups(arceos, group, &format!("arceos {group}"), &prepared).await
        }
        Launch::C { root, suite } => {
            let selections = suite.select(Some(&members.join(",")))?;
            let [selection] = selections.as_slice() else {
                anyhow::bail!("C startup must select exactly one batch");
            };
            c_suite::build_and_run(arceos, &target, &arch, root, suite, selection, environment)
                .await
        }
        Launch::Declared {
            manifest,
            group,
            id,
            suite,
        } => {
            let root = manifest.parent().context("declared suite directory")?;
            let selection = suite.select_members(id, &members)?;
            declared::run_selections(
                arceos,
                root,
                group,
                &arch,
                &target,
                &[selection],
                environment,
            )
            .await
        }
        Launch::Board(_) => anyhow::bail!("unexpected board batch on ArceOS QEMU target"),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RustReruns {
    rerun: Vec<RustRerun>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RustRerun {
    arch: String,
    variant: String,
    host_cpu_affinity: Vec<usize>,
}

fn discover_rust(
    root: &Path,
    dir: &Path,
    arch: &str,
    target: &str,
    entries: &mut Vec<Entry<Selection>>,
    reruns: &mut Vec<Entry<Selection>>,
) -> anyhow::Result<()> {
    let suite = rust_suite::load_catalog(dir)?;
    let inputs = vec![
        dir.join("suite.toml"),
        assets::arceos_test_root(root).join("common/rust"),
        assets::arceos_test_root(root).join("common/build-support"),
    ];
    for case in discovery::discover_rust_qemu_cases(dir, arch, target, None, false, &suite)? {
        let id = format!("rust/{}", case.case.name);
        let mut row = qemu_case(&case, id, inputs.clone());
        row.members = case.features.clone();
        for member in &row.members {
            let path = dir.join("cases").join(member).join("suite-variants.toml");
            if !path.is_file() {
                continue;
            }
            let profiles: RustReruns = toml::from_str(&fs::read_to_string(&path)?)
                .with_context(|| format!("invalid {}", path.display()))?;
            for profile in profiles
                .rerun
                .into_iter()
                .filter(|profile| profile.arch == arch)
            {
                let case = discovery::discover_rust_qemu_cases(
                    dir,
                    arch,
                    target,
                    Some(member),
                    false,
                    &suite,
                )?
                .pop()
                .context("missing variant's Rust test case")?;
                let id = format!("rust/{member}");
                let mut variant = qemu_case(&case, id.clone(), inputs.clone());
                ensure!(
                    !profile.variant.is_empty()
                        && profile.variant != "default"
                        && profile
                            .variant
                            .bytes()
                            .all(|ch| ch.is_ascii_alphanumeric() || ch == b'-')
                        && !profile.host_cpu_affinity.is_empty(),
                    "invalid Rust test rerun variant in {}",
                    path.display()
                );
                variant.batch = format!("{id}/{}", profile.variant);
                variant.variant = profile.variant;
                if !cfg!(target_os = "linux") {
                    variant.skip = Some("host CPU affinity requires Linux".into());
                }
                variant.members = vec![member.clone()];
                variant.inputs.push(path.clone());
                reruns.push(entry(
                    variant,
                    member.clone(),
                    &rust_launch(case, profile.host_cpu_affinity),
                ));
            }
        }
        entries.extend(member_entries(
            row,
            &rust_launch(case, Vec::new()),
            |member| format!("rust/{member}"),
        ));
    }
    Ok(())
}

fn rust_launch(case: ArceosQemuCase, affinity: Vec<usize>) -> Arc<Launch> {
    Arc::new(Launch::Qemu {
        group: "rust".into(),
        case: Box::new(case),
        profile: Some(rust_suite::apply_rust_qemu_feature_overrides),
        affinity,
    })
}

fn discover_c(dir: &Path, arch: &str, target: &str) -> anyhow::Result<Vec<Entry<Selection>>> {
    let suite = Arc::new(c_suite::catalog::Catalog::load(dir)?);
    let build = c_suite::arceos_c_test_suit_build_config_path(dir, target)?;
    let run = c_suite::arceos_c_test_suit_qemu_config_path(dir, arch)?;
    let launch = Arc::new(Launch::C {
        root: dir.to_path_buf(),
        suite: Arc::clone(&suite),
    });
    Ok(suite
        .select(None)?
        .into_iter()
        .flat_map(|selection| {
            let case = Case {
                batch: format!("c/{}", selection.id),
                build: Some(build.clone()),
                run: Some(run.clone()),
                inputs: vec![dir.join("suite.toml"), dir.join("src")],
                members: selection.members().into_iter().map(str::to_owned).collect(),
                ..Case::default()
            };
            member_entries(case, &launch, |member| format!("c/{member}"))
        })
        .collect())
}

fn discover_declared(
    root: &Path,
    dir: &Path,
    manifest: &Path,
    group: &str,
    arch: &str,
) -> anyhow::Result<Vec<Entry<Selection>>> {
    let suite = Arc::new(declared::catalog::Catalog::load(manifest)?);
    let suite_dir = manifest.parent().context("declared suite directory")?;
    let common = assets::arceos_test_root(root).join("common");
    let mut entries = Vec::new();
    for id in &suite.run_order {
        let batch = &suite.batches[id];
        if batch.arch != arch {
            continue;
        }
        let mut inputs = vec![
            manifest.to_path_buf(),
            dir.join("Cargo.toml"),
            dir.join("src"),
            dir.join("build.rs"),
            common.join("build-support"),
        ];
        if dir == assets::qemu_test_group_dir(root, "cpu") {
            inputs.push(common.join("cpu"));
        }
        let case = Case {
            batch: format!("{group}/{id}"),
            build: Some(suite_dir.join(&batch.build_config)),
            run: Some(suite_dir.join(&batch.qemu_config)),
            inputs,
            members: batch.tests.iter().map(|test| test.id.clone()).collect(),
            ..Case::default()
        };
        let launch = Arc::new(Launch::Declared {
            manifest: manifest.to_path_buf(),
            group: group.to_owned(),
            id: id.clone(),
            suite: Arc::clone(&suite),
        });
        entries.extend(member_entries(case, &launch, |member| {
            format!("{group}/{id}/{member}")
        }));
    }
    Ok(entries)
}

fn discover_directory(
    dir: &Path,
    group: &str,
    arch: &str,
    target: &str,
) -> anyhow::Result<Vec<Entry<Selection>>> {
    let cases = discovery::discover_catalog_directory(dir, arch, target, group)?;
    let mut counts = BTreeMap::new();
    for case in &cases {
        *counts.entry(case.case.name.clone()).or_insert(0) += 1;
    }
    Ok(cases
        .into_iter()
        .map(|case| {
            let name = if case.case.case_dir == dir && case.case.name == group {
                group.to_owned()
            } else if counts[&case.case.name] == 1 {
                format!("{group}/{}", case.case.name)
            } else {
                format!("{group}/{}", case.case.display_name)
            };
            let row = qemu_case(&case, name, vec![case.case.case_dir.clone()]);
            let launch = Arc::new(Launch::Qemu {
                group: group.to_owned(),
                case: Box::new(case),
                profile: None,
                affinity: Vec::new(),
            });
            entry(row, String::new(), &launch)
        })
        .collect())
}

fn qemu_case(case: &ArceosQemuCase, id: String, inputs: Vec<PathBuf>) -> Case {
    Case {
        batch: id.clone(),
        id,
        build: Some(case.build_config_path.clone()),
        run: Some(case.case.qemu_config_path.clone()),
        inputs,
        ..Case::default()
    }
}

fn resolve_target(arch: &str) -> anyhow::Result<(String, String)> {
    crate::context::resolve_arceos_arch_and_target(Some(arch.to_owned()), None)
}
