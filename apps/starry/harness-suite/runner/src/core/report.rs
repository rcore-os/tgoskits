//! Result matrix formatting.
//!
//! The line-oriented format is the stable contract consumed by the host
//! orchestrator and `qemu-x86_64.toml` success markers.

use crate::{
    core::dimension::{DimResult, Status},
    mock::json::Json,
};

/// Exact header line printed before every matrix.
pub const MATRIX_HEADER: &str =
    "HARNESS_MATRIX_HEADER: \
     agent|dim|status|elapsed_ms|requests|tool_calls|tool_results|errors|detail";

/// Uppercase status text used in matrix rows.
pub fn status_text(status: Status) -> &'static str {
    match status {
        Status::Pass => "PASS",
        Status::Fail => "FAIL",
        Status::Skip => "SKIP",
    }
}

/// Print the matrix header, one row per result, and the summary.
///
/// `detail` is the trailing field; newlines and literal `|` are flattened so
/// every row stays a single pipe-delimited line.
pub fn print_matrix(results: &[DimResult], agent_id: &str) {
    println!("{MATRIX_HEADER}");
    for result in results {
        println!("{}", matrix_row(agent_id, result));
    }
    println!("{}", summary_line(results));
}

fn matrix_row(agent_id: &str, result: &DimResult) -> String {
    format!(
        "HARNESS_MATRIX_ROW: {agent_id}|{}|{}|{}|{}|{}|{}|{}|{}",
        result.id,
        status_text(result.status),
        result.elapsed_ms,
        result.requests,
        result.tool_calls,
        result.tool_results,
        result.tool_errors,
        clean_detail(&result.detail)
    )
}

/// Count matrix rows by outcome: `(passed, skipped, failed)`.
pub fn summary_counts(results: &[DimResult]) -> (usize, usize, usize) {
    let mut passed = 0;
    let mut skipped = 0;
    let mut failed = 0;
    for result in results {
        match result.status {
            Status::Pass => passed += 1,
            Status::Skip => skipped += 1,
            Status::Fail => failed += 1,
        }
    }
    (passed, skipped, failed)
}

/// Encode one agent's matrix as the per-agent JSON document consumed by
/// `tools/merge.py`.
///
/// Status values match the matrix rows (`PASS`/`FAIL`/`SKIP`). Detail strings
/// are escaped through [`crate::mock::json`] so quotes, newlines and other
/// control characters survive a round trip. The registry `tier` and the
/// manifest's declared `caps` travel with the rows so the merge can enforce
/// the required-dimension gate on its side.
pub fn to_agent_json(
    agent_id: &str,
    tier: crate::registry::Tier,
    caps: &[String],
    results: &[DimResult],
) -> String {
    let caps_json: Vec<Json> = caps.iter().map(|cap| Json::Str(cap.clone())).collect();
    let rows: Vec<Json> = results
        .iter()
        .map(|result| {
            Json::Obj(vec![
                ("id".into(), Json::Str(result.id.into())),
                (
                    "status".into(),
                    Json::Str(status_text(result.status).into()),
                ),
                (
                    "elapsed_ms".into(),
                    Json::Num(result.elapsed_ms.to_string()),
                ),
                ("requests".into(), Json::Num(result.requests.to_string())),
                (
                    "tool_calls".into(),
                    Json::Num(result.tool_calls.to_string()),
                ),
                (
                    "tool_results".into(),
                    Json::Num(result.tool_results.to_string()),
                ),
                (
                    "tool_errors".into(),
                    Json::Num(result.tool_errors.to_string()),
                ),
                ("detail".into(), Json::Str(result.detail.clone())),
            ])
        })
        .collect();
    let (passed, skipped, failed) = summary_counts(results);
    Json::Obj(vec![
        ("agent".into(), Json::Str(agent_id.into())),
        ("tier".into(), Json::Str(tier.as_str().into())),
        ("caps".into(), Json::Arr(caps_json)),
        ("results".into(), Json::Arr(rows)),
        (
            "summary".into(),
            Json::Obj(vec![
                ("passed".into(), Json::Num(passed.to_string())),
                ("skipped".into(), Json::Num(skipped.to_string())),
                ("failed".into(), Json::Num(failed.to_string())),
            ]),
        ),
    ])
    .to_compact_string()
}

fn summary_line(results: &[DimResult]) -> String {
    let (passed, skipped, failed) = summary_counts(results);
    format!("HARNESS_SUMMARY: passed={passed} skipped={skipped} failed={failed}")
}

fn clean_detail(detail: &str) -> String {
    detail.replace(['\n', '\r'], " ").replace('|', "/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::json::Json;

    fn result(id: &'static str, status: Status, detail: &str) -> DimResult {
        DimResult {
            id,
            status,
            elapsed_ms: 12,
            requests: 5,
            tool_calls: 4,
            tool_results: 4,
            tool_errors: 1,
            detail: detail.to_string(),
        }
    }

    #[test]
    fn formats_rows_and_summary_exactly() {
        assert_eq!(
            MATRIX_HEADER,
            "HARNESS_MATRIX_HEADER: \
             agent|dim|status|elapsed_ms|requests|tool_calls|tool_results|errors|detail"
        );
        assert_eq!(status_text(Status::Pass), "PASS");
        assert_eq!(status_text(Status::Fail), "FAIL");
        assert_eq!(status_text(Status::Skip), "SKIP");

        let passed = result("D1_FS", Status::Pass, "ok");
        assert_eq!(
            matrix_row("fake", &passed),
            "HARNESS_MATRIX_ROW: fake|D1_FS|PASS|12|5|4|4|1|ok"
        );

        // Newlines and pipes in the detail must not break the row shape.
        let noisy = result("D2_SHELL", Status::Fail, "a|b\nc");
        assert_eq!(
            matrix_row("fake", &noisy),
            "HARNESS_MATRIX_ROW: fake|D2_SHELL|FAIL|12|5|4|4|1|a/b c"
        );

        let results = vec![
            result("D1_FS", Status::Pass, "ok"),
            result("D2_SHELL", Status::Skip, "missing tool shell"),
            result("D3_SEARCH", Status::Fail, "boom"),
        ];
        assert_eq!(
            summary_line(&results),
            "HARNESS_SUMMARY: passed=1 skipped=1 failed=1"
        );
        assert_eq!(
            summary_line(&[]),
            "HARNESS_SUMMARY: passed=0 skipped=0 failed=0"
        );
    }

    #[test]
    fn matrix_counts_pass_skip_fail() {
        let results = vec![
            result("D1_FS", Status::Pass, "ok"),
            result("D2_SHELL", Status::Skip, "missing tool shell"),
            result("D3_SEARCH", Status::Fail, "boom"),
        ];
        assert_eq!(summary_counts(&results), (1, 1, 1));
        assert_eq!(
            summary_line(&results),
            "HARNESS_SUMMARY: passed=1 skipped=1 failed=1"
        );
        assert_eq!(summary_counts(&[]), (0, 0, 0));
    }

    #[test]
    fn json_records_tier_and_caps() {
        let results = vec![result("D1_FS", Status::Pass, "ok")];
        let caps = vec!["D1_FS".to_string(), "D2_SHELL".to_string()];
        let text = to_agent_json("fake", crate::registry::Tier::Required, &caps, &results);
        let parsed = Json::parse(&text).expect("json parses");
        assert_eq!(parsed.get("tier").and_then(Json::as_str), Some("required"));
        let got_caps = parsed
            .get("caps")
            .and_then(Json::as_array)
            .expect("caps array");
        assert_eq!(got_caps.len(), 2, "json: {text}");
        assert_eq!(got_caps[0].as_str(), Some("D1_FS"));
        assert_eq!(got_caps[1].as_str(), Some("D2_SHELL"));
    }

    #[test]
    fn json_escapes_detail() {
        let detail = "quote \" slash \\ newline \n carriage \r tab \t control \u{1} pipe | end";
        let results = vec![
            result("D1_FS", Status::Pass, detail),
            result("D2_SHELL", Status::Skip, "missing tool"),
        ];
        let text = to_agent_json("fake", crate::registry::Tier::Required, &[], &results);

        // Python's json.load rejects raw U+0000..U+001F inside a string, so the
        // document must escape every control character, not just `\n`.
        assert!(
            !text.chars().any(char::is_control),
            "raw control character in JSON: {text:?}"
        );

        let parsed = crate::mock::json::Json::parse(&text).expect("json parses");
        assert_eq!(parsed.get("agent").and_then(Json::as_str), Some("fake"));
        let rows = parsed
            .get("results")
            .and_then(Json::as_array)
            .expect("results array");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].get("id").and_then(Json::as_str), Some("D1_FS"));
        assert_eq!(rows[0].get("status").and_then(Json::as_str), Some("PASS"));
        assert_eq!(
            rows[0].get("detail").and_then(Json::as_str),
            Some(detail),
            "detail must round-trip exactly"
        );
        assert_eq!(rows[0].get("elapsed_ms").and_then(Json::as_i64), Some(12));
        assert_eq!(rows[0].get("requests").and_then(Json::as_i64), Some(5));
        assert_eq!(rows[0].get("tool_calls").and_then(Json::as_i64), Some(4));
        assert_eq!(rows[0].get("tool_results").and_then(Json::as_i64), Some(4));
        assert_eq!(rows[0].get("tool_errors").and_then(Json::as_i64), Some(1));
        assert_eq!(rows[1].get("status").and_then(Json::as_str), Some("SKIP"));

        let summary = parsed.get("summary").expect("summary object");
        assert_eq!(summary.get("passed").and_then(Json::as_i64), Some(1));
        assert_eq!(summary.get("skipped").and_then(Json::as_i64), Some(1));
        assert_eq!(summary.get("failed").and_then(Json::as_i64), Some(0));
    }
}
