//! Keep aggregate usage and visible reads, not raw command output or private paths.
use std::{
    collections::BTreeSet,
    fs,
    io::{BufRead, BufReader},
    path::Path,
};

use anyhow::{Context, ensure};
use regex::Regex;
use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Default, Serialize)]
pub(super) struct Telemetry {
    input_tokens: Option<u64>,
    cached_input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    observed_reads: Option<BTreeSet<String>>,
}

impl Telemetry {
    pub(super) fn require_context(&self, name: &str) -> anyhow::Result<()> {
        // Claude does not expose individual command events.
        if let Some(paths) = &self.observed_reads {
            ensure!(
                paths.contains(&format!(".agent-review-context/{name}")),
                "no successful read of {name} observed in Codex trace"
            );
        }
        Ok(())
    }

    // Never turn missing usage from one invocation into a partial total.
    pub(super) fn combine(self, next: Self) -> Self {
        let sum = |a: Option<u64>, b| a.zip(b).and_then(|(a, b)| a.checked_add(b));
        Self {
            input_tokens: sum(self.input_tokens, next.input_tokens),
            cached_input_tokens: sum(self.cached_input_tokens, next.cached_input_tokens),
            output_tokens: sum(self.output_tokens, next.output_tokens),
            observed_reads: self
                .observed_reads
                .zip(next.observed_reads)
                .map(|(mut a, b)| {
                    a.extend(b);
                    a
                }),
        }
    }
}

pub(super) fn codex(trace: &Path) -> anyhow::Result<Telemetry> {
    let mut usage = Telemetry::default();
    let paths = Regex::new(
        r"\.(?:(?:agents|claude)/skills/[\w./-]+\.md|agent-review-context/refs/[\w./-]+)",
    )?;
    let mut reads = BTreeSet::new();
    let mut saw_patch = false;
    for line in BufReader::new(fs::File::open(trace)?).lines() {
        let event: Value = serde_json::from_str(&line?).context("invalid Codex JSON event")?;
        match event["type"].as_str() {
            Some("turn.completed") => {
                let tokens = &event["usage"];
                usage.input_tokens = tokens["input_tokens"].as_u64();
                usage.cached_input_tokens = tokens["cached_input_tokens"].as_u64();
                usage.output_tokens = tokens["output_tokens"].as_u64();
            }
            Some("item.completed") => {
                let item = &event["item"];
                if item["type"] != "command_execution" || item["exit_code"] != 0 {
                    continue;
                }
                let command = item["command"].as_str().unwrap_or_default();
                let output = item["aggregated_output"].as_str().unwrap_or_default();
                if output.is_empty() {
                    continue;
                }
                // A directory listing or a mere existence probe is not a content read.
                for (name, field) in [("stage.json", "\"task\""), ("drafts.json", "\"findings\"")] {
                    if command.contains(name) && output.contains(field) {
                        reads.insert(format!(".agent-review-context/{name}"));
                    }
                }
                saw_patch |= output.contains("diff --git ")
                    && (command.contains("diff") || command.contains("show"));
                if ["cat ", "rg ", "sed ", "head ", "tail ", "grep ", "nl "]
                    .iter()
                    .any(|tool| command.contains(tool))
                {
                    for path in paths.find_iter(command) {
                        reads.insert(path.as_str().to_string());
                    }
                }
            }
            _ => {}
        }
    }
    ensure!(
        saw_patch,
        "no successful patch read observed in Codex trace, check sandbox visibility"
    );
    usage.observed_reads = Some(reads);
    Ok(usage)
}

// Claude reports uncached input separately from cache hits and writes.
pub(super) fn claude(output: &Path) -> anyhow::Result<Telemetry> {
    let result: Value = super::read_json(output)?;
    ensure!(result["is_error"] != true, "Claude reported an error");
    let structured = result["structured_output"]
        .as_object()
        .context("Claude did not return structured_output")?;
    super::write_json(output, structured)?;
    let usage = &result["usage"];
    let cached_input_tokens = usage["cache_read_input_tokens"].as_u64();
    let input_tokens = usage["input_tokens"].as_u64().map(|tokens| {
        tokens
            + cached_input_tokens.unwrap_or_default()
            + usage["cache_creation_input_tokens"]
                .as_u64()
                .unwrap_or_default()
    });
    Ok(Telemetry {
        input_tokens,
        cached_input_tokens,
        output_tokens: usage["output_tokens"].as_u64(),
        observed_reads: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_only_successful_reads_and_requires_patch_evidence() {
        let root = tempfile::tempdir().unwrap();
        let trace = root.path().join("events");
        let mut events = vec![
            r#"{"type":"item.completed","item":{"type":"command_execution","exit_code":1,"command":"cat .agents/skills/example/SKILL.md","aggregated_output":"missing"}}"#,
            r#"{"type":"item.completed","item":{"type":"command_execution","exit_code":0,"command":"sed -n 5p .agent-review-context/refs/linux/mm/foo.c","aggregated_output":"ok"}}"#,
            r#"{"type":"turn.completed","usage":{"input_tokens":120,"cached_input_tokens":80,"output_tokens":7}}"#,
        ];
        fs::write(&trace, events.join("\n")).unwrap();
        assert!(codex(&trace).is_err());
        events.insert(0, r#"{"type":"item.completed","item":{"type":"command_execution","exit_code":0,"command":"git diff bench-base..HEAD","aggregated_output":"diff --git a/x b/x"}}"#);
        fs::write(&trace, events.join("\n")).unwrap();
        let usage = codex(&trace).unwrap();
        assert_eq!(
            (
                usage.input_tokens,
                usage.cached_input_tokens,
                usage.output_tokens
            ),
            (Some(120), Some(80), Some(7))
        );
        assert_eq!(
            usage.observed_reads.unwrap(),
            BTreeSet::from([".agent-review-context/refs/linux/mm/foo.c".into()])
        );
    }
}
