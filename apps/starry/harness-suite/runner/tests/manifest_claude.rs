//! Claude Code adapter manifest: field shape plus the `input_template`
//! translation from abstract tool inputs (path/old/new) to the real tools
//! (file_path/old_string/new_string).

use harness_suite::{
    adapter::manifest::{AgentManifest, LaunchMode, ProtocolId, translate_tool_calls},
    protocol::ToolCall,
};

fn claude_manifest() -> AgentManifest {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../adapters/claude-code/adapter.json"
    );
    let text = std::fs::read_to_string(path).expect("claude-code adapter.json must exist");
    let json =
        harness_suite::mock::json::Json::parse(&text).expect("adapter.json must be valid json");
    AgentManifest::parse(&json).expect("claude-code adapter.json must parse")
}

#[test]
fn claude_manifest_fields() {
    let manifest = claude_manifest();
    assert_eq!(manifest.id, "claude-code");
    assert_eq!(manifest.protocol, ProtocolId::parse("anthropic").unwrap());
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
    let write = manifest.tools.get("write").unwrap().as_ref().unwrap();
    assert_eq!(write.name, "Write");
    assert_eq!(
        manifest.tools.get("shell").unwrap().as_ref().unwrap().name,
        "Bash"
    );
    assert!(manifest.tools.get("git").unwrap().is_none());
}

#[test]
fn claude_config_templates_exist() {
    // `config_files[].template` names a file beside adapter.json; an inline
    // payload here only fails at run time (`read config template ...`).
    let manifest = claude_manifest();
    let adapter_dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../adapters/claude-code");
    assert!(
        !manifest.config_files.is_empty(),
        "expected a settings template"
    );
    for config in &manifest.config_files {
        let template = std::path::Path::new(adapter_dir).join(&config.template);
        assert!(
            template.is_file(),
            "config template {} does not exist",
            template.display()
        );
    }
}

#[test]
fn claude_template_remaps_abstract_keys() {
    let manifest = claude_manifest();
    // Scripts emit abstract tool keys; translation renames each call to the
    // harness's concrete tool and rebuilds the input from the template.
    let calls = translate_tool_calls(
        &manifest,
        vec![
            ToolCall {
                id: "c1".into(),
                name: "write".into(),
                input_json: r#"{"path":"d1.txt","content":"hi"}"#.into(),
            },
            ToolCall {
                id: "c2".into(),
                name: "edit".into(),
                input_json: r#"{"path":"d1.txt","old":"a","new":"b"}"#.into(),
            },
            ToolCall {
                id: "c3".into(),
                name: "shell".into(),
                input_json: r#"{"command":"ls"}"#.into(),
            },
        ],
    );
    assert_eq!(calls[0].name, "Write");
    assert_eq!(
        calls[0].input_json,
        r#"{"file_path":"d1.txt","content":"hi"}"#
    );
    assert_eq!(calls[1].name, "Edit");
    assert_eq!(
        calls[1].input_json,
        r#"{"file_path":"d1.txt","old_string":"a","new_string":"b"}"#
    );
    // shell takes {command} unchanged: plain name mapping, no template.
    assert_eq!(calls[2].name, "Bash");
    assert_eq!(calls[2].input_json, r#"{"command":"ls"}"#);
    // Identity of the call is preserved.
    assert_eq!(calls[0].id, "c1");
}

#[test]
fn template_values_are_json_escaped() {
    let manifest = claude_manifest();
    let calls = translate_tool_calls(
        &manifest,
        vec![ToolCall {
            id: "c1".into(),
            name: "write".into(),
            input_json: r#"{"path":"a.txt","content":"line1\nline2"}"#.into(),
        }],
    );
    // The escaped newline survives the round trip as a JSON string escape.
    assert_eq!(
        calls[0].input_json,
        r#"{"file_path":"a.txt","content":"line1\nline2"}"#
    );
}

#[test]
fn shared_concrete_tools_disambiguate_by_abstract_key() {
    // Codex has no write/read/edit tools: every abstract action runs through
    // the single `exec_command`, so distinct templates must survive the
    // shared concrete name.
    let json = harness_suite::mock::json::Json::parse(
        r#"{
            "id": "codex-cli",
            "protocol": "openai_responses",
            "tools": {
                "write": {"name": "exec_command", "input_template": "{\"cmd\":\"printf %s '{content}' > '{path}'\"}"},
                "read": {"name": "exec_command", "input_template": "{\"cmd\":\"cat '{path}'\"}"},
                "shell": {"name": "exec_command", "input_template": "{\"cmd\":\"{command}\"}"}
            },
            "caps": ["D1_FS"]
        }"#,
    )
    .expect("codex-shaped manifest must parse");
    let manifest = AgentManifest::parse(&json).expect("codex-shaped manifest must bind");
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
                id: "s".into(),
                name: "shell".into(),
                input_json: r#"{"command":"ls"}"#.into(),
            },
        ],
    );
    assert_eq!(calls[0].name, "exec_command");
    assert_eq!(calls[0].input_json, r#"{"cmd":"printf %s 'hi' > 'a.txt'"}"#);
    assert_eq!(calls[1].name, "exec_command");
    assert_eq!(calls[1].input_json, r#"{"cmd":"cat 'a.txt'"}"#);
    assert_eq!(calls[2].name, "exec_command");
    assert_eq!(calls[2].input_json, r#"{"cmd":"ls"}"#);
}
