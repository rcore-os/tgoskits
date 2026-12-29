use std::{fs, path::Path, time::Instant};

use super::{DimResult, bad_req, check_common_req, find_result, run_print_session, to_dim_result};
use crate::{
    json::Value,
    l2,
    mock::{MockRequest, MockResponse, MockStats, ToolCall},
    workdir::{WorkdirGuard, shell_quote},
};

pub(super) const D1_WRITE_ID: &str = "toolu_l4_d1_write";
pub(super) const D1_READ1_ID: &str = "toolu_l4_d1_read1";
pub(super) const D1_EDIT_ID: &str = "toolu_l4_d1_edit";
pub(super) const D1_READ2_ID: &str = "toolu_l4_d1_read2";
pub(super) const D1_INIT_CONTENT: &str = "alpha=1\nbeta=OLD_VALUE_L4\ngamma=3\n";
pub(super) const D1_FINAL_CONTENT: &str = "alpha=1\nbeta=NEW_VALUE_L4\ngamma=3\n";
pub(super) const D1_DONE: &str = "L4_D1_FS_DONE";

pub(super) const D3_GLOB_ID: &str = "toolu_l4_d3_glob";
pub(super) const D3_GREP_ID: &str = "toolu_l4_d3_grep";
pub(super) const D3_RG_ID: &str = "toolu_l4_d3_rg";
pub(super) const D3_NEEDLE: &str = "L4_SEARCH_NEEDLE_7391";
pub(super) const D3_DONE: &str = "L4_D3_SEARCH_DONE";

// ============================================================================
// D1_FS: File Write -> Read -> Edit -> Read + host byte-for-byte disk check
// ============================================================================

pub(super) fn handle_d1_fs(req: &MockRequest, target_file: &Path) -> MockResponse {
    if let Some(err) = check_common_req(req, &["Write", "Read", "Edit"]) {
        return err;
    }
    let path_str = target_file.to_string_lossy().into_owned();

    if let Some(res) = find_result(&req.tool_results, D1_READ2_ID) {
        if res.is_error {
            return bad_req(format!("Read2 error: {}", res.content));
        }
        if !res.content.contains("beta=NEW_VALUE_L4") || res.content.contains("OLD_VALUE_L4") {
            return bad_req(format!("Read2 content mismatch: {:?}", res.content));
        }
        return MockResponse::Text(D1_DONE.to_string());
    }

    if let Some(res) = find_result(&req.tool_results, D1_EDIT_ID) {
        if res.is_error {
            return bad_req(format!("Edit error: {}", res.content));
        }
        return MockResponse::ToolUse(ToolCall {
            id: D1_READ2_ID.to_string(),
            name: "Read".to_string(),
            input: Value::obj([("file_path", Value::String(path_str))]),
        });
    }

    if let Some(res) = find_result(&req.tool_results, D1_READ1_ID) {
        if res.is_error {
            return bad_req(format!("Read1 error: {}", res.content));
        }
        if !res.content.contains("beta=OLD_VALUE_L4") {
            return bad_req(format!("Read1 missing initial line: {:?}", res.content));
        }
        return MockResponse::ToolUse(ToolCall {
            id: D1_EDIT_ID.to_string(),
            name: "Edit".to_string(),
            input: Value::obj([
                ("file_path", Value::String(path_str)),
                ("old_string", Value::String("beta=OLD_VALUE_L4".to_string())),
                ("new_string", Value::String("beta=NEW_VALUE_L4".to_string())),
            ]),
        });
    }

    if let Some(res) = find_result(&req.tool_results, D1_WRITE_ID) {
        if res.is_error {
            return bad_req(format!("Write error: {}", res.content));
        }
        return MockResponse::ToolUse(ToolCall {
            id: D1_READ1_ID.to_string(),
            name: "Read".to_string(),
            input: Value::obj([("file_path", Value::String(path_str))]),
        });
    }

    if !req.tool_results.is_empty() {
        return bad_req(format!(
            "unexpected D1 tool_results: {:?}",
            req.tool_results
        ));
    }

    MockResponse::ToolUse(ToolCall {
        id: D1_WRITE_ID.to_string(),
        name: "Write".to_string(),
        input: Value::obj([
            ("file_path", Value::String(path_str)),
            ("content", Value::String(D1_INIT_CONTENT.to_string())),
        ]),
    })
}

pub(super) fn run_d1_fs(parent: &Path, claude_bin: &str) -> DimResult {
    let t0 = Instant::now();
    let res = (|| -> Result<MockStats, String> {
        let guard = WorkdirGuard::create(Some(parent.join("d1_fs")), "claude-l4-d1")?;
        let target = guard.work_dir().join("notes.txt");
        let target_cb = target.clone();
        let prompt = format!(
            "Create {}, read it, edit beta=OLD_VALUE_L4 to beta=NEW_VALUE_L4, and read again.",
            target.display()
        );
        let stats = run_print_session(
            &guard,
            claude_bin,
            &prompt,
            D1_DONE,
            (5, 5, 5, 4, 4, 0),
            move |req| handle_d1_fs(req, &target_cb),
        )?;
        let on_disk =
            fs::read_to_string(&target).map_err(|e| format!("read {}: {e}", target.display()))?;
        if on_disk != D1_FINAL_CONTENT {
            return Err(format!(
                "disk file mismatch: expected={D1_FINAL_CONTENT:?} actual={on_disk:?}"
            ));
        }
        Ok(stats)
    })();
    to_dim_result(
        "D1_FS",
        "file_rw_edit",
        t0.elapsed(),
        res,
        "Write->Read->Edit->Read + disk verified",
    )
}

// ============================================================================
// D2_SHELL: Shell execution & C compilation (reuses Level 2)
// ============================================================================

pub(super) fn run_d2_shell(parent: &Path, claude_bin: &str) -> DimResult {
    let t0 = Instant::now();
    let res = l2::run_l2_checked(Some(parent.join("d2_shell")), claude_bin);
    to_dim_result(
        "D2_SHELL",
        "shell_compile_run",
        t0.elapsed(),
        res,
        "Write hello.c -> Bash gcc+exec verified",
    )
}

// ============================================================================
// D3_SEARCH: Code Search (`Glob` -> `Grep` -> `Bash` `rg -n`)
// ============================================================================

pub(super) fn handle_d3_search(req: &MockRequest, work_dir: &Path) -> MockResponse {
    if let Some(err) = check_common_req(req, &["Glob", "Grep", "Bash"]) {
        return err;
    }
    let work_str = work_dir.to_string_lossy().into_owned();

    if let Some(res) = find_result(&req.tool_results, D3_RG_ID) {
        if res.is_error {
            return bad_req(format!("rg Bash error: {}", res.content));
        }
        if !res.content.contains("beta.c:2:") || !res.content.contains(D3_NEEDLE) {
            return bad_req(format!("rg output mismatch: {:?}", res.content));
        }
        return MockResponse::Text(D3_DONE.to_string());
    }

    if let Some(res) = find_result(&req.tool_results, D3_GREP_ID) {
        if res.is_error {
            return bad_req(format!("Grep error: {}", res.content));
        }
        if !res.content.contains("beta.c")
            || !res.content.contains(D3_NEEDLE)
            || res.content.contains("alpha.c")
            || res.content.contains("readme.md")
        {
            return bad_req(format!("Grep output mismatch: {:?}", res.content));
        }
        let cmd = format!("rg -n {} {}", D3_NEEDLE, shell_quote(&work_dir.join("src")));
        return MockResponse::ToolUse(ToolCall {
            id: D3_RG_ID.to_string(),
            name: "Bash".to_string(),
            input: Value::obj([("command", Value::String(cmd))]),
        });
    }

    if let Some(res) = find_result(&req.tool_results, D3_GLOB_ID) {
        if res.is_error {
            return bad_req(format!("Glob error: {}", res.content));
        }
        if !res.content.contains("alpha.c")
            || !res.content.contains("beta.c")
            || res.content.contains("readme.md")
        {
            return bad_req(format!("Glob output mismatch: {:?}", res.content));
        }
        return MockResponse::ToolUse(ToolCall {
            id: D3_GREP_ID.to_string(),
            name: "Grep".to_string(),
            input: Value::obj([
                ("pattern", Value::String(D3_NEEDLE.to_string())),
                ("path", Value::String(work_str)),
                ("output_mode", Value::String("content".to_string())),
            ]),
        });
    }

    if !req.tool_results.is_empty() {
        return bad_req(format!(
            "unexpected D3 tool_results: {:?}",
            req.tool_results
        ));
    }

    MockResponse::ToolUse(ToolCall {
        id: D3_GLOB_ID.to_string(),
        name: "Glob".to_string(),
        input: Value::obj([
            ("pattern", Value::String("src/*.c".to_string())),
            ("path", Value::String(work_str)),
        ]),
    })
}

pub(super) fn run_d3_search(parent: &Path, claude_bin: &str) -> DimResult {
    let t0 = Instant::now();
    let res = (|| -> Result<MockStats, String> {
        let guard = WorkdirGuard::create(Some(parent.join("d3_search")), "claude-l4-d3")?;
        let work = guard.work_dir();
        let src_dir = work.join("src");
        let docs_dir = work.join("docs");
        fs::create_dir_all(&src_dir).map_err(|e| format!("create src: {e}"))?;
        fs::create_dir_all(&docs_dir).map_err(|e| format!("create docs: {e}"))?;
        fs::write(src_dir.join("alpha.c"), "int alpha(void) { return 1; }\n")
            .map_err(|e| format!("write alpha.c: {e}"))?;
        fs::write(
            src_dir.join("beta.c"),
            format!("// header\nconst char *TAG = \"{D3_NEEDLE}\";\n"),
        )
        .map_err(|e| format!("write beta.c: {e}"))?;
        fs::write(docs_dir.join("readme.md"), "unrelated documentation\n")
            .map_err(|e| format!("write readme.md: {e}"))?;

        let work_cb = work.clone();
        let prompt = format!(
            "Search C files under {} using Glob, find {D3_NEEDLE} with Grep, and confirm with rg.",
            work.display()
        );
        run_print_session(
            &guard,
            claude_bin,
            &prompt,
            D3_DONE,
            (4, 4, 4, 3, 3, 0),
            move |req| handle_d3_search(req, &work_cb),
        )
    })();
    to_dim_result(
        "D3_SEARCH",
        "code_search_glob_grep_rg",
        t0.elapsed(),
        res,
        "Glob+Grep+rg verified",
    )
}
