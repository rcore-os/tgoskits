use std::fs;

use mock_anthropic::{
    MockReply, MockServer, TurnRequest, bash_call, extract_bash_stdout, prepare_workspace,
    run_claw, uses_external_api, write_file_call,
};

const CLAW_BYTES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/claw-binary"));
const PIPELINE_SCRIPT: &str = "\
#!/bin/sh
set -e
awk 'BEGIN { srand(42); for (i = 0; i < 100; i++) print int(rand() * 1000) }' \\
    | sort -n > /tmp/work/sorted.txt
awk '
{
    a[NR] = $1
    sum += $1
}
END {
    n = NR
    min = a[1]
    max = a[n]
    avg = sum / n
    if (n % 2 == 1) {
        med = a[(n + 1) / 2]
    } else {
        med = (a[n / 2] + a[n / 2 + 1]) / 2.0
    }
    printf \"- count: %d\\n- min: %d\\n- max: %d\\n- average: %.2f\\n- median: %.2f\\n\", n, min, \
                               max, avg, med
}
' /tmp/work/sorted.txt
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

    println!("=== Robust-11: data pipeline with statistics ===");
    let run = run_claw(
        server.as_ref(),
        900,
        &[
            "--allowedTools",
            "bash,write",
            "prompt",
            "write a multi-step data pipeline: generate 100 random numbers, sort them, compute \
             min/max/average/median, and write a summary report to stats.md",
        ],
    );
    println!("EXIT:{}", run.exit_code);
    if run.exit_code != 0 {
        fail(&format!("claw exited with {}", run.exit_code));
    }

    let s = fs::read_to_string("/tmp/work/stats.md").unwrap_or_else(|_| fail("stats.md NOT found"));
    println!("stats.md: {} lines", s.lines().count());
    let lower = s.to_lowercase();
    if !(lower.contains("min")
        && lower.contains("max")
        && lower.contains("average")
        && lower.contains("median"))
    {
        fail("stats.md must contain all four metrics: min, max, average, median");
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
        if stats.sse_requests < 4 || stats.tool_results_received < 3 || stats.auth_checked < 4 {
            fail("unexpected mock telemetry counts");
        }
    }

    println!("ALL_TESTS_DONE");
}

fn handle_turn(req: &TurnRequest) -> MockReply {
    match req.tool_results.len() {
        0 => MockReply::Tools(vec![write_file_call(
            "r11_pipe",
            "/tmp/work/pipeline.sh",
            PIPELINE_SCRIPT,
        )]),
        1 => MockReply::Tools(vec![bash_call("r11_run", "sh /tmp/work/pipeline.sh")]),
        2 => {
            let out = extract_bash_stdout(&req.tool_results[1].content);
            let report = format!("# Data Pipeline Statistics\n\n{}\n", out.trim());
            MockReply::Tools(vec![write_file_call(
                "r11_write",
                "/tmp/work/stats.md",
                &report,
            )])
        }
        _ => MockReply::Text("Wrote data pipeline summary to /tmp/work/stats.md".to_string()),
    }
}

fn fail(msg: &str) -> ! {
    println!("ALL_TESTS_FAILED: {msg}");
    std::process::exit(1);
}
