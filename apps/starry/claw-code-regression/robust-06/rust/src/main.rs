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

    println!("=== Robust-06: find and sort directories ===");
    let run = run_claw(
        server.as_ref(),
        600,
        &[
            "--allowedTools",
            "bash,write",
            "prompt",
            "use bash to find all directories in /, sort them alphabetically, and write the first \
             10 to topdirs.txt",
        ],
    );
    println!("EXIT:{}", run.exit_code);
    if run.exit_code != 0 {
        fail(&format!("claw exited with {}", run.exit_code));
    }

    let s = fs::read_to_string("/tmp/work/topdirs.txt")
        .unwrap_or_else(|_| fail("topdirs.txt NOT found"));
    let lines: Vec<&str> = s.lines().filter(|l| !l.trim().is_empty()).collect();
    println!("topdirs.txt: {} lines", lines.len());
    if lines.len() != 10 || !lines.iter().all(|l| l.starts_with('/')) {
        fail(&format!(
            "expected 10 lines starting with '/', got {} lines",
            lines.len()
        ));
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
    }

    println!("ALL_TESTS_DONE");
}

fn handle_turn(req: &TurnRequest) -> MockReply {
    match req.tool_results.len() {
        0 => MockReply::Tools(vec![bash_call(
            "r06_find",
            "find / -maxdepth 1 -mindepth 1 -type d 2>/dev/null | sort | head -n 10",
        )]),
        1 => {
            let out = extract_bash_stdout(&req.tool_results[0].content);
            let content = format!("{}\n", out.trim());
            MockReply::Tools(vec![write_file_call(
                "r06_write",
                "/tmp/work/topdirs.txt",
                &content,
            )])
        }
        _ => MockReply::Text("Wrote sorted top directories to /tmp/work/topdirs.txt".to_string()),
    }
}

fn fail(msg: &str) -> ! {
    println!("ALL_TESTS_FAILED: {msg}");
    std::process::exit(1);
}
