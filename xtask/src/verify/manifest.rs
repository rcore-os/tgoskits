//! Cargo metadata declarations and selection for local Verus verification.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, bail};
use serde::Deserialize;
use serde_json::Value;

/// The reviewed package set required by the repository verification gate.
pub const REQUIRED_PACKAGES: &[&str] = &["ax-memory-addr", "ax-memory-set", "rsext4"];
pub const VERUS_VERSION: &str = "0.2026.12.20.7c69201";
pub const VERUS_COMMIT: &str = "7c69201dc9760da87be2306d74fc2f281a4fbf50";
pub const VERUS_TOOLCHAIN: &str = "1.100.1";
pub const Z3_VERSION: &str = "4.16.0";
pub const VSTD_VERSION: &str = "0.0.0-2026-12-20-0236";
pub const CRATES_IO: &str = "registry+https://github.com/rust-lang/crates.io-index";
pub const TARGET: &str = "x86_64-unknown-linux-gnu";

#[derive(Debug, Deserialize)]
struct RawMetadata {
    workspace_root: PathBuf,
    workspace_members: Vec<String>,
    packages: Vec<RawPackage>,
    #[serde(default)]
    resolve: Option<RawResolve>,
}

#[derive(Debug, Deserialize)]
struct RawPackage {
    id: String,
    name: String,
    version: String,
    manifest_path: PathBuf,
    targets: Vec<RawTarget>,
    #[serde(default)]
    metadata: Value,
    #[serde(default)]
    features: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    dependencies: Vec<RawDependency>,
}

#[derive(Debug, Deserialize)]
struct RawDependency {
    name: String,
    rename: Option<String>,
    req: String,
    #[serde(default)]
    optional: bool,
    kind: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawTarget {
    name: String,
    kind: Vec<String>,
    src_path: PathBuf,
}

#[derive(Debug, Deserialize)]
struct RawResolve {
    #[serde(default)]
    nodes: Vec<RawNode>,
}

#[derive(Debug, Deserialize)]
struct RawNode {
    id: String,
    #[serde(default)]
    deps: Vec<RawDep>,
}

#[derive(Debug, Deserialize)]
struct RawDep {
    pkg: String,
    #[serde(default)]
    dep_kinds: Vec<RawDepKind>,
}

#[derive(Debug, Deserialize)]
struct RawDepKind {
    kind: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct VerusMetadata {
    verify: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct VerificationMetadata {
    features: Vec<String>,
    properties: Vec<PropertyMetadata>,
    #[serde(default)]
    exclusions: Vec<String>,
    #[serde(default)]
    external_trait_specifications: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct PropertyMetadata {
    id: String,
    production: Vec<String>,
    proofs: Vec<String>,
    note: String,
    #[serde(default)]
    witnesses: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct PropertySpec {
    pub id: String,
    pub production: Vec<String>,
    pub proofs: Vec<String>,
    pub note: String,
    pub witnesses: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct VerifiedPackage {
    pub name: String,
    pub version: String,
    pub crate_name: String,
    pub manifest_dir: PathBuf,
    pub features: Vec<String>,
    pub properties: Vec<PropertySpec>,
    pub exclusions: Vec<String>,
    pub external_trait_specifications: Vec<String>,
    pub dependencies: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct PackageInfo {
    pub name: String,
    pub root: String,
}

#[derive(Debug)]
pub struct Workspace {
    pub root: PathBuf,
    pub packages: BTreeMap<String, VerifiedPackage>,
    pub package_info: Vec<PackageInfo>,
    pub reverse_dependencies: BTreeMap<String, BTreeSet<String>>,
    pub verus_capable: BTreeSet<String>,
}

#[derive(Debug, Clone)]
pub struct PlanItem {
    pub package: VerifiedPackage,
    pub is_root: bool,
    pub dependencies: Vec<String>,
}

fn validate_names(names: &[String], label: &str, crate_name: &str) -> anyhow::Result<()> {
    if names.is_empty() {
        bail!("{label} must not be empty");
    }
    let mut seen = BTreeSet::new();
    for name in names {
        if name.trim().is_empty() {
            bail!("{label} contains an empty symbol");
        }
        if !name.starts_with(&format!("{crate_name}::")) {
            bail!("{label} symbol `{name}` is not in `{crate_name}`");
        }
        if !seen.insert(name.as_str()) {
            bail!("{label} contains duplicate symbol `{name}`");
        }
    }
    Ok(())
}

fn validate_exclusions(
    exclusions: &[String],
    crate_name: &str,
    used: &BTreeSet<String>,
) -> anyhow::Result<()> {
    let mut seen = BTreeSet::new();
    for target in exclusions {
        if !target.starts_with(&format!("{crate_name}::"))
            || target.split("::").any(|part| part.is_empty())
        {
            bail!("exclusion `{target}` is not a qualified function in `{crate_name}`");
        }
        if !seen.insert(target.as_str()) {
            bail!("duplicate exclusion `{target}`");
        }
        if used.contains(target) {
            bail!("exclusion `{target}` conflicts with a required production or proof symbol");
        }
    }
    Ok(())
}

fn validate_registered_dependencies(
    packages: &BTreeMap<String, VerifiedPackage>,
    raw_features: &BTreeMap<String, BTreeMap<String, Vec<String>>>,
    verus_capable: &BTreeSet<String>,
) -> anyhow::Result<()> {
    for (name, package) in packages {
        let verus_features = raw_features
            .get(name)
            .and_then(|features| features.get("verus"))
            .cloned()
            .unwrap_or_default();
        for dependency in &package.dependencies {
            if packages.contains_key(dependency) {
                continue;
            }
            let enables_dependency = verus_features
                .iter()
                .any(|feature| feature == &format!("{dependency}/verus"));
            if verus_capable.contains(dependency)
                || enables_dependency
                || REQUIRED_PACKAGES.contains(&dependency.as_str())
            {
                bail!(
                    "package `{name}` depends on unregistered Verus verification package \
                     `{dependency}`"
                );
            }
        }
    }
    Ok(())
}

fn parse_registered_package(raw: &RawPackage) -> anyhow::Result<Option<VerifiedPackage>> {
    let verus = raw.metadata.get("verus");
    let verification = raw
        .metadata
        .get("tgoskits")
        .and_then(|value| value.get("verification"));
    let verus_config = match verus {
        None => None,
        Some(value) => Some(
            serde_json::from_value::<VerusMetadata>(value.clone())
                .with_context(|| format!("invalid [package.metadata.verus] in `{}`", raw.name))?,
        ),
    };
    if verification.is_none() {
        if verus_config.is_some_and(|config| config.verify) {
            bail!(
                "package `{}` declares [package.metadata.verus] verify = true without \
                 [package.metadata.tgoskits.verification]",
                raw.name
            );
        }
        return Ok(None);
    }
    if !verus_config.as_ref().is_some_and(|config| config.verify) {
        bail!(
            "package `{}` has [package.metadata.tgoskits.verification] without \
             [package.metadata.verus] verify = true",
            raw.name
        );
    }
    let config: VerificationMetadata = serde_json::from_value(verification.unwrap().clone())
        .with_context(|| {
            format!(
                "invalid [package.metadata.tgoskits.verification] in `{}`",
                raw.name
            )
        })?;
    if config.features.is_empty() || !config.features.iter().any(|feature| feature == "verus") {
        bail!(
            "package `{}`: verification.features must enable `verus`",
            raw.name
        );
    }
    for feature in &config.features {
        if !raw.features.contains_key(feature) {
            bail!(
                "package `{}`: unknown verification feature `{feature}`",
                raw.name
            );
        }
    }
    if config.properties.is_empty() {
        bail!(
            "package `{}`: verification.properties must not be empty",
            raw.name
        );
    }
    let vstd_dependencies = raw
        .dependencies
        .iter()
        .filter(|dependency| {
            dependency.rename.as_deref().unwrap_or(&dependency.name) == "vstd"
                && dependency.kind.is_none()
        })
        .collect::<Vec<_>>();
    if vstd_dependencies.len() != 1
        || !vstd_dependencies[0].optional
        || vstd_dependencies[0].req != format!("={VSTD_VERSION}")
    {
        bail!(
            "package `{}`: expected optional direct vstd dependency pinned to ={VSTD_VERSION}",
            raw.name
        );
    }
    let verus_feature = raw
        .features
        .get("verus")
        .with_context(|| format!("package `{}` lacks verus feature", raw.name))?;
    if !verus_feature.iter().any(|feature| feature == "dep:vstd")
        && !raw
            .features
            .get("vstd")
            .is_some_and(|features| features.iter().any(|feature| feature == "dep:vstd"))
    {
        bail!(
            "package `{}`: verus feature must enable optional vstd dependency",
            raw.name
        );
    }

    let manifest_dir = raw
        .manifest_path
        .parent()
        .context("package manifest path has no parent")?
        .to_path_buf();
    let manifest_canonical = manifest_dir
        .canonicalize()
        .with_context(|| format!("cannot canonicalize manifest directory for `{}`", raw.name))?;
    let lib_targets: Vec<&RawTarget> = raw
        .targets
        .iter()
        .filter(|target| {
            target
                .kind
                .iter()
                .any(|kind| kind == "lib" || kind == "rlib")
        })
        .collect();
    if lib_targets.len() != 1 {
        bail!(
            "package `{}`: expected exactly one library target",
            raw.name
        );
    }
    let crate_name = lib_targets[0].name.clone();
    let src_path = lib_targets[0]
        .src_path
        .canonicalize()
        .with_context(|| format!("cannot canonicalize source path for `{}`", raw.name))?;
    if !src_path.starts_with(manifest_canonical.join("src")) {
        bail!("package `{}`: library source is outside `src/`", raw.name);
    }

    let mut properties = Vec::with_capacity(config.properties.len());
    let mut ids = BTreeSet::new();
    let mut used = BTreeSet::new();
    for property in config.properties {
        if property.id.trim().is_empty() || property.note.trim().is_empty() {
            bail!(
                "package `{}`: property id and note must not be empty",
                raw.name
            );
        }
        if !ids.insert(property.id.clone()) {
            bail!(
                "package `{}`: duplicate property id `{}`",
                raw.name,
                property.id
            );
        }
        validate_names(
            &property.production,
            &format!("property `{}` production", property.id),
            &crate_name,
        )?;
        validate_names(
            &property.proofs,
            &format!("property `{}` proofs", property.id),
            &crate_name,
        )?;
        if !property.witnesses.is_empty() {
            validate_names(
                &property.witnesses,
                &format!("property `{}` witnesses", property.id),
                &crate_name,
            )?;
        }
        used.extend(property.production.iter().cloned());
        used.extend(property.proofs.iter().cloned());
        used.extend(property.witnesses.iter().cloned());
        properties.push(PropertySpec {
            id: property.id,
            production: property.production,
            proofs: property.proofs,
            note: property.note,
            witnesses: property.witnesses,
        });
    }
    validate_exclusions(&config.exclusions, &crate_name, &used)?;
    if !config.external_trait_specifications.is_empty() {
        validate_names(
            &config.external_trait_specifications,
            "external_trait_specifications",
            &crate_name,
        )?;
    }
    Ok(Some(VerifiedPackage {
        name: raw.name.clone(),
        version: raw.version.clone(),
        crate_name,
        manifest_dir: manifest_canonical,
        features: config.features,
        properties,
        exclusions: config.exclusions,
        external_trait_specifications: config.external_trait_specifications,
        dependencies: Vec::new(),
    }))
}

impl Workspace {
    pub fn load(root: &Path) -> anyhow::Result<Self> {
        let root = root
            .canonicalize()
            .with_context(|| format!("cannot canonicalize workspace root {}", root.display()))?;
        let output = Command::new("cargo")
            .args([
                "metadata",
                "--locked",
                "--format-version=1",
                "--filter-platform",
                TARGET,
            ])
            .current_dir(&root)
            .output()
            .context("failed to run cargo metadata")?;
        if !output.status.success() {
            bail!(
                "cargo metadata failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let raw: RawMetadata =
            serde_json::from_slice(&output.stdout).context("invalid cargo metadata JSON")?;
        let metadata_root = raw
            .workspace_root
            .canonicalize()
            .context("invalid cargo metadata workspace root")?;
        if metadata_root != root {
            bail!(
                "cargo metadata workspace root {} does not match workspace {}",
                metadata_root.display(),
                root.display()
            );
        }
        let members: BTreeSet<&str> = raw.workspace_members.iter().map(String::as_str).collect();
        let package_by_id: HashMap<String, &RawPackage> =
            raw.packages.iter().map(|p| (p.id.clone(), p)).collect();

        let mut packages = BTreeMap::new();
        let mut package_info = Vec::new();
        let mut raw_features = BTreeMap::new();
        let mut verus_capable = BTreeSet::new();
        let mut seen_package_names = BTreeSet::new();
        for raw_package in &raw.packages {
            if !members.contains(raw_package.id.as_str()) {
                continue;
            }
            let manifest_dir = raw_package
                .manifest_path
                .parent()
                .context("package manifest path has no parent")?
                .canonicalize()
                .with_context(|| format!("cannot canonicalize package `{}`", raw_package.name))?;
            let relative = manifest_dir.strip_prefix(&root).with_context(|| {
                format!("package `{}` is outside the workspace", raw_package.name)
            })?;
            if !seen_package_names.insert(raw_package.name.clone()) {
                bail!("duplicate workspace package name `{}`", raw_package.name);
            }
            package_info.push(PackageInfo {
                name: raw_package.name.clone(),
                root: relative.to_string_lossy().replace('\\', "/"),
            });
            raw_features.insert(raw_package.name.clone(), raw_package.features.clone());
            let declares_verus = raw_package.features.contains_key("verus")
                || raw_package
                    .metadata
                    .get("verus")
                    .and_then(|value| value.get("verify"))
                    .and_then(Value::as_bool)
                    == Some(true);
            if declares_verus {
                verus_capable.insert(raw_package.name.clone());
            }
            if let Some(package) = parse_registered_package(raw_package)? {
                packages.insert(package.name.clone(), package);
            }
        }
        if packages.is_empty() {
            bail!("no packages declare reviewed Verus verification metadata");
        }

        let mut dependencies: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut reverse_dependencies: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        if let Some(resolve) = &raw.resolve {
            for node in &resolve.nodes {
                let Some(source) = package_by_id.get(&node.id) else {
                    continue;
                };
                let mut deps = Vec::new();
                for dep in &node.deps {
                    if !dep
                        .dep_kinds
                        .iter()
                        .any(|kind| kind.kind.is_none() || kind.kind.as_deref() == Some("build"))
                    {
                        continue;
                    }
                    if let Some(target) = package_by_id.get(&dep.pkg) {
                        deps.push(target.name.clone());
                        if members.contains(target.id.as_str()) {
                            reverse_dependencies
                                .entry(target.name.clone())
                                .or_default()
                                .insert(source.name.clone());
                        }
                    }
                }
                deps.sort();
                deps.dedup();
                if members.contains(source.id.as_str()) {
                    dependencies.insert(source.name.clone(), deps);
                }
            }
        }
        for package in packages.values_mut() {
            package.dependencies = dependencies.get(&package.name).cloned().unwrap_or_default();
        }
        validate_registered_dependencies(&packages, &raw_features, &verus_capable)?;
        for (name, package) in &packages {
            let features = raw_features
                .get(name)
                .with_context(|| format!("missing feature map for `{name}`"))?;
            let verus_features = features.get("verus").cloned().unwrap_or_default();
            if !verus_features.iter().any(|feature| feature == "dep:vstd")
                && !features
                    .get("vstd")
                    .is_some_and(|values| values.iter().any(|feature| feature == "dep:vstd"))
            {
                bail!("package `{name}`: verus feature does not enable vstd");
            }
            for dependency in &package.dependencies {
                if packages.contains_key(dependency)
                    && raw_features
                        .get(dependency)
                        .and_then(|features| features.get("verus"))
                        .is_some()
                    && !verus_features
                        .iter()
                        .any(|feature| feature == &format!("{dependency}/verus"))
                {
                    bail!("package `{name}`: verus feature must enable `{dependency}/verus`");
                }
            }
        }
        Ok(Self {
            root,
            packages,
            package_info,
            reverse_dependencies,
            verus_capable,
        })
    }

    fn all_registered(&self) -> Vec<String> {
        self.packages.keys().cloned().collect()
    }

    fn require_expected_set(&self) -> anyhow::Result<()> {
        for package in REQUIRED_PACKAGES {
            if !self.packages.contains_key(*package) {
                bail!("`--all` requires registered verification package `{package}`");
            }
        }
        Ok(())
    }

    fn package_for_path(&self, path: &str) -> Option<String> {
        self.package_info
            .iter()
            .filter(|package| {
                path == package.root
                    || path
                        .strip_prefix(&package.root)
                        .is_some_and(|rest| rest.starts_with('/'))
            })
            .max_by_key(|package| package.root.len())
            .map(|package| package.name.clone())
    }

    fn selected_since(&self, since: &str) -> anyhow::Result<(BTreeSet<String>, Option<String>)> {
        let mut rev = Command::new("git");
        rev.args(["rev-parse", "--verify"])
            .arg(format!("{since}^{{commit}}"));
        let output = rev
            .current_dir(&self.root)
            .output()
            .context("failed to run git rev-parse")?;
        if !output.status.success() {
            bail!(
                "cannot resolve verification diff base `{since}`: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let commit = String::from_utf8(output.stdout)
            .context("git rev-parse output is not UTF-8")?
            .trim()
            .to_string();
        let base = Command::new("git")
            .args(["merge-base", &commit, "HEAD"])
            .current_dir(&self.root)
            .output()
            .context("failed to run git merge-base")?;
        if !base.status.success() {
            bail!(
                "cannot find merge-base between `{since}` and HEAD: {}",
                String::from_utf8_lossy(&base.stderr).trim()
            );
        }
        let base = String::from_utf8(base.stdout)
            .context("git merge-base output is not UTF-8")?
            .trim()
            .to_string();
        let diff = Command::new("git")
            .args([
                "diff",
                "--name-only",
                "--no-renames",
                "-z",
                &format!("{base}...HEAD"),
                "--",
            ])
            .current_dir(&self.root)
            .output()
            .context("failed to run git diff")?;
        if !diff.status.success() {
            bail!(
                "git diff failed: {}",
                String::from_utf8_lossy(&diff.stderr).trim()
            );
        }
        let paths = diff
            .stdout
            .split(|byte| *byte == 0)
            .filter(|part| !part.is_empty())
            .map(|part| String::from_utf8_lossy(part).replace('\\', "/"))
            .collect::<Vec<_>>();
        let mut affected = BTreeSet::new();
        for path in paths {
            if is_global_verification_input(&path) {
                self.require_expected_set()?;
                return Ok((
                    self.all_registered().into_iter().collect(),
                    Some(format!("global verification input `{path}` changed")),
                ));
            }
            if let Some(package) = self.package_for_path(&path) {
                if !self.packages.contains_key(&package)
                    && (self.verus_capable.contains(&package)
                        || REQUIRED_PACKAGES.contains(&package.as_str()))
                {
                    bail!(
                        "affected verification package `{package}` lacks verification metadata \
                         (`{path}`)"
                    );
                }
                affected.insert(package);
            }
        }
        let mut closure = affected.clone();
        let mut stack: Vec<String> = affected.into_iter().collect();
        while let Some(package) = stack.pop() {
            if let Some(parents) = self.reverse_dependencies.get(&package) {
                for parent in parents {
                    if closure.insert(parent.clone()) {
                        stack.push(parent.clone());
                    }
                }
            }
        }
        let selected = closure
            .into_iter()
            .filter(|name| self.packages.contains_key(name))
            .collect::<BTreeSet<_>>();
        Ok((selected, None))
    }

    pub fn select(
        &self,
        requested: &[String],
        all: bool,
        since: Option<&str>,
    ) -> anyhow::Result<Vec<PlanItem>> {
        if requested.is_empty() && !all && since.is_none() {
            bail!("select verification packages with `--package`, `--all`, or `--since`");
        }
        if (!requested.is_empty() && all)
            || (all && since.is_some())
            || (!requested.is_empty() && since.is_some())
        {
            bail!("`--package`, `--all`, and `--since` are mutually exclusive");
        }
        let mut roots = BTreeSet::new();
        if !requested.is_empty() {
            for name in requested {
                if !self.packages.contains_key(name) {
                    bail!("unknown or unregistered verification package `{name}`");
                }
                if !roots.insert(name.clone()) {
                    bail!("duplicate verification package `{name}`");
                }
            }
        } else if all {
            self.require_expected_set()?;
            roots.extend(self.all_registered());
        } else if let Some(since) = since {
            let (selected, reason) = self.selected_since(since)?;
            if selected.is_empty() {
                println!("no registered verification packages affected by changes since `{since}`");
                return Ok(Vec::new());
            }
            if let Some(reason) = reason {
                println!("{reason}; selecting all registered verification packages");
            }
            roots.extend(selected);
        }
        let mut selected = roots.clone();
        let mut stack = roots.iter().cloned().collect::<Vec<_>>();
        while let Some(name) = stack.pop() {
            for dep in &self.packages[&name].dependencies {
                if self.packages.contains_key(dep) && selected.insert(dep.clone()) {
                    stack.push(dep.clone());
                }
            }
        }
        fn visit(
            name: &str,
            workspace: &Workspace,
            selected: &BTreeSet<String>,
            visiting: &mut BTreeSet<String>,
            done: &mut BTreeSet<String>,
            order: &mut Vec<String>,
        ) -> anyhow::Result<()> {
            if done.contains(name) {
                return Ok(());
            }
            if !visiting.insert(name.to_string()) {
                bail!("cycle in verification dependency graph at `{name}`");
            }
            for dep in &workspace.packages[name].dependencies {
                if selected.contains(dep) {
                    visit(dep, workspace, selected, visiting, done, order)?;
                }
            }
            visiting.remove(name);
            done.insert(name.to_string());
            order.push(name.to_string());
            Ok(())
        }
        let mut order = Vec::new();
        let mut visiting = BTreeSet::new();
        let mut done = BTreeSet::new();
        for name in &selected {
            visit(name, self, &selected, &mut visiting, &mut done, &mut order)?;
        }
        Ok(order
            .into_iter()
            .map(|name| PlanItem {
                dependencies: self.packages[&name]
                    .dependencies
                    .iter()
                    .filter(|dep| selected.contains(*dep))
                    .cloned()
                    .collect(),
                is_root: roots.contains(&name),
                package: self.packages[&name].clone(),
            })
            .collect())
    }
}

fn is_global_verification_input(path: &str) -> bool {
    ["Cargo.toml", "Cargo.lock", "rust-toolchain.toml"].contains(&path)
        || [
            ".cargo",
            "xtask",
            "scripts/test",
            "container/formal-verification",
        ]
        .iter()
        .any(|prefix| path == *prefix || path.starts_with(&format!("{prefix}/")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn global_inputs_include_verification_infrastructure() {
        assert!(is_global_verification_input("Cargo.lock"));
        assert!(is_global_verification_input("scripts/test/std_crates.csv"));
        assert!(is_global_verification_input("xtask/src/verify/mod.rs"));
        assert!(!is_global_verification_input("docs/README.md"));
        assert!(!is_global_verification_input("scripts/test_extra/file"));
    }

    #[test]
    fn declaration_rejects_unknown_fields() {
        let value = serde_json::json!({
            "features": ["verus"],
            "properties": [{
                "id": "p",
                "production": ["x::f"],
                "proofs": ["x::v"],
                "note": "p",
                "extra": true
            }]
        });
        assert!(serde_json::from_value::<VerificationMetadata>(value).is_err());
    }

    #[test]
    fn exclusion_conflicts_with_required_symbols() {
        let used = BTreeSet::from(["x::f".to_string()]);
        assert!(validate_exclusions(&["x::f".to_string()], "x", &used).is_err());
        assert!(validate_exclusions(&["other::f".to_string()], "x", &used).is_err());
        assert!(validate_exclusions(&["x::f".to_string()], "x", &BTreeSet::new()).is_ok());
    }

    fn package(name: &str, dependencies: &[&str]) -> VerifiedPackage {
        VerifiedPackage {
            name: name.to_string(),
            version: "0.1.0".to_string(),
            crate_name: name.replace('-', "_"),
            manifest_dir: PathBuf::from("/tmp").join(name),
            features: vec!["verus".to_string()],
            properties: vec![PropertySpec {
                id: "property".to_string(),
                production: vec![format!("{}::f", name.replace('-', "_"))],
                proofs: vec![format!("{}::proof", name.replace('-', "_"))],
                note: "property".to_string(),
                witnesses: Vec::new(),
            }],
            exclusions: Vec::new(),
            external_trait_specifications: Vec::new(),
            dependencies: dependencies
                .iter()
                .map(|value| (*value).to_string())
                .collect(),
        }
    }

    fn workspace(packages: Vec<VerifiedPackage>) -> Workspace {
        let mut map = BTreeMap::new();
        for package in packages {
            map.insert(package.name.clone(), package);
        }
        Workspace {
            root: PathBuf::from("/tmp"),
            packages: map,
            package_info: Vec::new(),
            reverse_dependencies: BTreeMap::new(),
            verus_capable: BTreeSet::new(),
        }
    }

    #[test]
    fn unregistered_verus_dependency_is_rejected() {
        let packages = BTreeMap::from([(
            "ax-memory-set".to_string(),
            package("ax-memory-set", &["ax-memory-addr"]),
        )]);
        let raw_features = BTreeMap::from([
            (
                "ax-memory-set".to_string(),
                BTreeMap::from([(
                    "verus".to_string(),
                    vec!["dep:vstd".to_string(), "ax-memory-addr/verus".to_string()],
                )]),
            ),
            (
                "ax-memory-addr".to_string(),
                BTreeMap::from([("verus".to_string(), vec!["dep:vstd".to_string()])]),
            ),
        ]);
        let verus_capable = BTreeSet::from(["ax-memory-addr".to_string()]);
        let error =
            validate_registered_dependencies(&packages, &raw_features, &verus_capable).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("unregistered Verus verification package"),
            "{error}"
        );

        let packages = BTreeMap::from([
            ("ax-memory-addr".to_string(), package("ax-memory-addr", &[])),
            (
                "ax-memory-set".to_string(),
                package("ax-memory-set", &["ax-memory-addr"]),
            ),
        ]);
        assert!(validate_registered_dependencies(&packages, &raw_features, &verus_capable).is_ok());
    }

    #[test]
    fn since_rejects_missing_metadata_and_global_missing_required() {
        let temp = tempfile::tempdir().unwrap();
        git(temp.path(), &["init", "-q"]);
        git(temp.path(), &["config", "user.name", "Verify Test"]);
        git(
            temp.path(),
            &["config", "user.email", "verify@example.invalid"],
        );
        commit_file(temp.path(), "README.md", "initial\n");

        let mut ws = workspace(vec![package("ax-memory-set", &["ax-memory-addr"])]);
        ws.root = temp.path().to_path_buf();
        ws.package_info = vec![PackageInfo {
            name: "ax-memory-addr".to_string(),
            root: "memory/memory_addr".to_string(),
        }];
        ws.verus_capable.insert("ax-memory-addr".to_string());
        commit_file(
            temp.path(),
            "memory/memory_addr/src/lib.rs",
            "pub fn f() {}\n",
        );
        let error = ws.selected_since("HEAD~1").unwrap_err().to_string();
        assert!(error.contains("lacks verification metadata"), "{error}");

        let mut ws = workspace(vec![
            package("ax-memory-addr", &[]),
            package("ax-memory-set", &["ax-memory-addr"]),
        ]);
        ws.root = temp.path().to_path_buf();
        commit_file(temp.path(), "Cargo.lock", "# lock\n");
        let error = ws.selected_since("HEAD~1").unwrap_err().to_string();
        assert!(error.contains("rsext4"), "{error}");
    }

    #[test]
    fn selected_packages_visit_registered_dependencies_first() {
        let ws = workspace(vec![
            package("ax-memory-addr", &[]),
            package("ax-memory-set", &["ax-memory-addr"]),
            package("rsext4", &[]),
        ]);
        let plan = ws
            .select(&["ax-memory-set".to_string()], false, None)
            .unwrap();
        let order = plan
            .iter()
            .map(|item| (item.package.name.as_str(), item.is_root))
            .collect::<Vec<_>>();
        assert_eq!(
            order,
            vec![("ax-memory-addr", false), ("ax-memory-set", true)]
        );
        assert_eq!(plan[1].dependencies, vec!["ax-memory-addr".to_string()]);
    }

    #[test]
    fn all_requires_the_reviewed_package_set() {
        let ws = workspace(vec![
            package("ax-memory-addr", &[]),
            package("ax-memory-set", &["ax-memory-addr"]),
        ]);
        let error = ws.select(&[], true, None).unwrap_err().to_string();
        assert!(error.contains("rsext4"), "{error}");
        let ws = workspace(vec![
            package("ax-memory-addr", &[]),
            package("ax-memory-set", &["ax-memory-addr"]),
            package("rsext4", &[]),
        ]);
        let plan = ws.select(&[], true, None).unwrap();
        assert_eq!(plan.len(), 3);
        assert!(plan.iter().all(|item| item.is_root));
    }

    fn git(root: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(args)
            .current_dir(root)
            .status()
            .expect("git");
        assert!(status.success(), "git {args:?}");
    }

    fn commit_file(root: &Path, path: &str, contents: &str) {
        let target = root.join(path);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(target, contents).unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-q", "-m", path]);
    }

    #[test]
    fn since_selects_reverse_dependencies_and_global_inputs() {
        let temp = tempfile::tempdir().unwrap();
        git(temp.path(), &["init", "-q"]);
        git(temp.path(), &["config", "user.name", "Verify Test"]);
        git(
            temp.path(),
            &["config", "user.email", "verify@example.invalid"],
        );
        commit_file(temp.path(), "README.md", "initial\n");

        let mut ws = workspace(vec![
            package("ax-memory-addr", &[]),
            package("ax-memory-set", &["ax-memory-addr"]),
            package("rsext4", &[]),
        ]);
        ws.root = temp.path().to_path_buf();
        ws.package_info = vec![
            PackageInfo {
                name: "ax-memory-addr".to_string(),
                root: "memory/memory_addr".to_string(),
            },
            PackageInfo {
                name: "ax-memory-set".to_string(),
                root: "memory/memory_set".to_string(),
            },
            PackageInfo {
                name: "rsext4".to_string(),
                root: "fs/rsext4".to_string(),
            },
        ];
        ws.reverse_dependencies.insert(
            "ax-memory-addr".to_string(),
            BTreeSet::from(["ax-memory-set".to_string()]),
        );

        commit_file(
            temp.path(),
            "memory/memory_addr/src/lib.rs",
            "pub fn f() {}\n",
        );
        let (selected, reason) = ws.selected_since("HEAD~1").unwrap();
        assert_eq!(
            selected,
            BTreeSet::from(["ax-memory-addr".to_string(), "ax-memory-set".to_string()])
        );
        assert!(reason.is_none());

        commit_file(temp.path(), "README.md", "docs only\n");
        let (selected, reason) = ws.selected_since("HEAD~1").unwrap();
        assert!(selected.is_empty());
        assert!(reason.is_none());

        commit_file(temp.path(), "Cargo.lock", "# lock\n");
        let (selected, reason) = ws.selected_since("HEAD~1").unwrap();
        assert_eq!(selected.len(), 3);
        assert!(reason.unwrap().contains("global verification input"));
    }

    #[test]
    fn duplicate_or_unknown_requests_fail() {
        let ws = workspace(vec![package("ax-memory-addr", &[])]);
        assert!(ws.select(&["missing".to_string()], false, None).is_err());
        assert!(
            ws.select(
                &["ax-memory-addr".to_string(), "ax-memory-addr".to_string()],
                false,
                None
            )
            .is_err()
        );
        assert!(ws.select(&[], false, None).is_err());
    }
}
