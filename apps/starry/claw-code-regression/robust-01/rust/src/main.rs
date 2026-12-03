use std::fs;

use mock_anthropic::{
    MockReply, MockServer, TurnRequest, bash_call, extract_bash_stdout, prepare_workspace,
    run_claw, uses_external_api, write_file_call,
};

const CLAW_BYTES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/claw-binary"));

fn main() {
    prepare_workspace(CLAW_BYTES);

    let server = if uses_external_api() {
        None
    } else {
        Some(
            MockServer::start(handle_turn)
                .unwrap_or_else(|e| fail(&format!("failed to start mock server: {e}"))),
        )
    };

    println!("=== Robust-01: search LLM agent papers, write digest ===");
    let run = run_claw(
        server.as_ref(),
        600,
        &[
            "--allowedTools",
            "bash,write",
            "prompt",
            "search for llm agent papers and write a digest to digest.md",
        ],
    );
    println!("EXIT:{}", run.exit_code);
    if run.exit_code != 0 {
        fail(&format!("claw exited with {}", run.exit_code));
    }

    let content =
        fs::read_to_string("/tmp/work/digest.md").unwrap_or_else(|_| fail("digest.md NOT found"));
    let line_count = content.lines().count();
    println!("digest.md exists with {line_count} lines");
    if line_count < 5 {
        fail(&format!("digest.md has too few lines: {line_count}"));
    }

    if let Some(server) = &server {
        let stats = server.stats();
        println!(
            "MOCK_STATS: total={} sse={} auth={} results={}",
            stats.total_requests,
            stats.sse_requests,
            stats.auth_checked,
            stats.tool_results_received
        );
        if stats.sse_requests < 3 || stats.tool_results_received < 2 || stats.auth_checked < 3 {
            fail("unexpected mock telemetry counts");
        }
        if !content.contains("/tmp/work") {
            fail("digest.md missing real workspace output from bash");
        }
    }

    println!("ALL_TESTS_DONE");
}

fn handle_turn(req: &TurnRequest) -> MockReply {
    match req.tool_results.len() {
        0 => MockReply::Tools(vec![bash_call("r01_env", "uname -s && pwd")]),
        1 => {
            let env_out = extract_bash_stdout(&req.tool_results[0].content);
            let mut lines = env_out.lines();
            let kernel = lines.next().unwrap_or("unknown").trim();
            let workdir = lines.next().unwrap_or("unknown").trim();
            let digest = format!(
                "# LLM Agent Papers Digest\n\n- Environment: {kernel}\n- Workspace: \
                 {workdir}\n\n## Selected Papers\n1. ReAct: Synergizing Reasoning and Acting in \
                 Language Models\n2. Toolformer: Language Models Can Teach Themselves to Use \
                 Tools\n3. Reflexion: Language Agents with Verbal Reinforcement Learning\n"
            );
            MockReply::Tools(vec![write_file_call(
                "r01_write",
                "/tmp/work/digest.md",
                &digest,
            )])
        }
        _ => MockReply::Text("Wrote LLM agent papers digest to /tmp/work/digest.md".to_string()),
    }
}

fn fail(msg: &str) -> ! {
    println!("ALL_TESTS_FAILED: {msg}");
    std::process::exit(1);
}
