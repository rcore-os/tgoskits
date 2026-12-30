use std::{
    fs,
    path::{Path, PathBuf},
};

use harness_suite::{
    adapter::manifest::{AgentManifest, DIMENSIONS, tool_bindings, translate_tool_calls},
    core::runner::translated_script,
    mock::json::Json,
    protocol::{MockReply, ModelRequest, ToolCall},
};

fn input(pairs: &[(&str, &str)]) -> String {
    Json::Obj(
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), Json::Str((*value).to_string())))
            .collect(),
    )
    .to_compact_string()
}

#[test]
fn every_adapter_manifest_parses_and_declares_known_capabilities() {
    let adapters = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../adapters");
    let mut count = 0;
    for entry in fs::read_dir(&adapters).expect("read adapters directory") {
        let path = entry.expect("adapter entry").path();
        let manifest_path = path.join("adapter.json");
        if !manifest_path.is_file() {
            continue;
        }
        let text = fs::read_to_string(&manifest_path).expect("read adapter manifest");
        let manifest = AgentManifest::parse(&Json::parse(&text).expect("adapter JSON"))
            .unwrap_or_else(|err| panic!("{}: {err}", manifest_path.display()));
        assert!(!manifest.id.is_empty(), "{}", manifest_path.display());
        for cap in &manifest.caps {
            assert!(
                DIMENSIONS.contains(&cap.as_str()),
                "{} declares unknown capability {cap}",
                manifest_path.display()
            );
        }
        count += 1;
    }
    assert!(count > 0, "expected at least one adapter manifest");
    assert!(adapters.join("dsh/adapter.json").is_file());
}

#[test]
fn dsh_tool_templates_render_and_escape_json_values() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../adapters/dsh/adapter.json");
    let text = fs::read_to_string(path).expect("read DSH manifest");
    let manifest =
        AgentManifest::parse(&Json::parse(&text).expect("DSH JSON")).expect("DSH manifest");
    assert_eq!(tool_bindings(&manifest).len(), 4);

    let translated = translate_tool_calls(
        &manifest,
        vec![
            ToolCall {
                id: "w1".into(),
                name: "write".into(),
                input_json: input(&[("path", "a\"b\n你好.txt"), ("content", "line1\n\"q\"")]),
            },
            ToolCall {
                id: "e1".into(),
                name: "edit".into(),
                input_json: input(&[
                    ("path", "f.txt"),
                    ("old", "old\nvalue"),
                    ("new", "new\nvalue"),
                ]),
            },
            ToolCall {
                id: "s1".into(),
                name: "shell".into(),
                input_json: input(&[("command", "printf 'ok\n'")]),
            },
        ],
    );
    assert_eq!(translated[0].name, "write");
    let parsed = Json::parse(&translated[0].input_json).expect("write input JSON");
    assert_eq!(
        parsed.get("file_path").and_then(Json::as_str),
        Some("a\"b\n你好.txt")
    );
    assert_eq!(
        parsed.get("content").and_then(Json::as_str),
        Some("line1\n\"q\"")
    );

    let parsed = Json::parse(&translated[1].input_json).expect("edit input JSON");
    assert_eq!(
        parsed.get("old_string").and_then(Json::as_str),
        Some("old\nvalue")
    );
    assert_eq!(
        parsed.get("new_string").and_then(Json::as_str),
        Some("new\nvalue")
    );

    let parsed = Json::parse(&translated[2].input_json).expect("shell input JSON");
    assert!(parsed.get("description").and_then(Json::as_str).is_some());
    assert_eq!(
        parsed.get("command").and_then(Json::as_str),
        Some("printf 'ok\n'")
    );
}

#[test]
fn empty_tool_template_passes_the_abstract_input_through() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../adapters/fake/adapter.json");
    let text = fs::read_to_string(path).expect("read fake manifest");
    let manifest =
        AgentManifest::parse(&Json::parse(&text).expect("fake JSON")).expect("fake manifest");
    let raw = input(&[("path", "x"), ("content", "y")]);
    let translated = translate_tool_calls(
        &manifest,
        vec![ToolCall {
            id: "w1".into(),
            name: "write".into(),
            input_json: raw.clone(),
        }],
    );
    assert_eq!(translated[0].name, "write_file");
    assert_eq!(translated[0].input_json, raw);
}

#[test]
fn dsh_manifest_has_expected_tool_bindings_and_launch() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../adapters/dsh/adapter.json");
    let text = fs::read_to_string(path).expect("read DSH manifest");
    let manifest =
        AgentManifest::parse(&Json::parse(&text).expect("DSH JSON")).expect("DSH manifest");
    assert_eq!(manifest.id, "dsh");
    assert_eq!(manifest.version, "0.3.0-rc.4");
    assert!(
        manifest
            .launch
            .cmd
            .iter()
            .any(|arg| arg.contains("{cli_dir}"))
    );
    for key in ["write", "read", "edit", "shell"] {
        let tool = manifest
            .tools
            .get(key)
            .and_then(|spec| spec.as_ref())
            .unwrap_or_else(|| panic!("missing DSH tool {key}"));
        assert!(
            !tool.input_template.is_empty(),
            "{key} needs input_template"
        );
    }
}

#[test]
fn dsh_script_tool_calls_are_translated_through_the_production_wrapper() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../adapters/dsh/adapter.json");
    let text = fs::read_to_string(path).expect("read DSH manifest");
    let manifest =
        AgentManifest::parse(&Json::parse(&text).expect("DSH JSON")).expect("DSH manifest");

    let mut script = translated_script(&manifest, |_request| {
        MockReply::Tools(vec![
            ToolCall {
                id: "w1".into(),
                name: "write".into(),
                input_json: input(&[("path", "out.txt"), ("content", "hello\nworld")]),
            },
            ToolCall {
                id: "s1".into(),
                name: "shell".into(),
                input_json: input(&[("command", "printf ok")]),
            },
        ])
    });

    let MockReply::Tools(calls) = script(&ModelRequest::default()) else {
        panic!("the wrapper must preserve tool batches");
    };
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].id, "w1");
    assert_eq!(calls[0].name, "write");
    let write = Json::parse(&calls[0].input_json).expect("translated write input");
    assert_eq!(
        write.get("file_path").and_then(Json::as_str),
        Some("out.txt")
    );
    assert_eq!(
        write.get("content").and_then(Json::as_str),
        Some("hello\nworld")
    );
    assert!(
        write.get("path").is_none(),
        "abstract key leaked: {write:?}"
    );

    assert_eq!(calls[1].id, "s1");
    assert_eq!(calls[1].name, "bash");
    let shell = Json::parse(&calls[1].input_json).expect("translated shell input");
    assert!(shell.get("description").and_then(Json::as_str).is_some());
    assert_eq!(
        shell.get("command").and_then(Json::as_str),
        Some("printf ok")
    );

    let mut text_script = translated_script(&manifest, |_request| MockReply::Text("done".into()));
    assert_eq!(
        text_script(&ModelRequest::default()),
        MockReply::Text("done".into())
    );
}
