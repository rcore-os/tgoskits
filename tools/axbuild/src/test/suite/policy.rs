//! Resolve product policy from suite defaults, the current target, and exact
//! public member IDs. A shared build never grants a shared boot or a rerun.
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::{Case, Target, valid_id, valid_name};

pub(super) const FILE: &str = "suite-policy.toml";

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Policy {
    pub(crate) tier: String,
    pub(crate) resource: String,
    pub(crate) requires: BTreeSet<String>,
    pub(crate) required_env: BTreeSet<String>,
    pub(crate) optional_env: BTreeSet<String>,
    #[serde(skip)]
    pub(crate) shared_boot: bool,
    #[serde(skip)]
    pub(crate) declared_tier: bool,
}

#[derive(Default)]
pub(crate) struct Policies(BTreeMap<PathBuf, Option<Declaration>>);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Declaration {
    #[serde(default)]
    defaults: Rule,
    #[serde(default)]
    target: BTreeMap<String, Rule>,
    #[serde(default)]
    member: BTreeMap<String, Rule>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    tier: Option<String>,
    resource: Option<String>,
    #[serde(default)]
    requires: Vec<String>,
    #[serde(default)]
    inputs: Vec<PathBuf>,
    #[serde(default)]
    required_env: Vec<String>,
    #[serde(default)]
    optional_env: Vec<String>,
    shared_boot: Option<bool>,
    #[serde(default)]
    shared_boot_selectors: Vec<String>,
    #[serde(default)]
    rerun: Vec<Rerun>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Rerun {
    pub(crate) arch: String,
    pub(crate) variant: String,
    pub(crate) host_cpu_affinity: Vec<usize>,
}

/// These observations are independent of whether the current machine can run the record.
#[derive(Default)]
pub(super) struct Coverage(BTreeSet<(String, String, String, bool)>);

impl Coverage {
    pub(super) fn observe(&mut self, target: &Target, case: &Case) {
        self.0.insert((
            target.name.clone(),
            case.id.clone(),
            case.variant.clone(),
            !case.host_cpu_affinity.is_empty(),
        ));
    }

    pub(super) fn check(&self, path: &Path) -> Result<()> {
        let mut policies = Policies::default();
        let declaration = policies.load(path)?.context("missing suite policy")?;
        for target in declaration.target.keys() {
            ensure!(
                self.0.iter().any(|entry| &entry.0 == target),
                "{}: unclaimed target rule {target:?}",
                path.display()
            );
        }
        for (id, rule) in &declaration.member {
            let members = || self.0.iter().filter(|entry| &entry.1 == id);
            ensure!(
                members().next().is_some(),
                "{}: unclaimed member rule {id:?}",
                path.display()
            );
            for selector in &rule.shared_boot_selectors {
                ensure!(
                    members().any(|entry| &entry.0 == selector),
                    "{}: unclaimed boot selector {selector:?} for {id}",
                    path.display()
                );
            }
            for rerun in &rule.rerun {
                ensure!(
                    members()
                        .any(|entry| entry.0 == rerun.arch && entry.2 == rerun.variant && entry.3),
                    "{}: unclaimed rerun {id}@{} on {}",
                    path.display(),
                    rerun.variant,
                    rerun.arch
                );
            }
        }
        Ok(())
    }
}

impl Policies {
    pub(crate) fn resolve(
        &mut self,
        root: &Path,
        target: &Target,
        case: &mut Case,
        companion: bool,
    ) -> Result<Policy> {
        self.resolve_from(&target.dir(root), target, case, companion)
    }

    /// Resolve only within the discovery root that owns this configuration.
    pub(crate) fn resolve_from(
        &mut self,
        base: &Path,
        target: &Target,
        case: &mut Case,
        companion: bool,
    ) -> Result<Policy> {
        let source = case
            .run
            .as_ref()
            .or(case.build.as_ref())
            .context("missing test configuration source")?;
        let parent = source.parent().context("invalid test configuration path")?;
        // A companion may borrow a product build, but not the originating case's policy.
        let relative = if companion {
            Path::new("")
        } else {
            parent
                .strip_prefix(base)
                .with_context(|| format!("{}: outside {}", source.display(), base.display()))?
        };
        let mut policy = Policy {
            tier: if case.explicit_only || case.missing_verdict {
                "manual"
            } else {
                "main"
            }
            .into(),
            resource: "default".into(),
            requires: BTreeSet::new(),
            required_env: BTreeSet::new(),
            optional_env: BTreeSet::new(),
            shared_boot: false,
            declared_tier: false,
        };
        let mut dir = base.to_path_buf();
        let mut inputs = Vec::new();
        self.apply(&dir, target, &case.id, &mut inputs, &mut policy)?;
        for component in relative.components() {
            dir.push(component);
            self.apply(&dir, target, &case.id, &mut inputs, &mut policy)?;
        }
        ensure!(
            policy.required_env.is_disjoint(&policy.optional_env),
            "{}: conflicting required and optional environment declarations",
            case.id
        );
        policy
            .requires
            .extend(policy.required_env.iter().map(|name| format!("env-{name}")));
        case.inputs.extend(inputs);
        Ok(policy)
    }

    /// Rust reruns are declared against an exact member of the owning suite.
    pub(crate) fn reruns(&mut self, dir: &Path, id: &str) -> Result<Vec<Rerun>> {
        Ok(self
            .load(&dir.join(FILE))?
            .and_then(|declaration| declaration.member.get(id))
            .map_or_else(Vec::new, |rule| rule.rerun.clone()))
    }

    fn apply(
        &mut self,
        dir: &Path,
        target: &Target,
        id: &str,
        inputs: &mut Vec<PathBuf>,
        policy: &mut Policy,
    ) -> Result<()> {
        let path = dir.join(FILE);
        let Some(declaration) = self.load(&path)? else {
            return Ok(());
        };
        inputs.push(path.clone());
        let exact = declaration.member.get(id);
        for rule in std::iter::once(&declaration.defaults)
            .chain(declaration.target.get(&target.name))
            .chain(exact)
        {
            rule.apply(dir, &path, inputs, policy)?;
        }
        if let Some(rule) = exact
            && (rule.shared_boot.is_some() || !rule.shared_boot_selectors.is_empty())
        {
            // The two forms preserve the old all-variants and exact-selector semantics.
            policy.shared_boot = rule.shared_boot.unwrap_or_default()
                || rule.shared_boot_selectors.contains(&target.name);
        }
        Ok(())
    }

    fn load(&mut self, path: &Path) -> Result<Option<&Declaration>> {
        if !self.0.contains_key(path) {
            let declaration = if path.try_exists()? {
                let text = fs::read_to_string(path).with_context(|| path.display().to_string())?;
                let value: Declaration =
                    toml::from_str(&text).with_context(|| path.display().to_string())?;
                value
                    .validate()
                    .with_context(|| format!("invalid {}", path.display()))?;
                Some(value)
            } else {
                None
            };
            self.0.insert(path.to_path_buf(), declaration);
        }
        Ok(self.0[path].as_ref())
    }
}

impl Declaration {
    fn validate(&self) -> Result<()> {
        self.defaults.validate(false)?;
        for (target, rule) in &self.target {
            ensure!(valid_name(target), "invalid target {target:?}");
            rule.validate(false)?;
        }
        for (id, rule) in &self.member {
            ensure!(valid_id(id), "invalid exact member ID {id:?}");
            rule.validate(true)?;
        }
        Ok(())
    }
}

impl Rule {
    fn validate(&self, exact: bool) -> Result<()> {
        ensure!(
            exact
                || (self.shared_boot.is_none()
                    && self.shared_boot_selectors.is_empty()
                    && self.rerun.is_empty()),
            "shared boot and reruns require an exact [member] declaration"
        );
        if let Some(tier) = &self.tier {
            ensure!(
                matches!(tier.as_str(), "main" | "nightly" | "manual"),
                "invalid tier {tier:?}"
            );
        }
        if let Some(resource) = &self.resource {
            ensure!(valid_name(resource), "invalid resource {resource:?}");
        }
        for requirement in &self.requires {
            ensure!(
                valid_name(requirement),
                "invalid capability {requirement:?}"
            );
        }
        for list in [&self.required_env, &self.optional_env] {
            let mut names = BTreeSet::new();
            for name in list {
                ensure!(
                    valid_environment_name(name),
                    "invalid environment variable {name:?}"
                );
                ensure!(
                    names.insert(name),
                    "duplicate environment variable {name:?}"
                );
            }
        }
        let mut selectors = BTreeSet::new();
        for selector in &self.shared_boot_selectors {
            ensure!(
                !selector.is_empty() && selector.trim() == selector && selectors.insert(selector),
                "empty or duplicate shared boot selector {selector:?}"
            );
        }
        let mut reruns = BTreeSet::new();
        for rerun in &self.rerun {
            ensure!(
                valid_name(&rerun.arch)
                    && valid_name(&rerun.variant)
                    && rerun.variant != "default"
                    && !rerun.host_cpu_affinity.is_empty()
                    && rerun
                        .host_cpu_affinity
                        .iter()
                        .collect::<BTreeSet<_>>()
                        .len()
                        == rerun.host_cpu_affinity.len()
                    && reruns.insert((&rerun.arch, &rerun.variant)),
                "invalid or duplicate rerun {:?}@{:?}",
                rerun.arch,
                rerun.variant
            );
        }
        for input in &self.inputs {
            ensure!(
                input.is_relative(),
                "expected relative input {}",
                input.display()
            );
        }
        Ok(())
    }

    fn apply(
        &self,
        dir: &Path,
        path: &Path,
        inputs: &mut Vec<PathBuf>,
        policy: &mut Policy,
    ) -> Result<()> {
        if let Some(tier) = &self.tier {
            policy.tier.clone_from(tier);
            policy.declared_tier = true;
        }
        if let Some(resource) = &self.resource {
            policy.resource.clone_from(resource);
        }
        policy.requires.extend(self.requires.iter().cloned());
        policy
            .required_env
            .extend(self.required_env.iter().cloned());
        policy
            .optional_env
            .extend(self.optional_env.iter().cloned());
        for input in &self.inputs {
            let dependency = dir.join(input);
            inputs.push(dependency.canonicalize().with_context(|| {
                format!("{}: missing input {}", path.display(), dependency.display())
            })?);
        }
        Ok(())
    }
}

fn valid_environment_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|byte| byte == b'_' || byte.is_ascii_alphabetic())
        && bytes.all(|byte| byte == b'_' || byte.is_ascii_alphanumeric())
}
