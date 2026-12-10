//! Result matrix formatting.
//!
//! The line-oriented format is the stable contract consumed by the host
//! orchestrator and `qemu-x86_64.toml` success markers.

use crate::core::dimension::{DimResult, Status};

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

fn summary_line(results: &[DimResult]) -> String {
    let passed = results
        .iter()
        .filter(|result| result.status == Status::Pass)
        .count();
    let skipped = results
        .iter()
        .filter(|result| result.status == Status::Skip)
        .count();
    let failed = results
        .iter()
        .filter(|result| result.status == Status::Fail)
        .count();
    format!("HARNESS_SUMMARY: passed={passed} skipped={skipped} failed={failed}")
}

fn clean_detail(detail: &str) -> String {
    detail.replace(['\n', '\r'], " ").replace('|', "/")
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
