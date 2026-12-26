//! Host command-line selection for lazily created builtin guests.

use alloc::vec::Vec;

use anyhow::{Result, bail};

const START_KEY: &str = "axvisor.vm_start";
const PREPARE_KEY: &str = "axvisor.vm_prepare";

/// The validated host startup selection: guests started at boot and guests
/// created while boot assets are available, with execution deferred.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartupSelection {
    start: Vec<usize>,
    prepare: Vec<usize>,
}

impl StartupSelection {
    /// Parses Linux-style host boot arguments up to the guest delimiter.
    /// Every selected ID must exist in the builtin catalog and only occur once.
    pub(super) fn parse(command_line: Option<&str>, known: impl Fn(usize) -> bool) -> Result<Self> {
        let start = select_ids(START_KEY, command_line, &known)?;
        let prepare = select_ids(PREPARE_KEY, command_line, &known)?;
        for id in &prepare {
            if start.contains(id) {
                bail!("VM[{id}] is selected by both `{START_KEY}` and `{PREPARE_KEY}`");
            }
        }
        Ok(Self { start, prepare })
    }

    /// Returns builtin guest IDs to execute immediately.
    pub fn start(&self) -> &[usize] {
        &self.start
    }

    /// Returns builtin guest IDs to prepare for later execution.
    pub fn prepare(&self) -> &[usize] {
        &self.prepare
    }
}

fn select_ids(
    key: &str,
    command_line: Option<&str>,
    known: impl Fn(usize) -> bool,
) -> Result<Vec<usize>> {
    let mut selected = None;
    for argument in ax_fs_ng::bootargs::tokens(command_line.unwrap_or(""))
        .into_iter()
        .take_while(|argument| argument != "--")
    {
        let Some(suffix) = argument.strip_prefix(key) else {
            continue;
        };
        if suffix.is_empty() {
            bail!("host command line parameter `{key}` requires a value");
        }
        let Some(value) = suffix.strip_prefix('=') else {
            continue;
        };
        if selected.is_some() {
            bail!("host command line parameter `{key}` appears more than once");
        }
        selected = Some(parse_ids(key, value, &known)?);
    }
    Ok(selected.unwrap_or_default())
}

fn parse_ids(key: &str, value: &str, known: impl Fn(usize) -> bool) -> Result<Vec<usize>> {
    if value.trim().is_empty() {
        bail!("host command line parameter `{key}` has an empty value");
    }
    let mut ids = Vec::new();
    for item in value.split(',') {
        let item = item.trim();
        if item.is_empty() {
            bail!("host command line parameter `{key}` contains an empty VM ID");
        }
        if !item.bytes().all(|byte| byte.is_ascii_digit()) {
            bail!("invalid VM ID `{item}` in `{key}`");
        }
        let id = item
            .parse::<usize>()
            .map_err(|_| anyhow::anyhow!("invalid VM ID `{item}` in `{key}`"))?;
        if !known(id) {
            bail!("VM[{id}] selected by `{key}` is not in the builtin catalog");
        }
        if ids.contains(&id) {
            bail!("VM[{id}] appears more than once in `{key}`");
        }
        ids.push(id);
    }
    Ok(ids)
}

#[cfg(any(test, axtest))]
mod tests;
