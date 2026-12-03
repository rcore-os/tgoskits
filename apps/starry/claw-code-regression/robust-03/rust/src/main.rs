use std::fs;

use mock_anthropic::{
    MockReply, MockServer, TurnRequest, bash_call, extract_bash_stdout, prepare_workspace,
    run_claw, uses_external_api, write_file_call,
};

const CLAW_BYTES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/claw-binary"));
const SQUARES_SCRIPT: &str = "\
#!/bin/sh
i=1
while [ \"$i\" -le 100 ]; do
    printf '%d %d\\n' \"$i\" \"$((i * i))\"
    i=$((i + 1))
done
";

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

    println!("=== Robust-03: print numbers 1-100 with squares ===");
    let run = run_claw(
        server.as_ref(),
        600,
        &[
            "--allowedTools",
            "bash,write",
            "prompt",
            "write a shell script that prints numbers 1 to 100 with their squares, run it, and \
             save the output to squares.txt",
        ],
    );
    println!("EXIT:{}", run.exit_code);
    if run.exit_code != 0 {
        fail(&format!("claw exited with {}", run.exit_code));
    }

    let s = fs::read_to_string("/tmp/work/squares.txt")
        .unwrap_or_else(|_| fail("squares.txt NOT found"));
    let lines: Vec<&str> = s.lines().collect();
    let last = lines.last().copied().unwrap_or("");
    println!("squares.txt: {} lines, last line: {last}", lines.len());
    if lines.len() != 100 || !last.contains("10000") {
        fail(&format!(
            "expected 100 lines ending with 10000, got {} lines (last={last:?})",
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
        0 => MockReply::Tools(vec![write_file_call(
            "r03_script",
            "/tmp/work/squares.sh",
            SQUARES_SCRIPT,
        )]),
        1 => MockReply::Tools(vec![bash_call(
            "r03_run",
            "sh /tmp/work/squares.sh > /tmp/work/squares.txt && tail -n 1 /tmp/work/squares.txt",
        )]),
        _ => {
            let tail = extract_bash_stdout(&req.tool_results[1].content);
            if tail.contains("10000") {
                MockReply::Text(format!("Generated squares.txt; last line: {}", tail.trim()))
            } else {
                MockReply::Text(format!("ERROR: unexpected tail output: {}", tail.trim()))
            }
        }
    }
}

fn fail(msg: &str) -> ! {
    println!("ALL_TESTS_FAILED: {msg}");
    std::process::exit(1);
}
