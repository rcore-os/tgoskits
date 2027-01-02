//! Join discovered targets to CI routing declarations in both directions:
//! a missing job and a job that has lost its last case are both errors.
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use walkdir::WalkDir;

use super::{
    Plan, Target, discover,
    policy::{self, Policy},
    valid_name,
};

const SYSTEMS: [&str; 3] = ["arceos", "starry", "axvisor"];

#[derive(Default)]
pub(super) struct Owners(BTreeMap<Route, String>);

#[derive(Debug, Eq, Ord, PartialEq, PartialOrd)]
struct Route {
    target: Target,
    tier: String,
    resource: String,
}

#[derive(Deserialize)]
struct Manifest {
    check: Vec<Check>,
}

#[derive(Deserialize)]
struct Check {
    id: String,
    #[serde(default)]
    suite: Vec<Suite>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Suite {
    kind: String,
    arch: Option<String>,
    board: Option<String>,
    tier: Option<String>,
    resource: Option<String>,
    cases: Option<Vec<String>>,
    group: Option<String>,
}

pub(super) fn check(root: &Path) -> Result<()> {
    let owners = Owners::load(root)?;
    ensure!(
        !owners.0.is_empty(),
        ".github/ci/checks: no system test owners"
    );
    let mut targets = owners
        .0
        .keys()
        .map(|r| r.target.clone())
        .collect::<BTreeSet<_>>();
    let mut sources = scan_sources(root, &mut targets)?;
    let mut unused: BTreeSet<_> = owners.0.keys().collect();
    let mut count = 0;
    for target in &targets {
        let jobs = discover(root, target)?;
        let plan = Plan::new(root, target, &owners, &jobs)?;
        for row in plan.records {
            let case = row.case;
            for input in case.run.iter().chain(case.build.iter()).chain(&case.inputs) {
                sources.remove(input);
            }
            if row.policy.tier != "manual" {
                unused.remove(&Route::new(target, &row.policy));
            }
            count += 1;
        }
    }
    ensure!(
        sources.is_empty(),
        "unclaimed system test inputs: {sources:?}"
    );
    ensure!(
        unused.is_empty(),
        ".github/ci/checks: empty suite routes: {unused:?}"
    );
    println!(
        "Validated {count} system test records across {} targets and {} CI routes",
        targets.len(),
        owners.0.len()
    );
    Ok(())
}

impl Owners {
    pub(super) fn load(root: &Path) -> Result<Self> {
        let mut owners = Self::default();
        let dir = root.join(".github/ci/checks");
        if !dir.try_exists()? {
            return Ok(owners);
        }
        for name in SYSTEMS.into_iter().chain(["axvisor-nightly"]) {
            let path = dir.join(format!("{name}.toml"));
            let manifest: Manifest = toml::from_str(
                &fs::read_to_string(&path).with_context(|| path.display().to_string())?,
            )
            .with_context(|| path.display().to_string())?;
            for check in manifest.check {
                for suite in check.suite {
                    let Some(route) = suite
                        .route()
                        .with_context(|| format!("{}: {}", path.display(), check.id))?
                    else {
                        continue;
                    };
                    if let Some(old) = owners.0.insert(route, check.id.clone()) {
                        anyhow::bail!(
                            "{}: duplicate suite ownership by {old} and {}",
                            path.display(),
                            check.id
                        );
                    }
                }
            }
        }
        Ok(owners)
    }

    pub(super) fn resolve(&self, target: &Target, policy: &Policy) -> Result<Option<String>> {
        if self.0.is_empty() || policy.tier == "manual" {
            return Ok(None);
        }
        let route = Route::new(target, policy);
        let owner = self
            .0
            .get(&route)
            .with_context(|| format!(".github/ci/checks: no CI owner for {route:?}"))?;
        Ok(Some(owner.clone()))
    }
}

impl Suite {
    pub(crate) fn local_command(suites: &[Self]) -> Result<String> {
        ensure!(!suites.is_empty(), "expected command or system suites");
        let mut commands = Vec::with_capacity(suites.len());
        for suite in suites {
            let route = suite.route()?.context("expected a system test route")?;
            let Target { os, env, name } = route.target;
            let flag = if env == "qemu" { "arch" } else { "board" };
            commands.push(format!(
                "cargo xtask test {env} --os {os} --{flag} {name} --resource {} --tier {}",
                route.resource, route.tier
            ));
        }
        if commands.len() == 1 {
            return Ok(commands.remove(0));
        }
        let groups = commands.join(" || status=1\n");
        Ok(format!("status=0\n{groups} || status=1\nexit $status"))
    }

    fn route(&self) -> Result<Option<Route>> {
        let Some((os, env)) = self.kind.split_once('-') else {
            return Ok(None);
        };
        if !SYSTEMS.contains(&os) || !matches!(env, "qemu" | "board") {
            return Ok(None);
        }
        ensure!(
            self.cases.is_none() && self.group.is_none(),
            "system route still selects cases"
        );
        let name = match (env, &self.arch, &self.board) {
            ("qemu", Some(name), None) | ("board", None, Some(name)) if valid_name(name) => name,
            _ => anyhow::bail!("invalid target for {}", self.kind),
        };
        let tier = self.tier.as_deref().unwrap_or("main");
        let resource = self.resource.as_deref().unwrap_or("default");
        ensure!(
            matches!(tier, "main" | "nightly") && valid_name(resource),
            "invalid tier or resource for {}",
            self.kind
        );
        Ok(Some(Route {
            target: Target {
                os: os.into(),
                env: env.into(),
                name: name.clone(),
            },
            tier: tier.into(),
            resource: resource.into(),
        }))
    }
}

impl Route {
    fn new(target: &Target, policy: &Policy) -> Self {
        Self {
            target: target.clone(),
            tier: policy.tier.clone(),
            resource: policy.resource.clone(),
        }
    }
}

/// This is an audit of input ownership, not a second case catalog. Only the
/// adapters know IDs, declared members, boot groups and package bindings.
fn scan_sources(root: &Path, targets: &mut BTreeSet<Target>) -> Result<BTreeSet<PathBuf>> {
    let mut sources = BTreeSet::new();
    for os in SYSTEMS {
        for env in ["qemu", "board"] {
            let dir = root.join("tests/system").join(os).join(env);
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
