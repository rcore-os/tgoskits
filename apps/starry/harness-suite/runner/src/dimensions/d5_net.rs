//! D5_NET: drive a guest-visible loopback HTTP service over the shell.
//!
//! A [`LoopbackHttp`] server is started by [`Dimension::script`] (before the
//! harness session) and its base URL is baked into two `curl` commands. The
//! fake agent has no native fetch tool, so the harness reaches the service
//! through its shell tool; native search/git/fetch tools are a later
//! extension. The script checks the tool result id/flag and the returned
//! bodies, and `run` asserts the server's own hit/header/body statistics, so
//! PASS never depends on what the agent claimed it did.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::{
    adapter::manifest::AgentManifest,
    core::dimension::{DimCtx, DimResult, Dimension},
    dimensions::{
        append_session_output, check_terminal_marker, check_tool_result, describe_payload,
        failure_reply, json_input, padded_payload, stress_kib,
    },
    mock::loopback_http::LoopbackHttp,
    protocol::{MockReply, ModelRequest, ToolCall},
};

/// Distinctive terminal reply the harness must print for a `PASS`.
const D5_DONE: &str = "d5 done";
/// Prefix of every abort reply.
const FAILURE_PREFIX: &str = "d5 script failure";
/// Number of tool rounds before the terminal text.
const TOOL_ROUNDS: usize = 2;
/// Header value the echo request must carry and the server must record.
const HARNESS_HEADER: &str = "d5";
/// Request body the echo route must return unchanged.
const ECHO_BODY: &str = "payload";

/// State handed from [`Dimension::script`] to [`Dimension::run`].
struct D5State {
    server: LoopbackHttp,
    base_url: String,
}

/// D5_NET dimension. `script` and `run` are separate calls on the same value,
/// so the live server is parked behind a mutex.
#[derive(Default)]
pub struct D5Net {
    state: Arc<Mutex<Option<D5State>>>,
}

impl Drop for D5Net {
    fn drop(&mut self) {
        if let Some(mut state) = lock(&self.state).take() {
            state.server.stop();
        }
    }
}

impl Dimension for D5Net {
    fn id(&self) -> &'static str {
        "D5_NET"
    }

    fn required_tools(&self) -> &'static [&'static str] {
        &["shell"]
    }

    fn script(
        &self,
        _manifest: &AgentManifest,
    ) -> Box<dyn FnMut(&ModelRequest) -> MockReply + Send> {
        let server = match LoopbackHttp::start() {
            Ok(server) => server,
            Err(err) => {
                let reason = format!("start loopback http server: {err}");
                return Box::new(move |_request: &ModelRequest| {
                    failure_reply(FAILURE_PREFIX, &reason)
                });
            }
        };
        let base_url = server.base_url();
        let health_command = format!("curl -fsS --noproxy '*' {base_url}/health");
        let echo_command = build_echo_command(&base_url, stress_kib());
        // Park the live server so `run` can read its counters after the
        // session; a previous state (if any) is dropped and stops its server.
        *lock(&self.state) = Some(D5State { server, base_url });

        let mut step = 0usize;
        let mut failure: Option<String> = None;

        Box::new(move |request: &ModelRequest| {
            if let Some(reason) = &failure {
                return failure_reply(FAILURE_PREFIX, reason);
            }

            // The result checked here is the only content any later step may
            // verify: a second lookup could pick a different listing of the
            // same id than the one this function accepted.
            let mut checked = None;
            if step == 0 {
                if !request.tool_results.is_empty() {
                    let reason = format!(
                        "expected no tool results on the first request, got {}",
                        request.tool_results.len()
                    );
                    failure = Some(reason.clone());
                    return failure_reply(FAILURE_PREFIX, &reason);
                }
            } else if step > TOOL_ROUNDS {
                let reason = "unexpected request after the final text".to_string();
                failure = Some(reason.clone());
                return failure_reply(FAILURE_PREFIX, &reason);
            } else {
                // Round `step` must answer the call emitted in the previous round.
                let expected = format!("d5-{step}");
                match check_tool_result(request, &expected) {
                    Ok(result) => checked = Some(result),
                    Err(reason) => {
                        failure = Some(reason.clone());
                        return failure_reply(FAILURE_PREFIX, &reason);
                    }
                }
            }

            match step {
                0 => {
                    step = 1;
                    MockReply::Tools(vec![ToolCall {
                        id: "d5-1".into(),
                        name: "shell".into(),
                        input_json: json_input(&[("command", &health_command)]),
                    }])
                }
                1 => {
                    let content = checked
                        .map(|result| result.content.as_str())
                        .unwrap_or_default();
                    if let Err(reason) = verify_health_output(content) {
                        failure = Some(reason.clone());
                        return failure_reply(FAILURE_PREFIX, &reason);
                    }
                    step = 2;
                    MockReply::Tools(vec![ToolCall {
                        id: "d5-2".into(),
                        name: "shell".into(),
                        input_json: json_input(&[("command", &echo_command)]),
                    }])
                }
                2 => {
                    let content = checked
                        .map(|result| result.content.as_str())
                        .unwrap_or_default();
                    if let Err(reason) = verify_echo_output(content) {
                        failure = Some(reason.clone());
                        return failure_reply(FAILURE_PREFIX, &reason);
                    }
                    step = 3;
                    MockReply::Text(D5_DONE.into())
                }
                _ => failure_reply(FAILURE_PREFIX, "unexpected request after the final text"),
            }
        })
    }

    fn run(&self, ctx: &mut DimCtx<'_>) -> DimResult {
        let session = ctx.run_session("perform the D5 network workflow");

        // Snapshot the server-side evidence, then stop the listener. The stats
        // come from the service, not from the harness's tool result text.
        let state = lock(&self.state).take();
        let stats = state.as_ref().map(|state| state.server.stats());
        let base_url = state
            .as_ref()
            .map(|state| state.base_url.clone())
            .unwrap_or_default();
        if let Some(mut state) = state {
            state.server.stop();
        }

        let mut problems = Vec::new();
        let mut hits = None;

        match &session {
            Err(err) => problems.push(err.clone()),
            Ok(outcome) => {
                if !outcome.success() {
                    let mut detail = format!("agent exited with {:?}", outcome.exit_code);
                    append_session_output(&mut detail, outcome);
                    problems.push(detail);
                }
                if let Err(err) = check_terminal_marker(&outcome.stdout, D5_DONE, FAILURE_PREFIX) {
                    problems.push(err);
                }
            }
        }

        match &stats {
            None => problems.push("loopback server was not started by script()".to_string()),
            Some(stats) => {
                hits = Some(stats.hits);
                if stats.hits != 2 {
                    problems.push(format!("expected 2 loopback hits, recorded {}", stats.hits));
                }
                match stats.last_harness.as_deref() {
                    Some(value) if value == HARNESS_HEADER => {}
                    other => problems.push(format!(
                        "expected last X-Harness header `{HARNESS_HEADER}`, got {other:?}"
                    )),
                }
                let expected = expected_body();
                match stats.last_body.as_deref() {
                    Some(value) if value == expected => {}
                    other => problems.push(format!(
                        "expected last echoed body {}, got {}",
                        describe_payload(&expected),
                        other.map(describe_payload).unwrap_or_else(|| "None".to_string())
                    )),
                }
            }
        }

        if problems.is_empty() {
            DimResult::pass(
                self.id(),
                format!(
                    "loopback server at {base_url} recorded {} hits; last X-Harness header `{}`; \
                     echoed body {}; agent printed `{D5_DONE}`",
                    hits.unwrap_or_default(),
                    HARNESS_HEADER,
                    describe_payload(&expected_body())
                ),
            )
        } else {
            DimResult::fail(self.id(), problems.join("; "))
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Script-side check that `GET /health` returned exactly `ok`.
fn verify_health_output(content: &str) -> Result<(), String> {
    let body = content.trim();
    if body == "ok" {
        Ok(())
    } else {
        Err(format!("health response body is {body:?}, expected `ok`"))
    }
}

/// Script-side check that `POST /echo` returned the request body.
fn verify_echo_output(content: &str) -> Result<(), String> {
    if content.contains(ECHO_BODY) {
        Ok(())
    } else {
        Err(format!(
            "echo response did not contain `{ECHO_BODY}`: {:?}",
            content.trim()
        ))
    }
}

/// The echo round's shell command. Unstressed, the body rides inline exactly
/// as always; under the `HARNESS_STRESS_KIB` knob it is generated into a file
/// first so the body can exceed command-line limits. The assertions are the
/// same either way (header, echoed body, hit count).
fn build_echo_command(base_url: &str, kib: usize) -> String {
    if kib == 0 {
        return format!(
            "curl -fsS --noproxy '*' -X POST -H 'X-Harness: {HARNESS_HEADER}' --data \
             '{ECHO_BODY}' {base_url}/echo"
        );
    }
    format!(
        "printf '{ECHO_BODY}' > d5body && \
         dd if=/dev/zero bs=1024 count={kib} 2>/dev/null | tr '\\0' x >> d5body && \
         curl -fsS --noproxy '*' -X POST -H 'X-Harness: {HARNESS_HEADER}' --data-binary \
         @d5body {base_url}/echo"
    )
}

/// The body the echo route must return unchanged: the same padded payload the
/// command posts (`base` + `kib` KiB of `x`).
fn expected_body() -> String {
    padded_payload(ECHO_BODY, stress_kib())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{mock::json::Json, protocol::ToolResult};

    fn fake_manifest() -> AgentManifest {
        AgentManifest::parse(
            &Json::parse(include_str!("../../../adapters/fake/adapter.json"))
                .expect("adapter json"),
        )
        .expect("fake manifest")
    }

    fn request(round: u64, results: Vec<ToolResult>) -> ModelRequest {
        ModelRequest {
            request_index: round,
            tool_results: results,
            ..ModelRequest::default()
        }
    }

    fn clean_result(id: &str, content: &str) -> ToolResult {
        ToolResult {
            id: id.into(),
            content: content.into(),
            is_error: false,
        }
    }

    #[test]
    fn script_checks_health_and_echo_and_finishes_with_marker() {
        let dim = D5Net::default();
        let mut script = dim.script(&fake_manifest());

        let first = script(&request(0, Vec::new()));
        match &first {
            MockReply::Tools(calls) => {
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0].id, "d5-1");
                // Scripts emit abstract tool keys; the adapter layer renames
                // them to the harness's concrete tools on the wire.
                assert_eq!(calls[0].name, "shell");
                assert!(
                    calls[0].input_json.contains("curl -fsS --noproxy '*'"),
                    "{}",
                    calls[0].input_json
                );
                assert!(
                    calls[0].input_json.contains("/health"),
                    "{}",
                    calls[0].input_json
                );
            }
            other => panic!("expected a tool call, got {other:?}"),
        }

        let second = script(&request(1, vec![clean_result("d5-1", "ok")]));
        match &second {
            MockReply::Tools(calls) => {
                assert_eq!(calls[0].id, "d5-2");
                assert!(
                    calls[0].input_json.contains("/echo"),
                    "{}",
                    calls[0].input_json
                );
                assert!(
                    calls[0].input_json.contains("X-Harness: d5"),
                    "{}",
                    calls[0].input_json
                );
                assert!(
                    calls[0].input_json.contains(ECHO_BODY),
                    "{}",
                    calls[0].input_json
                );
            }
            other => panic!("expected the echo tool call, got {other:?}"),
        }

        let third = script(&request(2, vec![clean_result("d5-2", ECHO_BODY)]));
        assert_eq!(third, MockReply::Text(D5_DONE.into()));

        let after = script(&request(3, vec![clean_result("d5-3", "x")]));
        assert!(
            matches!(&after, MockReply::Text(text) if text.starts_with(FAILURE_PREFIX)),
            "{after:?}"
        );
    }

    #[test]
    fn script_aborts_when_health_body_is_wrong() {
        let dim = D5Net::default();
        let mut script = dim.script(&fake_manifest());
        script(&request(0, Vec::new()));

        let replied = script(&request(1, vec![clean_result("d5-1", "service down")]));
        match &replied {
            MockReply::Text(text) => {
                assert!(text.starts_with(FAILURE_PREFIX), "{text}");
                assert!(text.contains("`ok`"), "{text}");
                assert!(!text.contains(D5_DONE), "{text}");
            }
            other => panic!("expected failure text, got {other:?}"),
        }
    }

    #[test]
    fn script_aborts_when_echo_body_is_wrong() {
        let dim = D5Net::default();
        let mut script = dim.script(&fake_manifest());
        script(&request(0, Vec::new()));
        script(&request(1, vec![clean_result("d5-1", "ok")]));

        let replied = script(&request(2, vec![clean_result("d5-2", "truncated")]));
        match &replied {
            MockReply::Text(text) => {
                assert!(text.starts_with(FAILURE_PREFIX), "{text}");
                assert!(text.contains("payload"), "{text}");
                assert!(!text.contains(D5_DONE), "{text}");
            }
            other => panic!("expected failure text, got {other:?}"),
        }
    }

    #[test]
    fn script_aborts_on_error_result_and_wrong_id() {
        let dim = D5Net::default();
        let mut script = dim.script(&fake_manifest());
        script(&request(0, Vec::new()));
        let failed = script(&request(
            1,
            vec![ToolResult {
                id: "d5-1".into(),
                content: "curl: (7) connection refused".into(),
                is_error: true,
            }],
        ));
        match &failed {
            MockReply::Text(text) => {
                assert!(text.starts_with(FAILURE_PREFIX), "{text}");
                assert!(text.contains("reported an error"), "{text}");
            }
            other => panic!("expected failure text, got {other:?}"),
        }

        let dim = D5Net::default();
        let mut script = dim.script(&fake_manifest());
        script(&request(0, Vec::new()));
        let wrong = script(&request(1, vec![clean_result("d5-9", "ok")]));
        match &wrong {
            MockReply::Text(text) => {
                assert!(text.contains("expected tool result id `d5-1`"), "{text}");
                assert!(text.contains("d5-9"), "{text}");
            }
            other => panic!("expected failure text, got {other:?}"),
        }
    }

    #[test]
    fn echo_command_scales_the_body_through_a_file_under_load() {
        let plain = build_echo_command("http://b", 0);
        assert!(plain.contains("--data 'payload'"), "{plain}");
        assert!(!plain.contains("d5body"), "{plain}");

        let big = build_echo_command("http://b", 4);
        assert!(big.contains("--data-binary @d5body"), "{big}");
        assert!(big.contains("count=4"), "{big}");
        assert!(big.contains("payload"), "{big}");
    }
}
