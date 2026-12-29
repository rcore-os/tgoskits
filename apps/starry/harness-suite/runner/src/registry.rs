//! Registry (`agents.json`): the roster of known harnesses.
//!
//! The registry is data, not code: adding an agent means adding an entry and
//! an adapter manifest, never editing the engine.

use std::{collections::BTreeSet, path::Path};

use crate::{
    adapter::manifest::{DIMENSIONS, ProtocolId},
    mock::json::Json,
};

/// CI tier: when the agent runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    Required,
    Full,
    Incubating,
}

impl Tier {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "required" => Ok(Self::Required),
            "full" => Ok(Self::Full),
            "incubating" => Ok(Self::Incubating),
            other => Err(format!(
                "unknown tier `{other}` (expected `required`, `full` or `incubating`)"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Required => "required",
            Self::Full => "full",
            Self::Incubating => "incubating",
        }
    }
}

/// Lifecycle state of the agent's adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Merged,
    OpenPr,
    Claimed,
    NotAdapted,
    Blocked,
    Planned,
}

impl Status {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "merged" => Ok(Self::Merged),
            "open-pr" => Ok(Self::OpenPr),
            "claimed" => Ok(Self::Claimed),
            "not-adapted" => Ok(Self::NotAdapted),
            "blocked" => Ok(Self::Blocked),
            "planned" => Ok(Self::Planned),
            other => Err(format!(
                "unknown status `{other}` (expected `merged`, `open-pr`, `claimed`, \
                 `not-adapted`, `blocked` or `planned`)"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Merged => "merged",
            Self::OpenPr => "open-pr",
            Self::Claimed => "claimed",
            Self::NotAdapted => "not-adapted",
            Self::Blocked => "blocked",
            Self::Planned => "planned",
        }
    }
}

/// One row of the registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentEntry {
    pub id: String,
    pub adapter: String,
    pub protocol: ProtocolId,
    pub tier: Tier,
    pub status: Status,
    pub owner: String,
    pub arches: Vec<String>,
    pub caps: Vec<String>,
}

impl AgentEntry {
    fn parse(value: &Json) -> Result<Self, String> {
        let id = required_str(value, "id")?.to_string();
        let protocol = ProtocolId::parse(required_str(value, "protocol")?)?;
        let tier = Tier::parse(required_str(value, "tier")?)?;
        let status = Status::parse(required_str(value, "status")?)?;
        let adapter = optional_str(value, "adapter")?.unwrap_or("").to_string();
        let owner = optional_str(value, "owner")?.unwrap_or("").to_string();
        let arches = string_array(value.get("arches"), "arches")?;
        let caps = string_array(value.get("caps"), "caps")?;
        for cap in &caps {
            if !DIMENSIONS.contains(&cap.as_str()) {
                return Err(format!(
                    "unknown capability `{cap}` (expected one of {})",
                    DIMENSIONS.join(", ")
                ));
            }
        }
        Ok(Self {
            id,
            adapter,
            protocol,
            tier,
            status,
            owner,
            arches,
            caps,
        })
    }
}

/// The parsed `agents.json` roster, in file order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registry {
    pub agents: Vec<AgentEntry>,
}

impl Registry {
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|err| format!("read {}: {err}", path.display()))?;
        Self::parse(&text)
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let root = Json::parse(text)?;
        let agents = root
            .get("agents")
            .ok_or_else(|| "registry: missing `agents` array".to_string())?
            .as_array()
            .ok_or_else(|| "registry: `agents` must be an array".to_string())?;
        let mut entries = Vec::with_capacity(agents.len());
        let mut ids = BTreeSet::new();
        for (index, agent) in agents.iter().enumerate() {
            let entry =
                AgentEntry::parse(agent).map_err(|err| format!("agents[{index}]: {err}"))?;
            if !ids.insert(entry.id.clone()) {
                return Err(format!(
                    "agents[{index}]: duplicate agent id `{}`",
                    entry.id
                ));
            }
            entries.push(entry);
        }
        Ok(Self { agents: entries })
    }

    pub fn find(&self, id: &str) -> Option<&AgentEntry> {
        self.agents.iter().find(|agent| agent.id == id)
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

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::{adapter::manifest::AgentManifest, mock::json::Json};

    #[test]
    fn registry_finds_fake_and_rejects_unknown_protocol() {
        let reg = Registry::load(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../agents.json")
                .as_path(),
        )
        .unwrap();
        assert!(reg.find("fake").is_some());
        assert!(
            AgentManifest::parse(&Json::parse(r#"{"id":"x","protocol":"bogus"}"#).unwrap())
                .is_err()
        );
    }
}
