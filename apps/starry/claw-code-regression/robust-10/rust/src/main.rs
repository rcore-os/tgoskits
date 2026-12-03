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

    println!("=== Robust-10: system reconnaissance report ===");
    let run = run_claw(
        server.as_ref(),
        900,
        &[
            "--allowedTools",
            "bash,write",
            "prompt",
            "create a comprehensive system reconnaissance report: check uname -a, list mount \
             points, show memory info from /proc/meminfo, list all running processes, and compile \
             everything into a sysreport.md file",
        ],
    );
    println!("EXIT:{}", run.exit_code);
    if run.exit_code != 0 {
        fail(&format!("claw exited with {}", run.exit_code));
    }

    let s = fs::read_to_string("/tmp/work/sysreport.md")
        .unwrap_or_else(|_| fail("sysreport.md NOT found"));
    println!("sysreport.md: {} lines", s.lines().count());
    let lower = s.to_lowercase();
    let has_os = lower.contains("uname") || lower.contains("linux") || lower.contains("starry");
    if !has_os || !s.contains("MemTotal") {
        fail("sysreport.md missing required OS identity or MemTotal info");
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
            "r10_recon",
            "printf '## uname\\n'; uname -a; printf '\\n## mount\\n'; mount; printf '\\n## \
             meminfo\\n'; head -n 10 /proc/meminfo; printf '\\n## ps\\n'; ps",
        )]),
        1 => {
            let out = extract_bash_stdout(&req.tool_results[0].content);
            let report = format!("# System Reconnaissance Report\n\n{}\n", out.trim());
            MockReply::Tools(vec![write_file_call(
                "r10_write",
                "/tmp/work/sysreport.md",
                &report,
            )])
        }
        _ => MockReply::Text("Wrote system report to /tmp/work/sysreport.md".to_string()),
    }
}

fn fail(msg: &str) -> ! {
    println!("ALL_TESTS_FAILED: {msg}");
    std::process::exit(1);
}
