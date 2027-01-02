//! Inherit runner requirements from the suite root down to a case's original
//! configuration directory. A build wrapper can serve different runner classes.
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::{Case, Target, valid_name};

pub(super) const FILE: &str = "suite-policy.toml";

#[derive(Clone, Debug, Serialize)]
pub(super) struct Policy {
    pub tier: String,
    pub resource: String,
    pub requires: BTreeSet<String>,
}

#[derive(Default)]
pub(super) struct Policies(BTreeMap<PathBuf, Option<Declaration>>);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Declaration {
    #[serde(default)]
    defaults: Rule,
    #[serde(default)]
    target: BTreeMap<String, Rule>,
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
}

impl Policies {
    pub(super) fn resolve(
        &mut self,
        root: &Path,
        target: &Target,
        case: &mut Case,
        companion: bool,
    ) -> Result<Policy> {
        let base = target.dir(root);
        let mut dir = base.clone();
        let mut policy = Policy {
            tier: if case.explicit_only { "manual" } else { "main" }.into(),
            resource: "default".into(),
            requires: BTreeSet::new(),
        };
        // Companion tests may deliberately borrow a system build wrapper. They
        // inherit the target policy, never the policy of the borrowed case.
        let source = case
            .run
            .as_ref()
            .or(case.build.as_ref())
            .context("missing test configuration source")?;
        let parent = source.parent().context("invalid test configuration path")?;
        let relative = if companion {
            PathBuf::new()
        } else {
            parent
                .strip_prefix(&base)
                .with_context(|| format!("{}: outside {}", source.display(), base.display()))?
                .to_owned()
        };
        self.apply(&dir, target, case, &mut policy)?;
        for component in relative.components() {
            dir.push(component);
            self.apply(&dir, target, case, &mut policy)?;
        }
        Ok(policy)
    }

    fn apply(
        &mut self,
        dir: &Path,
        target: &Target,
        case: &mut Case,
        policy: &mut Policy,
    ) -> Result<()> {
        let path = dir.join(FILE);
        if !self.0.contains_key(&path) {
            let declaration = if path.try_exists()? {
                let text = fs::read_to_string(&path).with_context(|| path.display().to_string())?;
                Some(toml::from_str(&text).with_context(|| path.display().to_string())?)
            } else {
                None
            };
            self.0.insert(path.clone(), declaration);
        }
        let Some(declaration) = &self.0[&path] else {
            return Ok(());
        };
        case.inputs.push(path.clone());
        for rule in
            std::iter::once(&declaration.defaults).chain(declaration.target.get(&target.name))
        {
            if let Some(tier) = &rule.tier {
                ensure!(
                    matches!(tier.as_str(), "main" | "nightly" | "manual"),
                    "{}: invalid tier {tier}",
                    path.display()
                );
                policy.tier.clone_from(tier);
            }
            if let Some(resource) = &rule.resource {
                ensure!(
                    valid_name(resource),
                    "{}: invalid resource {resource}",
                    path.display()
                );
                policy.resource.clone_from(resource);
            }
            for requirement in &rule.requires {
                ensure!(
                    valid_name(requirement),
                    "{}: invalid capability {requirement}",
                    path.display()
                );
                policy.requires.insert(requirement.clone());
            }
            for input in &rule.inputs {
                ensure!(
                    input.is_relative(),
                    "{}: expected relative input {}",
                    path.display(),
                    input.display()
                );
                let dependency = dir.join(input);
                case.inputs.push(dependency.canonicalize().with_context(|| {
                    format!("{}: missing input {}", path.display(), dependency.display())
                })?);
            }
        }
        Ok(())
    }
}
