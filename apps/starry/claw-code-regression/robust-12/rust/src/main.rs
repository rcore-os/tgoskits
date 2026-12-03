use std::{
    fs,
    sync::{
        Condvar, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use mock_anthropic::{
    MockReply, MockServer, TurnRequest, agent_call, bash_call, extract_bash_stdout,
    extract_json_field, prepare_workspace, run_claw, uses_external_api, write_file_call,
};

const CLAW_BYTES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/claw-binary"));
const RENDEZVOUS_TIMEOUT: Duration = Duration::from_secs(30);

static RENDEZVOUS: OnceLock<(Mutex<u8>, Condvar)> = OnceLock::new();
static RENDEZVOUS_MET: AtomicBool = AtomicBool::new(false);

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

    println!("=== Robust-12: multi-agent — spawn 2 sub-agents in parallel ===");
    let run = run_claw(
        server.as_ref(),
        600,
        &[
            "--allowedTools",
            "bash,write,Agent",
            "prompt",
            "Use two sub-agents in parallel. Sub-agent 1: create file /tmp/work/a.txt with \
             content \"apple\". Sub-agent 2: create file /tmp/work/b.txt with content \"banana\". \
             After both finish, create /tmp/work/merged.txt combining both contents on separate \
             lines. Say exactly DONE when complete.",
        ],
    );
    println!("EXIT:{}", run.exit_code);
    if run.exit_code != 0 {
        fail(&format!("claw exited with {}", run.exit_code));
    }

    let a = fs::read_to_string("/tmp/work/a.txt").unwrap_or_else(|_| fail("a.txt NOT found"));
    let b = fs::read_to_string("/tmp/work/b.txt").unwrap_or_else(|_| fail("b.txt NOT found"));
    let merged =
        fs::read_to_string("/tmp/work/merged.txt").unwrap_or_else(|_| fail("merged.txt NOT found"));
    println!("a.txt={:?} b.txt={:?} merged.txt={:?}", a, b, merged);

    let merged_lines: Vec<&str> = merged
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if a.trim() != "apple" || b.trim() != "banana" || merged_lines != vec!["apple", "banana"] {
        fail("a.txt, b.txt, or merged.txt content mismatch");
    }

    if let Some(server) = &server {
        let stats = server.stats();
        let rendezvous = RENDEZVOUS_MET.load(Ordering::SeqCst);
        println!(
            "MOCK_STATS: total={} sse={} auth={} calls={} results={} prompts={} peak_conc={} \
             rendezvous={}",
            stats.total_requests,
            stats.sse_requests,
            stats.auth_checked,
            stats.tool_calls_emitted,
            stats.tool_results_received,
            stats.distinct_prompts.len(),
            stats.peak_concurrency,
            rendezvous,
        );
        if !rendezvous || stats.peak_concurrency < 2 {
            fail(&format!(
                "sub-agents did not overlap concurrently (rendezvous={rendezvous}, peak_conc={})",
                stats.peak_concurrency
            ));
        }
        if stats.distinct_prompts.len() < 3 {
            fail(&format!(
                "expected >= 3 distinct prompts (parent + 2 sub-agents), got {}",
                stats.distinct_prompts.len()
            ));
        }
        if stats.tool_calls_emitted < 6 || stats.tool_results_received < 5 {
            fail(&format!(
                "expected calls >= 6 and results >= 5, got calls={} results={}",
                stats.tool_calls_emitted, stats.tool_results_received
            ));
        }
        if stats.sse_requests < 8 || stats.auth_checked < 8 {
            fail("unexpected mock SSE/auth counts");
        }
    }

    println!("ALL_TESTS_DONE");
}

fn wait_for_subagent_rendezvous(bit: u8) -> bool {
    let (lock, cvar) = RENDEZVOUS.get_or_init(|| (Mutex::new(0), Condvar::new()));
    let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
    *state |= bit;
    if *state == 0b11 {
        RENDEZVOUS_MET.store(true, Ordering::SeqCst);
        cvar.notify_all();
        return true;
    }
    cvar.notify_all();

    let deadline = Instant::now() + RENDEZVOUS_TIMEOUT;
    while *state != 0b11 {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return false;
        };
        let (guard, wait_res) = cvar
            .wait_timeout(state, remaining)
            .unwrap_or_else(|e| e.into_inner());
        state = guard;
        if *state == 0b11 {
            RENDEZVOUS_MET.store(true, Ordering::SeqCst);
            return true;
        }
        if wait_res.timed_out() {
            return false;
        }
    }
    true
}

fn handle_turn(req: &TurnRequest) -> MockReply {
    if req.user_prompt.contains("SUBAGENT_A") {
        return match req.tool_results.len() {
            0 => {
                if !wait_for_subagent_rendezvous(0b01) {
                    return MockReply::Text(
                        "ERROR: sub-agents did not overlap concurrently".to_string(),
                    );
                }
                MockReply::Tools(vec![write_file_call("sa1_w", "/tmp/work/a.txt", "apple\n")])
            }
            _ => MockReply::Text("a.txt created".to_string()),
        };
    }

    if req.user_prompt.contains("SUBAGENT_B") {
        return match req.tool_results.len() {
            0 => {
                if !wait_for_subagent_rendezvous(0b10) {
                    return MockReply::Text(
                        "ERROR: sub-agents did not overlap concurrently".to_string(),
                    );
                }
                MockReply::Tools(vec![write_file_call(
                    "sa2_w",
                    "/tmp/work/b.txt",
                    "banana\n",
                )])
            }
            _ => MockReply::Text("b.txt created".to_string()),
        };
    }

    // Parent conversation orchestrating two parallel Agent tool calls.
    // Dispatch by tool_use_id presence because claw-code's message converter
    // may retain only the first of multiple parallel tool_result messages.
    if req.tool_results.iter().any(|r| r.tool_use_id == "ag_merge") {
        return MockReply::Text("DONE".to_string());
    }

    if let Some(wait_res) = req.tool_results.iter().find(|r| r.tool_use_id == "ag_wait") {
        let out = extract_bash_stdout(&wait_res.content);
        let normalized = out
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        return MockReply::Tools(vec![write_file_call(
            "ag_merge",
            "/tmp/work/merged.txt",
            &format!("{normalized}\n"),
        )]);
    }

    let agent_results: Vec<_> = req
        .tool_results
        .iter()
        .filter(|r| r.tool_use_id == "ag1" || r.tool_use_id == "ag2")
        .collect();
    if !agent_results.is_empty() {
        let mut manifests = Vec::new();
        for res in &agent_results {
            let Some(path) = extract_json_field(&res.content, "manifestFile") else {
                return MockReply::Text(format!(
                    "ERROR: missing manifestFile for {}",
                    res.tool_use_id
                ));
            };
            manifests.push(path);
        }
        let mut cond = String::from("[ -s /tmp/work/a.txt ] && [ -s /tmp/work/b.txt ]");
        for path in &manifests {
            let quoted = shell_single_quote(path);
            cond.push_str(&format!(" && grep -q '\"completed\"' {quoted} 2>/dev/null"));
        }
        // Bounded readiness poll on both output files and every reported sub-agent manifest.
        let cmd = format!(
            "i=0; while [ \"$i\" -lt 200 ]; do if {cond}; then break; fi; i=$((i+1)); sleep 0.1 \
             2>/dev/null || sleep 1; done; cat /tmp/work/a.txt; cat /tmp/work/b.txt"
        );
        return MockReply::Tools(vec![bash_call("ag_wait", &cmd)]);
    }

    if req.tool_results.is_empty() {
        return MockReply::Tools(vec![
            agent_call(
                "ag1",
                "Sub-agent 1 create a.txt",
                "SUBAGENT_A: create /tmp/work/a.txt with apple",
            ),
            agent_call(
                "ag2",
                "Sub-agent 2 create b.txt",
                "SUBAGENT_B: create /tmp/work/b.txt with banana",
            ),
        ]);
    }

    MockReply::Text(format!(
        "ERROR: unexpected parent tool_results: {:?}",
        req.tool_results
    ))
}

fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn fail(msg: &str) -> ! {
    println!("ALL_TESTS_FAILED: {msg}");
    std::process::exit(1);
}
