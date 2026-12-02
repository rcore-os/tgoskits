use std::fs;

use mock_anthropic::{
    MockReply, MockServer, TurnRequest, bash_call, extract_bash_stdout, prepare_workspace,
    run_claw, uses_external_api, write_file_call,
};

const CLAW_BYTES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/claw-binary"));
const WORDS_TXT: &str = "\
zebra
apple
mango
quartz
velvet
harbor
canyon
falcon
glacier
lantern
meadow
neptune
orchid
prism
river
summit
thunder
urchin
voyage
willow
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

    println!("=== Robust-08: word list generation and analysis ===");
    let run = run_claw(
        server.as_ref(),
        900,
        &[
            "--allowedTools",
            "bash,write",
            "prompt",
            "create a text file with 20 random words, then use bash to sort them alphabetically, \
             count characters per word, and save the full analysis to wordstats.txt",
        ],
    );
    println!("EXIT:{}", run.exit_code);
    if run.exit_code != 0 {
        fail(&format!("claw exited with {}", run.exit_code));
    }

    let s = fs::read_to_string("/tmp/work/wordstats.txt")
        .unwrap_or_else(|_| fail("wordstats.txt NOT found"));
    let lines: Vec<&str> = s.lines().filter(|l| !l.trim().is_empty()).collect();
    println!("wordstats.txt: {} lines", lines.len());
    if lines.len() != 20 {
        fail(&format!(
            "expected 20 lines in wordstats.txt, got {}",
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
        if lines.first() != Some(&"apple 5") || lines.last() != Some(&"zebra 5") {
            fail(&format!(
                "wordstats.txt sorting/length mismatch: first={:?}, last={:?}",
                lines.first(),
                lines.last()
            ));
        }
    }

    println!("ALL_TESTS_DONE");
}

fn handle_turn(req: &TurnRequest) -> MockReply {
    match req.tool_results.len() {
        0 => MockReply::Tools(vec![write_file_call(
            "r08_words",
            "/tmp/work/words.txt",
            WORDS_TXT,
        )]),
        1 => MockReply::Tools(vec![bash_call(
            "r08_analyze",
            "sort /tmp/work/words.txt | awk '{printf \"%s %d\\n\", $0, length($0)}' > \
             /tmp/work/wordstats.txt && wc -l /tmp/work/wordstats.txt",
        )]),
        _ => {
            let out = extract_bash_stdout(&req.tool_results[1].content);
            if out.split_whitespace().next() == Some("20") {
                MockReply::Text(
                    "Saved 20-line word analysis to /tmp/work/wordstats.txt".to_string(),
                )
            } else {
                MockReply::Text(format!("ERROR: unexpected line count: {}", out.trim()))
            }
        }
    }
}

fn fail(msg: &str) -> ! {
    println!("ALL_TESTS_FAILED: {msg}");
    std::process::exit(1);
}
