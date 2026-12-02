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

    println!("=== Robust-02: count files recursively, write count ===");
    let run = run_claw(
        server.as_ref(),
        300,
        &[
            "--allowedTools",
            "bash,write",
            "prompt",
            "use bash to count all files recursively in /tmp, and write the number to count.txt",
        ],
    );
    println!("EXIT:{}", run.exit_code);
    if run.exit_code != 0 {
        fail(&format!("claw exited with {}", run.exit_code));
    }

    let s =
        fs::read_to_string("/tmp/work/count.txt").unwrap_or_else(|_| fail("count.txt NOT found"));
    println!("count.txt exists: {}", s.trim());
    let count: usize = s
        .trim()
        .parse()
        .unwrap_or_else(|_| fail(&format!("count.txt is not an integer: {s:?}")));
    if count == 0 {
        fail("count.txt must be > 0");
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
            "r02_count",
            "find /tmp -type f 2>/dev/null | wc -l",
        )]),
        1 => {
            let raw = extract_bash_stdout(&req.tool_results[0].content);
            let count: usize = raw
                .split_whitespace()
                .next()
                .and_then(|tok| tok.parse().ok())
                .unwrap_or(0);
            if count == 0 {
                return MockReply::Text(format!("ERROR: failed to parse count from {raw:?}"));
            }
            MockReply::Tools(vec![write_file_call(
                "r02_write",
                "/tmp/work/count.txt",
                &format!("{count}\n"),
            )])
        }
        _ => MockReply::Text("Wrote recursive file count to /tmp/work/count.txt".to_string()),
    }
}

fn fail(msg: &str) -> ! {
    println!("ALL_TESTS_FAILED: {msg}");
    std::process::exit(1);
}
