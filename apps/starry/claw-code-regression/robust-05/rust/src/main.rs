use std::{
    fs,
    sync::atomic::{AtomicBool, Ordering},
};

use mock_anthropic::{
    MockReply, MockServer, ToolResult, TurnRequest, bash_call, extract_bash_exit_code,
    extract_bash_stdout, prepare_workspace, run_claw, uses_external_api, write_file_call,
};

const CLAW_BYTES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/claw-binary"));
const PRIMES_PY: &str = "\
primes = []
n = 2
while len(primes) < 50:
    if all(n % p != 0 for p in primes):
        primes.append(n)
    n += 1
for p in primes:
    print(p)
";

// Option A (offline, zero-bloat rootfs): always write a real primes.py and
// attempt `python3 /tmp/work/primes.py` first. On standard Linux where python3
// is installed this succeeds directly in 2 tool turns; on StarryOS's minimal
// Alpine base rootfs (which intentionally omits python3), the bash attempt
// exits with 127 (`not found`) and exercises genuine multi-turn tool error recovery
// using BusyBox awk.
const AWK_PRIMES_CMD: &str = "awk 'BEGIN{c=0;n=2;while(c<50){ok=1;for(i=2;i*i<=n;i++)if(n%\
                              i==0){ok=0;break}if(ok){print n;c++}n++}}' > /tmp/work/primes.txt \
                              && tail -n 1 /tmp/work/primes.txt";

static UNEXPECTED_PYTHON_FAILURE: AtomicBool = AtomicBool::new(false);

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

    println!("=== Robust-05: generate first 50 prime numbers ===");
    let run = run_claw(
        server.as_ref(),
        600,
        &[
            "--allowedTools",
            "bash,write",
            "prompt",
            "write a Python script that generates the first 50 prime numbers, run it, and save \
             the output to primes.txt",
        ],
    );
    println!("EXIT:{}", run.exit_code);
    if run.exit_code != 0 {
        fail(&format!("claw exited with {}", run.exit_code));
    }

    let s =
        fs::read_to_string("/tmp/work/primes.txt").unwrap_or_else(|_| fail("primes.txt NOT found"));
    let lines: Vec<&str> = s.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    println!(
        "primes.txt: {} lines, first={:?}, last={:?}",
        lines.len(),
        lines.first(),
        lines.last()
    );
    if lines.len() != 50 || lines.first() != Some(&"2") || lines.last() != Some(&"229") {
        fail("primes.txt must contain exactly the first 50 primes (2..229)");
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

    if UNEXPECTED_PYTHON_FAILURE.load(Ordering::SeqCst) {
        fail("unexpected python3 or fallback bash failure observed");
    }

    println!("ALL_TESTS_DONE");
}

fn decide_python_turn(tr: &ToolResult, unexpected_flag: &AtomicBool) -> MockReply {
    let exit_code = extract_bash_exit_code(&tr.content);
    if !tr.is_error
        && exit_code == Some(0)
        && extract_bash_stdout(&tr.content)
            .lines()
            .any(|l| l.trim() == "229")
    {
        MockReply::Text("Generated primes.txt via python3, 50th prime: 229".to_string())
    } else if exit_code == Some(127) {
        // Real failure recovery only when python3 is unavailable (exit_code=127).
        MockReply::Tools(vec![bash_call("r05_fallback_awk", AWK_PRIMES_CMD)])
    } else {
        unexpected_flag.store(true, Ordering::SeqCst);
        MockReply::Text(format!(
            "ERROR: unexpected python3 result (is_error={}, exit_code={exit_code:?})",
            tr.is_error
        ))
    }
}

fn handle_turn(req: &TurnRequest) -> MockReply {
    match req.tool_results.len() {
        0 => MockReply::Tools(vec![write_file_call(
            "r05_py",
            "/tmp/work/primes.py",
            PRIMES_PY,
        )]),
        1 => MockReply::Tools(vec![bash_call(
            "r05_run_py",
            "python3 /tmp/work/primes.py > /tmp/work/primes.txt && tail -n 1 /tmp/work/primes.txt",
        )]),
        2 => decide_python_turn(&req.tool_results[1], &UNEXPECTED_PYTHON_FAILURE),
        _ => {
            let tr2 = &req.tool_results[2];
            let exit_code = extract_bash_exit_code(&tr2.content);
            let tail = extract_bash_stdout(&tr2.content);
            if !tr2.is_error && exit_code == Some(0) && tail.lines().any(|l| l.trim() == "229") {
                MockReply::Text(
                    "Generated primes.txt via awk fallback, 50th prime: 229".to_string(),
                )
            } else {
                UNEXPECTED_PYTHON_FAILURE.store(true, Ordering::SeqCst);
                MockReply::Text(format!(
                    "ERROR: unexpected fallback result (is_error={}, exit_code={exit_code:?}): {}",
                    tr2.is_error,
                    tail.trim()
                ))
            }
        }
    }
}

fn fail(msg: &str) -> ! {
    println!("ALL_TESTS_FAILED: {msg}");
    std::process::exit(1);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bash_res(content: &str, is_error: bool) -> ToolResult {
        ToolResult {
            tool_use_id: "r05_run_py".to_string(),
            content: content.to_string(),
            is_error,
        }
    }

    #[test]
    fn python3_success_returns_completion_text() {
        let flag = AtomicBool::new(false);
        let tr = bash_res(
            r#"{"stdout":"229\n","stderr":"","returnCodeInterpretation":null}"#,
            false,
        );
        assert_eq!(
            decide_python_turn(&tr, &flag),
            MockReply::Text("Generated primes.txt via python3, 50th prime: 229".to_string())
        );
        assert!(!flag.load(Ordering::SeqCst));
    }

    #[test]
    fn exit_127_triggers_awk_fallback() {
        let flag = AtomicBool::new(false);
        let tr = bash_res(
            r#"{"stdout":"","stderr":"sh: python3: not found\n","returnCodeInterpretation":"exit_code:127"}"#,
            false,
        );
        assert_eq!(
            decide_python_turn(&tr, &flag),
            MockReply::Tools(vec![bash_call("r05_fallback_awk", AWK_PRIMES_CMD)])
        );
        assert!(!flag.load(Ordering::SeqCst));
    }

    #[test]
    fn exit_1_fails_without_awk_fallback() {
        let flag = AtomicBool::new(false);
        let tr = bash_res(
            r#"{"stdout":"","stderr":"SyntaxError\n","returnCodeInterpretation":"exit_code:1"}"#,
            false,
        );
        assert_eq!(
            decide_python_turn(&tr, &flag),
            MockReply::Text(
                "ERROR: unexpected python3 result (is_error=false, exit_code=Some(1))".to_string()
            )
        );
        assert!(flag.load(Ordering::SeqCst));
    }

    #[test]
    fn exit_0_wrong_stdout_fails_without_awk_fallback() {
        let flag = AtomicBool::new(false);
        let tr = bash_res(
            r#"{"stdout":"999\n","stderr":"","returnCodeInterpretation":null}"#,
            false,
        );
        assert_eq!(
            decide_python_turn(&tr, &flag),
            MockReply::Text(
                "ERROR: unexpected python3 result (is_error=false, exit_code=Some(0))".to_string()
            )
        );
        assert!(flag.load(Ordering::SeqCst));
    }
}
