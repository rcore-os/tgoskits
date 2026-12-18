use colored::Colorize;
pub use ostool_service::output_matcher::*;
pub(crate) fn print_fail_match(matched: &FailMatch) {
    println!(
        "{}",
        format!("\n=== FAIL PATTERN MATCHED: {}", matched.matched_regex).red()
    );
}
