//! Parsing for adapter manifests (`adapters/<id>/adapter.json`).
//!
//! A manifest describes one harness in data: how to launch it, which tools
//! implement the suite's abstract actions, which dimensions it supports, and
//! how to recognise success. The engine never branches on an agent name.

use std::collections::BTreeMap;

use crate::mock::json::Json;

/// Closed set of dimension identifiers understood by the suite.
pub const DIMENSIONS: [&str; 6] = [
    "D1_FS",
    "D2_SHELL",
    "D3_SEARCH",
    "D4_GIT",
    "D5_NET",
    "D6_UI",
];

/// Model wire protocol spoken to the mock server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtocolId {
    Anthropic,
    OpenAiChat,
    Sidecar,
}

impl ProtocolId {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "anthropic" => Ok(Self::Anthropic),
            "openai-chat" => Ok(Self::OpenAiChat),
            "sidecar" => Ok(Self::Sidecar),
            other => Err(format!(
                "unknown protocol `{other}` (expected `anthropic`, `openai-chat` or `sidecar`)"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAiChat => "openai-chat",
            Self::Sidecar => "sidecar",
        }
    }
}

/// How the adapter starts the harness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LaunchMode {
    #[default]
    Exec,
    Tui,
    Sidecar,
}

impl LaunchMode {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "exec" => Ok(Self::Exec),
            "tui" => Ok(Self::Tui),
            "sidecar" => Ok(Self::Sidecar),
            other => Err(format!(
                "unknown launch mode `{other}` (expected `exec`, `tui` or `sidecar`)"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exec => "exec",
            Self::Tui => "tui",
            Self::Sidecar => "sidecar",
        }
    }
}

/// Launch command and environment. Placeholders such as `{prompt}`,
/// `{mock_url}`, `{workdir}` and `{home}` are substituted by the driver.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LaunchSpec {
    pub mode: LaunchMode,
    pub cmd: Vec<String>,
    pub env: BTreeMap<String, String>,
}

impl LaunchSpec {
    fn parse(value: &Json) -> Result<Self, String> {
        if !matches!(value, Json::Obj(_)) {
            return Err("`launch` must be an object".into());
        }
        let mode = match value.get("mode") {
            Some(Json::Str(mode)) => LaunchMode::parse(mode)?,
            Some(_) => return Err("`launch.mode` must be a string".into()),
            None => LaunchMode::Exec,
        };
        let cmd = string_array(value.get("cmd"), "launch.cmd")?;
        let mut env = BTreeMap::new();
        if let Some(env_json) = value.get("env") {
            match env_json {
                Json::Obj(pairs) => {
                    for (key, item) in pairs {
                        let item = item
                            .as_str()
                            .ok_or_else(|| format!("`launch.env.{key}` must be a string"))?;
                        env.insert(key.clone(), item.to_string());
                    }
                }
                _ => return Err("`launch.env` must be an object".into()),
            }
        }
        Ok(Self { mode, cmd, env })
    }
}

/// A file the driver must materialise before launch (template path is
/// relative to the adapter directory).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigFile {
    pub path: String,
    pub template: String,
}

impl ConfigFile {
    fn parse(value: &Json) -> Result<Self, String> {
        if !matches!(value, Json::Obj(_)) {
            return Err("entry must be an object".into());
        }
        Ok(Self {
            path: required_str(value, "path")?.to_string(),
            template: required_str(value, "template")?.to_string(),
        })
    }
}

/// One abstract action mapped to a harness-specific tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolSpec {
    pub name: String,
    pub input_template: String,
}

impl ToolSpec {
    fn parse(value: &Json) -> Result<Self, String> {
        match value {
            Json::Str(name) => Ok(Self {
                name: name.clone(),
                input_template: String::new(),
            }),
            Json::Obj(_) => Ok(Self {
                name: required_str(value, "name")?.to_string(),
                input_template: optional_str(value, "input_template")?
                    .unwrap_or("")
                    .to_string(),
            }),
            _ => Err("tool entry must be a string or an object".into()),
        }
    }
}

/// One abstract tool action bound to a concrete harness tool.
#[derive(Debug, Clone)]
pub struct ToolBinding {
    /// Concrete tool name on the wire.
    pub name: String,
    /// Input object template; empty means the abstract input passes through.
    pub input_template: String,
}

/// Map of abstract tool key (e.g. `write`) → [`ToolBinding`], for every
/// declared (non-null) tool.
///
/// Keyed by abstract key so several abstract actions may share one concrete
/// tool: codex runs write, read and edit all through its single
/// `exec_command`, each with its own input template.
pub fn tool_bindings(manifest: &AgentManifest) -> BTreeMap<String, ToolBinding> {
    manifest
        .tools
        .iter()
        .filter_map(|(key, spec)| {
            spec.as_ref().map(|spec| {
                (
                    key.clone(),
                    ToolBinding {
                        name: spec.name.clone(),
                        input_template: spec.input_template.clone(),
                    },
                )
            })
        })
        .collect()
}

/// Abstract→concrete tool translation for one batch of scripted tool calls.
///
/// Scripts name their calls by abstract key (`write`, `read`, `edit`, `shell`,
/// ...). Each call is renamed to the bound concrete tool and, when the binding
/// carries an `input_template`, its input object is rebuilt from that
/// template: `{key}` placeholders are filled from the abstract key/value
/// pairs, JSON-escaped (the template supplies the quotes). Unknown names pass
/// through unchanged.
pub fn translate_tool_calls(
    manifest: &AgentManifest,
    calls: Vec<crate::protocol::ToolCall>,
) -> Vec<crate::protocol::ToolCall> {
    translate_calls(&tool_bindings(manifest), calls)
}

/// [`translate_tool_calls`] with a pre-extracted binding map (for `'static`
/// scripted handlers).
pub fn translate_calls(
    bindings: &BTreeMap<String, ToolBinding>,
    calls: Vec<crate::protocol::ToolCall>,
) -> Vec<crate::protocol::ToolCall> {
    calls
        .into_iter()
        .map(|call| match bindings.get(&call.name) {
            Some(binding) => crate::protocol::ToolCall {
                name: binding.name.clone(),
                input_json: if binding.input_template.is_empty() {
                    call.input_json
                } else {
                    render_template(&binding.input_template, &call.input_json)
                },
                ..call
            },
            None => call,
        })
        .collect()
}

/// Render `template` with `{key}` placeholders filled from the abstract input
/// object's string values. Substituted values are JSON-escaped; surrounding
/// quotes belong to the template. An unparseable input is returned untouched.
fn render_template(template: &str, input_json: &str) -> String {
    let Ok(crate::mock::json::Json::Obj(pairs)) = crate::mock::json::Json::parse(input_json) else {
        return input_json.to_string();
    };
    let strings: BTreeMap<&str, &str> = pairs
        .iter()
        .filter_map(|(key, value)| match value {
            crate::mock::json::Json::Str(text) => Some((key.as_str(), text.as_str())),
            _ => None,
        })
        .collect();
    let mut rendered = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        rendered.push_str(&rest[..open]);
        let after_open = &rest[open + 1..];
        if let Some(close) = after_open.find('}') {
            let key = &after_open[..close];
            if let Some(value) = strings.get(key) {
                rendered.push_str(&crate::mock::json::quote(value));
                rest = &after_open[close + 1..];
                continue;
            }
        }
        rendered.push('{');
        rest = after_open;
    }
    rendered.push_str(rest);
    rendered
}

/// Kind of interactive surface, driving D6 PASS/SKIP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UiKind {
    Tui,
    Web,
    #[default]
    None,
}

impl UiKind {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "tui" => Ok(Self::Tui),
            "web" => Ok(Self::Web),
            "none" => Ok(Self::None),
            other => Err(format!(
                "unknown ui kind `{other}` (expected `tui`, `web` or `none`)"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tui => "tui",
            Self::Web => "web",
            Self::None => "none",
        }
    }
}

/// Interactive UI description (`cmd` is used for TUI/web launchers).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UiSpec {
    pub kind: UiKind,
    pub cmd: Vec<String>,
    pub exit: String,
}

impl UiSpec {
    fn parse(value: &Json) -> Result<Self, String> {
        if !matches!(value, Json::Obj(_)) {
            return Err("`ui` must be an object".into());
        }
        let kind = match value.get("kind") {
            Some(Json::Str(kind)) => UiKind::parse(kind)?,
            Some(_) => return Err("`ui.kind` must be a string".into()),
            None => UiKind::None,
        };
        Ok(Self {
            kind,
            cmd: string_array(value.get("cmd"), "ui.cmd")?,
            exit: optional_str(value, "exit")?.unwrap_or("").to_string(),
        })
    }
}

/// Success markers used by `selftest`/process checks.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Markers {
    pub success: Vec<String>,
    pub exit_code: i64,
}

impl Markers {
    fn parse(value: &Json) -> Result<Self, String> {
        if !matches!(value, Json::Obj(_)) {
            return Err("`markers` must be an object".into());
        }
        let success = match value.get("success") {
            None | Some(Json::Null) => Vec::new(),
            Some(Json::Str(marker)) => vec![marker.clone()],
            Some(other) => string_array(Some(other), "markers.success")?,
        };
        let exit_code = match value.get("exit_code") {
            None | Some(Json::Null) => 0,
            Some(item) => item
                .as_i64()
                .ok_or_else(|| "`markers.exit_code` must be an integer".to_string())?,
        };
        Ok(Self { success, exit_code })
    }
}

/// Per-dimension time budgets in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeouts {
    pub default_ms: u64,
    pub d6_ms: u64,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            default_ms: 60_000,
            d6_ms: 60_000,
        }
    }
}

impl Timeouts {
    fn parse(value: &Json) -> Result<Self, String> {
        if !matches!(value, Json::Obj(_)) {
            return Err("`timeouts` must be an object".into());
        }
        let default_ms = optional_ms(value, "default_ms")?.unwrap_or(60_000);
        let d6_ms = optional_ms(value, "d6_ms")?.unwrap_or(default_ms);
        Ok(Self { default_ms, d6_ms })
    }
}

/// A fully parsed adapter manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentManifest {
    pub id: String,
    pub display_name: String,
    pub version: String,
    pub protocol: ProtocolId,
    pub launch: LaunchSpec,
    pub config_files: Vec<ConfigFile>,
    pub tools: BTreeMap<String, Option<ToolSpec>>,
    pub ui: UiSpec,
    pub caps: Vec<String>,
    pub markers: Markers,
    pub timeouts: Timeouts,
}

impl AgentManifest {
    pub fn parse(value: &Json) -> Result<Self, String> {
        let id = required_str(value, "id")?.to_string();
        let protocol = ProtocolId::parse(required_str(value, "protocol")?)?;
        let display_name = optional_str(value, "display_name")?
            .unwrap_or(&id)
            .to_string();
        let version = optional_str(value, "version")?
            .unwrap_or("0.0.0")
            .to_string();

        let launch = match value.get("launch") {
            Some(Json::Null) | None => LaunchSpec::default(),
            Some(launch) => LaunchSpec::parse(launch)?,
        };

        let mut config_files = Vec::new();
        if let Some(files) = value.get("config_files") {
            let files = files
                .as_array()
                .ok_or_else(|| "`config_files` must be an array".to_string())?;
            for (index, file) in files.iter().enumerate() {
                config_files.push(
                    ConfigFile::parse(file)
                        .map_err(|err| format!("config_files[{index}]: {err}"))?,
                );
            }
        }

        let mut tools = BTreeMap::new();
        if let Some(tools_json) = value.get("tools") {
            match tools_json {
                Json::Obj(pairs) => {
                    for (action, spec) in pairs {
                        let spec = match spec {
                            Json::Null => None,
                            other => Some(
                                ToolSpec::parse(other)
                                    .map_err(|err| format!("tools.{action}: {err}"))?,
                            ),
                        };
                        tools.insert(action.clone(), spec);
                    }
                }
                _ => return Err("`tools` must be an object".into()),
            }
        }

        let ui = match value.get("ui") {
            Some(Json::Null) | None => UiSpec::default(),
            Some(ui) => UiSpec::parse(ui)?,
        };

        let caps = string_array(value.get("caps"), "caps")?;
        for cap in &caps {
            if !DIMENSIONS.contains(&cap.as_str()) {
                return Err(format!(
                    "unknown capability `{cap}` (expected one of {})",
                    DIMENSIONS.join(", ")
                ));
            }
        }

        let markers = match value.get("markers") {
            Some(Json::Null) | None => Markers::default(),
            Some(markers) => Markers::parse(markers)?,
        };

        let timeouts = match value.get("timeouts") {
            Some(Json::Null) | None => Timeouts::default(),
            Some(timeouts) => Timeouts::parse(timeouts)?,
        };

        Ok(Self {
            id,
            display_name,
            version,
            protocol,
            launch,
            config_files,
            tools,
            ui,
            caps,
            markers,
            timeouts,
        })
    }

    /// Whether the adapter declares support for dimension `dim`.
    pub fn supports(&self, dim: &str) -> bool {
        self.caps.iter().any(|cap| cap == dim)
    }
}

fn required_str<'a>(value: &'a Json, field: &str) -> Result<&'a str, String> {
    match value.get(field) {
        Some(Json::Str(text)) => Ok(text),
        Some(_) => Err(format!("`{field}` must be a string")),
        None => Err(format!("missing required field `{field}`")),
    }
}

fn optional_str<'a>(value: &'a Json, field: &str) -> Result<Option<&'a str>, String> {
    match value.get(field) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Str(text)) => Ok(Some(text)),
        Some(_) => Err(format!("`{field}` must be a string")),
    }
}

fn string_array(value: Option<&Json>, field: &str) -> Result<Vec<String>, String> {
    match value {
        None | Some(Json::Null) => Ok(Vec::new()),
        Some(Json::Arr(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| format!("`{field}` must contain only strings"))
            })
            .collect(),
        Some(_) => Err(format!("`{field}` must be an array of strings")),
    }
}

fn optional_ms(value: &Json, field: &str) -> Result<Option<u64>, String> {
    match value.get(field) {
        None | Some(Json::Null) => Ok(None),
        Some(item) => {
            let number = item
                .as_i64()
                .ok_or_else(|| format!("`{field}` must be a non-negative integer"))?;
            u64::try_from(number)
                .map(Some)
                .map_err(|_| format!("`{field}` must be a non-negative integer"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::json::Json;

    #[test]
    fn parses_fake_manifest_and_caps() {
        let m = AgentManifest::parse(
            &Json::parse(include_str!("../../../adapters/fake/adapter.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(m.id, "fake");
        assert!(m.supports("D1_FS"));
        assert!(!m.supports("D6_UI"));
    }

    #[test]
    fn render_template_substitutes_placeholders_once() {
        let rendered = render_template(
            r#"{"file_path":"{path}","content":"{content}"}"#,
            r#"{"path":"{content}","content":"{path}"}"#,
        );
        let parsed = Json::parse(&rendered).expect("rendered JSON");
        assert_eq!(
            parsed.get("file_path").and_then(Json::as_str),
            Some("{content}")
        );
        assert_eq!(parsed.get("content").and_then(Json::as_str), Some("{path}"));
        assert_eq!(
            render_template("{known}-{missing}", r#"{"known":"value"}"#),
            "value-{missing}"
        );
    }
}
