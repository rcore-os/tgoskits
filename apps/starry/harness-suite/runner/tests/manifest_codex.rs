//! Codex CLI adapter manifest: the Responses protocol binding, the exec
//! launch with an isolated `CODEX_HOME`, and the tool-input templates that
//! fold write/read/edit/shell into codex's single `exec_command`.

use std::collections::BTreeMap;

use harness_suite::{
    adapter::manifest::{
        AgentManifest, LaunchMode, ProtocolId, ToolBinding, tool_bindings, translate_tool_calls,
    },
    mock::json::Json,
    protocol::ToolCall,
};

fn codex_manifest() -> AgentManifest {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../adapters/codex-cli/adapter.json"
    );
    let text = std::fs::read_to_string(path).expect("codex-cli adapter.json must exist");
    let json = Json::parse(&text).expect("codex-cli adapter.json must be valid json");
    AgentManifest::parse(&json).expect("codex-cli adapter.json must parse")
}

#[test]
fn codex_manifest_fields() {
    let manifest = codex_manifest();
    assert_eq!(manifest.id, "codex-cli");
    assert_eq!(
        manifest.protocol,
        ProtocolId::parse("openai_responses").unwrap()
    );
    assert!(matches!(manifest.launch.mode, LaunchMode::Exec));
    assert_eq!(
        manifest.caps,
        vec![
            "D1_FS",
            "D2_SHELL",
            "D3_SEARCH",
            "D4_GIT",
            "D5_NET",
            "D6_UI"
        ]
    );
    // The launch must reach codex's non-interactive entry point.
    let cmd = manifest.launch.cmd.join(" ");
    assert!(cmd.contains("codex"), "{cmd}");
    assert!(cmd.contains("exec"), "{cmd}");
    assert!(cmd.contains("--skip-git-repo-check"), "{cmd}");
    // codex wraps stdout in exec_command metadata; the adapter — not the
    // scenario — unwraps it and reads the exit code out of the wrapper.
    assert_eq!(
        manifest.tool_result.extract_after.as_deref(),
        Some("Output:\n")
    );
    assert_eq!(
        manifest.tool_result.error_marker.as_deref(),
        Some("Process exited with code ")
    );
}

#[test]
fn codex_config_templates_exist_and_target_codex_home() {
    let manifest = codex_manifest();
    let adapter_dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../adapters/codex-cli");
    assert!(!manifest.config_files.is_empty(), "expected a config.toml");
    for config in &manifest.config_files {
        let template = std::path::Path::new(adapter_dir).join(&config.template);
        assert!(
            template.is_file(),
            "config template {} does not exist",
            template.display()
        );
        // The config must land inside the isolated CODEX_HOME, never in the
        // workspace under test (a stray tree would break D3/D4).
        assert!(
            config.path.starts_with("{home}/"),
            "config path `{}` must live under the sandbox home",
            config.path
        );
    }
}

#[test]
fn codex_tools_share_exec_command_with_distinct_templates() {
    let manifest = codex_manifest();
    let bindings: BTreeMap<String, ToolBinding> = tool_bindings(&manifest);
    for key in ["write", "read", "edit", "shell"] {
        let binding = bindings
            .get(key)
            .unwrap_or_else(|| panic!("{key} must be bound"));
        assert_eq!(binding.name, "exec_command", "{key}");
    }
    assert!(manifest.tools.get("git").unwrap().is_none());

    // Each abstract action must render its own command despite the shared
    // concrete tool name.
    let calls = translate_tool_calls(
        &manifest,
        vec![
            ToolCall {
                id: "w".into(),
                name: "write".into(),
                input_json: r#"{"path":"a.txt","content":"hi"}"#.into(),
            },
            ToolCall {
                id: "r".into(),
                name: "read".into(),
                input_json: r#"{"path":"a.txt"}"#.into(),
            },
            ToolCall {
                id: "e".into(),
                name: "edit".into(),
                input_json: r#"{"path":"a.txt","old":"hi","new":"hi\n"}"#.into(),
            },
            ToolCall {
                id: "s".into(),
                name: "shell".into(),
                input_json: r#"{"command":"ls"}"#.into(),
            },
        ],
    );
    assert_eq!(calls[0].input_json, r#"{"cmd":"printf %s 'hi' > 'a.txt'"}"#);
    assert_eq!(calls[1].input_json, r#"{"cmd":"cat 'a.txt'"}"#);
    assert!(
        calls[2].input_json.contains("python3"),
        "{}",
        calls[2].input_json
    );
    assert!(
        calls[2].input_json.contains("'a.txt'"),
        "{}",
        calls[2].input_json
    );
    assert!(
        calls[2].input_json.contains("'hi'"),
        "{}",
        calls[2].input_json
    );
    assert!(
        calls[2].input_json.contains("'hi\\n'"),
        "newline must survive as a JSON escape: {}",
        calls[2].input_json
    );
    assert_eq!(calls[3].input_json, r#"{"cmd":"ls"}"#);
}
