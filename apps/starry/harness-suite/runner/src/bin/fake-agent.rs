//! Scripted test agent for harness-suite.
//!
//! Speaks the Anthropic Messages wire protocol (streaming SSE) to the local
//! mock server and executes tool calls in the current directory. The `fake`
//! adapter uses it to exercise the engine end to end without a real agent.

use std::{
    collections::BTreeMap,
    env, fs,
    io::Write,
    net::TcpStream,
    path::Path,
    process::{Command, ExitCode},
    time::Duration,
};

use harness_suite::{
    adapter::MOCK_API_KEY,
    mock::{
        http::{HttpResponse, SseEvent, parse_sse, read_response},
        json::Json,
    },
};

const USAGE: &str = "usage: fake-agent --prompt <text> --base-url <url> [--protocol anthropic]\n\
                    \x20      fake-agent --tui --base-url <url>";
const MAX_ROUNDS: usize = 8;
const MAX_TOKENS: u64 = 1024;
const MODEL: &str = "mock-model";
const ANTHROPIC_VERSION: &str = "2023-06-01";
const READ_TIMEOUT: Duration = Duration::from_secs(30);

struct Args {
    prompt: String,
    base_url: String,
}

enum ParsedArgs {
    Help,
    Run(Args),
    Tui { base_url: String },
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(ParsedArgs::Help) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Ok(ParsedArgs::Run(args)) => args,
        Ok(ParsedArgs::Tui { base_url }) => {
            return match tui::run(&base_url) {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("fake-agent: {err}");
                    ExitCode::FAILURE
                }
            };
        }
        Err(err) => {
            eprintln!("fake-agent: {err}");
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };

    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("fake-agent: {err}");
            ExitCode::FAILURE
        }
    }
}

fn parse_args() -> Result<ParsedArgs, String> {
    let mut prompt = None;
    let mut base_url = None;
    let mut tui = false;

    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => return Ok(ParsedArgs::Help),
            "--prompt" => prompt = Some(next_value(&mut args, "--prompt")?),
            "--base-url" => base_url = Some(next_value(&mut args, "--base-url")?),
            "--tui" => tui = true,
            "--protocol" => {
                // `anthropic` is the default and the only implemented protocol.
                let protocol = next_value(&mut args, "--protocol")?;
                if protocol != "anthropic" {
                    return Err(format!(
                        "unsupported protocol `{protocol}` (only `anthropic` is implemented)"
                    ));
                }
            }
            other => return Err(format!("unexpected argument `{other}`")),
        }
    }

    let base_url = base_url.ok_or_else(|| "missing --base-url".to_string())?;
    if tui {
        return Ok(ParsedArgs::Tui { base_url });
    }
    Ok(ParsedArgs::Run(Args {
        prompt: prompt.ok_or_else(|| "missing --prompt".to_string())?,
        base_url,
    }))
}

fn next_value(args: &mut impl Iterator<Item = String>, flag: &str) -> Result<String, String> {
    args.next()
        .ok_or_else(|| format!("`{flag}` requires a value"))
}

/// Drive the tool-use loop until the mock sends final text or the round cap
/// is hit.
fn run(args: &Args) -> Result<(), String> {
    let mut messages = vec![user_text_message(&args.prompt)];

    for _ in 0..MAX_ROUNDS {
        let body = request_body(&messages);
        let response = post_messages(&args.base_url, &body)?;
        let events = parse_sse(&response.body)?;
        let turn = collect_turn(&events)?;
        if turn.is_empty() {
            return Err("mock returned no content blocks".into());
        }

        let has_tool_use = turn
            .iter()
            .any(|block| matches!(block, Block::ToolUse { .. }));
        if !has_tool_use {
            let text: String = turn
                .iter()
                .filter_map(|block| match block {
                    Block::Text(text) => Some(text.as_str()),
                    Block::ToolUse { .. } => None,
                })
                .collect();
            println!("{text}");
            return Ok(());
        }

        let mut assistant_content = Vec::new();
        let mut result_content = Vec::new();
        for block in &turn {
            match block {
                Block::Text(text) => assistant_content.push(text_block(text)),
                Block::ToolUse {
                    id,
                    name,
                    input_json,
                } => {
                    let input = parse_object(input_json);
                    assistant_content.push(tool_use_block(id, name, input));
                    let outcome = execute_tool(name, input_json);
                    result_content.push(tool_result_block(id, &outcome));
                }
            }
        }
        messages.push(Json::Obj(vec![
            ("role".into(), Json::Str("assistant".into())),
            ("content".into(), Json::Arr(assistant_content)),
        ]));
        messages.push(Json::Obj(vec![
            ("role".into(), Json::Str("user".into())),
            ("content".into(), Json::Arr(result_content)),
        ]));
    }

    Err(format!("no final text after {MAX_ROUNDS} rounds"))
}

/// One content block assembled from SSE deltas.
enum Block {
    Text(String),
    ToolUse {
        id: String,
        name: String,
        input_json: String,
    },
}

/// Reassemble the content blocks of one streamed assistant message.
fn collect_turn(events: &[SseEvent]) -> Result<Vec<Block>, String> {
    let mut blocks: BTreeMap<usize, Block> = BTreeMap::new();

    for event in events {
        if event.data.is_empty() {
            continue;
        }
        let value = Json::parse(&event.data).map_err(|err| format!("invalid sse data: {err}"))?;
        match value.get("type").and_then(Json::as_str) {
            Some("message_stop") => break,
            Some("error") => {
                let message = value
                    .get("error")
                    .and_then(|error| error.get("message"))
                    .and_then(Json::as_str)
                    .unwrap_or("unknown error");
                return Err(format!("mock protocol error: {message}"));
            }
            Some("content_block_start") => {
                let index = index_of(&value)?;
                let block = value
                    .get("content_block")
                    .ok_or_else(|| "content_block_start without content_block".to_string())?;
                match block.get("type").and_then(Json::as_str) {
                    Some("tool_use") => {
                        blocks.insert(
                            index,
                            Block::ToolUse {
                                id: block
                                    .get("id")
                                    .and_then(Json::as_str)
                                    .unwrap_or_default()
                                    .to_string(),
                                name: block
                                    .get("name")
                                    .and_then(Json::as_str)
                                    .unwrap_or_default()
                                    .to_string(),
                                input_json: String::new(),
                            },
                        );
                    }
                    _ => {
                        blocks.insert(
                            index,
                            Block::Text(
                                block
                                    .get("text")
                                    .and_then(Json::as_str)
                                    .unwrap_or_default()
                                    .to_string(),
                            ),
                        );
                    }
                }
            }
            Some("content_block_delta") => {
                let index = index_of(&value)?;
                let delta = value
                    .get("delta")
                    .ok_or_else(|| "content_block_delta without delta".to_string())?;
                let delta_type = delta.get("type").and_then(Json::as_str);
                match blocks.get_mut(&index) {
                    Some(Block::Text(text)) if delta_type == Some("text_delta") => {
                        if let Some(piece) = delta.get("text").and_then(Json::as_str) {
                            text.push_str(piece);
                        }
                    }
                    Some(Block::ToolUse { input_json, .. })
                        if delta_type == Some("input_json_delta") =>
                    {
                        if let Some(piece) = delta.get("partial_json").and_then(Json::as_str) {
                            input_json.push_str(piece);
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    Ok(blocks.into_values().collect())
}

fn index_of(value: &Json) -> Result<usize, String> {
    value
        .get("index")
        .and_then(Json::as_i64)
        .and_then(|index| usize::try_from(index).ok())
        .ok_or_else(|| "event missing content block index".to_string())
}

fn request_body(messages: &[Json]) -> String {
    Json::Obj(vec![
        ("model".into(), Json::Str(MODEL.into())),
        ("max_tokens".into(), Json::Num(MAX_TOKENS.to_string())),
        ("stream".into(), Json::Bool(true)),
        ("messages".into(), Json::Arr(messages.to_vec())),
        ("tools".into(), tools_json()),
    ])
    .to_compact_string()
}

fn tools_json() -> Json {
    Json::Arr(vec![
        tool_json(
            "write_file",
            "Write a file, creating parent directories.",
            &[("path", "string"), ("content", "string")],
        ),
        tool_json(
            "read_file",
            "Read a file and return its contents.",
            &[("path", "string")],
        ),
        tool_json(
            "edit_file",
            "Replace the first occurrence of `old` with `new` in a file.",
            &[("path", "string"), ("old", "string"), ("new", "string")],
        ),
        tool_json(
            "run_shell",
            "Run a shell command in the current directory.",
            &[("command", "string")],
        ),
    ])
}

fn tool_json(name: &str, description: &str, properties: &[(&str, &str)]) -> Json {
    let required = Json::Arr(
        properties
            .iter()
            .map(|(key, _)| Json::Str((*key).to_string()))
            .collect(),
    );
    let property_map = Json::Obj(
        properties
            .iter()
            .map(|(key, kind)| {
                (
                    (*key).to_string(),
                    Json::Obj(vec![("type".into(), Json::Str((*kind).to_string()))]),
                )
            })
            .collect(),
    );
    Json::Obj(vec![
        ("name".into(), Json::Str(name.into())),
        ("description".into(), Json::Str(description.into())),
        (
            "input_schema".into(),
            Json::Obj(vec![
                ("type".into(), Json::Str("object".into())),
                ("properties".into(), property_map),
                ("required".into(), required),
            ]),
        ),
    ])
}

fn text_block(text: &str) -> Json {
    Json::Obj(vec![
        ("type".into(), Json::Str("text".into())),
        ("text".into(), Json::Str(text.to_string())),
    ])
}

fn user_text_message(text: &str) -> Json {
    Json::Obj(vec![
        ("role".into(), Json::Str("user".into())),
        ("content".into(), Json::Arr(vec![text_block(text)])),
    ])
}

fn tool_use_block(id: &str, name: &str, input: Json) -> Json {
    Json::Obj(vec![
        ("type".into(), Json::Str("tool_use".into())),
        ("id".into(), Json::Str(id.to_string())),
        ("name".into(), Json::Str(name.to_string())),
        ("input".into(), input),
    ])
}

fn tool_result_block(id: &str, outcome: &Outcome) -> Json {
    Json::Obj(vec![
        ("type".into(), Json::Str("tool_result".into())),
        ("tool_use_id".into(), Json::Str(id.to_string())),
        ("content".into(), Json::Str(outcome.content.clone())),
        ("is_error".into(), Json::Bool(outcome.is_error)),
    ])
}

fn parse_object(input_json: &str) -> Json {
    match Json::parse(input_json) {
        Ok(value @ Json::Obj(_)) => value,
        _ => Json::Obj(Vec::new()),
    }
}

/// POST one streaming Messages request and return the parsed response.
fn post_messages(base_url: &str, body: &str) -> Result<HttpResponse, String> {
    let (authority, endpoint) = split_base_url(base_url)?;
    let mut stream =
        TcpStream::connect(&authority).map_err(|err| format!("connect {authority}: {err}"))?;
    stream
        .set_read_timeout(Some(READ_TIMEOUT))
        .map_err(|err| format!("set read timeout: {err}"))?;

    let head = format!(
        "POST {endpoint} HTTP/1.1\r\nHost: {authority}\r\nx-api-key: \
         {MOCK_API_KEY}\r\nanthropic-version: {ANTHROPIC_VERSION}\r\ncontent-type: \
         application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream
        .write_all(head.as_bytes())
        .map_err(|err| format!("send request headers: {err}"))?;
    stream
        .write_all(body.as_bytes())
        .map_err(|err| format!("send request body: {err}"))?;
    stream
        .flush()
        .map_err(|err| format!("flush request: {err}"))?;

    let response = read_response(&mut stream)?;
    if !(200..300).contains(&response.status) {
        let body = String::from_utf8_lossy(&response.body);
        return Err(format!(
            "mock server returned HTTP {}: {body}",
            response.status
        ));
    }
    Ok(response)
}

/// Split `http://host:port[/prefix]` into the authority and request prefix.
fn split_base_url(base_url: &str) -> Result<(String, String), String> {
    let rest = base_url
        .strip_prefix("http://")
        .ok_or_else(|| format!("unsupported base URL `{base_url}` (expected http://host:port)"))?;
    let (authority, prefix) = match rest.split_once('/') {
        Some((authority, prefix)) => (authority, prefix.trim_matches('/')),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return Err(format!("invalid base URL `{base_url}`"));
    }
    let endpoint = if prefix.is_empty() {
        "/v1/messages".to_string()
    } else {
        format!("/{prefix}/v1/messages")
    };
    Ok((authority.to_string(), endpoint))
}

struct Outcome {
    content: String,
    is_error: bool,
}

impl Outcome {
    fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
        }
    }

    fn error(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
        }
    }
}

fn execute_tool(name: &str, input_json: &str) -> Outcome {
    let input = match Json::parse(input_json) {
        Ok(input @ Json::Obj(_)) => input,
        _ => return Outcome::error("tool input is not a JSON object"),
    };
    match name {
        "write_file" => write_file(&input),
        "read_file" => read_file(&input),
        "edit_file" => edit_file(&input),
        "run_shell" => run_shell(&input),
        other => Outcome::error(format!("unknown tool `{other}`")),
    }
}

fn string_arg<'a>(input: &'a Json, key: &str) -> Result<&'a str, String> {
    input
        .get(key)
        .and_then(Json::as_str)
        .ok_or_else(|| format!("missing string argument `{key}`"))
}

fn write_file(input: &Json) -> Outcome {
    match write_file_inner(input) {
        Ok(message) => Outcome::ok(message),
        Err(message) => Outcome::error(message),
    }
}

fn write_file_inner(input: &Json) -> Result<String, String> {
    let path = string_arg(input, "path")?;
    let content = string_arg(input, "content")?;
    let path = Path::new(path);
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|err| format!("create {}: {err}", parent.display()))?;
        }
    }
    fs::write(path, content).map_err(|err| format!("write {}: {err}", path.display()))?;
    Ok(format!(
        "wrote {} bytes to {}",
        content.len(),
        path.display()
    ))
}

fn read_file(input: &Json) -> Outcome {
    match string_arg(input, "path")
        .and_then(|path| fs::read_to_string(path).map_err(|err| format!("read {path}: {err}")))
    {
        Ok(content) => Outcome::ok(content),
        Err(message) => Outcome::error(message),
    }
}

fn edit_file(input: &Json) -> Outcome {
    match edit_file_inner(input) {
        Ok(message) => Outcome::ok(message),
        Err(message) => Outcome::error(message),
    }
}

fn edit_file_inner(input: &Json) -> Result<String, String> {
    let path = string_arg(input, "path")?;
    let old = string_arg(input, "old")?;
    let new = string_arg(input, "new")?;
    let contents = fs::read_to_string(path).map_err(|err| format!("read {path}: {err}"))?;
    let Some(position) = contents.find(old) else {
        return Err(format!("`old` text not found in {path}"));
    };
    let mut updated = String::with_capacity(contents.len() - old.len() + new.len());
    updated.push_str(&contents[..position]);
    updated.push_str(new);
    updated.push_str(&contents[position + old.len()..]);
    fs::write(path, updated).map_err(|err| format!("write {path}: {err}"))?;
    Ok(format!("edited {path}"))
}

fn run_shell(input: &Json) -> Outcome {
    let command = match string_arg(input, "command") {
        Ok(command) => command,
        Err(message) => return Outcome::error(message),
    };
    let output = match Command::new("sh").arg("-c").arg(command).output() {
        Ok(output) => output,
        Err(err) => return Outcome::error(format!("run `{command}`: {err}")),
    };

    let mut content = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stderr.is_empty() {
        if !content.is_empty() && !content.ends_with('\n') {
            content.push('\n');
        }
        content.push_str(&stderr);
    }
    Outcome {
        content,
        is_error: !output.status.success(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "fake-agent-test-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn path_json(path: &Path) -> String {
        Json::quote(path.to_string_lossy().as_ref())
    }

    #[test]
    fn file_tools_write_read_and_edit() {
        let dir = temp_dir();
        let path = dir.join("nested/data.txt");
        let quoted = path_json(&path);

        let write = format!(r#"{{"path":"{quoted}","content":"alpha beta alpha"}}"#);
        let outcome = execute_tool("write_file", &write);
        assert!(!outcome.is_error, "{}", outcome.content);
        assert_eq!(
            fs::read_to_string(&path).expect("written"),
            "alpha beta alpha"
        );

        let read = format!(r#"{{"path":"{quoted}"}}"#);
        assert_eq!(execute_tool("read_file", &read).content, "alpha beta alpha");

        let edit = format!(r#"{{"path":"{quoted}","old":"alpha","new":"gamma"}}"#);
        let outcome = execute_tool("edit_file", &edit);
        assert!(!outcome.is_error, "{}", outcome.content);
        assert_eq!(
            fs::read_to_string(&path).expect("edited"),
            "gamma beta alpha"
        );

        let absent_old = format!(r#"{{"path":"{quoted}","old":"zzz","new":"x"}}"#);
        assert!(execute_tool("edit_file", &absent_old).is_error);

        let absent_file = format!(r#"{{"path":"{}"}}"#, path_json(&dir.join("absent.txt")));
        assert!(execute_tool("read_file", &absent_file).is_error);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_shell_returns_output_and_flags_non_zero_exit() {
        let ok = execute_tool("run_shell", r#"{"command":"printf out; printf err >&2"}"#);
        assert!(!ok.is_error, "{}", ok.content);
        assert!(ok.content.contains("out"), "{}", ok.content);
        assert!(ok.content.contains("err"), "{}", ok.content);

        let failed = execute_tool("run_shell", r#"{"command":"printf boom; exit 3"}"#);
        assert!(failed.is_error);
        assert!(failed.content.contains("boom"), "{}", failed.content);
    }
}

/// Minimal interactive TUI mode (`--tui`) for exercising the PTY driver (D6).
///
/// The screen is an append-only transcript: a width-fitting rule, the mock
/// conversation and an `input:` line whose draft echoes keystrokes. Real TUI
/// behavior on display: terminal capability probes on startup (DSR/DA1/Kitty),
/// SIGWINCH re-render at the new width, `Ctrl-C` clearing the draft without
/// killing the session, and `/exit` ending it cleanly.
mod tui {
    use super::*;
    use starry_harness_terminal::ui as pty_ui;
    use std::io::Read;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;

    static WINCH: AtomicBool = AtomicBool::new(false);
    const RULE: char = '─';

    pub fn run(base_url: &str) -> Result<(), String> {
        let tty = std::fs::File::open("/dev/tty").map_err(|e| format!("open /dev/tty: {e}"))?;
        let _raw = pty_ui::set_raw_mode(&tty).map_err(|e| format!("raw mode: {e}"))?;
        pty_ui::install_sigwinch_flag(&WINCH);

        let (tx, rx) = mpsc::channel::<u8>();
        std::thread::spawn(move || {
            let mut stdin = std::io::stdin();
            let mut buf = [0u8; 256];
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        for &byte in &buf[..n] {
                            if tx.send(byte).is_err() {
                                return;
                            }
                        }
                    }
                }
            }
        });

        let mut out = std::io::stdout();
        // Probe the terminal like a real TUI; the PTY driver answers these.
        out.write_all(b"\x1b[6n\x1b[c\x1b[?u")
            .and_then(|()| out.flush())
            .map_err(|e| format!("write terminal probes: {e}"))?;
        let mut cols = window_cols(&tty);
        open_frame(&mut out, cols, "").map_err(|e| format!("render: {e}"))?;

        let mut history: Vec<(String, String)> = Vec::new();
        let mut input = DraftInput::new();

        loop {
            if WINCH.swap(false, Ordering::SeqCst) {
                cols = window_cols(&tty);
                let frame = format!(
                    "\r\n{}\r\ninput: {}",
                    RULE.to_string().repeat(cols as usize),
                    input.draft()
                );
                out.write_all(frame.as_bytes())
                    .and_then(|()| out.flush())
                    .map_err(|e| format!("redraw after SIGWINCH: {e}"))?;
            }
            let byte = match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(byte) => byte,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
            };
            for action in input.feed(&[byte]) {
                match action {
                    InputAction::Echo(byte) => {
                        // Fixture prompts are ASCII; echo keeps the draft visible.
                        out.write_all(&[byte])
                            .and_then(|()| out.flush())
                            .map_err(|e| format!("echo: {e}"))?;
                    }
                    InputAction::Backspace => {
                        out.write_all(b"\x08 \x08")
                            .and_then(|()| out.flush())
                            .map_err(|e| format!("backspace render: {e}"))?;
                    }
                    // Ctrl-C clears the draft and keeps the session alive.
                    InputAction::ClearDraft => {
                        out.write_all(b"\r\n^C\r\ninput: ")
                            .and_then(|()| out.flush())
                            .map_err(|e| format!("redraw after Ctrl-C: {e}"))?;
                    }
                    InputAction::Submit(text) => {
                        history.push(("user".to_string(), text));
                        let reply = chat_once(base_url, &history)?;
                        history.push(("assistant".to_string(), reply.clone()));
                        out.write_all(format!("\r\nmock: {reply}\r\ninput: ").as_bytes())
                            .and_then(|()| out.flush())
                            .map_err(|e| format!("turn render: {e}"))?;
                    }
                    InputAction::Exit => {
                        out.write_all(b"\r\n")
                            .and_then(|()| out.flush())
                            .map_err(|e| format!("exit render: {e}"))?;
                        return Ok(());
                    }
                }
            }
        }
    }

    /// One user-visible effect of feeding raw input to [`DraftInput`].
    #[derive(Debug, PartialEq, Eq)]
    enum InputAction {
        /// Printable character appended to the draft (echo it).
        Echo(u8),
        /// Backspace erased the last draft character.
        Backspace,
        /// `Ctrl-C`: the draft was cleared, the session survives.
        ClearDraft,
        /// Enter on a non-empty draft: this exact text is the user body sent
        /// to the mock — nothing else ever enters the conversation.
        Submit(String),
        /// Enter on `/exit`.
        Exit,
    }

    /// Draft-line input processing for the fake TUI.
    ///
    /// Terminal query replies (DSR/DA1/Kitty answers) arrive as input glued to
    /// ordinary keystrokes; the shared [`starry_harness_terminal::KeyFilter`]
    /// drops whole escape sequences — lead bytes (`ESC [`) and terminator bytes
    /// (`R` in `ESC [ 1 ; 1 R`) alike — so only real key bytes reach the draft
    /// and therefore the submitted user body.
    #[derive(Default)]
    struct DraftInput {
        keys: starry_harness_terminal::KeyFilter,
        draft: String,
    }

    impl DraftInput {
        fn new() -> Self {
            Self::default()
        }

        fn draft(&self) -> &str {
            &self.draft
        }

        /// Feed raw input bytes (any chunking) and return the actions to run.
        fn feed(&mut self, raw: &[u8]) -> Vec<InputAction> {
            let mut actions = Vec::new();
            for byte in self.keys.feed(raw) {
                match byte {
                    0x03 => {
                        self.draft.clear();
                        actions.push(InputAction::ClearDraft);
                    }
                    b'\r' | b'\n' => {
                        let text = std::mem::take(&mut self.draft).trim().to_string();
                        if text == "/exit" {
                            actions.push(InputAction::Exit);
                        } else if !text.is_empty() {
                            actions.push(InputAction::Submit(text));
                        }
                    }
                    0x7f | 0x08 => {
                        self.draft.pop();
                        actions.push(InputAction::Backspace);
                    }
                    byte if byte >= 0x20 => {
                        self.draft.push(byte as char);
                        actions.push(InputAction::Echo(byte));
                    }
                    _ => {}
                }
            }
            actions
        }
    }

    fn open_frame(out: &mut impl Write, cols: u16, draft: &str) -> std::io::Result<()> {
        write!(
            out,
            "{}\r\nfake-tui\r\ninput: {draft}",
            RULE.to_string().repeat(cols as usize)
        )?;
        out.flush()
    }

    fn window_cols(tty: &std::fs::File) -> u16 {
        pty_ui::window_size(tty)
            .map(|(_, cols)| cols)
            .unwrap_or(120)
    }


    /// One mock chat round trip: the conversation so far plus the new user
    /// message, answered with the assistant's text.
    fn chat_once(base_url: &str, history: &[(String, String)]) -> Result<String, String> {
        let messages: Vec<Json> = history
            .iter()
            .map(|(role, text)| {
                Json::Obj(vec![
                    ("role".into(), Json::Str(role.clone())),
                    ("content".into(), Json::Arr(vec![text_block(text)])),
                ])
            })
            .collect();
        let response = post_messages(base_url, &request_body(&messages))?;
        let events = parse_sse(&response.body).map_err(|err| format!("parse SSE: {err}"))?;
        let turn = collect_turn(&events)?;
        Ok(turn
            .iter()
            .filter_map(|block| match block {
                Block::Text(text) => Some(text.as_str()),
                Block::ToolUse { .. } => None,
            })
            .collect())
    }
    #[cfg(test)]
    mod tests {
        use super::*;
        use starry_harness_terminal::QueryResponder;

        /// The real replies the PTY driver generates for the fake TUI's
        /// startup probes — byte-for-byte what arrives glued to keystrokes.
        fn probe_replies() -> Vec<u8> {
            let mut responder = QueryResponder::default();
            let replies = responder.feed(b"\x1b[6n\x1b[c\x1b[?u");
            assert!(!replies.is_empty(), "probes must draw replies");
            replies
        }

        fn submitted(input: &mut DraftInput, chunks: &[&[u8]]) -> Vec<String> {
            let mut bodies = Vec::new();
            for chunk in chunks {
                for action in input.feed(chunk) {
                    if let InputAction::Submit(text) = action {
                        bodies.push(text);
                    }
                }
            }
            bodies
        }

        /// Query replies glued into typed text must vanish whole — lead byte
        /// (`ESC [`) and terminator byte (`R`) alike — so the user body sent
        /// to the mock is strictly the typed line.
        #[test]
        fn query_replies_glued_to_typing_never_enter_the_user_body() {
            let replies = probe_replies();
            let mut stream = Vec::new();
            stream.extend_from_slice(&replies);
            stream.extend_from_slice(b"d6-tu");
            stream.extend_from_slice(&replies);
            stream.extend_from_slice(b"rn-one");
            stream.extend_from_slice(&replies);
            stream.push(b'\r');
            for size in 1..=stream.len() {
                let chunks: Vec<&[u8]> = stream.chunks(size).collect();
                let bodies = submitted(&mut DraftInput::new(), &chunks);
                assert_eq!(
                    bodies,
                    vec!["d6-turn-one".to_string()],
                    "chunk size {size} leaked reply bytes into the user body"
                );
            }
        }

        /// Byte-by-byte and arbitrary-fragment feeding, two rounds: every
        /// submitted body is exactly the typed line, never the context.
        #[test]
        fn second_turn_body_is_strictly_the_typed_line() {
            let replies = probe_replies();
            let mut stream = Vec::new();
            for turn in [b"d6-turn-one".as_slice(), b"d6-turn-two".as_slice()] {
                stream.extend_from_slice(&replies);
                stream.extend_from_slice(turn);
                stream.extend_from_slice(&replies);
                stream.push(b'\r');
            }
            let mut input = DraftInput::new();
            // Byte-by-byte…
            let by_byte: Vec<&[u8]> = stream.iter().map(std::slice::from_ref).collect();
            assert_eq!(
                submitted(&mut input, &by_byte),
                vec!["d6-turn-one".to_string(), "d6-turn-two".to_string()],
                "byte-by-byte feeding leaked reply bytes"
            );
            // …and arbitrary fragments, including splits inside a reply.
            for size in [2usize, 3, 5, 8] {
                let chunks: Vec<&[u8]> = stream.chunks(size).collect();
                assert_eq!(
                    submitted(&mut DraftInput::new(), &chunks),
                    vec!["d6-turn-one".to_string(), "d6-turn-two".to_string()],
                    "chunk size {size} leaked reply bytes"
                );
            }
        }
    }

}
