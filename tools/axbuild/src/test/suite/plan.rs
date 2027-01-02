use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::Serialize;

use super::{
    Case, Jobs, Selection, Target,
    environment::{HostEvidence, apply_runtime_policy},
    policy::{Policies, Policy},
    valid_id, valid_name,
};

pub(super) struct Plan<'a> {
    target: &'a Target,
    pub records: Vec<Record>,
}

#[derive(Serialize)]
pub(super) struct Record {
    #[serde(flatten)]
    pub case: Case,
    #[serde(flatten)]
    pub policy: Policy,
    pub reason: Vec<String>,
    pub decision: &'static str,
}

impl<'a> Plan<'a> {
    pub(super) fn new(root: &Path, target: &'a Target, jobs: &[Jobs]) -> Result<Self> {
        let mut policies = Policies::default();
        let mut records = Vec::new();
        for job in jobs {
            for case in job.cases() {
                let record = Record::resolve(
                    root,
                    target,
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
        Ok(Self { target, records })
    }

    pub(super) fn select(
        &mut self,
        root: &Path,
        args: &Selection,
        host: &HostEvidence,
    ) -> Result<()> {
        ensure!(
            !args.portable
                || (self.target.env == "qemu" && args.tier == "main" && args.resource.is_none()),
            "--portable only selects QEMU main cases and cannot be combined with --resource"
        );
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
            record.reason.clear();
            let eligible = if args.portable {
                record.portable()
            } else {
                record.policy.tier == args.tier
                    && args
                        .resource
                        .as_ref()
                        .is_none_or(|r| *r == record.policy.resource)
            };
            let mut selected = args.cases.is_empty();
            for selector in &args.cases {
                if record.matches(selector) {
                    ensure!(
                        !args.portable || eligible || !record.matches_exact(selector),
                        "{}@{} is outside --portable; select a portable variant explicitly or \
                         omit --portable",
                        record.case.id,
                        record.case.variant
                    );
                    if eligible {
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
                } else {
                    record.evaluate(self.target, host)
                }
            };
        }
        for selector in &args.cases {
            ensure!(
                matched.contains(selector),
                "{}: no match for --case {selector:?} on {} in tier {}{}",
                self.target.dir(root).display(),
                self.target.name,
                args.tier,
                if args.portable { " (--portable)" } else { "" }
            );
        }
        ensure!(
            count != 0,
            "{}: no {} cases for {} (resource {:?}{})",
            self.target.dir(root).display(),
            args.tier,
            self.target.name,
            args.resource,
            if args.portable { ", --portable" } else { "" }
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
                    "schema_version": 2, "target": self.target, "records": selected,
                    "blocker": self.runner_conflict()
                }))?
            );
            return Ok(());
        }
        println!(
            "{} {} {} ({})",
            self.target.os, self.target.env, self.target.name, args.tier
        );
        if let Some(conflict) = self.runner_conflict() {
            println!("blocked: {conflict}");
        }
        for record in selected {
            let case = &record.case;
            println!(
                "{}@{} [{}] {} {:?} {}",
                case.id,
                case.variant,
                record.policy.resource,
                record.decision,
                record.policy.requires,
                record.reason.join("; ")
            );
            if args.plan {
                println!(
                    "  batch={} build={:?} run={:?} members={:?} inputs={:?} affinity={:?}",
                    case.batch,
                    case.build,
                    case.run,
                    case.members,
                    case.inputs,
                    case.host_cpu_affinity
                );
            }
        }
        Ok(())
    }

    pub(super) fn preflight(&self) -> Result<()> {
        if let Some(conflict) = self.runner_conflict() {
            anyhow::bail!("{conflict}");
        }
        let mut blocked = Vec::new();
        let mut runnable = 0;
        let mut optional = 0;
        let mut affected = 0;
        for record in &self.records {
            match record.decision {
                "skipped" => {
                    affected += 1;
                    eprintln!(
                        "skipped {}@{}: {}",
                        record.case.id,
                        record.case.variant,
                        record.reason.join("; ")
                    );
                    optional += usize::from(record.case.skip.is_none());
                }
                "blocked" => {
                    affected += 1;
                    blocked.push(format!(
                        "{}@{}: {}",
                        record.case.id,
                        record.case.variant,
                        record.reason.join("; ")
                    ));
                }
                "run" => {
                    affected += 1;
                    runnable += 1;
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
            blocked.is_empty(),
            "suite blocked before execution:\n{}",
            blocked.join("\n")
        );
        ensure!(
            runnable != 0 || affected == 0 || optional == affected,
            "no affected case has a runnable verdict"
        );
        Ok(())
    }

    pub(super) fn decisions(&self) -> impl Iterator<Item = bool> + '_ {
        self.records.iter().map(|record| record.decision == "run")
    }

    fn runner_conflict(&self) -> Option<String> {
        let resources = |feature| {
            self.records
                .iter()
                .filter(|record| {
                    matches!(record.decision, "run" | "blocked")
                        && record.policy.requires.contains(feature)
                })
                .map(|record| record.policy.resource.as_str())
                .collect::<BTreeSet<_>>()
        };
        let vmx = resources("vmx");
        let svm = resources("svm");
        if vmx.is_empty() || svm.is_empty() {
            return None;
        }
        let hint = if vmx.is_disjoint(&svm) {
            "Select each --resource separately"
        } else {
            "Select each platform's cases explicitly"
        };
        Some(format!(
            "Intel VMX and AMD SVM require different hosts. {hint} on the proper runner (VMX: \
             {vmx:?}; SVM: {svm:?})"
        ))
    }
}

impl Record {
    fn resolve(
        root: &Path,
        target: &Target,
        policies: &mut Policies,
        mut case: Case,
        companion: bool,
    ) -> Result<Self> {
        if case.variant.is_empty() {
            case.variant = "default".into();
        }
        let mut policy = match case.resolved_policy.take() {
            Some(policy) => policy,
            None => policies.resolve(root, target, &mut case, companion)?,
        };
        apply_runtime_policy(target, &mut case, &mut policy)?;
        if !case.host_cpu_affinity.is_empty() {
            policy.requires.insert("host-cpu-affinity".into());
        }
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
        Ok(Self {
            case,
            policy,
            reason: Vec::new(),
            decision: "run",
        })
    }

    fn portable(&self) -> bool {
        self.policy.tier == "main"
            && self.policy.resource == "default"
            && self.policy.requires.is_empty()
            && self.policy.optional_env.is_empty()
            && self.case.host_files.is_empty()
    }

    fn evaluate(&mut self, target: &Target, host: &HostEvidence) -> &'static str {
        if let Some(reason) = &self.case.skip {
            self.reason.push(reason.clone());
            return "skipped";
        }
        let optional = host.env.missing(&self.policy.optional_env);
        if !optional.is_empty() {
            self.reason.push(format!(
                "missing optional environment: {}",
                optional.join(", ")
            ));
            return "skipped";
        }
        self.reason = host.blockers(target, &self.case, &self.policy);
        if self.reason.is_empty() {
            "run"
        } else {
            "blocked"
        }
    }

    fn matches_exact(&self, selector: &str) -> bool {
        selector.split_once('@').map_or(selector, |(id, _)| id) == self.case.id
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
            valid_id(&case.id) && valid_name(&case.variant) && !case.batch.trim().is_empty(),
            "{:?}: invalid case ID, variant or batch",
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
        ensure!(
            !(policy.requires.contains("vmx") && policy.requires.contains("svm")),
            "{}@{} requires both mutually exclusive VMX and SVM",
            case.id,
            case.variant
        );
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
    use crate::test::suite::{discover, environment::EnvEvidence, filter};

    #[test]
    fn board_discovery_and_exact_environment_selection_are_independent_of_ci() -> Result<()> {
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
            "[defaults]\\nresource = 'lab'\\n[member.first]\\noptional_env = \
             ['WIRELESS']\\nshared_boot_selectors = ['fixture']",
        )?;
        for id in ["first", "first/added"] {
            let case = dir.join(id);
            fs::create_dir(&case)?;
            fs::write(
                case.join("board-fixture.toml"),
                "board_type = 'fixture'\\n[[shell_check_steps]]\\nshell_cmd = \
                 'check'\\nsuccess_regex = ['OK']",
            )?;
        }

        let mut jobs = discover(&root, &target)?;
        let mut plan = Plan::new(&root, &target, &jobs)?;
        let mut args = Selection {
            tier: "main".into(),
            ..Default::default()
        };
        let host = HostEvidence::default();
        plan.select(&root, &args, &host)?;
        plan.preflight()?;
        let [first, added] = &plan.records[..] else {
            panic!("expected two board cases");
        };
        assert_eq!(first.case.id, "first");
        assert_eq!(first.decision, "skipped");
        assert_eq!(first.reason, ["missing optional environment: WIRELESS"]);
        assert!(first.policy.shared_boot);
        assert_eq!(added.case.id, "first/added");
        assert_eq!(added.decision, "run");
        assert!(!added.policy.shared_boot);
        assert!(added.policy.optional_env.is_empty());
        assert!(
            plan.records
                .iter()
                .all(|record| record.policy.resource == "lab")
        );
        let checks = root.join(".github/ci/checks");
        fs::create_dir_all(&checks)?;
        fs::write(checks.join("starry.toml"), "malformed CI content ([[")?;
        plan = Plan::new(&root, &target, &discover(&root, &target)?)?;
        let empty = HostEvidence::with_environment(EnvEvidence::from_vars([(
            "WIRELESS".into(),
            "".into(),
        )]));
        plan.select(&root, &args, &empty)?;
        assert_eq!(plan.decisions().filter(|&run| run).count(), 1);
        let evidence = HostEvidence::with_environment(EnvEvidence::from_vars([(
            "WIRELESS".into(),
            "fixture-secret".into(),
        )]));
        plan.select(&root, &args, &evidence)?;
        assert_eq!(plan.decisions().filter(|&run| run).count(), 2);
        assert!(!serde_json::to_string(&plan.records)?.contains("fixture-secret"));
        let changed = dir
            .join("first/added/board-fixture.toml")
            .strip_prefix(&root)?
            .to_owned();
        assert!(narrowable(&root, &target, &plan.records, vec![changed.clone()]).is_none());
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
        args.cases = vec!["first/added".into(), "typo".into()];
        assert!(plan.select(&root, &args, &host).is_err());
        args.cases.pop();
        plan.select(&root, &args, &host)?;
        let Jobs::Starry(entries) = jobs.remove(0) else {
            panic!("expected Starry jobs");
        };
        let selected = filter(entries, plan.decisions().collect());
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].case.id, "first/added");
        fs::create_dir(root.join("src"))?;
        fs::write(root.join("src/lib.rs"), "")?;
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = 'board-fixture'\nversion = '0.1.0'\nedition = '2024'",
        )?;
        let records = super::super::catalog::check_system_catalog(&root, &["starry"])?;
        assert_eq!(records.len(), 2, "catalog must retain an optional member");
        let orphan = dir.join("not-a-case");
        fs::create_dir(&orphan)?;
        fs::write(
            orphan.join("suite-policy.toml"),
            "[defaults]\ntier = 'manual'",
        )?;
        let error = super::super::catalog::check_system_catalog(&root, &["starry"])
            .expect_err("unclaimed policy is an invalid product input");
        assert!(error.to_string().contains("unclaimed system test inputs"));
        assert!(!root.join("target").exists());
        Ok(())
    }

    #[test]
    fn portable_uses_product_constraints_not_installed_tools_or_credentials() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let target = Target {
            os: "starry".into(),
            env: "qemu".into(),
            name: "x86_64".into(),
        };
        let dir = target.dir(root);
        let mut records = Vec::new();
        let mut policies = Policies::default();
        for (name, content, rule) in [
            (
                "ordinary",
                "args = ['-accel', 'tcg']\\nsuccess_regex = ['OK']",
                "",
            ),
            (
                "host",
                "args = ['-machine=q35,accel=kvm']\\nsuccess_regex = ['OK']",
                "",
            ),
            (
                "protected",
                "success_regex = ['OK']",
                "[defaults]\\nrequired_env = ['CREDENTIAL']",
            ),
            ("manual", "standalone = true\\nsuccess_regex = ['OK']", ""),
            ("unverified", "timeout = 1", ""),
        ] {
            let leaf = dir.join(name);
            fs::create_dir_all(&leaf)?;
            let run = leaf.join("qemu-x86_64.toml");
            fs::write(&run, content)?;
            if !rule.is_empty() {
                fs::write(leaf.join("suite-policy.toml"), rule)?;
            }
            records.push(Record::resolve(
                root,
                &target,
                &mut policies,
                Case {
                    id: name.into(),
                    batch: name.into(),
                    run: Some(run),
                    ..Case::default()
                },
                false,
            )?);
        }
        validate(&records)?;
        let mut plan = Plan {
            target: &target,
            records,
        };
        let host = HostEvidence::default();
        let mut args = Selection {
            portable: true,
            tier: "main".into(),
            ..Default::default()
        };
        plan.select(root, &args, &host)?;
        assert_eq!(
            plan.records
                .iter()
                .map(|rec| rec.decision)
                .collect::<Vec<_>>(),
            ["blocked", "excluded", "excluded", "excluded", "excluded"]
        );
        assert!(
            plan.preflight()
                .unwrap_err()
                .to_string()
                .contains("missing qemu-system-x86_64")
        );
        assert!(plan.records[1].policy.requires.contains("kvm"));
        assert_eq!(plan.records[3].policy.tier, "manual");
        assert_eq!(plan.records[4].policy.tier, "manual");
        args.cases = vec!["host".into()];
        assert!(plan.select(root, &args, &host).is_err());
        args.portable = false;
        args.cases.clear();
        plan.records[1].policy.requires.insert("vmx".into());
        plan.records[2].policy.requires.insert("svm".into());
        plan.select(root, &args, &host)?;
        assert!(
            plan.records[2]
                .reason
                .iter()
                .any(|reason| reason.contains("CREDENTIAL"))
        );
        assert!(
            plan.preflight()
                .unwrap_err()
                .to_string()
                .contains("different hosts")
        );
        Ok(())
    }
}
