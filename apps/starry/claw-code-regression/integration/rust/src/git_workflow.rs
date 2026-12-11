use std::{
    fs,
    process::Command,
    sync::{Arc, Mutex},
};

use mock_anthropic::{
    MockReply, MockServer, bash_call, extract_bash_exit_code, extract_bash_stdout, run_claw,
};

const ROOT: &str = "/tmp/work/git-example";
const PROMPT: &str =
    "In git-example, inspect the diff for notes.txt, then stage and commit only that file.";
const CALL_ID: &str = "git_workflow";
const COMMAND: &str = "cd git-example && git --no-pager diff -- notes.txt && git add -- notes.txt \
                       && git -c user.name=Fixture -c user.email=fixture@example.invalid commit \
                       -m 'Update notes'";

pub fn run() -> Result<(), String> {
    fs::create_dir(ROOT).map_err(|error| format!("create Git fixture: {error}"))?;
    git(&["init", "-q"])?;
    write("notes.txt", "original notes\n")?;
    write("unrelated.txt", "original unrelated content\n")?;
    git(&["add", "--", "notes.txt", "unrelated.txt"])?;
    git(&[
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.invalid",
        "commit",
        "-qm",
        "Initial fixture",
    ])?;
    let initial = git(&["rev-parse", "HEAD"])?;
    write("notes.txt", "updated notes\n")?;
    write("unrelated.txt", "keep this edit uncommitted\n")?;

    let outcome = Arc::new(Mutex::new(None));
    let observed = Arc::clone(&outcome);
    let server = MockServer::start(move |request| {
        if request.user_prompt == PROMPT && request.tool_results.is_empty() {
            return MockReply::Tools(vec![bash_call(CALL_ID, COMMAND)]);
        }
        let result = match request.tool_results.as_slice() {
            [result]
                if request.user_prompt == PROMPT
                    && result.tool_use_id == CALL_ID
                    && !result.is_error
                    && extract_bash_exit_code(&result.content) == Some(0) =>
            {
                let output = extract_bash_stdout(&result.content);
                if output.lines().any(|line| line == "-original notes")
                    && output.lines().any(|line| line == "+updated notes")
                {
                    Ok(())
                } else {
                    Err(format!(
                        "missing expected git diff in tool output: {output}"
                    ))
                }
            }
            _ => Err(format!(
                "unexpected or failed Git tool result: {:?}",
                request.tool_results
            )),
        };
        let reply = match &result {
            Ok(()) => "Git tool result verified.".into(),
            Err(error) => format!("ERROR: {error}"),
        };
        *observed.lock().expect("Git result lock") = Some(result);
        MockReply::Text(reply)
    })
    .map_err(|error| format!("start Git mock: {error}"))?;

    println!("=== Project: inspect, stage and commit a Git change ===");
    let run = run_claw(
        Some(&server),
        120,
        &["--allowedTools", "bash", "prompt", PROMPT],
    );
    if run.exit_code != 0 {
        return Err(format!("Git Harness exited with {}", run.exit_code));
    }
    outcome
        .lock()
        .expect("Git result lock")
        .take()
        .ok_or("missing Git tool result")??;

    let parent = git(&["rev-parse", "HEAD^"])?;
    let changed = git(&["diff-tree", "--no-commit-id", "--name-only", "-r", "HEAD"])?;
    let notes = git(&["show", "HEAD:notes.txt"])?;
    let status = git(&["status", "--porcelain"])?;
    if parent != initial
        || changed != "notes.txt\n"
        || notes != "updated notes\n"
        || status != " M unrelated.txt\n"
    {
        return Err(format!(
            "incorrect Git commit or worktree: parent={parent:?}, files={changed:?}, \
             notes={notes:?}, status={status:?}"
        ));
    }
    println!("HARNESS_GIT_WORKFLOW_PASSED");
    Ok(())
}

fn write(name: &str, contents: &str) -> Result<(), String> {
    fs::write(format!("{ROOT}/{name}"), contents).map_err(|error| format!("write {name}: {error}"))
}

fn git(args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(ROOT)
        .output()
        .map_err(|error| format!("run git {args:?}: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    String::from_utf8(output.stdout).map_err(|error| format!("decode git {args:?}: {error}"))
}
