//! Audit product inputs independently of any runner configuration.
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use walkdir::WalkDir;

use super::{Jobs, Plan, Target, companion, discover_normal, policy, valid_name, validate_systems};
use crate::test::std::check_std_catalog;

/// A selectable record, including manual cases and variants that cannot run on this host.
#[derive(Debug, Eq, PartialEq, serde::Serialize)]
pub struct SuiteRecord {
    pub os: String,
    pub env: String,
    pub target: String,
    pub tier: String,
    pub resource: String,
    pub id: String,
    pub variant: String,
    pub requires: BTreeSet<String>,
}

/// Validate host and registered system test inputs and return the complete product catalog.
///
/// This does not select cases, evaluate CI ownership, or start any test.
pub fn check_test_catalog(root: &Path, systems: &[&str]) -> Result<Vec<SuiteRecord>> {
    validate_systems(systems)?;
    let root = root
        .canonicalize()
        .with_context(|| format!("resolving workspace {}", root.display()))?;
    check_std_catalog(&root)?;
    check_system_catalog(&root, systems)
}

pub(super) fn check_system_catalog(root: &Path, systems: &[&str]) -> Result<Vec<SuiteRecord>> {
    let mut targets = BTreeSet::new();
    let mut sources = scan_sources(root, systems, &mut targets)?;
    let mut companions = if systems.is_empty() {
        Default::default()
    } else {
        companion::discover_catalog(root, systems)?
    };
    targets.extend(companions.keys().cloned());
    for &os in systems {
        ensure!(
            targets.iter().any(|target| target.os == os),
            "no system test targets for {os}"
        );
    }
    let mut records = Vec::new();
    let mut coverage = BTreeMap::<PathBuf, policy::Coverage>::new();
    for target in &targets {
        let mut jobs = discover_normal(root, target)?;
        if let Some(entries) = companions.remove(target) {
            jobs.push(Jobs::Companion(entries));
        }
        let plan = Plan::new(root, target, &jobs)?;
        for row in plan.records {
            let case = row.case;
            for input in case.run.iter().chain(case.build.iter()).chain(&case.inputs) {
                sources.remove(input);
                if input.file_name().is_some_and(|name| name == policy::FILE) {
                    coverage
                        .entry(root.join(input))
                        .or_default()
                        .observe(target, &case);
                }
            }
            records.push(SuiteRecord {
                os: target.os.clone(),
                env: target.env.clone(),
                target: target.name.clone(),
                tier: row.policy.tier,
                resource: row.policy.resource,
                id: case.id,
                variant: case.variant,
                requires: row.policy.requires,
            });
        }
    }
    ensure!(
        sources.is_empty(),
        "unclaimed system test inputs: {sources:?}"
    );
    for (source, uses) in coverage {
        uses.check(&source)?;
    }
    Ok(records)
}

/// This is an audit of input ownership, not a second case catalog. Only the
/// adapters know IDs, declared members, boot groups and package bindings.
fn scan_sources(
    root: &Path,
    systems: &[&str],
    targets: &mut BTreeSet<Target>,
) -> Result<BTreeSet<PathBuf>> {
    let mut sources = BTreeSet::new();
    for &os in systems {
        for env in ["qemu", "board"] {
            let dir = root.join("tests/system").join(os).join(env);
            if !dir.try_exists()? {
                continue;
            }
            for entry in WalkDir::new(&dir) {
                let entry = entry?;
                if !entry.file_type().is_file() {
                    continue;
                }
                let path = entry.path();
                // AxVisor reserves this directory for preset fragments, not
                // independently bootable cases (no enclosing build wrapper).
                if os == "axvisor" && env == "qemu" && path.starts_with(dir.join("profiles")) {
                    continue;
                }
                let file = entry.file_name().to_string_lossy();
                let Some(stem) = file.strip_suffix(".toml") else {
                    continue;
                };
                if file == policy::FILE {
                    sources.insert(path.strip_prefix(root)?.to_owned());
                    continue;
                }
                let Some(name) = stem.strip_prefix(&format!("{env}-")) else {
                    continue;
                };
                let name = if env == "qemu" {
                    name.split_once('-').map_or(name, |(arch, _)| arch)
                } else {
                    name
                };
                ensure!(valid_name(name), "{}: invalid {env} target", path.display());
                targets.insert(Target {
                    os: os.into(),
                    env: env.into(),
                    name: name.into(),
                });
                if !path
                    .ancestors()
                    .take_while(|p| *p != dir)
                    .any(|p| p.join("suite.toml").is_file())
                {
                    sources.insert(path.strip_prefix(root)?.to_owned());
                }
            }
        }
    }
    Ok(sources)
}
