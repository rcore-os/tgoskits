//! Two text-only turns through a real guest PTY and a loopback model endpoint.

use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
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
const WAIT: Duration = Duration::from_secs(90);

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
    let result = dialogue(&mut terminal);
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
    if stats.inference_requests != 2 || !stats.errors.is_empty() {
        return Err("expected exactly two verified interactive model requests".into());
    }
    verify_session(&guard.home_dir().join(".qoder/projects"))?;
    println!("L3_SESSION: one session contains both user/assistant turns in order");
    Ok(())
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
                if message["role"] == role
                    && (content == text
                        || content
                            .as_array()
                            .is_some_and(|parts| parts.iter().any(|part| part["text"] == text)))
                {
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

fn dialogue(terminal: &mut PtySession) -> Result<(), String> {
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
