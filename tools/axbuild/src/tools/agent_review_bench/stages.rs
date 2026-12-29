//! Keep review drafts independent. Only the final reviewer sees the drafts.
//! The plan depends exclusively on the synthetic patch, never the case metadata.
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    process::Command,
    time::Instant,
};

use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};

use super::{
    AgentConfiguration, BenchCase, Versions, read_json,
    runner::{AgentKind, AgentOptions, AgentRunner},
    sandbox::ReviewSandbox,
    scoring::ReviewOutput,
    telemetry::Telemetry,
    write_json,
};

#[derive(Deserialize, Serialize, Debug, PartialEq)]
#[serde(tag = "task", rename_all = "lowercase", deny_unknown_fields)]
enum Task {
    Local { paths: Vec<String> },
    Integration,
    Design,
    Tests,
    Concurrency,
    Recovery,
    Structure,
    Destruction { paths: Vec<String> },
    Verify,
}

// Read only provenance from the earlier run. Never pass scores, the earlier
// final review, original file paths or the benchmark identity to the reviewer.
#[derive(Debug, Deserialize, Serialize, PartialEq)]
pub(super) struct DraftOrigin {
    generated_at: String,
    inputs: Versions,
    reviewer: AgentConfiguration,
}

#[derive(Deserialize)]
struct SourceRun {
    #[serde(flatten)]
    origin: DraftOrigin,
    staged: bool,
    frozen_drafts: Option<DraftOrigin>,
    frozen_checks: Option<serde::de::IgnoredAny>,
    cases: Vec<SourceCase>,
}

#[derive(Deserialize)]
struct SourceCase {
    case_id: String,
    base: String,
    head: String,
}

pub(super) struct DraftSource {
    pub origin: DraftOrigin,
    root: PathBuf,
    cases: Vec<SourceCase>,
}

impl DraftSource {
    pub fn open(
        root: PathBuf,
        references: &BTreeMap<String, String>,
        parent: Option<&DraftOrigin>,
    ) -> anyhow::Result<Self> {
        let run: SourceRun = read_json(&root.join("summary.json"))?;
        ensure!(
            run.staged && run.origin.inputs.skills_commit.is_some() && run.frozen_checks.is_none(),
            "expected a staged source with pinned skills and original checks"
        );
        ensure!(
            run.frozen_drafts.as_ref() == parent,
            "the recorded draft source does not match the requested run"
        );
        ensure!(
            &run.origin.inputs.references == references,
            "reference commits differ from the draft run"
        );
        Ok(Self {
            origin: run.origin,
            root,
            cases: run.cases,
        })
    }

    pub fn for_case(&self, case: &BenchCase) -> anyhow::Result<FrozenCase> {
        let mut matches = self.cases.iter().filter(|entry| entry.case_id == case.id);
        let entry = matches.next().context("case missing from draft run")?;
        ensure!(
            matches.next().is_none() && entry.base == case.base && entry.head == case.head,
            "ambiguous or mismatched draft snapshots for {}",
            case.id
        );
        Ok(FrozenCase {
            stages: self.root.join(&case.id).join("stages"),
            codex: self.origin.reviewer.agent == "codex",
        })
    }
}

pub(super) struct FrozenCase {
    stages: PathBuf,
    codex: bool,
}

impl FrozenCase {
    fn draft(&self, number: usize) -> anyhow::Result<ReviewOutput> {
        #[derive(Deserialize)]
        struct Usage {
            telemetry: Telemetry,
        }
        let dir = self.stages.join(number.to_string());
        let usage: Usage = read_json(&dir.join("usage.json"))?;
        if self.codex {
            usage.telemetry.require_codex_read("stage.json")?;
        }
        read_json(&dir.join("review.json"))
    }
}

pub(super) async fn review(
    agent: &AgentRunner,
    sandbox: &ReviewSandbox,
    case_dir: &Path,
    options: &AgentOptions,
    frozen: Option<&FrozenCase>,
    checks: Option<&FrozenCase>,
    cross_check: bool,
) -> anyhow::Result<Telemetry> {
    let repo = sandbox.repo();
    ensure!(
        repo.join(".agents/skills/review-single-pr/references/stages.md")
            .is_file(),
        "selected review skill does not support --staged"
    );
    let mut plan = plan(repo)?;
    let basic = plan.len() - 1;
    if cross_check {
        ensure!(
            repo.join(".agents/skills/review-single-pr/references/cross-check.md")
                .is_file(),
            "selected review skill does not support --cross-check"
        );
        plan.splice(
            basic..basic,
            [Task::Concurrency, Task::Recovery, Task::Structure],
        );
        if repo
            .join(".agents/skills/review-single-pr/references/destruction.md")
            .is_file()
        {
            let paths = destructor_changes(repo)?;
            if !paths.is_empty() {
                plan.insert(plan.len() - 1, Task::Destruction { paths });
            }
        }
    }
    let mut replay = load_drafts(&plan, basic, frozen, checks)?.into_iter();
    let artifacts = case_dir.join("stages");
    fs::create_dir(&artifacts)?;
    write_json(&artifacts.join("plan.json"), &plan)?;
    let context = repo.join(".agent-review-context");
    let mut exclude = OpenOptions::new()
        .create(true)
        .append(true)
        .open(repo.join(".git/info/exclude"))?;
    writeln!(
        exclude,
        "\n/.agent-review-context/stage.json\n/.agent-review-context/drafts.json"
    )?;
    let mut drafts = Vec::new();
    let mut total: Option<Telemetry> = None;
    for (index, task) in plan.iter().enumerate() {
        let dir = artifacts.join((index + 1).to_string());
        fs::create_dir(&dir)?;
        if let Some(draft) = replay.next() {
            write_json(&dir.join("review.json"), &draft)?;
            drafts.push(draft);
            continue;
        }
        println!("  review stage {}/{}", index + 1, plan.len());
        let assignment = context.join("stage.json");
        let path = if *task == Task::Verify {
            write_json(&assignment, &verification_index(&drafts))?;
            write_json(&context.join("drafts.json"), &drafts)?;
            case_dir.join("review.json")
        } else {
            write_json(&assignment, task)?;
            dir.join("review.json")
        };
        let start = Instant::now();
        let usage = agent
            .review(sandbox, &path, options)
            .await
            .with_context(|| format!("review stage {} failed", index + 1))?;
        let elapsed = start.elapsed().as_secs_f64();
        write_json(
            &dir.join("usage.json"),
            &serde_json::json!({
                "seconds": elapsed, "telemetry": usage,
            }),
        )?;
        // Claude does not expose individual command events.
        if agent.kind() == AgentKind::Codex {
            usage.require_codex_read("stage.json")?;
            if *task == Task::Verify {
                usage.require_codex_read("drafts.json")?;
            }
        }
        total = Some(match total {
            Some(sum) => sum.combine(usage),
            None => usage,
        });
        if *task != Task::Verify {
            drafts.push(read_json::<ReviewOutput>(&path)?);
        }
    }
    total.context("empty staged review plan")
}

// Long draft bodies can push isolated suggestions outside the visible part of
// a command result. Keep a locator for every opinion, without ranking by votes
// or consulting the benchmark. The original drafts remain authoritative.
fn verification_index(drafts: &[ReviewOutput]) -> serde_json::Value {
    let mut index = BTreeMap::<&str, Vec<String>>::new();
    for (i, draft) in drafts.iter().enumerate() {
        for (j, finding) in draft.findings.iter().enumerate() {
            index.entry(&finding.path).or_default().push(format!(
                "[{i}][{j}] L{} {:?} {}",
                finding.line, finding.severity, finding.title
            ));
        }
    }
    serde_json::json!({ "task": "verify", "by_file": index })
}

// A run made before destructor inspection existed can supply its full prefix.
// Never skip an existing check, reorder it or reuse it for different files.
fn same_or_extended(previous: &[Task], plan: &[Task]) -> bool {
    previous == plan
        || matches!(
            plan,
            [prefix @ .., Task::Destruction { .. }, Task::Verify]
                if previous.strip_suffix(&[Task::Verify]) == Some(prefix)
        )
}

fn load_drafts(
    plan: &[Task],
    basic: usize,
    frozen: Option<&FrozenCase>,
    checks: Option<&FrozenCase>,
) -> anyhow::Result<Vec<ReviewOutput>> {
    let Some(source) = frozen else {
        ensure!(checks.is_none(), "missing original drafts");
        return Ok(Vec::new());
    };
    let original: Vec<Task> = read_json(&source.stages.join("plan.json"))?;
    if checks.is_none() && same_or_extended(&original, plan) {
        return (1..original.len()).map(|i| source.draft(i)).collect();
    }
    ensure!(
        original.len() == basic + 1
            && original[..basic] == plan[..basic]
            && original.last() == Some(&Task::Verify),
        "draft stage plan differs from the current patch"
    );
    let mut drafts = (1..=basic)
        .map(|i| source.draft(i))
        .collect::<anyhow::Result<Vec<_>>>()?;
    if let Some(extra) = checks {
        let checked: Vec<Task> = read_json(&extra.stages.join("plan.json"))?;
        ensure!(
            checked.len() > basic + 1 && same_or_extended(&checked, plan),
            "cross-check stage plan differs from the requested plan"
        );
        for (index, draft) in drafts.iter().enumerate() {
            let copy = extra
                .stages
                .join((index + 1).to_string())
                .join("review.json");
            ensure!(
                read_json::<serde_json::Value>(&copy)? == serde_json::to_value(draft)?,
                "cross-check input differs from original draft {}",
                index + 1
            );
        }
        for i in basic + 1..checked.len() {
            drafts.push(extra.draft(i)?);
        }
    }
    Ok(drafts)
}

// This is a routing hint, not a parser or an assertion of a defect. Keep
// deleted declarations too: removing cleanup can change the ownership contract.
fn destructor_changes(repo: &Path) -> anyhow::Result<Vec<String>> {
    let diff = Command::new("git")
        .current_dir(repo)
        .args([
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            r"-G^[[:space:]]*(impl.*[[:space:]]Drop[[:space:]]+for|fn[[:space:]]+drop[[:space:]]*\()",
            "bench-base..HEAD",
            "--",
            "*.rs",
        ])
        .output()?;
    ensure!(
        diff.status.success(),
        "could not enumerate changed destructors"
    );
    Ok(std::str::from_utf8(&diff.stdout)
        .context("non-UTF-8 destructor path")?
        .split_terminator('\0')
        .map(str::to_owned)
        .collect())
}

fn plan(repo: &Path) -> anyhow::Result<Vec<Task>> {
    let diff = Command::new("git")
        .current_dir(repo)
        .args([
            "diff",
            "--numstat",
            "-z",
            "--no-renames",
            "bench-base..HEAD",
            "--",
        ])
        .output()?;
    ensure!(diff.status.success(), "could not enumerate changed files");
    partition(std::str::from_utf8(&diff.stdout).context("non-UTF-8 path in staged review")?)
}

fn partition(numstat: &str) -> anyhow::Result<Vec<Task>> {
    // Keep each file intact. Bound the number of paid sessions even for large imports.
    const MAX_GROUPS: usize = 12;
    const GROUP_LINES: usize = 800;
    const FILE_WEIGHT: usize = GROUP_LINES / 10;
    let mut files = Vec::new();
    for record in numstat.split_terminator('\0') {
        let mut fields = record.splitn(3, '\t');
        let mut count = 0;
        for _ in 0..2 {
            let field = fields.next().context("missing change count")?;
            if field != "-" {
                count += field.parse::<usize>()?;
            }
        }
        let path = fields.next().context("missing change path")?;
        files.push((path, count.max(FILE_WEIGHT)));
    }
    ensure!(!files.is_empty(), "empty patch for staged review");

    // Assign each file by the midpoint of its span in the cumulative weight.
    // This keeps neighbours together and distributes excess work across all
    // groups. A large indivisible file may span multiple empty buckets.
    let weight = files.iter().map(|(_, size)| size).sum::<usize>();
    let width = weight.div_ceil(MAX_GROUPS).max(GROUP_LINES);
    let mut tasks = Vec::new();
    let mut paths = Vec::new();
    let mut offset = 0;
    let mut previous = 0;
    for (path, size) in files {
        let bucket = (offset + size / 2) / width;
        if bucket != previous && !paths.is_empty() {
            tasks.push(Task::Local {
                paths: std::mem::take(&mut paths),
            });
        }
        paths.push(path.to_owned());
        previous = bucket;
        offset += size;
    }
    tasks.push(Task::Local { paths });
    tasks.extend([Task::Integration, Task::Design, Task::Tests, Task::Verify]);
    Ok(tasks)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partition_preserves_paths_and_bounds_paid_sessions() {
        let mut stat = "800\t0\ta b\0-\t-\tb\tc\0".to_owned();
        for i in 0..20 {
            stat.push_str(&format!("8\t900\tf{i}\0"));
        }
        let tasks = partition(&stat).unwrap();
        assert_eq!(tasks.len(), 16);
        // Twenty equal-size large files fit in twelve buckets with at most two
        // large files per bucket. No tail bucket may absorb the whole remainder.
        for task in &tasks {
            if let Task::Local { paths } = task {
                assert!(
                    paths.iter().filter(|path| path.starts_with('f')).count() <= 2,
                    "unbalanced local batch: {paths:?}"
                );
            }
        }
        let paths: Vec<_> = tasks
            .iter()
            .filter_map(|task| match task {
                Task::Local { paths } => Some(paths.as_slice()),
                _ => None,
            })
            .flatten()
            .collect();
        assert_eq!(paths.len(), 22);
        assert_eq!(paths[1], "b\tc");
        assert_eq!(paths[21], "f19");
        assert_eq!(
            tasks[12..],
            [Task::Integration, Task::Design, Task::Tests, Task::Verify]
        );
        assert!(partition("").is_err());
        assert!(partition("1\t2\0").is_err());
    }
}
