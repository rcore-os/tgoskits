//! The six-dimension scenario set.
//!
//! Dimensions are pure scenarios: each scripts protocol-neutral replies through
//! [`crate::core::Dimension::script`] and asserts real side effects. They never
//! branch on the harness id; tool names come from the adapter manifest.

pub mod d1_fs;
pub mod d2_shell;

use crate::{adapter::manifest::AgentManifest, core::dimension::Dimension, mock::json::Json};

/// All implemented dimensions, in suite order (D1..D6 as they land).
pub fn all() -> Vec<Box<dyn Dimension>> {
    vec![Box::new(d1_fs::D1Fs), Box::new(d2_shell::D2Shell)]
}

/// Resolve a manifest tool key (e.g. `write`) to the harness tool name.
///
/// [`crate::core::runner::run_dimension`] skips dimensions whose required keys
/// are missing, so the fallback only guards direct `script` calls.
fn tool_name(manifest: &AgentManifest, key: &str) -> String {
    manifest
        .tools
        .get(key)
        .and_then(|spec| spec.as_ref())
        .map(|spec| spec.name.clone())
        .unwrap_or_else(|| key.to_string())
}

/// Build a JSON object string for a tool call input. Values are strings.
fn json_input(pairs: &[(&str, &str)]) -> String {
    Json::Obj(
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), Json::Str((*value).to_string())))
            .collect(),
    )
    .to_compact_string()
}

/// Append a failed session's captured output to a diagnostic detail.
fn append_session_output(detail: &mut String, outcome: &crate::core::SessionOutcome) {
    let stdout = outcome.stdout.trim();
    let stderr = outcome.stderr.trim();
    if !stdout.is_empty() {
        detail.push_str("; stdout: ");
        detail.push_str(stdout);
    }
    if !stderr.is_empty() {
        detail.push_str("; stderr: ");
        detail.push_str(stderr);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_input_escapes_newlines_and_unicode() {
        assert_eq!(
            json_input(&[("path", "d1.txt"), ("new", "你好\n")]),
            r#"{"path":"d1.txt","new":"你好\n"}"#
        );
    }
}
