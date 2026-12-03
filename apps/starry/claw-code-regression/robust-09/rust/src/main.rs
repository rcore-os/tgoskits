use std::fs;

use mock_anthropic::{
    MockReply, MockServer, TurnRequest, bash_call, extract_bash_stdout, prepare_workspace,
    run_claw, uses_external_api, write_file_call,
};

const CLAW_BYTES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/claw-binary"));
const CSV_AVG_SCRIPT: &str = "\
#!/bin/sh
set -e
cat <<'EOF' > /tmp/work/data.csv
name,age,score
Alice,24,80
Bob,27,90
Carol,22,85
Dave,31,88
Eve,29,92
Frank,25,81
Grace,28,89
Heidi,26,84
Ivan,30,87
Judy,23,89
EOF
awk -F, 'NR > 1 { sum += $3; n++ } END { printf \"%.2f\\n\", sum / n }' /tmp/work/data.csv > \
                              /tmp/work/avg.txt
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

    println!("=== Robust-09: CSV generation and average score ===");
    let run = run_claw(
        server.as_ref(),
        900,
        &[
            "--allowedTools",
            "bash,write",
            "prompt",
            "write a shell script that generates a CSV file with headers name,age,score and 10 \
             rows of sample data, then compute the average score using awk or cut and save the \
             average to avg.txt",
        ],
    );
    println!("EXIT:{}", run.exit_code);
    if run.exit_code != 0 {
        fail(&format!("claw exited with {}", run.exit_code));
    }

    let s = fs::read_to_string("/tmp/work/avg.txt").unwrap_or_else(|_| fail("avg.txt NOT found"));
    println!("avg.txt: {}", s.trim());
    if s.trim() != "86.50" {
        fail(&format!("expected avg.txt == 86.50, got {:?}", s.trim()));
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
            "r09_script",
            "/tmp/work/csv_avg.sh",
            CSV_AVG_SCRIPT,
        )]),
        1 => MockReply::Tools(vec![bash_call(
            "r09_run",
            "sh /tmp/work/csv_avg.sh && cat /tmp/work/avg.txt",
        )]),
        _ => {
            let out = extract_bash_stdout(&req.tool_results[1].content);
            if out.trim() == "86.50" {
                MockReply::Text(format!("Computed average score: {}", out.trim()))
            } else {
                MockReply::Text(format!("ERROR: unexpected average output: {}", out.trim()))
            }
        }
    }
}

fn fail(msg: &str) -> ! {
    println!("ALL_TESTS_FAILED: {msg}");
    std::process::exit(1);
}
