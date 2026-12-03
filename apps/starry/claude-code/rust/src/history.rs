//! Conversation history persistence as JSON Lines.
//!
//! One JSON object per line keeps appends crash-safe: a torn final line only
//! costs the last entry, and [`load`] reports exactly which line is corrupt.

use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::Context;
use serde::{Deserialize, Serialize};

/// One transcript entry written to the history file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    /// `"user"`, `"assistant"`, or `"tool"`.
    pub role: String,
    pub text: String,
    pub ts_unix_ms: u64,
}

impl HistoryEntry {
    /// Build an entry stamped with the current wall-clock time.
    pub fn now(role: impl Into<String>, text: impl Into<String>) -> Self {
        let ts_unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as u64)
            .unwrap_or(0);
        Self {
            role: role.into(),
            text: text.into(),
            ts_unix_ms,
        }
    }
}

/// Append one entry, creating parent directories as needed.
pub fn append(path: &Path, entry: &HistoryEntry) -> anyhow::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create history directory {}", parent.display()))?;
    }
    let line = serde_json::to_string(entry).context("failed to serialize history entry")?;
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("failed to open history file {}", path.display()))?;
    writeln!(file, "{line}")
        .with_context(|| format!("failed to append to history file {}", path.display()))?;
    Ok(())
}

/// Load all entries; a missing file is an empty transcript.
pub fn load(path: &Path) -> anyhow::Result<Vec<HistoryEntry>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let content =
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
    let mut entries = Vec::new();
    for (index, line) in content.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let entry: HistoryEntry = serde_json::from_str(line)
            .with_context(|| format!("corrupt history line {}", index + 1))?;
        entries.push(entry);
    }
    Ok(entries)
}
