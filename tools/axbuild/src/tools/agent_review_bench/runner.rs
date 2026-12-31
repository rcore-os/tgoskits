use std::{
    fs,
    path::{Path, PathBuf},
    process::Stdio,
};

use anyhow::{Context, bail};
use clap::ValueEnum;
use tempfile::tempdir;
use tokio::process::Command;

use super::{
    cases::BenchCase,
    sandbox::ReviewSandbox,
    scoring::ReviewFinding,
    telemetry::{self, Telemetry},
};
use crate::support::process::{retry_text_file_busy, run_process};

const CODEX_REVIEW_PROMPT: &str = "$review-single-pr offline-benchmark";
const CLAUDE_REVIEW_PROMPT: &str = "/review-single-pr offline-benchmark";
const STATIC_REVIEW: &str = "本次是离线基准，只做静态审查。即使直接修改 \
                             apps/**，也禁止启动应用、构建或运行任何测试、执行项目脚本、启动 QEMU \
                             或连接设备。在线审查的应用验证例外不适用。只读补丁、\
                             仓库源码与随附参考资料，依据代码说明行为，不得声称已做运行验证。";
const GRADE_PROMPT: &str =
    "You are grading one offline code-review case. Read only `known_findings.json` and \
     `candidate_findings.json` in the current directory. For every known finding, decide whether \
     one or more candidate findings identify the same underlying defect or material risk. \
     Different wording, anchors, omitted consequences, and different or absent remediation are \
     acceptable; exact numbers, PR references, and historical context are not required. Candidate \
     findings may jointly cover one known finding. Generic advice, mere proximity, or a different \
     issue does not match. Return exactly one match object per known finding ID. \
     `finding_indices` are zero-based indices in `candidate_findings.json` and must contain every \
     candidate used to support the match, or be empty when missed. Do not inspect any other paths.";
const GRADE_SCHEMA: &str = include_str!("assets/grade.schema.json");

const CLAUDE_COMMON_ARGS: &[&str] = &[
    "-p",
    "--no-session-persistence",
    "--output-format",
    "json",
    "--strict-mcp-config",
    "--mcp-config",
    r#"{"mcpServers":{}}"#,
    "--no-chrome",
    "--permission-mode",
    "dontAsk",
];
const CLAUDE_REVIEW_SETTING_SOURCES: &str = "user,project";
const CLAUDE_REVIEW_SETTINGS: &str = r#"{
    "disableAllHooks": true,
    "disableAgentView": true,
    "disableSkillShellExecution": true,
    "env": {
        "CLAUDE_CODE_DISABLE_AUTO_MEMORY": "1",
        "CLAUDE_CODE_DISABLE_BACKGROUND_TASKS": "1",
        "CLAUDE_CODE_DISABLE_CLAUDE_MDS": "1",
        "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1",
        "CLAUDE_CODE_DISABLE_OFFICIAL_MARKETPLACE_AUTOINSTALL": "1"
    }
}"#;
const CLAUDE_GRADE_ARGS: &[&str] = &["--safe-mode"];
const CLAUDE_REVIEW_TOOLS: &str = "Bash,Read,Glob,Grep,Skill";
const CLAUDE_REVIEW_ALLOWED_TOOLS: &[&str] = &[
    "Skill",
    "Read",
    "Glob",
    "Grep",
    "Bash(git diff *)",
    "Bash(git show *)",
    "Bash(git status *)",
    "Bash(git log *)",
    "Bash(git grep *)",
];
const CLAUDE_GRADE_TOOLS: &str = "Read";
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub(super) enum AgentKind {
    #[default]
    Codex,
    Claude,
}

impl AgentKind {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
        }
    }

    fn program(self) -> &'static str {
        self.as_str()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct AgentOptions {
    pub(super) profile: Option<String>,
    pub(super) model: Option<String>,
    pub(super) reasoning_effort: String,
    pub(super) timeout_secs: u64,
}

pub(super) struct AgentRunner {
    kind: AgentKind,
    program: PathBuf,
}

impl AgentRunner {
    pub(super) fn discover(kind: AgentKind) -> anyhow::Result<Self> {
        let runner = Self {
            kind,
            program: PathBuf::from(kind.program()),
        };
        runner
            .version()
            .with_context(|| format!("{} CLI is unavailable", kind.as_str()))?;
        Ok(runner)
    }

    pub(super) fn kind(&self) -> AgentKind {
        self.kind
    }

    pub(super) fn version(&self) -> anyhow::Result<String> {
        let output = retry_text_file_busy(|| {
            std::process::Command::new(&self.program)
                .arg("--version")
                .output()
        })
        .with_context(|| format!("failed to execute {} --version", self.program.display()))?;
        if !output.status.success() {
            bail!(
                "{} --version exited with {}",
                self.program.display(),
                output.status
            );
        }
        let version = String::from_utf8(output.stdout).context("agent version was not UTF-8")?;
        let version = version.trim();
        if version.is_empty() {
            bail!("{} CLI returned an empty version", self.kind.as_str());
        }
        Ok(version.to_string())
    }

    pub(super) async fn review(
        &self,
        sandbox: &ReviewSandbox,
        artifact_path: &Path,
        options: &AgentOptions,
    ) -> anyhow::Result<Telemetry> {
        match self.kind {
            AgentKind::Codex => {
                self.review_with_codex(sandbox, artifact_path, options)
                    .await
            }
            AgentKind::Claude => {
                self.review_with_claude(sandbox, artifact_path, options)
                    .await
            }
        }
    }

    pub(super) async fn grade(
        &self,
        case: &BenchCase,
        findings: &[ReviewFinding],
        artifact_path: &Path,
        options: &AgentOptions,
    ) -> anyhow::Result<()> {
        let grader_dir = tempdir().context("failed to create isolated grader directory")?;
        let known_findings = serde_json::to_string_pretty(&case.expected)?;
        fs::write(
            grader_dir.path().join("known_findings.json"),
            known_findings,
        )?;
        let candidate_findings = serde_json::to_string_pretty(findings)?;
        fs::write(
            grader_dir.path().join("candidate_findings.json"),
            candidate_findings,
        )?;
        let schema_path = grader_dir.path().join("grade.schema.json");
        fs::write(&schema_path, GRADE_SCHEMA)?;
        let temporary_output = grader_dir.path().join("grade.json");

        match self.kind {
            AgentKind::Codex => {
                self.grade_with_codex(grader_dir.path(), &schema_path, &temporary_output, options)
                    .await?;
            }
            AgentKind::Claude => {
                self.grade_with_claude(grader_dir.path(), &temporary_output, options)
                    .await?;
            }
        }
        copy_nonempty_output(&temporary_output, artifact_path, "grader")
    }

    async fn review_with_codex(
        &self,
        sandbox: &ReviewSandbox,
        artifact_path: &Path,
        options: &AgentOptions,
    ) -> anyhow::Result<Telemetry> {
        let temporary_output = sandbox.temporary_review_output();
        remove_if_exists(&temporary_output)?;
        let mut command = Command::new(&self.program);
        command
            .current_dir(sandbox.repo())
            .args(["exec", "--ephemeral", "--sandbox", "read-only"])
            .args(["-c", "approval_policy=\"never\""])
            .args(["-c", "sandbox_workspace_write.network_access=false"])
            .arg("--output-schema")
            .arg(sandbox.review_schema())
            .arg("--output-last-message")
            .arg(&temporary_output)
            .arg("--json")
            .stdout(Stdio::from(fs::File::create(
                temporary_output.with_extension("jsonl"),
            )?));
        apply_codex_options(&mut command, options);
        // Keep the invocation on a separate line so the skill receives exactly
        // "offline-benchmark" even when replaying older project instructions.
        command.arg(format!("{STATIC_REVIEW}\n\n{CODEX_REVIEW_PROMPT}"));

        run_process(&mut command, options.timeout_secs, "Codex reviewer").await?;
        let usage = telemetry::codex(&temporary_output.with_extension("jsonl"))?;
        copy_nonempty_output(&temporary_output, artifact_path, "reviewer")?;
        Ok(usage)
    }

    async fn review_with_claude(
        &self,
        sandbox: &ReviewSandbox,
        artifact_path: &Path,
        options: &AgentOptions,
    ) -> anyhow::Result<Telemetry> {
        let temporary_output = sandbox.temporary_review_output();
        remove_if_exists(&temporary_output)?;
        let output = fs::File::create(&temporary_output)?;
        let schema = claude_schema(&fs::read_to_string(sandbox.review_schema())?)?;
        let mut command = Command::new(&self.program);
        command
            .current_dir(sandbox.repo())
            .args(CLAUDE_COMMON_ARGS)
            .args(["--append-system-prompt", STATIC_REVIEW])
            .args(["--setting-sources", CLAUDE_REVIEW_SETTING_SOURCES])
            .args(["--settings", CLAUDE_REVIEW_SETTINGS])
            .args(["--tools", CLAUDE_REVIEW_TOOLS])
            .arg("--allowedTools")
            .args(CLAUDE_REVIEW_ALLOWED_TOOLS)
            .args(["--json-schema", &schema])
            .stdout(Stdio::from(output));
        apply_claude_options(&mut command, options);
        command.arg(CLAUDE_REVIEW_PROMPT);

        run_process(&mut command, options.timeout_secs, "Claude reviewer").await?;
        let usage = telemetry::claude(&temporary_output)?;
        copy_nonempty_output(&temporary_output, artifact_path, "reviewer")?;
        Ok(usage)
    }

    async fn grade_with_codex(
        &self,
        grader_dir: &Path,
        schema_path: &Path,
        temporary_output: &Path,
        options: &AgentOptions,
    ) -> anyhow::Result<()> {
        let mut command = Command::new(&self.program);
        command
            .current_dir(grader_dir)
            .args(["exec", "--skip-git-repo-check", "--ephemeral"])
            .args(["--sandbox", "read-only"])
            .args(["-c", "approval_policy=\"never\""])
            .args(["-c", "sandbox_workspace_write.network_access=false"])
            .arg("--cd")
            .arg(grader_dir)
            .arg("--output-schema")
            .arg(schema_path)
            .arg("--output-last-message")
            .arg(temporary_output)
            .stdout(Stdio::null());
        apply_codex_options(&mut command, options);
        command.arg(GRADE_PROMPT);

        run_process(&mut command, options.timeout_secs, "Codex grader").await
    }

    async fn grade_with_claude(
        &self,
        grader_dir: &Path,
        temporary_output: &Path,
        options: &AgentOptions,
    ) -> anyhow::Result<()> {
        let output = fs::File::create(temporary_output)?;
        let schema = claude_schema(GRADE_SCHEMA)?;
        let mut command = Command::new(&self.program);
        command
            .current_dir(grader_dir)
            .args(CLAUDE_COMMON_ARGS)
            .args(CLAUDE_GRADE_ARGS)
            .args(["--tools", CLAUDE_GRADE_TOOLS])
            .args(["--allowedTools", "Read"])
            .args(["--json-schema", &schema])
            .stdout(Stdio::from(output));
        apply_claude_options(&mut command, options);
        command.arg(GRADE_PROMPT);

        run_process(&mut command, options.timeout_secs, "Claude grader").await?;
        telemetry::claude(temporary_output)?;
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn from_program(kind: AgentKind, program: PathBuf) -> Self {
        Self { kind, program }
    }
}

fn apply_codex_options(command: &mut Command, options: &AgentOptions) {
    super::inputs::hide_paths(command);
    if let Some(model) = &options.model {
        command.args(["--model", model]);
    }
    if let Some(profile) = &options.profile {
        command.args(["--profile", profile]);
    }
    command.args([
        "--no-subagents",
        "--web-search",
        "disabled",
        "-c",
        "features.memories=false",
    ]);
    command.args(["--effort", &options.reasoning_effort]);
}

fn apply_claude_options(command: &mut Command, options: &AgentOptions) {
    super::inputs::hide_paths(command);
    if let Some(model) = &options.model {
        command.args(["--model", model]);
    }
    command.args(["--effort", &options.reasoning_effort]);
}

fn claude_schema(schema: &str) -> anyhow::Result<String> {
    let mut schema = serde_json::from_str::<serde_json::Value>(schema)
        .context("invalid JSON Schema supplied to Claude")?;
    let object = schema
        .as_object_mut()
        .context("Claude JSON Schema must be an object")?;
    object.remove("$schema");
    serde_json::to_string(&schema).context("failed to serialize Claude JSON Schema")
}

fn copy_nonempty_output(source: &Path, destination: &Path, role: &str) -> anyhow::Result<()> {
    let metadata = fs::metadata(source)
        .with_context(|| format!("{role} did not create {}", source.display()))?;
    if metadata.len() == 0 {
        bail!("{role} created an empty output file");
    }
    fs::copy(source, destination).with_context(|| {
        format!(
            "failed to copy {role} output from {} to {}",
            source.display(),
            destination.display()
        )
    })?;
    Ok(())
}

fn remove_if_exists(path: &Path) -> anyhow::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("failed to remove {}", path.display())),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reports_nonzero_and_timeout_processes() {
        let mut failure = Command::new("sh");
        failure.args(["-c", "exit 7"]);
        assert!(run_process(&mut failure, 1, "mock failure").await.is_err());

        let mut slow = Command::new("sh");
        // A stopped shell cannot exit before the already due timeout.
        slow.args(["-c", "kill -STOP $$"]);
        let error = run_process(&mut slow, 0, "mock timeout")
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("timed out"));
    }
}
