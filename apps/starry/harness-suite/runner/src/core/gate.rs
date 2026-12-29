//! Required-dimension gate for the result matrix.
//!
//! #3412 acceptance requires `D1_FS` and `D2_SHELL` to PASS for `required`
//! tier agents. The covered decision additionally requires every dimension
//! the adapter declares (its manifest caps) to PASS: a SKIP there — undeclared
//! at runtime or missing tools — means the claim is unproven, and the merge
//! must not report success. Undeclared dimensions may SKIP. Filtered
//! (`--only-dim`) runs are views of one row and are never gated.

use crate::{
    core::dimension::{DimResult, Status},
    registry::Tier,
};

/// Dimensions that must appear as `PASS` for `required` agents regardless of
/// their declaration (#3412 acceptance).
pub const REQUIRED_DIMS: [&str; 2] = ["D1_FS", "D2_SHELL"];

/// Returns one violation line per gate failure; empty means the matrix passes.
///
/// `caps` is the adapter manifest's declared dimension list — the same list
/// that turns undeclared dimensions into `SKIP` rows in the runner.
pub fn matrix_gate(
    rows: &[DimResult],
    tier: Tier,
    caps: &[String],
    full_matrix: bool,
) -> Vec<String> {
    let mut violations = Vec::new();
    if !full_matrix {
        return violations;
    }
    for row in rows {
        if row.status == Status::Fail {
            violations.push(format!("{}: FAIL ({})", row.id, row.detail));
        }
    }
    if tier == Tier::Required {
        for dim in REQUIRED_DIMS {
            require_pass(rows, dim, "required dimension", &mut violations);
        }
    }
    for cap in caps {
        require_pass(rows, cap, "declared capability", &mut violations);
    }
    violations
}

fn require_pass(rows: &[DimResult], dim: &str, why: &str, violations: &mut Vec<String>) {
    match rows.iter().find(|row| row.id == dim) {
        Some(row) if row.status == Status::Pass => {}
        Some(row) => violations.push(format!(
            "{dim}: {why} is {} ({}), must PASS",
            status_label(row.status),
            row.detail
        )),
        None => violations.push(format!("{dim}: {why} missing from the matrix")),
    }
}

fn status_label(status: Status) -> &'static str {
    match status {
        Status::Pass => "PASS",
        Status::Fail => "FAIL",
        Status::Skip => "SKIP",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::dimension::DimResult;

    fn rows(specs: &[(&'static str, Status)]) -> Vec<DimResult> {
        specs
            .iter()
            .map(|(id, status)| match status {
                Status::Pass => DimResult::pass(id, "ok"),
                Status::Fail => DimResult::fail(id, "assertion"),
                Status::Skip => DimResult::skip(id, "not declared"),
            })
            .collect()
    }

    fn caps(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn required_agent_with_required_passes_and_undeclared_skips_is_green() {
        let rows = rows(&[
            ("D1_FS", Status::Pass),
            ("D2_SHELL", Status::Pass),
            ("D3_SEARCH", Status::Pass),
            ("D4_GIT", Status::Skip),
            ("D5_NET", Status::Skip),
        ]);
        let violations = matrix_gate(&rows, Tier::Required, &caps(&["D3_SEARCH"]), true);
        assert!(
            violations.is_empty(),
            "unexpected violations: {violations:?}"
        );
    }

    #[test]
    fn required_agent_missing_required_dimension_fails() {
        let rows = rows(&[("D1_FS", Status::Skip), ("D2_SHELL", Status::Pass)]);
        let violations = matrix_gate(&rows, Tier::Required, &caps(&[]), true);
        assert!(
            violations.iter().any(|line| line.contains("D1_FS")),
            "missing D1_FS PASS must violate, got {violations:?}"
        );
    }

    #[test]
    fn skip_on_declared_capability_fails_even_with_reason() {
        let rows = rows(&[
            ("D1_FS", Status::Pass),
            ("D2_SHELL", Status::Pass),
            ("D3_SEARCH", Status::Skip),
        ]);
        let violations = matrix_gate(&rows, Tier::Required, &caps(&["D3_SEARCH"]), true);
        assert!(
            violations.iter().any(|line| line.contains("D3_SEARCH")),
            "declared D3_SEARCH skipping must violate, got {violations:?}"
        );
    }

    #[test]
    fn skip_on_undeclared_dimension_is_allowed() {
        let rows = rows(&[
            ("D1_FS", Status::Pass),
            ("D2_SHELL", Status::Pass),
            ("D4_GIT", Status::Skip),
        ]);
        let violations = matrix_gate(&rows, Tier::Required, &caps(&[]), true);
        assert!(
            violations.is_empty(),
            "unexpected violations: {violations:?}"
        );
    }

    #[test]
    fn any_fail_row_violates() {
        let rows = rows(&[
            ("D1_FS", Status::Pass),
            ("D2_SHELL", Status::Pass),
            ("D5_NET", Status::Fail),
        ]);
        let violations = matrix_gate(&rows, Tier::Required, &caps(&[]), true);
        assert!(
            violations.iter().any(|line| line.contains("D5_NET")),
            "a FAIL row must violate, got {violations:?}"
        );
    }

    #[test]
    fn filtered_run_is_not_gated() {
        let rows = rows(&[("D1_FS", Status::Skip)]);
        let violations = matrix_gate(&rows, Tier::Required, &caps(&["D1_FS"]), false);
        assert!(violations.is_empty(), "filtered run must not gate");
    }

    #[test]
    fn missing_required_row_fails() {
        let rows = rows(&[("D1_FS", Status::Pass)]);
        let violations = matrix_gate(&rows, Tier::Required, &caps(&[]), true);
        assert!(
            violations.iter().any(|line| line.contains("D2_SHELL")),
            "absent D2_SHELL row must violate, got {violations:?}"
        );
    }
}
