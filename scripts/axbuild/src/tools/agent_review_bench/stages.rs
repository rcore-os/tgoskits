//! Keep review drafts independent. Only the final reviewer sees the drafts.
//! The plan depends exclusively on the synthetic patch, never the case metadata.
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
    process::Command,
    time::Instant,
};

use anyhow::{Context, ensure};
use serde::Serialize;

use super::{
    read_json,
    runner::{AgentOptions, AgentRunner},
    sandbox::ReviewSandbox,
    scoring::ReviewOutput,
    telemetry::Telemetry,
    write_json,
};

#[derive(Serialize, Debug, PartialEq)]
#[serde(tag = "task", rename_all = "lowercase")]
enum Task {
    Local { paths: Vec<String> },
    Integration,
    Design,
    Tests,
    Verify,
}

pub(super) async fn review(
    agent: &AgentRunner,
    sandbox: &ReviewSandbox,
    case_dir: &Path,
    options: &AgentOptions,
) -> anyhow::Result<Telemetry> {
    let repo = sandbox.repo();
    ensure!(
        repo.join(".agents/skills/review-single-pr/references/stages.md")
            .is_file(),
        "selected review skill does not support --staged"
    );
    let plan = plan(repo)?;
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
        println!("  review stage {}/{}", index + 1, plan.len());
        let dir = artifacts.join((index + 1).to_string());
        fs::create_dir(&dir)?;
        write_json(&context.join("stage.json"), task)?;
        let path = if *task == Task::Verify {
            write_json(&context.join("drafts.json"), &drafts)?;
            case_dir.join("review.json")
        } else {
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
        usage.require_context("stage.json")?;
        if *task == Task::Verify {
            usage.require_context("drafts.json")?;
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
