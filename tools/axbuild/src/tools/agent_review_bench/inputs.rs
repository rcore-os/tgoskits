//! Resolve inputs once, before invoking any reviewer. Only committed reference
//! sources and their logical names are made visible inside a review repository.
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, ensure};
use serde::Serialize;
use tempfile::TempDir;

use super::sandbox::extract_snapshot;

const SOURCE: &str = "AGENT_REVIEW_REF_";
const REVISION: &str = "AGENT_REVIEW_REV_";

#[derive(Debug, serde::Deserialize, Serialize, PartialEq)]
pub(super) struct Versions {
    pub skills_commit: Option<String>,
    pub references: BTreeMap<String, String>,
}

impl Versions {
    // The full manifest stays attached to the new review. Compare the remaining
    // set exactly with each source run, so an existing version cannot be replaced.
    pub fn original_references(
        &self,
        additions: &[String],
    ) -> anyhow::Result<BTreeMap<String, String>> {
        let mut original = self.references.clone();
        for name in additions {
            ensure!(
                original.remove(&name.to_ascii_lowercase()).is_some(),
                "missing additional reference or duplicate name: {name}"
            );
        }
        Ok(original)
    }
}

pub(super) struct Inputs {
    root: TempDir,
    pub skills: PathBuf,
    pub versions: Versions,
}

impl Inputs {
    pub fn prepare(workspace: &Path, skills_rev: Option<&str>) -> anyhow::Result<Self> {
        Self::from_vars(workspace, skills_rev, std::env::vars_os())
    }

    pub(super) fn from_vars(
        workspace: &Path,
        skills_rev: Option<&str>,
        vars: impl Iterator<Item = (OsString, OsString)>,
    ) -> anyhow::Result<Self> {
        let root = tempfile::tempdir()?;
        let mut sources = BTreeMap::new();
        let mut revisions = BTreeMap::new();
        for (key, value) in vars {
            let Some(key) = key.to_str() else { continue };
            if let Some(name) = key.strip_prefix(SOURCE) {
                ensure!(!value.is_empty(), "{key} is empty");
                sources.insert(name.to_string(), PathBuf::from(value));
            } else if let Some(name) = key.strip_prefix(REVISION) {
                revisions.insert(
                    name.to_string(),
                    value
                        .into_string()
                        .map_err(|_| anyhow::anyhow!("{key} must be UTF-8"))?,
                );
            }
        }
        let mut references = BTreeMap::new();
        for (name, repo) in sources {
            ensure!(
                !name.is_empty()
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'),
                "invalid reference name {name:?}, use uppercase ASCII letters, digits and \
                 underscores"
            );
            let revision = revisions.remove(&name).unwrap_or_else(|| "HEAD".into());
            let commit = resolve_commit(&repo, &revision)
                .with_context(|| format!("invalid reference {name}"))?;
            let alias = name.to_ascii_lowercase();
            let destination = root.path().join("refs").join(&alias);
            fs::create_dir_all(&destination)?;
            extract_snapshot(&repo, &commit, &destination, &["."])?;
            isolate_source(&destination)?;
            references.insert(alias, commit);
        }
        ensure!(
            revisions.is_empty(),
            "revision without reference directory: {:?}",
            revisions.keys()
        );
        let skills_commit = skills_rev
            .map(|rev| resolve_commit(workspace, rev))
            .transpose()?;
        let skills = if let Some(commit) = &skills_commit {
            let destination = root.path().join("instructions");
            fs::create_dir(&destination)?;
            extract_snapshot(
                workspace,
                commit,
                &destination,
                &["AGENTS.md", "CLAUDE.md", ".agents/skills"],
            )?;
            destination
        } else {
            workspace.to_owned()
        };
        Ok(Self {
            root,
            skills,
            versions: Versions {
                skills_commit,
                references,
            },
        })
    }

    // Reviewers run sequentially. Move the directory, not the contents, between
    // private temporary roots. On error the owning TempDir removes it.
    pub fn attach(&self, repo: &Path) -> anyhow::Result<()> {
        if self.versions.references.is_empty() {
            return Ok(());
        }
        let context = repo.join(".agent-review-context");
        fs::write(
            repo.join(".git/info/exclude"),
            "/.agent-review-context/refs/\n/.agent-review-context/references.json\n",
        )?;
        fs::write(
            context.join("references.json"),
            serde_json::to_vec_pretty(&self.versions.references)?,
        )?;
        fs::rename(self.root.path().join("refs"), context.join("refs"))?;
        Ok(())
    }

    pub fn detach(&self, repo: &Path) -> anyhow::Result<()> {
        if !self.versions.references.is_empty() {
            fs::rename(
                repo.join(".agent-review-context/refs"),
                self.root.path().join("refs"),
            )?;
        }
        Ok(())
    }
}

fn resolve_commit(repo: &Path, revision: &str) -> anyhow::Result<String> {
    let git = |args: &[&str]| -> anyhow::Result<String> {
        let output = Command::new("git")
            .current_dir(repo)
            .args(args)
            .output()
            .with_context(|| format!("cannot open {}", repo.display()))?;
        ensure!(
            output.status.success(),
            "git in {}: {}",
            repo.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    };
    ensure!(
        git(&["rev-parse", "--show-prefix"])?.is_empty(),
        "expected repository root: {}",
        repo.display()
    );
    ensure!(!revision.is_empty(), "empty revision");
    git(&[
        "rev-parse",
        "--verify",
        "--end-of-options",
        &format!("{revision}^{{commit}}"),
    ])
}

fn isolate_source(root: &Path) -> anyhow::Result<()> {
    let mut entries = walkdir::WalkDir::new(root).min_depth(1).into_iter();
    while let Some(entry) = entries.next() {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type();
        if matches!(
            entry.file_name().to_str(),
            Some(".agents" | ".claude" | ".codex" | "AGENTS.md" | "CLAUDE.md" | ".git")
        ) {
            if kind.is_dir() {
                entries.skip_current_dir();
                fs::remove_dir_all(path)?;
            } else {
                fs::remove_file(path)?;
            }
        } else if kind.is_symlink() {
            // Only relative links resolving within the archived tree survive.
            if fs::read_link(path)?.is_absolute()
                || !path.canonicalize().is_ok_and(|p| p.starts_with(root))
            {
                fs::remove_file(path)?;
            }
        } else if kind.is_file() {
            #[cfg(unix)]
            {
                let mut permissions = fs::metadata(path)?.permissions();
                permissions.set_readonly(true);
                fs::set_permissions(path, permissions)?;
            }
        }
    }
    Ok(())
}

pub(super) fn hide_paths(command: &mut tokio::process::Command) {
    for (name, _) in std::env::vars_os() {
        if name
            .to_str()
            .is_some_and(|s| s.starts_with(SOURCE) || s.starts_with(REVISION))
        {
            command.env_remove(name);
        }
    }
}
