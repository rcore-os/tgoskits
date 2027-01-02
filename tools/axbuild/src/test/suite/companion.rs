//! Package-owned suites that run alongside the system test cases.
use std::{collections::BTreeMap, path::Path};

use anyhow::{Context, bail, ensure};
use cargo_metadata::{Metadata, Package};

use super::{Entry, Target};
use crate::{
    context::{AppContext, workspace_metadata_root_manifest},
    test::{cross, ktest},
};

#[derive(Debug)]
pub(crate) enum Payload {
    Ktest(Box<ktest::QemuUnit>),
    Cross(cross::CrossTestArgs),
}

/// Read Cargo's workspace-only metadata once, without resolving dependencies
/// (which can download crates or update the lockfile).
pub(crate) fn discover(root: &Path, target: &Target) -> anyhow::Result<Vec<Entry<Payload>>> {
    if target.env != "qemu" {
        return Ok(Vec::new());
    }
    let root = root
        .canonicalize()
        .with_context(|| format!("resolving suite root {}", root.display()))?;
    let metadata = workspace_metadata_root_manifest(&root.join("Cargo.toml"))?;
    Ok(discover_entries(&root, &metadata, |entry| entry == target)?
        .into_iter()
        .map(|(_, entry)| entry)
        .collect())
}

pub(super) fn discover_catalog(
    root: &Path,
    systems: &[&str],
) -> anyhow::Result<BTreeMap<Target, Vec<Entry<Payload>>>> {
    let metadata = workspace_metadata_root_manifest(&root.join("Cargo.toml"))?;
    let mut catalog: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for (target, entry) in discover_entries(root, &metadata, |entry| {
        systems.contains(&entry.os.as_str())
    })? {
        catalog.entry(target).or_default().push(entry);
    }
    Ok(catalog)
}

/// Run the caller's selected launches in order and collect independent failures.
pub(crate) async fn run(
    root: &Path,
    target: &Target,
    selected: Vec<Entry<Payload>>,
) -> anyhow::Result<()> {
    let mut app = None;
    let mut failures = Vec::new();
    for Entry { case, payload } in selected {
        if case.skip.is_some() {
            continue;
        }
        println!("[suite] {} ({})", case.id, case.variant);
        if let Err(error) = run_batch(root, &mut app, payload).await {
            failures.push(format!("{} ({}): {error:#}", case.id, case.variant));
        }
    }
    if failures.is_empty() {
        return Ok(());
    }
    bail!(
        "{}/{}: {} companion batch(es) failed:\n  {}",
        target.os,
        target.name,
        failures.len(),
        failures.join("\n  ")
    )
}

fn discover_entries(
    root: &Path,
    metadata: &Metadata,
    include: impl Fn(&Target) -> bool,
) -> anyhow::Result<Vec<(Target, Entry<Payload>)>> {
    let ktests = ktest::suite::discover(root, metadata, &include)?;
    let cross_tests = cross::discover(metadata, include)?;
    Ok(ktests
        .into_iter()
        .map(|(target, Entry { case, payload })| {
            (
                target,
                Entry {
                    case,
                    payload: Payload::Ktest(Box::new(payload)),
                },
            )
        })
        .chain(
            cross_tests
                .into_iter()
                .map(|(target, Entry { case, payload })| {
                    (
                        target,
                        Entry {
                            case,
                            payload: Payload::Cross(payload),
                        },
                    )
                }),
        )
        .collect())
}

async fn run_batch(
    root: &Path,
    app: &mut Option<anyhow::Result<AppContext>>,
    payload: Payload,
) -> anyhow::Result<()> {
    match payload {
        Payload::Ktest(qemu) => {
            match app.get_or_insert_with(|| AppContext::from_workspace_root(root, None)) {
                Ok(app) => qemu.run(app).await,
                Err(error) => bail!("cannot initialize ktest runtime: {error:#}"),
            }
        }
        Payload::Cross(args) => cross::run_in(root, args),
    }
}

pub(in crate::test) fn validate_features<'a>(
    metadata: &Metadata,
    package: &Package,
    features: impl IntoIterator<Item = &'a str>,
) -> anyhow::Result<()> {
    for feature in features {
        crate::build::validate_feature(feature)?;
        ensure!(
            package_has_feature(metadata, package, feature),
            "package `{}` has no verifiable feature `{feature}`",
            package.name
        );
    }
    Ok(())
}

pub(in crate::test) fn validate_label(label: &str) -> anyhow::Result<()> {
    ensure!(
        !label.is_empty()
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')),
        "invalid suite identifier component `{label}`"
    );
    Ok(())
}

fn package_has_feature(metadata: &Metadata, package: &Package, feature: &str) -> bool {
    let Some((prefix, feature)) = feature.split_once('/') else {
        return package.features.contains_key(feature);
    };
    if prefix == package.name.as_str() {
        return package.features.contains_key(feature);
    }
    let weak = prefix.ends_with('?');
    let dependency_name = prefix.strip_suffix('?').unwrap_or(prefix);
    package.dependencies.iter().any(|dep| {
        dep.rename.as_deref().unwrap_or(&dep.name) == dependency_name
            && (!weak || dep.optional)
            && dep.path.as_ref().is_some_and(|path| {
                metadata.packages.iter().any(|dependency| {
                    dependency.manifest_path.parent() == Some(path)
                        && dependency.features.contains_key(feature)
                })
            })
    })
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use super::{Payload, Target, discover};

    #[test]
    fn package_opt_in_discovers_typed_launches_and_rejects_invalid_inputs() {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path();
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nresolver = \"3\"\nmembers = [\"axtest\", \"kernel\", \"manual\"]\n",
        )
        .unwrap();
        write_package(root, "axtest", "");
        let kernel = r#"
[dev-dependencies]
axtest = { path = "../axtest" }
[features]
axtest = []
extra = []
[[test]]
name = "kernel-tests"
harness = false
[package.metadata.axtest]
runtime = "axvisor"
target_triples = ["aarch64-unknown-none-softfloat"]
"#;
        write_package(root, "manual", kernel);
        let registrations = r#"
[package.metadata.axtest.suite.aarch64]
build = "kernel/build.toml"
run = "kernel/run.toml"
[[package.metadata.axtest.suite.aarch64.variants]]
name = "extra"
features = ["extra"]
[[package.metadata.cross-test]]
os = "axvisor"
arches = ["aarch64"]
features = ["extra"]
no_default_features = true
lib = true
name_filter = "selected"
"#;
        write_package(root, "kernel", &format!("{kernel}{registrations}"));
        fs::write(
            root.join("kernel/build.toml"),
            "target = \"aarch64-unknown-none-softfloat\"\n",
        )
        .unwrap();
        fs::write(
            root.join("kernel/run.toml"),
            "args = []\nuefi = false\nfail_regex = []\n",
        )
        .unwrap();

        let mut target = Target {
            env: "qemu".into(),
            os: "axvisor".into(),
            name: "aarch64".into(),
        };
        let entries = discover(root, &target).unwrap();
        let launches = entries
            .iter()
            .map(|entry| (entry.case.id.as_str(), entry.case.variant.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            launches,
            [
                ("ktest/kernel/kernel-tests", "default"),
                ("ktest/kernel/kernel-tests", "extra"),
                ("cross-test/kernel/selected", "default"),
            ]
        );
        assert_ne!(entries[0].case.batch, entries[1].case.batch);
        assert_eq!(
            entries[0].case.run,
            Some(root.join("kernel/run.toml").canonicalize().unwrap())
        );
        let Payload::Cross(args) = &entries[2].payload else {
            panic!("cross-test must retain typed args");
        };
        assert_eq!(args.name_filter.as_deref(), Some("selected"));
        assert!(args.lib && args.no_default_features);
        // No files under tests/system describe this target. The complete
        // catalog must still include its package-owned inputs and variants.
        let records = super::super::catalog::check_system_catalog(
            &root.canonicalize().unwrap(),
            &["axvisor"],
        )
        .unwrap();
        assert_eq!(
            records
                .iter()
                .map(|row| (row.id.as_str(), row.variant.as_str()))
                .collect::<Vec<_>>(),
            launches
        );
        assert!(!root.join("Cargo.lock").exists());
        assert!(!root.join("target").exists());

        target.env = "board".into();
        assert!(discover(root, &target).unwrap().is_empty());
        target.env = "qemu".into();

        for (broken, expected) in [
            (
                registrations.replace("features = [\"extra\"]", "features = [\"typo\"]"),
                "no verifiable feature",
            ),
            (
                registrations.replace("\"kernel/run.toml\"", "\"../run.toml\""),
                "must be workspace-relative",
            ),
            (
                registrations.replace("\"kernel/run.toml\"", "\"kernel/missing.toml\""),
                "missing suite configuration",
            ),
        ] {
            write_package(root, "kernel", &format!("{kernel}{broken}"));
            let error = discover(root, &target)
                .err()
                .expect("invalid input should fail");
            assert!(format!("{error:#}").contains(expected), "{error:#}");
        }
    }

    fn write_package(root: &Path, name: &str, extra: &str) {
        let directory = root.join(name);
        fs::create_dir_all(directory.join("src")).unwrap();
        fs::create_dir_all(directory.join("tests")).unwrap();
        fs::write(directory.join("src/lib.rs"), "").unwrap();
        fs::write(directory.join("tests/kernel-tests.rs"), "fn main() {}\n").unwrap();
        fs::write(
            directory.join("Cargo.toml"),
            format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n{extra}"
            ),
        )
        .unwrap();
    }
}
