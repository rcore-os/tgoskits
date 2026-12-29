//! Dimension extension point.
//!
//! A dimension is a scripted conversation plus a real side-effect assertion:
//! the mock server replies to the harness with tool calls, the harness executes
//! them for real in an isolated workspace, and the dimension checks the result
//! on disk or via a shell command. Dimensions never know agent names or tool
//! names; the adapter manifest maps abstract tool keys to concrete tools.

use std::{path::Path, time::Duration};

use crate::{
    adapter::{Adapter, manifest::AgentManifest},
    protocol::{MockReply, ModelRequest},
};

/// Outcome of one dimension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Pass,
    Fail,
    Skip,
}

/// One row of the result matrix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DimResult {
    /// Dimension id, e.g. `D1_FS`.
    pub id: &'static str,
    pub status: Status,
    pub elapsed_ms: u64,
    /// Protocol counters, filled in by the runner from [`crate::mock::MockStats`].
    pub requests: u32,
    pub tool_calls: u32,
    pub tool_results: u32,
    pub tool_errors: u32,
    /// Human-readable evidence: assertion failure, skip reason or success note.
    pub detail: String,
}

impl DimResult {
    pub fn new(id: &'static str, status: Status, detail: impl Into<String>) -> Self {
        Self {
            id,
            status,
            elapsed_ms: 0,
            requests: 0,
            tool_calls: 0,
            tool_results: 0,
            tool_errors: 0,
            detail: detail.into(),
        }
    }

    pub fn pass(id: &'static str, detail: impl Into<String>) -> Self {
        Self::new(id, Status::Pass, detail)
    }

    pub fn fail(id: &'static str, detail: impl Into<String>) -> Self {
        Self::new(id, Status::Fail, detail)
    }

    pub fn skip(id: &'static str, detail: impl Into<String>) -> Self {
        Self::new(id, Status::Skip, detail)
    }
}

/// Captured result of one agent session (one launch, one wait).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionOutcome {
    pub stdout: String,
    pub stderr: String,
    /// `None` when the process was terminated by a signal.
    pub exit_code: Option<i32>,
}

impl SessionOutcome {
    /// Whether the harness exited cleanly (code 0).
    pub fn success(&self) -> bool {
        self.exit_code == Some(0)
    }
}

/// Runtime context handed to [`Dimension::run`].
pub struct DimCtx<'a> {
    /// Isolated workspace; the harness runs with this as its cwd.
    pub workdir: &'a Path,
    /// Isolated `HOME` for the harness.
    pub home: &'a Path,
    /// The adapter manifest under test.
    pub manifest: &'a AgentManifest,
    /// Base URL of the scripted mock server.
    pub mock_url: &'a str,
    /// Adapter bound to `workdir`/`home`/`mock_url`.
    pub adapter: &'a Adapter,
    /// Session budget.
    pub timeout: Duration,
}

impl DimCtx<'_> {
    /// Launch one long-lived harness session, wait for it under the dimension
    /// budget, and return its captured output.
    ///
    /// A launch or wait error is returned as a message the dimension turns
    /// into a `FAIL` row; the process tree is already cleaned up by the driver.
    pub fn run_session(&self, prompt: &str) -> Result<SessionOutcome, String> {
        let mut process = self.adapter.launch(prompt)?;
        let status = match process.wait_timeout(self.timeout) {
            Ok(status) => status,
            Err(err) => return Err(with_session_output(err, &process)),
        };
        Ok(SessionOutcome {
            stdout: process.stdout,
            stderr: process.stderr,
            exit_code: status.code(),
        })
    }
}

/// Append captured output to a session error for diagnosable `FAIL` details.
fn with_session_output(message: String, process: &crate::adapter::AgentProcess) -> String {
    let mut message = message;
    let stdout = process.stdout.trim();
    let stderr = process.stderr.trim();
    if !stdout.is_empty() {
        message.push_str("; stdout: ");
        message.push_str(stdout);
    }
    if !stderr.is_empty() {
        message.push_str("; stderr: ");
        message.push_str(stderr);
    }
    message
}

/// One testable capability of a harness.
///
/// `required_tools` names manifest tool-map keys (e.g. `write`, `read`,
/// `edit`, `shell`); a missing or `null` mapping makes the dimension skip.
/// `script` builds the mock conversation; the engine starts a fresh server per
/// dimension, so `request_index` counts rounds from zero within the session.
pub trait Dimension {
    /// Stable dimension id (`D1_FS`, ...).
    fn id(&self) -> &'static str;

    /// Manifest tool keys the scenario needs.
    fn required_tools(&self) -> &'static [&'static str];

    /// Scripted model replies for this dimension.
    fn script(&self, manifest: &AgentManifest)
    -> Box<dyn FnMut(&ModelRequest) -> MockReply + Send>;

    /// Run the scenario against an isolated workspace and assert its effects.
    fn run(&self, ctx: &mut DimCtx<'_>) -> DimResult;
}
