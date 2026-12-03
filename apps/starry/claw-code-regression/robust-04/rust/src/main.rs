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

    println!("=== Robust-04: date and /etc listing report ===");
    let run = run_claw(
        server.as_ref(),
        600,
        &[
            "--allowedTools",
            "bash,write",
            "prompt",
            "create a markdown report with the current date and a listing of files in /etc, save \
             to report.md",
        ],
    );
    println!("EXIT:{}", run.exit_code);
    if run.exit_code != 0 {
        fail(&format!("claw exited with {}", run.exit_code));
    }

    let s =
        fs::read_to_string("/tmp/work/report.md").unwrap_or_else(|_| fail("report.md NOT found"));
    let line_count = s.lines().count();
    println!("report.md: {line_count} lines");
    if line_count < 10 || !(s.to_lowercase().contains("date") || s.contains("20")) {
        fail("report.md missing expected lines or date");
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
            "r04_collect",
            "printf 'Date: '; date; printf '\\n/etc files:\\n'; ls /etc | head -n 40",
        )]),
        1 => {
            let out = extract_bash_stdout(&req.tool_results[0].content);
            let report = format!(
                "# System Date and /etc Report\n\n```\n{}\n```\n",
                out.trim()
            );
            MockReply::Tools(vec![write_file_call(
                "r04_write",
                "/tmp/work/report.md",
                &report,
            )])
        }
        _ => MockReply::Text("Wrote report to /tmp/work/report.md".to_string()),
    }
}

fn fail(msg: &str) -> ! {
    println!("ALL_TESTS_FAILED: {msg}");
    std::process::exit(1);
}
