use std::fs;

use mock_anthropic::{
    MockReply, MockServer, TurnRequest, bash_call, extract_bash_stdout, prepare_workspace,
    run_claw, uses_external_api, write_file_call,
};

const CLAW_BYTES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/claw-binary"));
const EULER1_C: &str = "\
#include <stdio.h>

int main(void) {
    int sum = 0;
    for (int i = 1; i < 1000; i++) {
        if (i % 3 == 0 || i % 5 == 0) {
            sum += i;
        }
    }
    printf(\"%d\\n\", sum);
    return 0;
}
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

    println!("=== Robust-07: C program for Project Euler #1 ===");
    let run = run_claw(
        server.as_ref(),
        900,
        &[
            "--allowedTools",
            "bash,write",
            "prompt",
            "write a C program that computes the sum of all multiples of 3 or 5 below 1000, \
             compile it with gcc, run it, and save the output to euler1.txt",
        ],
    );
    println!("EXIT:{}", run.exit_code);
    if run.exit_code != 0 {
        fail(&format!("claw exited with {}", run.exit_code));
    }

    let s =
        fs::read_to_string("/tmp/work/euler1.txt").unwrap_or_else(|_| fail("euler1.txt NOT found"));
    println!("euler1.txt: {}", s.trim());
    if s.trim() != "233168" {
        fail(&format!(
            "expected euler1.txt == 233168, got {:?}",
            s.trim()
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
            "r07_c",
            "/tmp/work/euler1.c",
            EULER1_C,
        )]),
        1 => MockReply::Tools(vec![bash_call(
            "r07_build",
            "gcc -O2 -o /tmp/work/euler1 /tmp/work/euler1.c && /tmp/work/euler1 > \
             /tmp/work/euler1.txt && cat /tmp/work/euler1.txt",
        )]),
        _ => {
            let out = extract_bash_stdout(&req.tool_results[1].content);
            if out.contains("233168") {
                MockReply::Text(format!("Computed Project Euler #1: {}", out.trim()))
            } else {
                MockReply::Text(format!("ERROR: unexpected euler1 output: {}", out.trim()))
            }
        }
    }
}

fn fail(msg: &str) -> ! {
    println!("ALL_TESTS_FAILED: {msg}");
    std::process::exit(1);
}
