use std::{
    fs,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use mock_anthropic::{
    MockReply, MockServer, ToolCall, TurnRequest, bash_call, extract_bash_exit_code,
    extract_bash_stdout, json, run_claw, uses_external_api,
};

const PATH: &str = "/tmp/work/greeting.sh";
const COMPLETION: &str = "/tmp/work/.workflow-command-ok";
const BEFORE: &str = "printf '%s\\n' 'hello'\n";
const AFTER: &str = "printf '%s\\n' '你好'\n";
const PROMPT: &str =
    "Read greeting.sh, edit only hello to 你好, then run sh greeting.sh and report its output.";

pub fn run() -> Result<(), String> {
    fs::write(PATH, BEFORE).map_err(|e| format!("prepare greeting.sh: {e}"))?;
    match fs::remove_file(COMPLETION) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("remove previous command completion: {e}")),
    }
    let completed = Arc::new(AtomicBool::new(false));
    let observed = Arc::clone(&completed);
    let server = if uses_external_api() {
        None
    } else {
        Some(
            MockServer::start(move |req| handle_turn(req, &observed))
                .map_err(|e| format!("start file workflow mock: {e}"))?,
        )
    };
    println!("=== Project: read, edit and execute ===");
    let result = run_claw(
        server.as_ref(),
        120,
        &["--allowedTools", "read,edit,bash", "prompt", PROMPT],
    );
    let actual = fs::read_to_string(PATH).map_err(|e| format!("read edited greeting.sh: {e}"))?;
    if result.exit_code != 0 || actual != AFTER {
        return Err(format!(
            "file workflow: exit={}, content={actual:?}",
            result.exit_code
        ));
    }
    // This Claw version encodes signal termination like exit 0. Require an
    // independent receipt written only after the program exits successfully.
    if server.is_some()
        && (!completed.load(Ordering::SeqCst)
            || fs::read_to_string(COMPLETION).ok().as_deref() != Some("done\n"))
    {
        return Err(
            "file workflow did not return successful read/edit/execute tool results".into(),
        );
    }
    if server.is_none() && !result.stdout.contains("你好") {
        return Err("external file workflow did not report the program output".into());
    }
    println!("HARNESS_FILE_WORKFLOW_PASSED");
    Ok(())
}

fn handle_turn(req: &TurnRequest, completed: &AtomicBool) -> MockReply {
    match next_call(req) {
        Ok(Some(call)) => MockReply::Tools(vec![call]),
        Ok(None) => {
            completed.store(true, Ordering::SeqCst);
            MockReply::Text("File workflow verified.".into())
        }
        Err(error) => MockReply::Text(format!("ERROR: {error}")),
    }
}

fn next_call(req: &TurnRequest) -> Result<Option<ToolCall>, String> {
    if req.user_prompt != PROMPT {
        return Err("unexpected file workflow prompt".into());
    }
    let results = &req.tool_results;
    let ids = ["workflow_read", "workflow_edit", "workflow_run"];
    if results.len() > ids.len()
        || results
            .iter()
            .zip(ids)
            .any(|(result, id)| result.tool_use_id != id || result.is_error)
    {
        return Err("unexpected or failed file workflow tool result".into());
    }
    if let Some(read) = results.first() {
        let root = json::parse(&read.content).map_err(|e| format!("read result JSON: {e}"))?;
        let content = root
            .get("file")
            .and_then(|file| file.get("content"))
            .and_then(json::Json::as_str);
        // read_file serializes selected lines without the final line separator.
        if content != Some(BEFORE.trim_end_matches('\n')) {
            return Err(format!(
                "read_file returned unexpected content: {content:?}"
            ));
        }
    }
    match results.len() {
        0 => Ok(Some(ToolCall {
            id: ids[0].into(),
            name: "read_file".into(),
            input_json: format!(r#"{{"path":{}}}"#, json::quote(PATH)),
        })),
        1 => Ok(Some(ToolCall {
            id: ids[1].into(),
            name: "edit_file".into(),
            input_json: format!(
                r#"{{"path":{},"old_string":"hello","new_string":"你好"}}"#,
                json::quote(PATH)
            ),
        })),
        2 => Ok(Some(bash_call(
            ids[2],
            "sh greeting.sh && printf 'done\\n' > .workflow-command-ok",
        ))),
        3 => {
            let run = &results[2];
            if extract_bash_exit_code(&run.content) != Some(0)
                || extract_bash_stdout(&run.content) != "你好\n"
            {
                return Err(format!(
                    "unexpected program execution result: {}",
                    run.content
                ));
            }
            Ok(None)
        }
        _ => unreachable!(),
    }
}
