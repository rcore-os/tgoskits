//! D6_UI: interactive TUI over a real PTY.
//!
//! The harness plays terminal emulator (window sizing, `SIGWINCH`, capability
//! queries) while the adapter's TUI renders the conversation. Assertions are
//! surface-agnostic: width-fitting chrome ([`has_exact_rule_width`]), the mock
//! scripted reply markers appearing on screen, a typed draft echoed then
//! cleared by `Ctrl-C`, and a clean exit through the manifest's `ui.exit`
//! command. Scenario skeleton follows #3205's L3 TUI driver, with attribution.

use std::time::Duration;

use starry_harness_terminal::{PtySession, has_exact_rule_width, max_run_of, slice_from_offset};

use crate::{
    adapter::manifest::{AgentManifest, UiKind, WidthStyle},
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
/// Fill appended to each scripted reply so wrap-style TUIs (no rule chrome)
/// still prove width-adaptive rendering: the fill re-flows at the terminal
/// width in effect for that turn. One char per turn so runs are attributable.
const TURN1_FILL: char = 'W';
const TURN2_FILL: char = 'Y';
const FILL_LEN: usize = 280;
/// Wrap-style fits allow small indents to eat columns (continuation lines).
const WIDTH_TOL: usize = 6;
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
            // The user body the harness sends (the per-protocol extraction the
            // mock parses out of the request) must be strictly the typed line:
            // a draft polluted by terminal query replies still *contains* it,
            // so substring matching would bless garbage as a clean turn.
            if request.prompt != expect {
                let reason = format!(
                    "turn {} expected user body `{expect}`, got {:?}",
                    step + 1,
                    request.prompt
                );
                failure = Some(reason.clone());
                return failure_reply(FAILURE_PREFIX, &reason);
            }
            step += 1;
            match step {
                1 => MockReply::Text(format!(
                    "{TURN1_ACK} {}",
                    TURN1_FILL.to_string().repeat(FILL_LEN)
                )),
                _ => MockReply::Text(format!(
                    "{TURN2_ACK} {}",
                    TURN2_FILL.to_string().repeat(FILL_LEN)
                )),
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
    let timeout = Duration::from_millis(ctx.manifest.timeouts.d6_ms);
    let cmd = ctx.adapter.tui_command()?;
    let mut pty = PtySession::spawn(cmd, INITIAL_ROWS, INITIAL_COLS)?;

    // 0. First-run startup dialogs (trust prompts) answer with `Enter`, taking
    //    the highlighted default. TUIs that show no dialog are left alone.
    if let Some(pattern) = ctx.manifest.ui.startup_dismiss.clone() {
        dismiss_startup_dialog(&mut pty, &pattern)?;
    }

    // 1. Initial render must fit the initial width. Rule-style chrome draws
    //    full-width U+2500 runs; wrap-style TUIs have no width-fitting chrome,
    //    so readiness is any render and the width proof comes from the replies.
    match ctx.manifest.ui.width_style {
        WidthStyle::Rule => {
            pty.wait_until("initial render", timeout, |s| {
                has_exact_rule_width(s, INITIAL_COLS as usize)
            })?;
        }
        WidthStyle::Wrap => {
            pty.wait_until("initial render", timeout, |s| !s.trim().is_empty())?;
            if !pty.is_alive()? {
                return Err("TUI exited before the session could start".into());
            }
        }
    }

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
    if ctx.manifest.ui.width_style == WidthStyle::Wrap {
        wait_fill_width(
            &mut pty,
            timeout,
            TURN1_FILL,
            INITIAL_COLS as usize,
            "turn1",
        )?;
    }

    // 3. Resize (SIGWINCH): rule-style chrome re-renders at the new width.
    //    Wrap-style TUIs re-flow on their next render instead (checked after
    //    turn two below), so all that must hold here is survival.
    let off = pty.plain_len();
    pty.resize(RESIZED_ROWS, RESIZED_COLS)?;
    match ctx.manifest.ui.width_style {
        WidthStyle::Rule => {
            pty.wait_until("resize redraw", timeout, |s| {
                has_exact_rule_width(slice_from_offset(s, off), RESIZED_COLS as usize)
            })?;
        }
        WidthStyle::Wrap => {
            if !pty.is_alive()? {
                return Err("TUI exited on SIGWINCH".into());
            }
        }
    }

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
    if ctx.manifest.ui.width_style == WidthStyle::Wrap {
        wait_fill_width(
            &mut pty,
            timeout,
            TURN2_FILL,
            RESIZED_COLS as usize,
            "turn2",
        )?;
    }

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
        "tui rendered {}x{} then {}x{} chrome; two turns ({TURN1_ACK}, {TURN2_ACK}); Ctrl-C \
         cleared the draft; `{exit_cmd}` exited {code}; {} terminal queries answered",
        INITIAL_COLS, INITIAL_ROWS, RESIZED_COLS, RESIZED_ROWS, queries.answered
    ))
}

/// Answers a first-run startup dialog (trust prompt) with `Enter`, which takes
/// the highlighted default. If no matching dialog appears the session is left
/// alone; a genuinely wedged TUI fails later with a better-tailed error.
/// Whitespace-stripped haystack/needle match: TUI screen redraws lose their
/// inter-word spaces in the stripped transcript, so compare without them.
fn dialog_seen(screen: &str, pattern: &str) -> bool {
    let strip = |text: &str| -> String {
        text.chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
    };
    strip(screen).contains(&strip(pattern))
}

fn dismiss_startup_dialog(pty: &mut PtySession, pattern: &str) -> Result<(), String> {
    let dialog_timeout = Duration::from_secs(30);
    if pty
        .wait_until("startup dialog", dialog_timeout, |s| {
            dialog_seen(s, pattern)
        })
        .is_err()
    {
        return Ok(());
    }
    // Let the dialog finish painting: a key sent mid-paint can be dropped.
    std::thread::sleep(Duration::from_millis(800));
    // Enter confirms the highlighted default (codex trust prompt). Where Enter
    // is a no-op (claude's external-imports prompt) fall back to Down+Enter,
    // which moves the selection to "allow" before confirming. Each attempt
    // only proceeds to the next when it produced no output at all, so a
    // working Enter is never followed by stray keys in the TUI input box.
    let attempts: [&[u8]; 3] = [b"\r", b"\x1b[B\r", b"\x1b[B\r"];
    for keys in attempts {
        let off = pty.plain_len();
        pty.write_all(keys)?;
        let redrawn = pty
            .wait_until("startup dismiss redraw", Duration::from_secs(6), |s| {
                s.len() > off
            })
            .is_ok();
        if redrawn {
            return Ok(());
        }
    }
    Err(format!(
        "startup dialog `{pattern}` ignored Enter and Down+Enter; tail:\n{}",
        pty.screen()
    ))
}

/// Wrap-style width proof: the turn's fill must have rendered as a run filling
/// (almost) exactly `cols` columns, i.e. the TUI laid that text out at the
/// width in effect for the turn. `cols - WIDTH_TOL ..= cols` tolerates the
/// small continuation indents some TUIs use.
fn wait_fill_width(
    pty: &mut PtySession,
    timeout: Duration,
    fill: char,
    cols: usize,
    what: &str,
) -> Result<(), String> {
    let min = cols.saturating_sub(WIDTH_TOL);
    let mut best = 0usize;
    pty.wait_until("fill width", timeout, |s| {
        best = max_run_of(s, fill);
        best >= min && best <= cols
    })
    .map_err(|_| {
        format!(
            "{what}: longest `{fill}` run is {best}, expected {min}..={cols} (text did not lay \
             out at the terminal width)"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{adapter::manifest::AgentManifest, mock::json::Json};

    fn fake_manifest() -> AgentManifest {
        AgentManifest::parse(
            &Json::parse(include_str!("../../../adapters/fake/adapter.json"))
                .expect("adapter json"),
        )
        .expect("fake manifest")
    }

    fn request_with_prompt(prompt: &str) -> ModelRequest {
        ModelRequest {
            prompt: prompt.into(),
            ..ModelRequest::default()
        }
    }

    /// A draft polluted by terminal query replies still contains the typed
    /// line as a substring; the script must reject it, not bless it. The
    /// comparison runs on the per-protocol user body (`ModelRequest::prompt`),
    /// never on the whole request context.
    #[test]
    fn script_rejects_polluted_user_bodies_but_accepts_the_exact_line() {
        let mut script = D6Ui.script(&fake_manifest());

        // First turn clean: strictly the typed line.
        let clean = script(&request_with_prompt(TURN1_PROMPT));
        assert!(
            matches!(&clean, MockReply::Text(text) if text.starts_with(TURN1_ACK)),
            "{clean:?}"
        );

        // Second turn with reply bytes leaked into the body: substring of
        // "d6-turn-two" is present, yet the turn is garbage → abort.
        let mut script = D6Ui.script(&fake_manifest());
        let _ = script(&request_with_prompt(TURN1_PROMPT));
        let polluted = script(&request_with_prompt("d6-tu\x1b[1;1Rrn-two"));
        assert!(
            matches!(&polluted, MockReply::Text(text) if text.starts_with(FAILURE_PREFIX)),
            "{polluted:?}"
        );

        // Second turn strictly clean: accepted.
        let mut script = D6Ui.script(&fake_manifest());
        let _ = script(&request_with_prompt(TURN1_PROMPT));
        let clean = script(&request_with_prompt(TURN2_PROMPT));
        assert!(
            matches!(&clean, MockReply::Text(text) if text.starts_with(TURN2_ACK)),
            "{clean:?}"
        );
    }
}
