use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::Serialize;

use super::{
    Case, Jobs, Owners, Selection, Target,
    policy::{Policies, Policy},
};

pub(super) struct Plan<'a> {
    schema_version: u8,
    target: &'a Target,
    pub records: Vec<Record>,
}

#[derive(Serialize)]
pub(super) struct Record {
    #[serde(flatten)]
    pub case: Case,
    #[serde(flatten)]
    pub policy: Policy,
    pub owner: Option<String>,
    pub decision: &'static str,
}

impl<'a> Plan<'a> {
    pub(super) fn new(
        root: &Path,
        target: &'a Target,
        owners: &Owners,
        jobs: &[Jobs],
    ) -> Result<Self> {
        let mut policies = Policies::default();
        let mut records = Vec::new();
        for job in jobs {
            for case in job.cases() {
                let record = Record::resolve(
                    root,
                    target,
                    owners,
                    &mut policies,
                    case.clone(),
                    matches!(job, Jobs::Companion(_)),
                )
                .with_context(|| format!("{}: {}", target.dir(root).display(), case.id))?;
                records.push(record);
            }
        }
        ensure!(
            !records.is_empty(),
            "{}: no cases for {}",
            target.dir(root).display(),
            target.name
        );
        validate(&records)?;
        Ok(Self {
            schema_version: 1,
            target,
            records,
        })
    }

    pub(super) fn select(&mut self, root: &Path, args: &Selection) -> Result<()> {
        let changes = args.since.as_ref().and_then(|since| {
            match crate::support::git::changed_paths_since(root, since) {
                Ok(paths) => narrowable(root, self.target, &self.records, paths),
                Err(err) => {
                    eprintln!("Cannot determine changes: {err:#}; running the full target");
                    None
                }
            }
        });
        let mut matched = BTreeSet::new();
        let mut count = 0;
        for record in &mut self.records {
            let eligible = record.policy.tier == args.tier
                && args
                    .resource
                    .as_ref()
                    .is_none_or(|r| *r == record.policy.resource);
            let mut selected = args.cases.is_empty();
            if eligible {
                for selector in &args.cases {
                    if record.matches(selector) {
                        matched.insert(selector);
                        selected = true;
                    }
                }
            }
            record.decision = if !eligible || !selected {
                "excluded"
            } else {
                count += 1;
                if changes
                    .as_ref()
                    .is_some_and(|paths| !paths.iter().any(|p| record.affected(p)))
                {
                    "unaffected"
                } else if record.case.skip.is_some() {
                    "skipped"
                } else {
                    "run"
                }
            };
        }
        for selector in &args.cases {
            ensure!(
                matched.contains(selector),
                "{}: no match for --case {selector:?} on {} in tier {}",
                self.target.dir(root).display(),
                self.target.name,
                args.tier
            );
        }
        ensure!(
            count != 0,
            "{}: no {} cases for {} (resource {:?})",
            self.target.dir(root).display(),
            args.tier,
            self.target.name,
            args.resource
        );
        Ok(())
    }

    pub(super) fn print(&self, args: &Selection) -> Result<()> {
        let selected: Vec<_> = self
            .records
            .iter()
            .filter(|r| r.decision != "excluded")
            .collect();
        if args.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "schema_version": self.schema_version, "target": self.target, "records": selected
                }))?
            );
            return Ok(());
        }
        println!(
            "{} {} {} ({})",
            self.target.os, self.target.env, self.target.name, args.tier
        );
        for record in selected {
            let case = &record.case;
            println!(
                "{}@{} [{}] {} {} {:?} {}",
                case.id,
                case.variant,
                record.policy.resource,
                record.owner.as_deref().unwrap_or("-"),
                record.decision,
                record.policy.requires,
                case.skip.as_deref().unwrap_or("")
            );
            if args.plan {
                println!(
                    "  batch={} build={:?} run={:?} members={:?} inputs={:?}",
                    case.batch, case.build, case.run, case.members, case.inputs
                );
            }
        }
        Ok(())
    }

    pub(super) fn preflight(&self) -> Result<()> {
        let mut requires = BTreeSet::new();
        let mut affected = 0;
        for record in &self.records {
            match record.decision {
                "skipped" => {
                    affected += 1;
                    eprintln!(
                        "skipped {}: {}",
                        record.case.id,
                        record.case.skip.as_deref().unwrap_or_default()
                    );
                }
                "run" => {
                    affected += 1;
                    requires.extend(record.policy.requires.iter().map(String::as_str));
                }
                _ => {}
            }
        }
        if affected == 0 {
            eprintln!(
                "No affected cases for {} {} {}",
                self.target.os, self.target.env, self.target.name
            );
        }
        ensure!(
            !(requires.contains("vmx") && requires.contains("svm")),
            "Intel VMX and AMD SVM require different hosts; run --resource vmx and --resource svm \
             on their respective runners"
        );
        for feature in ["vmx", "svm"] {
            if requires.contains(feature) && cfg!(target_os = "linux") {
                let cpu = std::fs::read_to_string("/proc/cpuinfo")
                    .context("checking KVM capabilities")?;
                ensure!(
                    cpu.split_ascii_whitespace().any(|word| word == feature)
                        && Path::new("/dev/kvm").exists(),
                    "missing {feature} or /dev/kvm; use --plan to identify required runners and \
                     select --resource"
                );
            }
        }
        Ok(())
    }

    pub(super) fn decisions(&self) -> impl Iterator<Item = bool> + '_ {
        self.records.iter().map(|record| record.decision == "run")
    }
}

impl Record {
    fn resolve(
        root: &Path,
        target: &Target,
        owners: &Owners,
        policies: &mut Policies,
        mut case: Case,
        companion: bool,
    ) -> Result<Self> {
        if case.variant.is_empty() {
            case.variant = "default".into();
        }
        let policy = policies.resolve(root, target, &mut case, companion)?;
        ensure!(
            !case.explicit_only || policy.tier == "manual",
            "{:?}: standalone case cannot run in tier {}",
            case.run,
            policy.tier
        );
        ensure!(
            !case.missing_verdict || policy.tier == "manual",
            "{:?}: missing automated verdict for tier {}",
            case.run,
            policy.tier
        );
        for path in case
            .build
            .iter_mut()
            .chain(&mut case.run)
            .chain(&mut case.inputs)
        {
            ensure!(path.exists(), "missing test input {}", path.display());
            if let Ok(relative) = path.strip_prefix(root) {
                *path = relative.to_owned();
            }
        }
        case.inputs.sort();
        case.inputs.dedup();
        let owner = owners
            .resolve(target, &policy)
            .with_context(|| format!("{:?}: {}@{}", case.run, case.id, case.variant))?;
        Ok(Self {
            case,
            policy,
            owner,
            decision: "run",
        })
    }

    fn matches(&self, selector: &str) -> bool {
        let (id, variant) = selector
            .split_once('@')
            .map_or((selector, None), |(id, v)| (id, Some(v)));
        !id.is_empty()
            && variant.is_none_or(|v| v == self.case.variant)
            && (self.case.id == id
                || self
                    .case
                    .id
                    .strip_prefix(id)
                    .is_some_and(|rest| rest.starts_with('/')))
    }

    fn affected(&self, path: &Path) -> bool {
        self.case
            .run
            .as_deref()
            .and_then(Path::parent)
            .is_some_and(|dir| path.starts_with(dir))
            || self.case.build.as_deref() == Some(path)
            || self.case.inputs.iter().any(|input| path.starts_with(input))
    }
}

fn validate(records: &[Record]) -> Result<()> {
    let mut unique = BTreeMap::new();
    let mut batches = BTreeMap::new();
    for record in records {
        let case = &record.case;
        ensure!(
            !case.id.trim().is_empty() && !case.batch.trim().is_empty(),
            "{:?}: missing case ID or batch",
            case.run
        );
        let other = unique.insert((&case.id, &case.variant), &case.run);
        ensure!(
            other.is_none(),
            "duplicate {}@{}: {:?} and {:?}",
            case.id,
            case.variant,
            other,
            case.run
        );
        let policy = &record.policy;
        let group = (&policy.tier, &policy.resource);
        ensure!(
            batches
                .insert(&case.batch, group)
                .is_none_or(|old| old == group),
            "{:?}: batch {} spans different tiers or runners",
            case.run,
            case.batch
        );
    }
    Ok(())
}

/// Shared inputs, deletions and unknown consumers require the full target.
fn narrowable(
    root: &Path,
    target: &Target,
    records: &[Record],
    paths: Vec<PathBuf>,
) -> Option<Vec<PathBuf>> {
    let dir = target.dir(root);
    paths
        .iter()
        .all(|path| {
            let source = root.join(path);
            source.starts_with(&dir)
                && source.is_file()
                && records.iter().filter(|r| r.affected(path)).take(2).count() == 1
        })
        .then_some(paths)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::test::suite::{discover, filter};

    #[test]
    fn new_board_case_inherits_ownership_and_reaches_the_execution_queue() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let target = Target {
            os: "starry".into(),
            env: "board".into(),
            name: "fixture".into(),
        };
        let dir = target.dir(&root).join("fixture");
        fs::create_dir_all(&dir)?;
        fs::write(
            dir.join("build-aarch64-unknown-none-softfloat.toml"),
            "target = 'aarch64-unknown-none-softfloat'",
        )?;
        fs::write(
            dir.join("suite-policy.toml"),
            "[defaults]\nresource = 'lab'",
        )?;
        let checks = root.join(".github/ci/checks");
        fs::create_dir_all(&checks)?;
        for name in ["arceos", "axvisor", "axvisor-nightly"] {
            fs::write(checks.join(format!("{name}.toml")), "check = []")?;
        }
        let declaration = "[[check]]\nid = 'board-job'\n[[check.suite]]\nkind = \
                           'starry-board'\nboard = 'fixture'\nresource = 'lab'\n";
        let path = checks.join("starry.toml");
        fs::write(&path, declaration)?;
        let owners = Owners::load(&root)?;
        for id in ["first", "added"] {
            let case = dir.join(id);
            fs::create_dir(&case)?;
            fs::write(
                case.join("board-fixture.toml"),
                "board_type = 'fixture'\n[[shell_check_steps]]\nshell_cmd = \
                 'check'\nsuccess_regex = ['OK']",
            )?;
        }
        let mut jobs = discover(&root, &target)?;
        let mut plan = Plan::new(&root, &target, &owners, &jobs)?;
        let mut args = Selection {
            tier: "main".into(),
            ..Default::default()
        };
        plan.select(&root, &args)?;
        assert_eq!(plan.decisions().filter(|&run| run).count(), 2);
        assert!(
            plan.records
                .iter()
                .all(|r| r.owner.as_deref() == Some("board-job"))
        );
        let changed = dir
            .join("added/board-fixture.toml")
            .strip_prefix(&root)?
            .to_owned();
        assert!(narrowable(&root, &target, &plan.records, vec![changed.clone()]).is_some());
        assert_eq!(
            plan.records.iter().filter(|r| r.affected(&changed)).count(),
            1
        );
        let shared = dir.strip_prefix(&root)?.join("suite-policy.toml");
        assert!(narrowable(&root, &target, &plan.records, vec![shared]).is_none());
        assert!(
            narrowable(
                &root,
                &target,
                &plan.records,
                vec![changed.with_extension("deleted")]
            )
            .is_none()
        );
        args.cases = vec!["added".into(), "typo".into()];
        assert!(plan.select(&root, &args).is_err());
        args.cases.pop();
        plan.select(&root, &args)?;
        fs::write(&path, declaration.replace("'lab'", "'other'"))?;
        let missing = Owners::load(&root)?;
        assert!(Plan::new(&root, &target, &missing, &jobs).is_err());
        let Jobs::Starry(entries) = &mut jobs[0] else {
            panic!("expected Starry jobs")
        };
        entries
            .iter_mut()
            .find(|e| e.case.id == "first")
            .unwrap()
            .case
            .explicit_only = true;
        let mut scoped = Plan::new(&root, &target, &owners, &jobs)?;
        args.cases.clear();
        scoped.select(&root, &args)?;
        assert_eq!(scoped.decisions().filter(|&run| run).count(), 1);
        args.tier = "manual".into();
        scoped.select(&root, &args)?;
        assert_eq!(scoped.decisions().filter(|&run| run).count(), 1);
        let Jobs::Starry(entries) = jobs.remove(0) else {
            panic!("expected Starry jobs")
        };
        let selected = filter(entries, plan.decisions().collect());
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].case.id, "added");
        assert!(!root.join("target").exists());
        fs::write(&path, declaration.repeat(2))?;
        assert!(Owners::load(&root).is_err());
        Ok(())
    }
}
