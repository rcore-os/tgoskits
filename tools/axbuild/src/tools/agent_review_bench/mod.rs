//! Offline agent-review benchmark orchestration.

use std::{fs, path::PathBuf, time::Instant};

use anyhow::{Context, bail};
use chrono::Utc;
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};

use crate::context;

mod cases;
mod inputs;
mod runner;
mod sandbox;
mod scoring;
mod stages;
mod telemetry;

use cases::{BenchCase, load_cases, prepare_case, select_cases};
use inputs::{Inputs, Versions};
use runner::{AgentKind, AgentOptions, AgentRunner};
use sandbox::ReviewSandbox;
use scoring::{CaseScore, GradeOutput, ReviewOutput, score_review};

const DEFAULT_TIMEOUT_SECS: u64 = 1800;

#[derive(Subcommand, Debug)]
pub(crate) enum Command {
    /// List configured benchmark cases without fetching commits
    List,
    /// Validate cases and their historical Git snapshots without invoking an agent CLI
    Check,
    /// Review and grade selected cases sequentially
    Run(Box<RunArgs>),
}

#[derive(Args, Clone, Debug, PartialEq, Eq)]
pub(crate) struct RunArgs {
    /// Select a case by exact ID; repeat to select more cases
    #[arg(long = "case", value_name = "ID")]
    cases: Vec<String>,
    /// Select every case sourced from a PR; repeat to select more PRs
    #[arg(long = "pr", value_name = "NUMBER")]
    prs: Vec<u64>,
    /// CLI used for review
    #[arg(long, value_enum, default_value_t = AgentKind::Codex)]
    agent: AgentKind,
    /// Codex configuration profile used by the reviewer
    #[arg(long)]
    profile: Option<String>,
    /// Independent grader model (uses the same CLI without the review profile)
    #[arg(long)]
    grader_model: Option<String>,
    /// Optional Codex configuration profile for independent grading
    #[arg(long)]
    grader_profile: Option<String>,
    /// Read project instructions and skills from this Git revision
    #[arg(long)]
    skills_rev: Option<String>,
    /// Model passed unchanged to the reviewer CLI; omit to inherit its configuration
    #[arg(long)]
    model: Option<String>,
    /// Reasoning effort passed unchanged to the reviewer CLI
    #[arg(long, default_value = "high")]
    reasoning_effort: String,
    /// Check implementation, integration, design and tests separately, then verify one report
    #[arg(long)]
    staged: bool,
    /// Check shared state, failure paths, structure and changed Rust destructors independently
    #[arg(long, requires = "staged")]
    cross_check: bool,
    /// Reuse the drafts from a pinned staged run and evaluate any added checks and the final review
    #[arg(long, requires = "staged", value_name = "RUN_DIR")]
    drafts_from: Option<PathBuf>,
    /// Reuse all recorded checks added to the specified original drafts
    #[arg(long, requires_all = ["drafts_from", "cross_check"], value_name = "RUN_DIR")]
    checks_from: Option<PathBuf>,
    /// Explicitly add a named reference absent from frozen inputs, without replacing any
    #[arg(long = "additional-ref", requires = "drafts_from", value_name = "NAME")]
    additional_refs: Vec<String>,
    /// Timeout for each reviewer or grader invocation
    #[arg(long, default_value_t = DEFAULT_TIMEOUT_SECS)]
    timeout_secs: u64,
    /// Fail when total recall is below this percentage
    #[arg(long, value_parser = clap::value_parser!(u8).range(0..=100))]
    min_recall: Option<u8>,
    /// Minimum percentage of blocking defects both found and marked major or critical
    #[arg(long, value_parser = clap::value_parser!(u8).range(0..=100))]
    min_blocking_recall: Option<u8>,
    /// Replay a corrected squash commit for one case and fail on repeated claims
    #[arg(long, conflicts_with_all = ["min_recall", "min_blocking_recall"])]
    control_head: Option<String>,
    /// Artifact directory; relative paths are resolved from the workspace root
    #[arg(long)]
    output: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum Metrics {
    Review {
        caught: usize,
        expected: usize,
        recall_percent: f64,
        blockers: usize,
        correctly_blocked: usize,
        blocking_recall_percent: Option<f64>,
        extra_findings: usize,
    },
    Control {
        repeated_claims: usize,
        extra_findings: usize,
    },
}

impl CaseScore {
    fn metrics(&self, control: bool) -> Metrics {
        if control {
            Metrics::Control {
                repeated_claims: self.caught,
                extra_findings: self.extra_findings,
            }
        } else {
            Metrics::Review {
                caught: self.caught,
                expected: self.expected,
                recall_percent: percentage(self.caught, self.expected),
                blockers: self.blockers,
                correctly_blocked: self.correctly_blocked,
                blocking_recall_percent: (self.blockers > 0)
                    .then(|| percentage(self.correctly_blocked, self.blockers)),
                extra_findings: self.extra_findings,
            }
        }
    }
}

#[derive(Debug, Serialize)]
struct RunSummary {
    generated_at: String,
    inputs: Versions,
    staged: bool,
    cross_check: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    frozen_drafts: Option<stages::DraftOrigin>,
    #[serde(skip_serializing_if = "Option::is_none")]
    frozen_checks: Option<stages::DraftOrigin>,
    reviewer: AgentConfiguration,
    grader: AgentConfiguration,
    timeout_secs: u64,
    min_recall: Option<u8>,
    min_blocking_recall: Option<u8>,
    control_head: Option<String>,
    #[serde(flatten)]
    metrics: Metrics,
    cases: Vec<CaseResult>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
struct AgentConfiguration {
    agent: String,
    profile: Option<String>,
    version: String,
    model: Option<String>,
    reasoning_effort: String,
}

#[derive(Debug, Serialize)]
struct CaseResult {
    case_id: String,
    base: String,
    head: String,
    telemetry: telemetry::Telemetry,
    pr: u64,
    #[serde(flatten)]
    metrics: Metrics,
    review_seconds: f64,
    grade_seconds: f64,
}

pub(crate) async fn execute(command: Command) -> anyhow::Result<()> {
    let workspace_root = context::workspace_root_path()?;
    let all_cases = load_cases(&workspace_root)?;

    match command {
        Command::List => list_cases(&all_cases),
        Command::Check => {
            let inputs = Inputs::prepare(&workspace_root, None)?;
            println!("references: {:?}", inputs.versions.references);
            check_cases(&workspace_root, &all_cases)
        }
        Command::Run(args) => run_cases(&workspace_root, &all_cases, *args).await,
    }
}

fn list_cases(cases: &[BenchCase]) -> anyhow::Result<()> {
    for case in cases {
        println!(
            "{}\tPR #{}\t{} expected\t{}",
            case.id,
            case.pr,
            case.expected.len(),
            case.title
        );
    }
    Ok(())
}

fn check_cases(workspace_root: &std::path::Path, cases: &[BenchCase]) -> anyhow::Result<()> {
    for case in cases {
        prepare_case(workspace_root, case)
            .with_context(|| format!("benchmark case `{}` is invalid", case.id))?;
        println!("checked {} (PR #{})", case.id, case.pr);
    }
    println!("OK: {} agent-review benchmark cases", cases.len());
    Ok(())
}

async fn run_cases(
    workspace_root: &std::path::Path,
    all_cases: &[BenchCase],
    args: RunArgs,
) -> anyhow::Result<()> {
    if args.timeout_secs == 0 {
        bail!("--timeout-secs must be greater than zero");
    }
    let agent = AgentRunner::discover(args.agent)?;
    run_cases_with_runner(workspace_root, all_cases, args, &agent).await
}

async fn run_cases_with_runner(
    workspace_root: &std::path::Path,
    all_cases: &[BenchCase],
    args: RunArgs,
    agent: &AgentRunner,
) -> anyhow::Result<()> {
    if args.timeout_secs == 0 {
        bail!("--timeout-secs must be greater than zero");
    }

    let selected = select_cases(all_cases, &args.cases, &args.prs)?;
    if args.control_head.is_some() && selected.len() != 1 {
        bail!("--control-head requires exactly one case");
    }
    let output_dir = resolve_output_dir(workspace_root, args.output.as_deref());
    if output_dir.join("inputs.json").exists() || output_dir.join("summary.json").exists() {
        bail!("benchmark output already exists, choose another --output directory");
    }
    fs::create_dir_all(&output_dir).with_context(|| {
        format!(
            "failed to create benchmark artifact directory {}",
            output_dir.display()
        )
    })?;

    let options = resolve_agent_options(&args);
    if agent.kind() != AgentKind::Codex && (args.profile.is_some() || args.grader_profile.is_some())
    {
        bail!("--profile and --grader-profile require Codex");
    }
    let grading = if args.grader_model.is_some() || args.grader_profile.is_some() {
        AgentOptions {
            profile: args.grader_profile.clone(),
            model: args.grader_model.clone(),
            ..options.clone()
        }
    } else {
        options.clone()
    };
    let inputs = Inputs::prepare(workspace_root, args.skills_rev.as_deref())?;
    let original_refs = inputs.versions.original_references(&args.additional_refs)?;
    let source = args
        .drafts_from
        .as_ref()
        .map(|path| stages::DraftSource::open(workspace_root.join(path), &original_refs, None))
        .transpose()?;
    let checks = args
        .checks_from
        .as_ref()
        .map(|path| {
            let original = source
                .as_ref()
                .context("--checks-from requires --drafts-from")?;
            stages::DraftSource::open(
                workspace_root.join(path),
                &original_refs,
                Some(&original.origin),
            )
        })
        .transpose()?;
    write_json(&output_dir.join("inputs.json"), &inputs.versions)?;
    let version = agent.version()?;

    let mut total = CaseScore::default();
    let mut results = Vec::with_capacity(selected.len());
    for case in selected {
        println!("reviewing {} (PR #{})", case.id, case.pr);
        prepare_case(workspace_root, case)?;
        let control = args
            .control_head
            .as_deref()
            .map(|head| cases::control_case(workspace_root, case, head))
            .transpose()?;
        let case = control.as_ref().unwrap_or(case);
        let case_dir = output_dir.join(&case.id);
        fs::create_dir_all(&case_dir)?;

        let sandbox = ReviewSandbox::create(workspace_root, &inputs.skills, case)?;
        inputs.attach(sandbox.repo())?;
        let review_path = case_dir.join("review.json");
        let review_started = Instant::now();
        let telemetry = if args.staged {
            let frozen = source.as_ref().map(|s| s.for_case(case)).transpose()?;
            let added = checks.as_ref().map(|s| s.for_case(case)).transpose()?;
            stages::review(
                agent,
                &sandbox,
                &case_dir,
                &options,
                frozen.as_ref(),
                added.as_ref(),
                args.cross_check,
            )
            .await
        } else {
            agent.review(&sandbox, &review_path, &options).await
        }
        .with_context(|| format!("reviewer failed for `{}`", case.id))?;
        inputs.detach(sandbox.repo())?;
        let review_seconds = review_started.elapsed().as_secs_f64();
        let review = read_json::<ReviewOutput>(&review_path)?;

        let grade_path = case_dir.join("grade.json");
        let grade_started = Instant::now();
        agent
            .grade(case, &review.findings, &grade_path, &grading)
            .await
            .with_context(|| format!("grader failed for `{}`", case.id))?;
        let grade_seconds = grade_started.elapsed().as_secs_f64();
        let grade = read_json::<GradeOutput>(&grade_path)?;
        let score = score_review(case, &review, &grade)?;
        total.caught += score.caught;
        total.expected += score.expected;
        total.extra_findings += score.extra_findings;
        total.blockers += score.blockers;
        total.correctly_blocked += score.correctly_blocked;
        let result = CaseResult {
            case_id: case.id.clone(),
            pr: case.pr,
            base: case.base.clone(),
            head: case.head.clone(),
            telemetry,
            metrics: score.metrics(control.is_some()),
            review_seconds,
            grade_seconds,
        };
        write_json(&case_dir.join("result.json"), &result)?;
        if control.is_none() {
            println!(
                "  recall {}/{}, blocking {}/{}, extra findings {}",
                score.caught,
                score.expected,
                score.correctly_blocked,
                score.blockers,
                score.extra_findings
            );
        }
        results.push(result);
    }

    let summary = RunSummary {
        inputs: inputs.versions,
        generated_at: Utc::now().to_rfc3339(),
        staged: args.staged,
        cross_check: args.cross_check,
        frozen_drafts: source.map(|s| s.origin),
        frozen_checks: checks.map(|s| s.origin),
        reviewer: agent_configuration(agent, &version, &options),
        grader: agent_configuration(agent, &version, &grading),
        timeout_secs: args.timeout_secs,
        min_recall: args.min_recall,
        min_blocking_recall: args.min_blocking_recall,
        control_head: args.control_head.clone(),
        metrics: total.metrics(args.control_head.is_some()),
        cases: results,
    };
    write_json(&output_dir.join("summary.json"), &summary)?;
    println!("artifacts: {}", output_dir.display());
    match summary.metrics {
        Metrics::Control {
            repeated_claims,
            extra_findings,
        } => {
            println!(
                "control: {repeated_claims} repeated claims, {extra_findings} unmatched findings"
            );
            if repeated_claims > 0 {
                bail!("reviewer reported an expected defect on the corrected control");
            }
        }
        Metrics::Review {
            caught,
            expected,
            recall_percent,
            blockers,
            correctly_blocked,
            blocking_recall_percent,
            extra_findings,
        } => {
            println!(
                "agent-review recall: {caught}/{expected} ({recall_percent:.1}%); blocking: \
                 {correctly_blocked}/{blockers}; extra findings: {extra_findings}"
            );
            if let Some(recall) = blocking_recall_percent
                && recall_gate_failed(recall, args.min_blocking_recall)
            {
                bail!("blocking recall {recall:.1}% is below the requested gate");
            }
            if recall_gate_failed(recall_percent, args.min_recall) {
                bail!("agent-review recall {recall_percent:.1}% is below the requested gate");
            }
        }
    }
    Ok(())
}

fn resolve_agent_options(args: &RunArgs) -> AgentOptions {
    AgentOptions {
        profile: args.profile.clone(),
        model: args.model.clone(),
        reasoning_effort: args.reasoning_effort.clone(),
        timeout_secs: args.timeout_secs,
    }
}

fn resolve_output_dir(
    workspace_root: &std::path::Path,
    output: Option<&std::path::Path>,
) -> PathBuf {
    if let Some(output) = output {
        return if output.is_absolute() {
            output.to_path_buf()
        } else {
            workspace_root.join(output)
        };
    }
    let run_id = Utc::now().format("%Y%m%d-%H%M%S-%3fZ");
    workspace_root
        .join("target/agent-review-bench")
        .join(run_id.to_string())
}

fn agent_configuration(
    runner: &AgentRunner,
    version: &str,
    options: &AgentOptions,
) -> AgentConfiguration {
    AgentConfiguration {
        profile: options.profile.clone(),
        agent: runner.kind().as_str().to_string(),
        version: version.to_string(),
        model: options.model.clone(),
        reasoning_effort: options.reasoning_effort.clone(),
    }
}

fn recall_gate_failed(recall_percent: f64, min_recall: Option<u8>) -> bool {
    min_recall.is_some_and(|minimum| recall_percent < f64::from(minimum))
}

fn percentage(numerator: usize, denominator: usize) -> f64 {
    if denominator == 0 {
        0.0
    } else {
        100.0 * numerator as f64 / denominator as f64
    }
}

fn read_json<T: serde::de::DeserializeOwned>(path: &std::path::Path) -> anyhow::Result<T> {
    let text =
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("invalid JSON in {}", path.display()))
}

fn write_json(path: &std::path::Path, value: &impl Serialize) -> anyhow::Result<()> {
    let mut text = serde_json::to_string_pretty(value)?;
    text.push('\n');
    fs::write(path, text).with_context(|| format!("failed to write {}", path.display()))
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command as ProcessCommand};

    use clap::Parser;

    use super::*;
    #[cfg(unix)]
    use crate::tools::agent_review_bench::cases::{ExpectedFinding, Severity};

    #[derive(Parser)]
    struct TestCli {
        #[command(subcommand)]
        command: Command,
    }

    #[cfg(unix)]
    #[test]
    fn pinned_sources_are_reused_outside_the_review_history() {
        use std::os::unix::fs::symlink;

        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path();
        let case = create_test_case(root);
        symlink("../outside", root.join("external")).unwrap();
        symlink("src/lib.rs", root.join("internal")).unwrap();
        git(root, &["add", "internal", "external"]);
        git(root, &["commit", "--quiet", "-m", "links"]);
        let head = git_output(root, &["rev-parse", "HEAD"]);
        fs::write(root.join("AGENTS.md"), "uncommitted rules").unwrap();
        fs::write(root.join("src/lib.rs"), "uncommitted data").unwrap();
        fs::write(root.join("local"), "local data").unwrap();
        let vars = [
            ("AGENT_REVIEW_REF_FIRST".into(), root.as_os_str().to_owned()),
            (
                "AGENT_REVIEW_REF_SECOND".into(),
                root.as_os_str().to_owned(),
            ),
            ("AGENT_REVIEW_REV_SECOND".into(), case.base.clone().into()),
        ];
        let inputs = Inputs::from_vars(root, Some(&case.base), vars.into_iter()).unwrap();
        assert_eq!(inputs.versions.references["first"], head);
        assert_eq!(inputs.versions.references["second"], case.base);
        git(root, &["add", "src/lib.rs"]);
        git(root, &["commit", "--quiet", "-m", "move HEAD"]);
        let sandbox = ReviewSandbox::create(root, &inputs.skills, &case).unwrap();
        let repo = sandbox.repo();
        assert_eq!(
            fs::read_to_string(repo.join("AGENTS.md")).unwrap(),
            "current rules\n"
        );
        for _ in 0..2 {
            inputs.attach(repo).unwrap();
            let context = repo.join(".agent-review-context");
            let versions = fs::read_to_string(context.join("references.json")).unwrap();
            assert!(versions.contains(&head));
            assert!(!versions.contains(root.to_str().unwrap()));
            let first = context.join("refs/first");
            assert_eq!(
                fs::read_to_string(first.join("internal")).unwrap(),
                "pub fn value() -> u8 { 2 }\n"
            );
            assert!(
                first
                    .join("internal")
                    .metadata()
                    .unwrap()
                    .permissions()
                    .readonly()
            );
            assert_eq!(
                fs::read_to_string(context.join("refs/second/src/lib.rs")).unwrap(),
                "pub fn value() -> u8 { 1 }\n"
            );
            for name in [
                "external",
                ".git",
                "AGENTS.md",
                "CLAUDE.md",
                ".agents",
                "local",
            ] {
                assert!(first.join(name).symlink_metadata().is_err());
            }
            assert_eq!(git_output(repo, &["status", "--porcelain"]), "");
            assert!(!git_output(repo, &["ls-files"]).contains(".agent-review-context/refs"));
            inputs.detach(repo).unwrap();
        }
        assert_eq!(
            fs::read_to_string(root.join("AGENTS.md")).unwrap(),
            "uncommitted rules"
        );
        assert!(cases::control_case(root, &case, &head).is_err());
        assert_eq!(
            cases::control_case(root, &case, &git_output(root, &["rev-parse", "HEAD"]))
                .unwrap()
                .base,
            head
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_invalid_sources_and_dangling_revisions() {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path();
        let dir = root.to_str().unwrap();
        let prepare = |vars: Vec<(&str, &str)>| {
            Inputs::from_vars(
                root,
                None,
                vars.into_iter().map(|(k, v)| (k.into(), v.into())),
            )
        };
        assert!(prepare(vec![("AGENT_REVIEW_REF_X", dir)]).is_err());
        create_test_case(root);
        for vars in [
            vec![("AGENT_REVIEW_REF_../X", dir)],
            vec![("AGENT_REVIEW_REF_", "")],
            vec![("AGENT_REVIEW_REF_X", "")],
            vec![("AGENT_REVIEW_REV_X", "HEAD")],
            vec![
                ("AGENT_REVIEW_REF_X", dir),
                ("AGENT_REVIEW_REV_X", "missing"),
            ],
            vec![("AGENT_REVIEW_REF_X", dir), ("AGENT_REVIEW_REV_X", "")],
        ] {
            assert!(prepare(vars).is_err());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn mock_agents_write_artifacts_and_reject_invalid_json() {
        let workspace = tempfile::tempdir().unwrap();
        let case = create_test_case(workspace.path());
        let output = workspace.path().join("artifacts");
        let program = workspace.path().join("mock-codex");
        write_mock_agent(
            &program,
            r#"{"summary":"found one issue","findings":[{"title":"caught","body":"body","path":"src/lib.rs","line":1,"severity":"major"},{"title":"extra","body":"body","path":"src/lib.rs","line":1,"severity":"minor"}]}"#,
            r#"{"matches":[{"expected_id":"sample-finding","finding_indices":[0],"reason":"same defect"}]}"#,
        );
        let claude = AgentRunner::from_program(AgentKind::Claude, program.clone());
        let args = test_run_args(output.clone());

        run_cases_with_runner(workspace.path(), std::slice::from_ref(&case), args, &claude)
            .await
            .unwrap();

        let case_dir = output.join(&case.id);
        for artifact in [
            case_dir.join("review.json"),
            case_dir.join("grade.json"),
            case_dir.join("result.json"),
            output.join("summary.json"),
        ] {
            assert!(
                artifact.is_file(),
                "missing artifact {}",
                artifact.display()
            );
        }
        let summary = read_json::<serde_json::Value>(&output.join("summary.json")).unwrap();
        assert_eq!(summary["caught"], 1);
        assert_eq!(summary["expected"], 1);
        assert_eq!(summary["correctly_blocked"], 1);
        assert_eq!(summary["blocking_recall_percent"], 100.0);
        assert_eq!(summary["cases"][0]["telemetry"]["input_tokens"], 23);
        assert_eq!(summary["extra_findings"], 1);
        assert_eq!(summary["timeout_secs"], 30);
        assert_eq!(summary["reviewer"]["agent"], "claude");
        assert_eq!(summary["reviewer"]["model"], "mock model");
        assert_eq!(summary["reviewer"]["reasoning_effort"], "custom effort");
        assert_eq!(summary["grader"], summary["reviewer"]);
        let captured_args = fs::read_to_string(format!("{}.args", program.display())).unwrap();
        assert!(
            captured_args
                .lines()
                .any(|s| s == "/review-single-pr offline-benchmark")
        );
        assert!(captured_args.contains("--append-system-prompt\n"));
        assert_eq!(captured_args.matches("禁止启动应用").count(), 1);
        assert_eq!(
            captured_args
                .matches("You are grading one offline code-review case")
                .count(),
            1
        );
        let grader_files = fs::read_to_string(format!("{}.files", program.display())).unwrap();
        assert!(grader_files.contains("known_findings.json"));
        assert!(grader_files.contains("candidate_findings.json"));
        assert!(!grader_files.contains("review.json"));
        assert!(!grader_files.contains("expected.json"));

        let reverse_output = workspace.path().join("reverse-artifacts");
        let mut reverse_args = test_run_args(reverse_output.clone());
        reverse_args.agent = AgentKind::Codex;
        let codex = AgentRunner::from_program(AgentKind::Codex, program.clone());
        run_cases_with_runner(
            workspace.path(),
            std::slice::from_ref(&case),
            reverse_args,
            &codex,
        )
        .await
        .unwrap();
        let reverse_summary =
            read_json::<serde_json::Value>(&reverse_output.join("summary.json")).unwrap();
        assert_eq!(reverse_summary["reviewer"]["agent"], "codex");
        assert_eq!(reverse_summary["grader"], reverse_summary["reviewer"]);
        assert_eq!(reverse_summary["caught"], 1);
        let captured_args = fs::read_to_string(format!("{}.args", program.display())).unwrap();
        assert!(captured_args.contains("\n\n$review-single-pr offline-benchmark\n"));
        assert_eq!(captured_args.matches("禁止启动应用").count(), 2);

        let mut control = test_run_args(workspace.path().join("control"));
        fs::write(
            workspace.path().join("src/lib.rs"),
            "pub fn value() -> u8 { 3 }\n",
        )
        .unwrap();
        git(workspace.path(), &["commit", "-q", "-am", "correction"]);
        control.control_head = Some(git_output(workspace.path(), &["rev-parse", "HEAD"]));
        let error = run_cases_with_runner(
            workspace.path(),
            std::slice::from_ref(&case),
            control,
            &claude,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("corrected control"));
        let control =
            read_json::<serde_json::Value>(&workspace.path().join("control/summary.json")).unwrap();
        assert_eq!(control["repeated_claims"], 1);
        assert!(control.get("recall_percent").is_none());

        let mut downgrade = test_run_args(workspace.path().join("downgrade"));
        downgrade.min_blocking_recall = Some(100);
        downgrade.min_recall = Some(100);
        write_mock_agent(
            &program,
            r#"{"summary":"underestimated","findings":[{"title":"caught","body":"body","path":"src/lib.rs","line":1,"severity":"minor"}]}"#,
            r#"{"matches":[{"expected_id":"sample-finding","finding_indices":[0],"reason":"same defect"}]}"#,
        );
        let error = run_cases_with_runner(
            workspace.path(),
            std::slice::from_ref(&case),
            downgrade,
            &claude,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("blocking recall 0.0%"));

        write_mock_agent(
            &program,
            "not JSON",
            r#"{"matches":[{"expected_id":"sample-finding","finding_indices":[],"reason":"missed"}]}"#,
        );
        let invalid_output = workspace.path().join("invalid-artifacts");
        let error = run_cases_with_runner(
            workspace.path(),
            &[case],
            test_run_args(invalid_output),
            &claude,
        )
        .await
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("invalid JSON"),
            "unexpected error: {error:#}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn staged_review_grades_only_the_verified_output() {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path();
        let mut case = create_test_case(root);
        fs::write(
            root.join("src/guard.rs"),
            "struct Guard;\nimpl Drop for Guard {\n    fn drop(&mut self) {}\n}\n",
        )
        .unwrap();
        git(root, &["add", "src/guard.rs"]);
        git(root, &["commit", "--quiet", "-m", "introduce a guard"]);
        case.head = git_output(root, &["rev-parse", "HEAD"]);
        let program = root.join("mock-codex");
        let agent = AgentRunner::from_program(AgentKind::Codex, program.clone());
        write_mock_agent(
            &program,
            r#"{"summary":"retracted","findings":[]}"#,
            r#"{"matches":[{"expected_id":"sample-finding","finding_indices":[],"reason":"absent"}]}"#,
        );
        let mut args = test_run_args(root.join("unsupported"));
        args.staged = true;
        let error = run_cases_with_runner(root, std::slice::from_ref(&case), args.clone(), &agent)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("does not support --staged"));
        let refs = root.join(".agents/skills/review-single-pr/references");
        fs::create_dir_all(&refs).unwrap();
        fs::write(refs.join("stages.md"), "stage instructions").unwrap();
        fs::write(refs.join("cross-check.md"), "check instructions").unwrap();
        git(root, &["add", ".agents"]);
        git(root, &["commit", "--quiet", "-m", "staged skill"]);
        args.skills_rev = Some("HEAD".into());
        let output = root.join("staged");
        args.output = Some(output.clone());
        run_cases_with_runner(root, std::slice::from_ref(&case), args.clone(), &agent)
            .await
            .unwrap();
        let summary = read_json::<serde_json::Value>(&output.join("summary.json")).unwrap();
        assert_eq!(summary["staged"], true);
        assert_eq!(summary["caught"], 0);
        assert_eq!(summary["extra_findings"], 0);
        assert_eq!(summary["cases"][0]["telemetry"]["input_tokens"], 50);
        let calls = fs::read_to_string(format!("{}.args", program.display())).unwrap();
        assert_eq!(
            calls.matches("$review-single-pr offline-benchmark").count(),
            5
        );
        assert_eq!(calls.matches("禁止启动应用").count(), 5);
        assert_eq!(
            calls
                .matches("You are grading one offline code-review case")
                .count(),
            1
        );
        let artifacts = output.join(&case.id);
        for stage in 1..=4 {
            let draft =
                read_json::<ReviewOutput>(&artifacts.join(format!("stages/{stage}/review.json")))
                    .unwrap();
            assert_eq!(draft.findings.len(), 1);
        }
        assert!(
            read_json::<ReviewOutput>(&artifacts.join("review.json"))
                .unwrap()
                .findings
                .is_empty()
        );

        // The source report and grade must play no role in the new review.
        fs::remove_file(artifacts.join("review.json")).unwrap();
        fs::remove_file(artifacts.join("grade.json")).unwrap();
        let replay = root.join("verify-only");
        args.drafts_from = Some(output.clone());
        args.output = Some(replay.clone());
        run_cases_with_runner(root, std::slice::from_ref(&case), args.clone(), &agent)
            .await
            .unwrap();
        let replayed = read_json::<serde_json::Value>(&replay.join("summary.json")).unwrap();
        assert_eq!(replayed["frozen_drafts"]["inputs"], summary["inputs"]);
        assert_eq!(replayed["cases"][0]["telemetry"]["input_tokens"], 10);
        assert_eq!(replayed["caught"], 0);
        let calls = fs::read_to_string(program.with_extension("args")).unwrap();
        assert_eq!(
            calls.matches("$review-single-pr offline-benchmark").count(),
            6
        );
        let checked = root.join("checked");
        let mut extra = args.clone();
        extra.cross_check = true;
        extra.output = Some(checked.clone());
        fs::write(program.with_extension("extra"), "").unwrap();
        run_cases_with_runner(root, std::slice::from_ref(&case), extra, &agent)
            .await
            .unwrap();
        let mut combined = args.clone();
        combined.cross_check = true;
        combined.checks_from = Some(checked.clone());
        let verified = root.join("verified");
        combined.output = Some(verified.clone());
        run_cases_with_runner(root, std::slice::from_ref(&case), combined.clone(), &agent)
            .await
            .unwrap();
        let grading_calls = || {
            fs::read_to_string(program.with_extension("args"))
                .unwrap()
                .matches("You are grading one offline code-review case")
                .count()
        };
        assert_eq!(grading_calls(), 4);
        // A newer skill can extend the three frozen checks. It must actually
        // run the new inspection before asking for the single final verdict.
        fs::write(refs.join("destruction.md"), "trace implicit exits").unwrap();
        git(root, &["add", ".agents"]);
        git(root, &["commit", "--quiet", "-m", "inspect implicit exits"]);
        let extended = root.join("extended");
        let mut latest = combined.clone();
        latest.output = Some(extended.clone());
        run_cases_with_runner(root, std::slice::from_ref(&case), latest, &agent)
            .await
            .unwrap();
        let plan =
            read_json::<serde_json::Value>(&extended.join(&case.id).join("stages/plan.json"))
                .unwrap();
        assert_eq!(
            plan[7],
            serde_json::json!({"task":"destruction","paths":["src/guard.rs"]})
        );
        let updated = read_json::<serde_json::Value>(&extended.join("summary.json")).unwrap();
        assert_eq!(updated["cases"][0]["telemetry"]["input_tokens"], 20);
        assert_eq!(grading_calls(), 5);
        fs::remove_file(program.with_extension("extra")).unwrap();
        fs::write(checked.join(&case.id).join("stages/1/review.json"), "{}").unwrap();
        combined.output = Some(root.join("different-input"));
        let error = run_cases_with_runner(root, std::slice::from_ref(&case), combined, &agent)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("differs from original draft"));
        let result = read_json::<serde_json::Value>(&verified.join("summary.json")).unwrap();
        let checked = read_json::<serde_json::Value>(&checked.join("summary.json")).unwrap();
        assert_eq!(
            result["frozen_checks"]["generated_at"],
            checked["generated_at"]
        );
        assert_eq!(result["cases"][0]["telemetry"]["input_tokens"], 10);
        assert_eq!(checked["cross_check"], true);
        assert_eq!(checked["cases"][0]["telemetry"]["input_tokens"], 40);
        assert_eq!(checked["caught"], 0);
        let Command::Run(extra) = TestCli::try_parse_from([
            "bench",
            "run",
            "--staged",
            "--drafts-from",
            output.to_str().unwrap(),
            "--additional-ref",
            "deps",
            "--output",
            root.join("missing-ref").to_str().unwrap(),
        ])
        .unwrap()
        .command
        else {
            unreachable!();
        };
        let error = run_cases_with_runner(root, std::slice::from_ref(&case), *extra, &agent)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("missing additional reference"));
        let mut versions = Inputs::prepare(root, None).unwrap().versions;
        assert!(stages::DraftSource::open(replay, &versions.references, None).is_err());
        versions
            .references
            .insert("linux".into(), case.head.clone());
        assert!(stages::DraftSource::open(output.clone(), &versions.references, None).is_err());
        let additional = ["LINUX".to_owned()];
        let original = versions.original_references(&additional).unwrap();
        stages::DraftSource::open(output.clone(), &original, None).unwrap();
        assert_eq!(versions.references["linux"], case.head);
        assert!(
            versions
                .original_references(&["linux".into(), "LINUX".into()])
                .is_err()
        );
        versions
            .references
            .insert("other".into(), case.base.clone());
        let undeclared = versions.original_references(&additional).unwrap();
        assert!(stages::DraftSource::open(output, &undeclared, None).is_err());
        let plan = artifacts.join("stages/plan.json");
        fs::write(&plan, "[]").unwrap();
        args.output = Some(root.join("different-plan"));
        let error = run_cases_with_runner(root, std::slice::from_ref(&case), args.clone(), &agent)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("draft stage plan differs"));

        args.drafts_from = None;
        fs::write(program.with_extension("ignore-drafts"), "").unwrap();
        args.output = Some(root.join("missing-evidence"));
        let error = run_cases_with_runner(root, &[case], args, &agent)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("drafts.json"));
        assert_eq!(grading_calls(), 5);
    }

    #[cfg(unix)]
    fn create_test_case(workspace: &Path) -> BenchCase {
        fs::write(workspace.join("AGENTS.md"), "current rules\n").unwrap();
        fs::write(workspace.join("CLAUDE.md"), "see AGENTS.md\n").unwrap();
        fs::create_dir_all(workspace.join(".agents/skills/review-single-pr")).unwrap();
        fs::write(
            workspace.join(".agents/skills/review-single-pr/SKILL.md"),
            "current review skill\n",
        )
        .unwrap();
        fs::create_dir_all(workspace.join(".agents/skills/rust-code-quality")).unwrap();
        fs::write(
            workspace.join(".agents/skills/rust-code-quality/SKILL.md"),
            "current code-quality skill\n",
        )
        .unwrap();
        git(workspace, &["init", "--quiet"]);
        git(workspace, &["config", "user.name", "test"]);
        git(workspace, &["config", "user.email", "test@invalid"]);
        fs::create_dir_all(workspace.join("src")).unwrap();
        fs::write(workspace.join("src/lib.rs"), "pub fn value() -> u8 { 1 }\n").unwrap();
        git(workspace, &["add", "--all"]);
        git(workspace, &["commit", "--quiet", "-m", "base"]);
        let base = git_output(workspace, &["rev-parse", "HEAD"]);

        fs::write(workspace.join("src/lib.rs"), "pub fn value() -> u8 { 2 }\n").unwrap();
        git(workspace, &["add", "--all"]);
        git(workspace, &["commit", "--quiet", "-m", "head"]);
        let head = git_output(workspace, &["rev-parse", "HEAD"]);

        // Keep the benchmark snapshot distinct from the mutable test workspace
        // where mock runners write artifacts during repeated invocations.
        fs::write(workspace.join("workspace-state.txt"), "test workspace\n").unwrap();
        git(workspace, &["add", "--all"]);
        git(
            workspace,
            &["commit", "--quiet", "-m", "test workspace state"],
        );

        BenchCase {
            id: "0001-sample".into(),
            pr: 1,
            title: "sample change".into(),
            remote: "https://example.invalid/repo.git".into(),
            base,
            head,
            source: "secret source".into(),
            expected: vec![ExpectedFinding {
                id: "sample-finding".into(),
                path: "src/lib.rs".into(),
                line: 1,
                severity: Severity::Major,
                description: "secret answer".into(),
            }],
        }
    }

    #[cfg(unix)]
    fn test_run_args(output: PathBuf) -> RunArgs {
        RunArgs {
            cases: Vec::new(),
            prs: Vec::new(),
            agent: AgentKind::Claude,
            profile: None,
            grader_profile: None,
            grader_model: None,
            skills_rev: None,
            model: Some("mock model".into()),
            reasoning_effort: "custom effort".into(),
            staged: false,
            cross_check: false,
            drafts_from: None,
            checks_from: None,
            additional_refs: Vec::new(),
            timeout_secs: 30,
            min_recall: None,
            min_blocking_recall: None,
            control_head: None,
            output: Some(output),
        }
    }

    #[cfg(unix)]
    fn write_mock_agent(program: &Path, review: &str, grade: &str) {
        let script = format!(
            r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo 'codex-cli mock'; exit 0; fi
printf '%s\n' "$@" >> "$0.args"
output=
while [ "$#" -gt 0 ]; do
    case "$1" in
        --output-last-message|-o) shift; output=$1 ;;
    esac
    shift
done
if [ -f known_findings.json ]; then
    ls -1 > "$0.files"
    payload='{grade}'
elif [ -f .agent-review-context/stage.json ]; then
    set -eu
    test -z "$(git status --porcelain)"
    test ! -e known_findings.json
    if grep -q '"verify"' .agent-review-context/stage.json; then
        grep -q '"task": "verify"' .agent-review-context/stage.json
        count=4
        if [ -f "$0.extra" ]; then count=7; fi
        if [ -f "$0.extra" ] && [ -f .agents/skills/review-single-pr/references/destruction.md ]; then count=8; fi
        test "$(grep -c 'L1 Major caught' .agent-review-context/stage.json)" = "$count"
        test "$(grep -c 'draft-only' .agent-review-context/stage.json || true)" = 0
        test "$(grep -c draft-only .agent-review-context/drafts.json)" = "$count"
        payload='{review}'
    else
        test ! -e .agent-review-context/drafts.json
        ! grep -q 'by_file' .agent-review-context/stage.json || exit 1
        payload='{{"summary":"draft-only","findings":[{{"title":"caught","body":"body","path":"src/lib.rs","line":1,"severity":"major"}}]}}'
    fi
else
    payload='{review}'
fi
if [ -n "$output" ]; then
    printf '%s\n' "$payload" > "$output"
    if [ -f .agent-review-context/stage.json ]; then
        echo '{{"type":"item.completed","item":{{"type":"command_execution","command":"cat .agent-review-context/stage.json","aggregated_output":"\u0022task\u0022","exit_code":0}}}}'
    fi
    if [ -f .agent-review-context/drafts.json ] && [ ! -f "$0.ignore-drafts" ]; then
        echo '{{"type":"item.completed","item":{{"type":"command_execution","command":"cat .agent-review-context/drafts.json","aggregated_output":"\u0022findings\u0022","exit_code":0}}}}'
    fi
    echo '{{"type":"turn.completed","usage":{{"input_tokens":10}}}}'
    echo '{{"type":"item.completed","item":{{"type":"command_execution","command":"git diff bench-base..HEAD","aggregated_output":"diff --git a/x b/x","exit_code":0}}}}'
else
    printf '{{"structured_output":%s,"usage":{{"input_tokens":10,"cache_read_input_tokens":8,"cache_creation_input_tokens":5}}}}\n' "$payload"
fi
"#
        );
        fs::write(program, script).unwrap();
        fs::set_permissions(program, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    fn git(workspace: &Path, args: &[&str]) {
        assert!(
            ProcessCommand::new("git")
                .current_dir(workspace)
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    }

    #[cfg(unix)]
    fn git_output(workspace: &Path, args: &[&str]) -> String {
        let output = ProcessCommand::new("git")
            .current_dir(workspace)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap().trim().into()
    }
}
