//! D6_UI: interactive TUI over a real PTY.
//!
//! The harness plays terminal emulator (window sizing, `SIGWINCH`, capability
//! queries) while the adapter's TUI renders the conversation. Assertions are
//! surface-agnostic: width-fitting chrome ([`has_exact_rule_width`]), the mock
//! scripted reply markers appearing on screen, a typed draft echoed then
//! cleared by `Ctrl-C`, and a clean exit through the manifest's `ui.exit`
//! command. Scenario skeleton follows #3205's L3 TUI driver, with attribution.

use std::time::Duration;

use starry_harness_terminal::{PtySession, has_exact_rule_width, slice_from_offset};

use crate::{
    adapter::manifest::{AgentManifest, UiKind},
    core::{
        DimCtx,
        dimension::{DimResult, Dimension},
    },
    dimensions::failure_reply,
    protocol::{MockReply, ModelRequest},
};

/// Initial terminal size (cols x rows), matching #3205's L3 fixture.
const INITIAL_COLS: u16 = 120;
const INITIAL_ROWS: u16 = 40;
/// Resized terminal size; the TUI must re-render width-fitting chrome.
const RESIZED_COLS: u16 = 100;
const RESIZED_ROWS: u16 = 30;
/// First turn prompt and the reply marker the mock scripts for it.
const TURN1_PROMPT: &str = "d6-turn-one";
const TURN1_ACK: &str = "d6-turn1-done";
/// Second turn prompt/reply; proves multi-turn conversation rendering.
const TURN2_PROMPT: &str = "d6-turn-two";
const TURN2_ACK: &str = "d6-turn2-done";
/// Draft typed but never submitted; `Ctrl-C` must clear it without killing the TUI.
const DRAFT: &str = "d6-draft-text";
const FAILURE_PREFIX: &str = "d6 script failure";

pub struct D6Ui;

impl Dimension for D6Ui {
    fn id(&self) -> &'static str {
        "D6_UI"
    }

    fn required_tools(&self) -> &'static [&'static str] {
        &[]
    }

    fn script(
        &self,
        _manifest: &AgentManifest,
    ) -> Box<dyn FnMut(&ModelRequest) -> MockReply + Send> {
        let mut step = 0usize;
        let mut failure: Option<String> = None;

        Box::new(move |request: &ModelRequest| {
            if let Some(reason) = &failure {
                return failure_reply(FAILURE_PREFIX, reason);
            }
            let expect = match step {
                0 => TURN1_PROMPT,
                1 => TURN2_PROMPT,
                _ => {
                    let reason = "unexpected request after the final text".to_string();
                    failure = Some(reason.clone());
                    return failure_reply(FAILURE_PREFIX, &reason);
                }
            };
            if !request.prompt.contains(expect) {
                let reason = format!(
                    "turn {} expected prompt to contain `{expect}`, got {:?}",
                    step + 1,
                    request.prompt
                );
                failure = Some(reason.clone());
                return failure_reply(FAILURE_PREFIX, &reason);
            }
            step += 1;
            match step {
                1 => MockReply::Text(TURN1_ACK.into()),
                _ => MockReply::Text(TURN2_ACK.into()),
            }
        })
    }

    fn run(&self, ctx: &mut DimCtx<'_>) -> DimResult {
        if !matches!(ctx.manifest.ui.kind, UiKind::Tui) {
            return DimResult::skip(
                self.id(),
                format!("ui kind is `{}`, not tui", ctx.manifest.ui.kind.as_str()),
            );
        }
        match run_tui_session(ctx) {
            Ok(detail) => DimResult::pass(self.id(), detail),
            Err(reason) => DimResult::fail(self.id(), reason),
        }
    }
}

fn run_tui_session(ctx: &mut DimCtx<'_>) -> Result<String, String> {
    let timeout = Duration::from_millis(ctx.manifest.timeouts.default_ms);
    let cmd = ctx.adapter.tui_command()?;
    let mut pty = PtySession::spawn(cmd, INITIAL_ROWS, INITIAL_COLS)?;

    // 1. Initial render must fit the initial width (width-fitting chrome).
    pty.wait_until("initial render", timeout, |s| {
        has_exact_rule_width(s, INITIAL_COLS as usize)
    })?;

    // 2. Turn one: the typed prompt echoes, then the mock's reply renders.
    let off = pty.plain_len();
    pty.write_all(TURN1_PROMPT.as_bytes())?;
    pty.wait_until("turn1 echo", timeout, |s| {
        slice_from_offset(s, off).contains(TURN1_PROMPT)
    })?;
    pty.write_all(b"\r")?;
    pty.wait_until("turn1 reply", timeout, |s| {
        slice_from_offset(s, off).contains(TURN1_ACK)
    })?;

    // 3. Resize (SIGWINCH): the TUI re-renders chrome at the new width.
    let off = pty.plain_len();
    pty.resize(RESIZED_ROWS, RESIZED_COLS)?;
    pty.wait_until("resize redraw", timeout, |s| {
        has_exact_rule_width(slice_from_offset(s, off), RESIZED_COLS as usize)
    })?;

    // 4. Turn two: multi-turn conversation keeps rendering.
    let off = pty.plain_len();
    pty.write_all(TURN2_PROMPT.as_bytes())?;
    pty.wait_until("turn2 echo", timeout, |s| {
        slice_from_offset(s, off).contains(TURN2_PROMPT)
    })?;
    pty.write_all(b"\r")?;
    pty.wait_until("turn2 reply", timeout, |s| {
        slice_from_offset(s, off).contains(TURN2_ACK)
    })?;

    // 5. A draft echoes, then Ctrl-C clears it without killing the session.
    let off = pty.plain_len();
    pty.write_all(DRAFT.as_bytes())?;
    pty.wait_until("draft echo", timeout, |s| {
        slice_from_offset(s, off).contains(DRAFT)
    })?;
    let off_ctrlc = pty.plain_len();
    pty.write_all(b"\x03")?;
    pty.wait_until("ctrl-c redraw", timeout, |s| s.len() > off_ctrlc)?;
    let cleared = slice_from_offset(pty.screen(), off_ctrlc).to_string();
    if cleared.contains(DRAFT) {
        return Err(format!(
            "draft `{DRAFT}` still on screen after Ctrl-C; segment: {cleared:?}"
        ));
    }
    if !pty.is_alive()? {
        return Err("TUI exited after a single Ctrl-C that should only clear the draft".into());
    }

    // 6. The manifest's exit command ends the session cleanly.
    let exit_cmd = ctx.manifest.ui.exit.clone();
    let off = pty.plain_len();
    pty.write_all(exit_cmd.as_bytes())?;
    pty.wait_until("exit echo", timeout, |s| {
        slice_from_offset(s, off).contains(&exit_cmd)
    })?;
    pty.write_all(b"\r")?;
    let status = pty.wait_exit(timeout)?;
    let expected_code = ctx.manifest.markers.exit_code as i32;
    let code = status.code().unwrap_or(-1);
    if code != expected_code {
        return Err(format!(
            "TUI exited with code {code}, expected {expected_code}; tail:\n{}",
            slice_from_offset(pty.screen(), pty.plain_len().saturating_sub(600))
        ));
    }

    // The interactive surface must have probed the terminal (DSR/DA1/Kitty).
    let queries = pty.query_summary();
    if queries.answered < 2 {
        return Err(format!(
            "TUI answered only {} terminal capability queries, expected >= 2",
            queries.answered
        ));
    }

    Ok(format!(
        "tui rendered {}x{} then {}x{} chrome; two turns ({TURN1_ACK}, {TURN2_ACK}); \
         Ctrl-C cleared the draft; `{exit_cmd}` exited {code}; {} terminal queries answered",
        INITIAL_COLS, INITIAL_ROWS, RESIZED_COLS, RESIZED_ROWS, queries.answered
    ))
}
