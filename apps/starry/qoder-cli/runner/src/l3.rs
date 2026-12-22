//! Two text-only turns through a real guest PTY and a loopback model endpoint.

use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use serde_json::Value;
use starry_harness_terminal::PtySession;

use crate::{
    l2::{WorkdirGuard, mock_command},
    mock::{MODEL_KEY, MockServer},
};

const PROMPTS: [&str; 2] = [
    "Remember this label: alpine-orbit.",
    "Repeat the label from my previous message.",
];
const REPLIES: [&str; 2] = ["QODER_FIRST_ACK", "QODER_SECOND_ACK: alpine-orbit"];
// Bun cold start, PAT exchange, and TUI startup take well over 90 seconds under
// QEMU TCG without KVM; 240 seconds leaves margin on a busy host.
const WAIT: Duration = Duration::from_secs(240);

pub(crate) fn reply(seq: usize) -> Result<&'static str, String> {
    REPLIES
        .get(seq)
        .copied()
        .ok_or_else(|| format!("unexpected interactive request {seq}"))
}

pub(crate) fn run(workdir: Option<PathBuf>, qoder_bin: &str) -> Result<(), String> {
    let guard = WorkdirGuard::create(workdir)?;
    let server = MockServer::start_interactive(guard.work_dir())?;
    let mut command = mock_command(
        &guard,
        qoder_bin,
        &format!("http://127.0.0.1:{}", server.port()),
        "xterm-256color",
    );
    command
        .env("COLORTERM", "truecolor")
        .args(["--model", MODEL_KEY]);
    let mut terminal = PtySession::spawn(command, 40, 120)?;
    terminal.capture_raw();
    let projects = guard.home_dir().join(".qoder/projects");
    let result = dialogue(&mut terminal, &projects);
    if result.is_err() {
        let raw = terminal.raw();
        eprintln!(
            "L3 PTY head: {:?}",
            String::from_utf8_lossy(&raw[..raw.len().min(1400)])
        );
        eprintln!(
            "L3 PTY tail: {:?}",
            String::from_utf8_lossy(&raw[raw.len().saturating_sub(4000)..])
        );
    }
    drop(terminal);
    let stats = server.shutdown()?;
    println!("L3_MOCK_STATS: {stats:?}");
    result?;
    if stats.token_exchange_requests != 1
        || stats.userinfo_requests != 1
        || stats.model_list_requests == 0
        || stats.inference_requests != 2
        || !stats.errors.is_empty()
    {
        return Err(format!(
            "expected one auth exchange, one userinfo, model catalog, and exactly two verified \
             interactive model requests; got {stats:?}"
        ));
    }
    verify_session(&projects)?;
    println!("L3_SESSION: one session contains both user/assistant turns in order");
    Ok(())
}

fn message_content_matches(content: &Value, text: &str) -> bool {
    content == text
        || content
            .as_array()
            .is_some_and(|parts| parts.iter().any(|part| part["text"] == text))
}

/// Qoder appends the assistant record asynchronously after rendering the reply.
/// Poll complete JSONL lines before sending `/exit` so the final turn is flushed
/// even when the guest runs slowly under TCG.
fn transcript_has_all_replies(projects: &Path) -> bool {
    let Ok(projects) = fs::read_dir(projects) else {
        return false;
    };
    for project in projects.flatten() {
        let Ok(entries) = fs::read_dir(project.path()) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "jsonl") {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            let mut found = [false; REPLIES.len()];
            for line in text.lines() {
                let Ok(entry) = serde_json::from_str::<Value>(line) else {
                    continue;
                };
                let message = &entry["message"];
                if message["role"] != "assistant" {
                    continue;
                }
                for (index, reply) in REPLIES.iter().enumerate() {
                    if message_content_matches(&message["content"], reply) {
                        found[index] = true;
                    }
                }
            }
            if found.into_iter().all(|seen| seen) {
                return true;
            }
        }
    }
    false
}

fn verify_session(projects: &Path) -> Result<(), String> {
    let projects = fs::read_dir(projects).map_err(|e| format!("read Qoder projects: {e}"))?;
    let mut sessions = Vec::new();
    for project in projects {
        let project = project.map_err(|e| e.to_string())?;
        if !project.file_type().map_err(|e| e.to_string())?.is_dir() {
            continue;
        }
        for entry in fs::read_dir(project.path()).map_err(|e| e.to_string())? {
            let path = entry.map_err(|e| e.to_string())?.path();
            if path.extension().is_some_and(|ext| ext == "jsonl") {
                sessions.push(path);
            }
        }
    }
    let [session] = sessions.as_slice() else {
        return Err(format!(
            "expected one Qoder session transcript, found {}",
            sessions.len()
        ));
    };
    let text = fs::read_to_string(session).map_err(|e| format!("read Qoder transcript: {e}"))?;
    let mut entries = text.lines().map(serde_json::from_str::<Value>);
    for (prompt, reply) in PROMPTS.iter().zip(REPLIES) {
        for (role, text) in [("user", *prompt), ("assistant", reply)] {
            let mut found = false;
            for entry in entries.by_ref() {
                let entry = entry.map_err(|e| format!("parse Qoder transcript: {e}"))?;
                let message = &entry["message"];
                let content = &message["content"];
                if message["role"] == role && message_content_matches(content, text) {
                    found = true;
                    break;
                }
            }
            if !found {
                return Err(format!("Qoder transcript missing {role} message {text:?}"));
            }
        }
    }
    Ok(())
}

fn dialogue(terminal: &mut PtySession, projects: &Path) -> Result<(), String> {
    terminal.wait_until("trust prompt for the generated workspace", WAIT, |out| {
        out.contains("1. Trust folder")
    })?;
    terminal.write_all(b"\r")?;
    let offset = terminal.plain_len();
    terminal.wait_until("Qoder input", WAIT, |out| {
        let new = starry_harness_terminal::slice_from_offset(out, offset);
        new.contains("Qoder L2 Mock")
            || new.contains("for shortcuts")
            || new.contains("Type a message")
    })?;
    for (prompt, reply) in PROMPTS.iter().zip(REPLIES) {
        println!("L3 prompt: {prompt}");
        terminal.write_all(format!("{prompt}\r").as_bytes())?;
        terminal.wait_until(reply, WAIT, |out| out.contains(reply))?;
        println!("L3 rendered: {reply}");
    }
    let deadline = Instant::now() + WAIT;
    while !transcript_has_all_replies(projects) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(200));
    }
    terminal.write_all(b"/exit\r")?;
    let status = terminal.wait_exit(WAIT)?;
    if !status.success() {
        return Err(format!("Qoder interactive exit: {status}"));
    }
    let raw = terminal.raw();
    for (label, sequence) in [
        ("clear", b"\x1b[J".as_slice()),
        ("cursor hide", b"\x1b[?25l"),
        ("cursor show", b"\x1b[?25h"),
        ("truecolor", b"\x1b[38;2;"),
    ] {
        if !raw.windows(sequence.len()).any(|part| part == sequence) {
            return Err(format!("missing terminal sequence: {label}"));
        }
    }
    let has_sequence = |sequence: &[u8]| raw.windows(sequence.len()).any(|part| part == sequence);
    let alt_enter =
        has_sequence(b"\x1b[?1049h") || has_sequence(b"\x1b[?47h") || has_sequence(b"\x1b[?1047h");
    let alt_exit =
        has_sequence(b"\x1b[?1049l") || has_sequence(b"\x1b[?47l") || has_sequence(b"\x1b[?1047l");
    if alt_enter != alt_exit {
        return Err("Qoder did not restore the original terminal screen".into());
    }
    println!(
        "L3_TUI: clear=true cursor_hide=true cursor_show=true truecolor=true \
         alternate_screen={alt_enter} exit={status}"
    );
    Ok(())
}
