mod code_search;
mod file_workflow;
mod git_workflow;

use std::{
    fs,
    io::Write,
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
};

use mock_anthropic::{
    MockReply, MockServer, TurnRequest, bash_call, extract_bash_stdout, prepare_workspace,
    run_claw, uses_external_api, write_file_call,
};

const CLAW_BYTES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/claw-binary"));

fn main() {
    prepare_workspace(CLAW_BYTES);
    for stale in ["/tmp/claw-hello.txt", "/tmp/hello.c", "/tmp/hello"] {
        let _ = fs::remove_file(stale);
    }

    run_smoke("/tmp/claw --help", "=== Smoke: claw --help ===");
    run_smoke("/tmp/claw version", "=== Diagnostic: claw version ===");

    let injected_429 = AtomicBool::new(false);
    let server = if uses_external_api() {
        None
    } else {
        Some(
            MockServer::start(move |req| handle_turn(req, &injected_429))
                .unwrap_or_else(|e| fail(&format!("failed to start mock server: {e}"))),
        )
    };

    // Step 1: basic prompt with 1 transient HTTP 429 retry
    println!("=== Functional: claw prompt ===");
    let step1 = run_claw(
        server.as_ref(),
        300,
        &["prompt", "say just the word ok and nothing else"],
    );
    println!("EXIT:{}", step1.exit_code);
    if step1.exit_code != 0 || !step1.stdout.to_lowercase().contains("ok") {
        fail("functional prompt did not exit 0 with 'ok'");
    }

    // Step 2: bash tool echo
    println!("=== Tool: bash echo ===");
    let step2 = run_claw(
        server.as_ref(),
        300,
        &[
            "--allowedTools",
            "bash",
            "prompt",
            "use bash to echo hello world",
        ],
    );
    println!("EXIT:{}", step2.exit_code);
    if step2.exit_code != 0 || !step2.stdout.contains("hello world") {
        fail("bash echo did not exit 0 with 'hello world'");
    }

    // Step 3: write_file workspace boundary refusal -> bash recovery
    println!("=== Project: create file ===");
    let step3 = run_claw(
        server.as_ref(),
        300,
        &[
            "--allowedTools",
            "bash,write",
            "prompt",
            "create a file /tmp/claw-hello.txt containing exactly: hello from claw",
        ],
    );
    println!("EXIT:{}", step3.exit_code);
    let hello_txt = fs::read_to_string("/tmp/claw-hello.txt").unwrap_or_default();
    println!("=== Verify: /tmp/claw-hello.txt ===\n{hello_txt}");
    if step3.exit_code != 0 || hello_txt.trim() != "hello from claw" {
        fail("create file did not produce expected /tmp/claw-hello.txt content");
    }

    // Step 4: write C source in workspace, compile with gcc, and run
    println!("=== Project: C compile & run ===");
    let step4 = run_claw(
        server.as_ref(),
        300,
        &[
            "--allowedTools",
            "bash,write",
            "prompt",
            "write a C program /tmp/hello.c that prints \"StarryOS CLAW OK\", compile it, and run \
             it",
        ],
    );
    println!("EXIT:{}", step4.exit_code);
    let hello_c = fs::read_to_string("/tmp/hello.c").unwrap_or_default();
    println!("=== Verify: /tmp/hello.c ===\n{hello_c}");
    if step4.exit_code != 0
        || hello_c.trim().is_empty()
        || !step4.stdout.contains("StarryOS CLAW OK")
    {
        fail("C compile & run did not produce /tmp/hello.c and 'StarryOS CLAW OK'");
    }

    if let Some(server) = &server {
        let stats = server.stats();
        println!(
            "MOCK_STATS: total={} sse={} auth={} 429={} calls={} results={} errors={}",
            stats.total_requests,
            stats.sse_requests,
            stats.auth_checked,
            stats.injected_429,
            stats.tool_calls_emitted,
            stats.tool_results_received,
            stats.tool_errors_observed,
        );
        if stats.injected_429 != 1 {
            fail(&format!(
                "expected injected_429 == 1, got {}",
                stats.injected_429
            ));
        }
        if stats.tool_errors_observed < 1 {
            fail(&format!(
                "expected tool_errors_observed >= 1, got {}",
                stats.tool_errors_observed
            ));
        }
        if stats.sse_requests < 7 {
            fail(&format!(
                "expected sse_requests >= 7, got {}",
                stats.sse_requests
            ));
        }
        if stats.tool_results_received < 5 {
            fail(&format!(
                "expected tool_results_received >= 5, got {}",
                stats.tool_results_received
            ));
        }
        if stats.auth_checked < 7 {
            fail(&format!(
                "expected auth_checked >= 7, got {}",
                stats.auth_checked
            ));
        }
    }

    file_workflow::run().unwrap_or_else(|e| fail(&e));

    if !uses_external_api() {
        code_search::run().unwrap_or_else(|e| fail(&e));
        git_workflow::run().unwrap_or_else(|e| fail(&e));
    }

    println!("ALL_TESTS_DONE");
}

fn handle_turn(req: &TurnRequest, injected_429: &AtomicBool) -> MockReply {
    if req.user_prompt.contains("say just the word ok") {
        if !injected_429.swap(true, Ordering::SeqCst) {
            return MockReply::HttpError {
                status: 429,
                reason: "Too Many Requests",
                error_type: "rate_limit_error",
                message: "simulated rate limit",
                retry_after: Some("0"),
            };
        }
        return MockReply::Text("ok".to_string());
    }

    if req.user_prompt.contains("echo hello world") {
        return match req.tool_results.len() {
            0 => MockReply::Tools(vec![bash_call("t_echo", "echo hello world")]),
            _ => {
                let out = extract_bash_stdout(&req.tool_results[0].content);
                MockReply::Text(format!("bash echoed: {}", out.trim()))
            }
        };
    }

    if req.user_prompt.contains("/tmp/claw-hello.txt") {
        return match req.tool_results.len() {
            0 => MockReply::Tools(vec![write_file_call(
                "t_wf_deny",
                "/tmp/claw-hello.txt",
                "hello from claw\n",
            )]),
            1 => {
                if !req.tool_results[0].is_error {
                    return MockReply::Text(
                        "ERROR: expected workspace boundary refusal for /tmp/claw-hello.txt"
                            .to_string(),
                    );
                }
                MockReply::Tools(vec![bash_call(
                    "t_wf_recover",
                    "printf 'hello from claw\\n' > /tmp/claw-hello.txt",
                )])
            }
            _ => MockReply::Text("Created /tmp/claw-hello.txt".to_string()),
        };
    }

    if req.user_prompt.contains("/tmp/hello.c") {
        return match req.tool_results.len() {
            0 => MockReply::Tools(vec![write_file_call(
                "t_c_write",
                "/tmp/work/hello.c",
                "#include <stdio.h>\nint main(void) {\n    puts(\"StarryOS CLAW OK\");\n    \
                 return 0;\n}\n",
            )]),
            1 => {
                if req.tool_results[0].is_error {
                    return MockReply::Text(format!(
                        "ERROR: write_file failed: {}",
                        req.tool_results[0].content
                    ));
                }
                MockReply::Tools(vec![bash_call(
                    "t_c_build",
                    "cp /tmp/work/hello.c /tmp/hello.c && gcc -O2 -o /tmp/hello /tmp/hello.c && \
                     /tmp/hello",
                )])
            }
            _ => {
                let out = extract_bash_stdout(&req.tool_results[1].content);
                if out.contains("StarryOS CLAW OK") {
                    MockReply::Text(format!("Compiled and ran /tmp/hello: {}", out.trim()))
                } else {
                    MockReply::Text(format!("ERROR: unexpected program output: {}", out.trim()))
                }
            }
        };
    }

    MockReply::Text(format!("ERROR: unexpected prompt: {}", req.user_prompt))
}

fn run_smoke(cmd: &str, label: &str) {
    println!("{label}");
    let output = Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .output()
        .expect("failed to execute smoke command");
    std::io::stdout().write_all(&output.stdout).unwrap();
    std::io::stderr().write_all(&output.stderr).unwrap();
    let code = output.status.code().unwrap_or(-1);
    println!("EXIT:{code}");
    if code != 0 {
        fail(&format!("smoke command failed: {cmd}"));
    }
}

fn fail(msg: &str) -> ! {
    println!("ALL_TESTS_FAILED: {msg}");
    std::process::exit(1);
}
