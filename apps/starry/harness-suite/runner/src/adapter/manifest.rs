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
    OpenAiResponses,
    Sidecar,
}

impl ProtocolId {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "anthropic" => Ok(Self::Anthropic),
            "openai-chat" => Ok(Self::OpenAiChat),
            "openai_responses" => Ok(Self::OpenAiResponses),
            "sidecar" => Ok(Self::Sidecar),
            other => Err(format!(
                "unknown protocol `{other}` (expected `anthropic`, `openai-chat`, \
                 `openai_responses` or `sidecar`)"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAiChat => "openai-chat",
            Self::OpenAiResponses => "openai_responses",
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
    let mut rendered = template.to_string();
    for (key, value) in pairs {
        if let crate::mock::json::Json::Str(text) = value {
            rendered = rendered.replace(&format!("{{{key}}}"), &crate::mock::json::quote(&text));
        }
    }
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

/// How D6 proves the TUI fits the terminal width.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WidthStyle {
    /// Chrome draws full-width `U+2500` horizontal rules (default).
    #[default]
    Rule,
    /// No rule chrome; content text wraps to fill the terminal width instead.
    Wrap,
}

/// Interactive UI description (`cmd` is used for TUI/web launchers).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UiSpec {
    pub kind: UiKind,
    pub cmd: Vec<String>,
    pub exit: String,
    pub width_style: WidthStyle,
    /// Substring identifying a first-run startup dialog (trust prompt) that the
    /// session driver answers with `Enter` before the scenario starts.
    pub startup_dismiss: Option<String>,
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
        let width_style = match optional_str(value, "width_style")? {
            Some("wrap") => WidthStyle::Wrap,
            Some("rule") | None => WidthStyle::Rule,
            Some(other) => {
                return Err(format!(
                    "`ui.width_style` must be `rule` or `wrap`, got {other:?}"
                ));
            }
        };
        Ok(Self {
            kind,
            cmd: string_array(value.get("cmd"), "ui.cmd")?,
            exit: optional_str(value, "exit")?.unwrap_or("").to_string(),
            width_style,
            startup_dismiss: optional_str(value, "startup_dismiss")?.map(str::to_string),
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

/// How one agent's tools wrap raw output in their result content.
///
/// The tool mapping is two-way: `input_template` shapes abstract inputs into
/// the concrete tool call, and this shape folds the concrete tool result back
/// into the abstract one. codex's `exec_command` reports `Command:`/`Chunk
/// ID:`/exit-code metadata around the actual stdout; scenarios assert on the
/// stdout, so the adapter — not the scenario — unwraps it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolResultShape {
    /// When this marker occurs in the content, the abstract output is what
    /// follows its first occurrence; text before it is transport metadata.
    pub extract_after: Option<String>,
    /// Text whose presence reports a command's exit status; the digits right
    /// after it decide the error flag (0 = clean).
    pub error_marker: Option<String>,
}

impl ToolResultShape {
    fn parse(value: &Json) -> Result<Self, String> {
        Ok(Self {
            extract_after: optional_str(value, "extract_after")?.map(str::to_string),
            error_marker: optional_str(value, "error_marker")?.map(str::to_string),
        })
    }

    /// Fold one concrete tool result into the abstract shape, in place.
    pub fn normalize(&self, result: &mut crate::protocol::ToolResult) {
        if let Some(marker) = &self.error_marker {
            if let Some(pos) = result.content.find(marker.as_str()) {
                let rest = &result.content[pos + marker.len()..];
                let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
                if digits.parse::<u64>().is_ok_and(|code| code != 0) {
                    result.is_error = true;
                }
            }
        }
        if let Some(marker) = &self.extract_after {
            if let Some(pos) = result.content.find(marker.as_str()) {
                result.content = result.content[pos + marker.len()..].to_string();
            }
        }
    }
}

/// Body shape of the user turn the harness sends (manifest `body_shape`).
///
/// Some harnesses wrap the user's typed line in runtime-injected metadata
/// blocks (claude-code puts `<system-reminder>` notes around it). Scenarios
/// assert the typed line strictly, so the adapter declares the envelope and
/// the runner unwraps it before a scenario sees the body — the same rule as
/// `tool_result` shells and the same boundary.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BodyShape {
    /// Tag names whose `<tag>...</tag>` blocks are transport metadata, not
    /// user text.
    pub strip_blocks: Vec<String>,
}

impl BodyShape {
    fn parse(value: &Json) -> Result<Self, String> {
        Ok(Self {
            strip_blocks: string_array(value.get("strip_blocks"), "strip_blocks")?,
        })
    }

    /// Remove every `<tag>…</tag>` block for each declared tag and trim the
    /// remainder, leaving the user's typed body.
    pub fn normalize(&self, prompt: &str) -> String {
        let mut out = prompt.to_string();
        for tag in &self.strip_blocks {
            out = strip_tag_blocks(&out, tag);
        }
        out.trim().to_string()
    }
}

/// Cut every well-formed `<tag …>…</tag>` block out of `text`. A lookalike
/// opener whose tag name runs on (`<tag-x>`) is left alone, and an opener
/// with no closing marker keeps its text rather than dropping half a body.
fn strip_tag_blocks(text: &str, tag: &str) -> String {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(&open) {
        let after = &rest[start + open.len()..];
        let boundary = after.chars().next();
        if !matches!(boundary, Some('>') | Some(' ') | Some('\n') | Some('\t')) {
            out.push_str(&rest[..start + open.len()]);
            rest = after;
            continue;
        }
        match after.find(&close) {
            Some(end) => {
                out.push_str(&rest[..start]);
                rest = &after[end + close.len()..];
            }
            None => {
                out.push_str(&rest[..start + open.len()]);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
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
    pub tool_result: ToolResultShape,
    pub body_shape: BodyShape,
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

        let tool_result = match value.get("tool_result") {
            Some(Json::Null) | None => ToolResultShape::default(),
            Some(shape) => ToolResultShape::parse(shape)?,
        };

        let body_shape = match value.get("body_shape") {
            Some(Json::Null) | None => BodyShape::default(),
            Some(shape) => BodyShape::parse(shape)?,
        };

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
            tool_result,
            body_shape,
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
        assert!(m.supports("D6_UI"));
        assert_eq!(m.ui.kind, UiKind::Tui);
    }

    #[test]
    fn tool_result_shape_extracts_output_and_flags_exit_codes() {
        let shape = ToolResultShape {
            extract_after: Some("Output:\n".into()),
            error_marker: Some("Process exited with code ".into()),
        };

        let mut ok = crate::protocol::ToolResult {
            id: "d5-1".into(),
            content: "Command: x\nProcess exited with code 0\nOutput:\nok".into(),
            is_error: false,
        };
        shape.normalize(&mut ok);
        assert_eq!(ok.content, "ok");
        assert!(!ok.is_error);

        let mut failed = crate::protocol::ToolResult {
            id: "d2-2".into(),
            content: "Command: x\nProcess exited with code 1\nOutput:\nboom".into(),
            is_error: false,
        };
        shape.normalize(&mut failed);
        assert_eq!(failed.content, "boom");
        assert!(failed.is_error);

        // Without the shape (or without the marker) the result passes through.
        let mut raw = crate::protocol::ToolResult {
            id: "d1-1".into(),
            content: "1\t你好".into(),
            is_error: false,
        };
        ToolResultShape::default().normalize(&mut raw);
        assert_eq!(raw.content, "1\t你好");
        assert!(!raw.is_error);
    }

    #[test]
    fn body_shape_strips_injected_blocks_around_the_typed_line() {
        let shape = BodyShape {
            strip_blocks: vec!["system-reminder".into()],
        };
        // claude-code wraps the typed line in a runtime-injected reminder.
        assert_eq!(
            shape.normalize(
                "<system-reminder>\nAttribution for git commits...\n</system-reminder>\nd6-turn-one"
            ),
            "d6-turn-one"
        );
        // A clean body passes through untouched.
        assert_eq!(shape.normalize("d6-turn-two"), "d6-turn-two");
        // Several blocks may sandwich typed text.
        assert_eq!(
            shape.normalize(
                "<system-reminder>a</system-reminder>hello<system-reminder>b</system-reminder>"
            ),
            "hello"
        );
        // Without the shape nothing is rewritten.
        assert_eq!(
            BodyShape::default().normalize("<system-reminder>x</system-reminder>keep"),
            "<system-reminder>x</system-reminder>keep"
        );
    }

    #[test]
    fn body_shape_parses_strip_blocks_from_manifest() {
        let shape =
            BodyShape::parse(&Json::parse(r#"{"strip_blocks": ["system-reminder"]}"#).unwrap())
                .unwrap();
        assert_eq!(shape.strip_blocks, vec!["system-reminder".to_string()]);
    }
}
