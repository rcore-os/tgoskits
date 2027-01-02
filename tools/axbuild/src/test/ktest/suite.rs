//! Opt-in QEMU coverage for the OS test suite, independent of manual ktest selection.
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, ensure};
use cargo_metadata::{Metadata, Package};
use ostool::run::qemu::QemuConfig;
use serde::Deserialize;

use super::{
    AXTEST_FEATURE, ArgsKtestQemu, DiscoveredKtestPackage, KtestRuntime, QemuUnit, axtest_metadata,
    discover_ktest_package,
    plan::{QemuPlanSelector, arch_for_target, build_qemu_plan},
    runtime_name, workspace_axtest_dir,
};
use crate::test::suite::{
    Case, Entry, Target,
    companion::{validate_features, validate_label},
};

/// An empty table opts in to the normal ktest configuration for every
/// declared bare-metal target. Per-architecture entries only override it.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(transparent)]
pub(super) struct QemuSuite(BTreeMap<String, QemuOverrides>);

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct QemuOverrides {
    build: Option<PathBuf>,
    run: Option<PathBuf>,
    #[serde(default)]
    variants: Vec<QemuVariant>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct QemuVariant {
    name: String,
    features: Vec<String>,
}

pub(crate) fn discover(
    root: &Path,
    metadata: &Metadata,
    include: impl Fn(&Target) -> bool,
) -> anyhow::Result<Vec<(Target, Entry<QemuUnit>)>> {
    let mut entries = Vec::new();
    for package in metadata.workspace_packages() {
        // Other axtest targets remain available via the explicit ktest CLI.
        if package
            .metadata
            .get("axtest")
            .and_then(|table| table.get("suite"))
            .is_none()
        {
            continue;
        }
        discover_package(root, metadata, package, &include, &mut entries)
            .with_context(|| format!("invalid axtest suite in {}", package.manifest_path))?;
    }
    Ok(entries)
}

fn discover_package(
    root: &Path,
    metadata: &Metadata,
    package: &Package,
    include: &impl Fn(&Target) -> bool,
    entries: &mut Vec<(Target, Entry<QemuUnit>)>,
) -> anyhow::Result<()> {
    let axtest = axtest_metadata(&package.name, &package.metadata)?;
    let suite = axtest.suite.as_ref().context("expected a suite table")?;
    let arches = axtest.suite_arches()?;
    let discovered = discover_ktest_package(package, workspace_axtest_dir(metadata)?, &axtest)?;
    axtest.validate_target_flags(&discovered)?;
    for (arch, overrides) in &suite.0 {
        ensure!(
            arches.contains(arch.as_str()),
            "undeclared suite architecture `{arch}`"
        );
        overrides.validate(metadata, package)?;
    }
    // Expand the same harness=false tests the explicit --package invocation
    // would run. Validate the opt-in even if the requested OS/arch filters it out.
    let plan = build_qemu_plan(
        std::slice::from_ref(&discovered),
        &QemuPlanSelector {
            packages: vec![discovered.name.clone()],
            ..Default::default()
        },
    )?;
    ensure!(!plan.is_empty(), "suite matches no QEMU axtest targets");
    for unit in plan {
        let target = Target {
            os: runtime_name(unit.runtime).into(),
            env: "qemu".into(),
            name: unit.arch.clone(),
        };
        if !include(&target) {
            continue;
        }
        let defaults = QemuOverrides::default();
        let overrides = suite.0.get(&unit.arch).unwrap_or(&defaults);
        let args = ArgsKtestQemu {
            config: resolve_override(root, overrides.build.as_deref())?,
            qemu_config: resolve_override(root, overrides.run.as_deref())?,
            ..Default::default()
        };
        let qemu = QemuUnit::resolve(root, args, &discovered, unit)?;
        qemu.validate_suite_input(root, metadata, package)?;
        let case = qemu_case(&qemu, &discovered);
        let variants = overrides
            .variants
            .iter()
            .map(|variant| {
                let mut variant_case = case.clone();
                variant_case.variant.clone_from(&variant.name);
                variant_case.batch = format!("{}/{}", case.id, variant.name);
                Entry {
                    case: variant_case,
                    payload: qemu.with_suite_features(&variant.features),
                }
            })
            .collect::<Vec<_>>();
        entries.push((
            target.clone(),
            Entry {
                case,
                payload: qemu,
            },
        ));
        entries.extend(variants.into_iter().map(|entry| (target.clone(), entry)));
    }
    Ok(())
}

fn resolve_override(root: &Path, path: Option<&Path>) -> anyhow::Result<Option<PathBuf>> {
    let Some(path) = path else { return Ok(None) };
    ensure!(
        path.components().next().is_some()
            && path
                .components()
                .all(|part| matches!(part, Component::Normal(_))),
        "suite configuration path must be workspace-relative: {}",
        path.display()
    );
    let resolved = root
        .join(path)
        .canonicalize()
        .with_context(|| format!("missing suite configuration {}", path.display()))?;
    ensure!(
        resolved.starts_with(root) && resolved.is_file(),
        "suite configuration must be a file inside the workspace: {}",
        path.display()
    );
    Ok(Some(resolved))
}

fn qemu_case(qemu: &QemuUnit, package: &DiscoveredKtestPackage) -> Case {
    let id = format!("ktest/{}/{}", qemu.unit.package, qemu.unit.test);
    let mut inputs = vec![package.manifest_path.clone()];
    if let Some(directory) = qemu.qemu_config.parent() {
        inputs.extend(
            ["guest-builds.toml", "prepare.toml", "host-initramfs.toml"]
                .into_iter()
                .map(|name| directory.join(name))
                .filter(|path| path.is_file()),
        );
    }
    Case {
        batch: format!("{id}/default"),
        id,
        variant: "default".into(),
        build: Some(
            qemu.build
                .config_path()
                .unwrap_or(&package.manifest_path)
                .to_path_buf(),
        ),
        run: Some(qemu.qemu_config.clone()),
        adapter_verdict: true,
        inputs,
        ..Case::default()
    }
}

impl super::AxtestMetadata {
    fn suite_arches(&self) -> anyhow::Result<BTreeSet<&str>> {
        ensure!(
            self.runtime
                .is_some_and(|runtime| runtime != KtestRuntime::Board),
            "suite requires an explicit OS runtime compatible with QEMU"
        );
        ensure!(
            self.declared_triples,
            "suite requires explicit target_triples"
        );
        let mut arches = BTreeSet::new();
        for triple in self.test_targets.iter().flatten() {
            let arch = arch_for_target(triple)?;
            ensure!(arches.insert(arch), "duplicate suite architecture `{arch}`");
        }
        ensure!(
            !arches.is_empty(),
            "target_triples selects no architectures"
        );
        Ok(arches)
    }

    fn validate_target_flags(&self, package: &DiscoveredKtestPackage) -> anyhow::Result<()> {
        for name in self.board_only.keys() {
            ensure!(
                package
                    .targets
                    .iter()
                    .any(|target| target.name == *name && super::is_harness_false_test(target)),
                "axtest flags refer to missing harness=false test `{name}`"
            );
        }
        Ok(())
    }
}

impl QemuOverrides {
    fn validate(&self, metadata: &Metadata, package: &Package) -> anyhow::Result<()> {
        let mut names = BTreeSet::new();
        let mut configurations = BTreeSet::new();
        for variant in &self.variants {
            validate_label(&variant.name)?;
            ensure!(
                variant.name != "default" && names.insert(&variant.name),
                "reserved or duplicate suite variant `{}`",
                variant.name
            );
            ensure!(
                !variant.features.is_empty(),
                "suite variant `{}` adds no features",
                variant.name
            );
            validate_features(
                metadata,
                package,
                variant.features.iter().map(String::as_str),
            )?;
            let features = variant.features.iter().collect::<BTreeSet<_>>();
            ensure!(
                configurations.insert(features),
                "suite variant `{}` duplicates another feature combination",
                variant.name
            );
        }
        Ok(())
    }
}

impl QemuUnit {
    fn validate_suite_input(
        &self,
        root: &Path,
        metadata: &Metadata,
        package: &Package,
    ) -> anyhow::Result<()> {
        self.build.validate_suite_source(root, &self.unit)?;
        ensure!(
            self.qemu_config.starts_with(root),
            "run configuration escapes the workspace: {}",
            self.qemu_config.display()
        );
        let raw = std::fs::read_to_string(&self.qemu_config)
            .with_context(|| format!("reading {}", self.qemu_config.display()))?;
        // Ostool expands Cargo variables only at execution; validate its wire
        // format now without creating an invocation or resolving run assets.
        let _: QemuConfig = toml::from_str(&raw)
            .with_context(|| format!("invalid QEMU config {}", self.qemu_config.display()))?;
        validate_features(
            metadata,
            package,
            self.build
                .suite_features()
                .iter()
                .chain(&self.target.required_features)
                .map(String::as_str)
                .chain([AXTEST_FEATURE])
                .chain((self.unit.runtime == KtestRuntime::Arceos).then_some("ax-std/arceos")),
        )
    }

    fn with_suite_features(&self, features: &[String]) -> Self {
        Self {
            args: ArgsKtestQemu {
                features: features.to_vec(),
                ..self.args.clone()
            },
            ..self.clone()
        }
    }
}
