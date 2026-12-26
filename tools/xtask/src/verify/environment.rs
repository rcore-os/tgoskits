//! Tool discovery and source-state evidence for local Verus verification.

use std::{
    collections::BTreeMap,
    env,
    ffi::OsStr,
    fmt, fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, bail};
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::manifest::{VERUS_COMMIT, VERUS_TOOLCHAIN, VERUS_VERSION, Z3_VERSION};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SourceSnapshot {
    pub revision: String,
    pub dirty: bool,
    pub changes: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug)]
pub struct ToolDiscoveryError {
    pub category: &'static str,
    pub message: String,
}

impl fmt::Display for ToolDiscoveryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ToolDiscoveryError {}

fn tool_missing(message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(ToolDiscoveryError {
        category: "tool-missing",
        message: message.into(),
    })
}

fn tool_invalid(message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(ToolDiscoveryError {
        category: "invalid",
        message: message.into(),
    })
}

pub fn tool_error_category(error: &anyhow::Error) -> &'static str {
    error
        .downcast_ref::<ToolDiscoveryError>()
        .map(|error| error.category)
        .unwrap_or("invalid")
}

fn validate_verus_version(text: &str) -> anyhow::Result<()> {
    let mut version = None;
    let mut commit = None;
    for line in text.lines().map(str::trim) {
        if let Some(value) = line.strip_prefix("Version:") {
            version = Some(value.trim());
        } else if let Some(value) = line.strip_prefix("Commit:") {
            commit = Some(value.trim());
        }
    }
    if version != Some(VERUS_VERSION) {
        bail!("expected Verus {VERUS_VERSION}, got: {}", text.trim());
    }
    if let Some(commit) = commit
        && commit != VERUS_COMMIT
    {
        bail!("expected Verus commit {VERUS_COMMIT}, got: {}", text.trim());
    }
    Ok(())
}

fn validate_z3_version(text: &str) -> anyhow::Result<()> {
    let line = text.trim();
    let expected = format!("Z3 version {Z3_VERSION}");
    if line != expected && line != format!("{expected} - 64 bit") {
        bail!("expected {expected}, got: {line}");
    }
    Ok(())
}

fn validate_rustc_version(text: &str) -> anyhow::Result<()> {
    let line = text.trim();
    let observed = line
        .strip_prefix("rustc ")
        .and_then(|rest| rest.split_whitespace().next());
    if observed != Some(VERUS_TOOLCHAIN) {
        bail!("expected rustc {VERUS_TOOLCHAIN}, got: {line}");
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct ToolEnvironment {
    pub verus: PathBuf,
    pub z3: PathBuf,
    pub z3_version: String,
    pub verus_version: String,
    pub rustc_version: String,
}

fn git_output(root: &Path, args: &[&str]) -> anyhow::Result<Vec<u8>> {
    let output = Command::new("git")
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .current_dir(root)
        .output()
        .with_context(|| format!("failed to run `git {}`", args.join(" ")))?;
    if !output.status.success() {
        bail!(
            "`git {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.stdout)
}

fn is_hex_revision(revision: &str) -> bool {
    (revision.len() == 40 || revision.len() == 64)
        && revision.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn path_key(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn capture_path(root: &Path, relative: &str) -> anyhow::Result<serde_json::Value> {
    let path = root.join(relative);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(serde_json::json!({"deleted": true}));
        }
        Err(error) => return Err(error).with_context(|| format!("cannot inspect `{relative}`")),
    };
    if metadata.file_type().is_symlink() {
        let target =
            fs::read_link(&path).with_context(|| format!("cannot read symlink `{relative}`"))?;
        return Ok(serde_json::json!({"symlink": path_key(&target)}));
    }
    if metadata.is_dir() {
        if path.join(".git").exists() {
            let nested = source_snapshot(&path)
                .with_context(|| format!("cannot snapshot submodule `{relative}`"))?;
            return Ok(serde_json::json!({"submodule": nested}));
        }
        bail!("directory `{relative}` is not an initialized git submodule");
    }
    let bytes = fs::read(&path).with_context(|| format!("cannot read `{relative}`"))?;
    let digest = Sha256::digest(&bytes);
    let mut object = serde_json::Map::new();
    object.insert(
        "sha256".to_string(),
        serde_json::Value::String(format!("{digest:x}")),
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        object.insert(
            "mode".to_string(),
            serde_json::Value::from(metadata.permissions().mode()),
        );
    }
    Ok(serde_json::Value::Object(object))
}

fn check_index_flags(root: &Path) -> anyhow::Result<()> {
    let flags = git_output(root, &["ls-files", "-v", "-z"])?;
    for entry in flags
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
    {
        let tag = *entry.first().context("empty git index entry")?;
        if matches!(tag, b'S' | b's' | b'h') {
            bail!(
                "unsupported git index flag `{}` for `{}`",
                tag as char,
                String::from_utf8_lossy(entry.get(2..).unwrap_or_default()).trim()
            );
        }
    }
    let staged = git_output(root, &["ls-files", "--stage", "-z"])?;
    for entry in staged
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
    {
        let Some(tab) = entry.iter().position(|byte| *byte == b'\t') else {
            continue;
        };
        if !entry[..tab].starts_with(b"160000 ") {
            continue;
        }
        let relative = String::from_utf8_lossy(&entry[tab + 1..]).replace('\\', "/");
        let submodule = root.join(&relative);
        if submodule.is_dir() && submodule.join(".git").exists() {
            check_index_flags(&submodule)
                .with_context(|| format!("cannot audit submodule `{relative}`"))?;
        }
    }
    Ok(())
}

/// Captures the revision, tracked/untracked dirty state and content hashes.
pub fn source_snapshot(root: &Path) -> anyhow::Result<SourceSnapshot> {
    let root = root
        .canonicalize()
        .with_context(|| format!("cannot canonicalize source root {}", root.display()))?;
    let top = git_output(&root, &["rev-parse", "--show-toplevel"])?;
    let top = String::from_utf8(top)
        .context("git top-level path is not UTF-8")?
        .trim()
        .to_string();
    let top = Path::new(&top)
        .canonicalize()
        .context("cannot canonicalize git top-level path")?;
    if top != root {
        bail!(
            "verification source root {} is not the git workspace root {}",
            root.display(),
            top.display()
        );
    }
    let revision = String::from_utf8(git_output(&root, &["rev-parse", "HEAD"])?)
        .context("git revision is not UTF-8")?
        .trim()
        .to_string();
    if !is_hex_revision(&revision) {
        bail!("unexpected git revision `{revision}`");
    }

    check_index_flags(&root)?;

    let status = git_output(
        &root,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--no-renames",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
    )?;
    let mut changes = BTreeMap::new();
    for entry in status
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
    {
        if entry.len() < 4 || entry[2] != b' ' {
            bail!(
                "unexpected git status entry `{}`",
                String::from_utf8_lossy(entry)
            );
        }
        let path = String::from_utf8_lossy(&entry[3..]).replace('\\', "/");
        changes.insert(path.clone(), capture_path(&root, &path)?);
    }

    // Untracked Cargo configuration can change resolution without appearing as a source package.
    let untracked_cargo = git_output(
        &root,
        &[
            "ls-files",
            "--others",
            "-z",
            "--",
            ".cargo/config",
            ".cargo/config.toml",
            ".cargo/*.toml",
        ],
    )?;
    for entry in untracked_cargo
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
    {
        let path = String::from_utf8_lossy(entry).replace('\\', "/");
        if path == ".cargo/config" || path == ".cargo/config.toml" || path.ends_with(".toml") {
            changes
                .entry(path.clone())
                .or_insert(capture_path(&root, &path)?);
        }
    }

    Ok(SourceSnapshot {
        revision,
        dirty: !changes.is_empty(),
        changes,
    })
}

fn find_in_path(program: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    env::split_paths(&path)
        .map(|directory| directory.join(program))
        .find(|candidate| candidate.is_file())
        .and_then(|candidate| candidate.canonicalize().ok())
}

fn command_output(
    program: &Path,
    args: &[&str],
    envs: &[(&str, &OsStr)],
) -> anyhow::Result<String> {
    let mut command = Command::new(program);
    command.args(args);
    for (key, value) in envs {
        command.env(key, value);
    }
    let output = command
        .output()
        .with_context(|| format!("failed to run {}", program.display()))?;
    if !output.status.success() {
        bail!(
            "{} {} failed: {}",
            program.display(),
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub fn discover_tools(root: &Path) -> anyhow::Result<ToolEnvironment> {
    let cargo_verus = find_in_path("cargo-verus")
        .ok_or_else(|| tool_missing("cargo-verus was not found in PATH"))?;
    let verus = {
        let sibling = cargo_verus
            .parent()
            .map(|directory| directory.join("verus"));
        match sibling {
            Some(candidate) if candidate.is_file() => {
                candidate.canonicalize().map_err(|error| {
                    tool_invalid(format!("cannot canonicalize verus binary: {error:#}"))
                })?
            }
            _ => find_in_path("verus")
                .ok_or_else(|| tool_missing("verus was not found beside cargo-verus or in PATH"))?,
        }
    };
    let z3 = match env::var_os("VERUS_Z3_PATH") {
        Some(value) => {
            if value.is_empty() {
                return Err(tool_invalid("VERUS_Z3_PATH is empty"));
            }
            let path = PathBuf::from(value);
            if path.components().count() == 1 && !path.is_absolute() {
                find_in_path(&path.to_string_lossy())
                    .ok_or_else(|| tool_missing("VERUS_Z3_PATH was not found in PATH"))?
            } else {
                let resolved = if path.is_absolute() {
                    path
                } else {
                    root.join(path)
                };
                resolved.canonicalize().map_err(|error| {
                    tool_invalid(format!(
                        "cannot canonicalize VERUS_Z3_PATH {}: {error:#}",
                        resolved.display()
                    ))
                })?
            }
        }
        None => {
            let path = verus
                .parent()
                .map(|directory| directory.join("z3"))
                .ok_or_else(|| tool_invalid("verus binary has no parent directory"))?;
            path.canonicalize().map_err(|error| {
                tool_missing(format!(
                    "z3 was not found next to verus at {}; set VERUS_Z3_PATH: {error:#}",
                    path.display()
                ))
            })?
        }
    };
    let verus_version = command_output(&verus, &["--version"], &[])
        .map_err(|error| tool_invalid(format!("cannot read Verus version: {error:#}")))?;
    validate_verus_version(&verus_version).map_err(|error| tool_invalid(error.to_string()))?;
    let z3_version = command_output(&z3, &["--version"], &[])
        .map_err(|error| tool_invalid(format!("cannot read Z3 version: {error:#}")))?;
    validate_z3_version(&z3_version).map_err(|error| tool_invalid(error.to_string()))?;
    let rustc_version = command_output(
        Path::new("rustc"),
        &["--version"],
        &[("RUSTUP_TOOLCHAIN", OsStr::new(VERUS_TOOLCHAIN))],
    )
    .map_err(|error| tool_invalid(format!("cannot read rustc version: {error:#}")))?;
    validate_rustc_version(&rustc_version).map_err(|error| tool_invalid(error.to_string()))?;
    Ok(ToolEnvironment {
        verus,
        z3,
        z3_version: z3_version.trim().to_string(),
        verus_version: verus_version.trim().to_string(),
        rustc_version: rustc_version.trim().to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_versions_require_exact_pinned_tokens() {
        assert!(validate_verus_version(&format!("Verus\n  Version: {VERUS_VERSION}\n")).is_ok());
        assert!(validate_verus_version(&format!("Verus\n  Version: {VERUS_VERSION}0\n")).is_err());
        assert!(
            validate_verus_version(&format!(
                "Verus\n  Version: {VERUS_VERSION}\n  Commit: {VERUS_COMMIT}\n"
            ))
            .is_ok()
        );
        assert!(validate_z3_version(&format!("Z3 version {Z3_VERSION} - 64 bit")).is_ok());
        assert!(validate_z3_version("Z3 version 4.16.01 - 64 bit").is_err());
        assert!(validate_z3_version("Z3 version 4.16.0.1 - 64 bit").is_err());
        assert!(validate_rustc_version("rustc 1.100.1 (20ddd0171 2026-11-25)").is_ok());
        assert!(validate_rustc_version("rustc 1.100.10 (20ddd0171 2026-11-25)").is_err());
    }

    fn git(root: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .expect("git");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    fn init_repo(root: &Path) {
        std::fs::create_dir_all(root).unwrap();
        git(root, &["init", "-q"]);
        git(root, &["config", "user.name", "Verify Test"]);
        git(root, &["config", "user.email", "verify@example.invalid"]);
        git(root, &["config", "commit.gpgsign", "false"]);
    }

    fn commit_all(root: &Path, message: &str) {
        git(root, &["add", "."]);
        git(root, &["commit", "-q", "-m", message]);
    }

    #[test]
    fn revision_validation() {
        assert!(is_hex_revision("763f537505b45e488e0c09ab549c13052202edf2"));
        assert!(!is_hex_revision("HEAD"));
        assert!(!is_hex_revision("not-a-revision"));
    }

    #[test]
    fn snapshot_rejects_hidden_index_flags_and_ignored_cargo_config() {
        let temp = tempfile::tempdir().unwrap();
        init_repo(temp.path());
        std::fs::write(temp.path().join(".gitignore"), ".cargo/\n").unwrap();
        std::fs::write(temp.path().join("tracked.rs"), "pub fn value() {}\n").unwrap();
        commit_all(temp.path(), "initial");
        git(
            temp.path(),
            &["update-index", "--assume-unchanged", "tracked.rs"],
        );
        let error = source_snapshot(temp.path()).unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("unsupported git index flag"), "{error}");

        git(
            temp.path(),
            &["update-index", "--no-assume-unchanged", "tracked.rs"],
        );
        std::fs::create_dir_all(temp.path().join(".cargo")).unwrap();
        std::fs::write(
            temp.path().join(".cargo/config.toml"),
            "[net]\noffline = true\n",
        )
        .unwrap();
        let snapshot = source_snapshot(temp.path()).unwrap();
        assert!(
            snapshot.changes.contains_key(".cargo/config.toml"),
            "{:?}",
            snapshot.changes
        );
    }

    #[test]
    fn snapshot_supports_linked_worktrees() {
        let temp = tempfile::tempdir().unwrap();
        let main = temp.path().join("main");
        init_repo(&main);
        std::fs::write(main.join("file.rs"), "pub fn value() {}\n").unwrap();
        commit_all(&main, "initial");
        let linked = temp.path().join("linked");
        git(
            &main,
            &["worktree", "add", "-q", linked.to_str().unwrap(), "HEAD"],
        );
        let snapshot = source_snapshot(&linked).expect("linked worktree snapshot");
        assert!(!snapshot.dirty);
    }

    #[test]
    fn snapshot_rejects_special_flags_inside_initialized_submodule() {
        let temp = tempfile::tempdir().unwrap();
        let sub = temp.path().join("sub");
        init_repo(&sub);
        std::fs::write(sub.join("nested.rs"), "pub fn nested() {}\n").unwrap();
        commit_all(&sub, "sub initial");

        let parent = temp.path().join("parent");
        init_repo(&parent);
        std::fs::write(parent.join("root.rs"), "pub fn root() {}\n").unwrap();
        commit_all(&parent, "parent initial");
        git(
            &parent,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                sub.to_str().unwrap(),
                "sub",
            ],
        );
        commit_all(&parent, "add submodule");
        git(
            &parent.join("sub"),
            &["update-index", "--skip-worktree", "nested.rs"],
        );
        let error = source_snapshot(&parent).unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("unsupported git index flag"), "{error}");
    }
}
