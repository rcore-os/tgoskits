use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

#[derive(Clone, Debug, Serialize)]
pub(crate) struct AppEntry {
    pub id: String,
    pub env: String,
    pub target: String,
    pub variant: Option<String>,
    pub automatic: bool,
    pub requires: Vec<String>,
    pub build: Option<PathBuf>,
    pub run: PathBuf,
    pub inputs: Vec<PathBuf>,
    pub prepare: Vec<Preparation>,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Preparation {
    pub kind: String,
    pub environment: String,
    pub source: Option<PathBuf>,
    pub output: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct AppPolicy {
    pub automatic: Option<bool>,
    pub requires: Vec<String>,
    pub inputs: Vec<String>,
}

impl AppEntry {
    pub(super) fn apply_policy(
        &mut self,
        root: &Path,
        scope: &Path,
        default: bool,
    ) -> anyhow::Result<()> {
        self.automatic = default;
        for directory in self
            .run
            .parent()
            .context("application run config has no parent")?
            .ancestors()
            .take_while(|directory| directory.starts_with(scope))
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
        {
            let path = directory.join("app.toml");
            if !path.try_exists()? {
                continue;
            }
            let path = checked_path(root, &path)?;
            let policy: AppPolicy = read_toml(&path)?;
            self.inputs.push(path);
            if let Some(automatic) = policy.automatic {
                self.automatic = automatic && default;
            }
            self.requires.extend(policy.requires);
            for input in policy.inputs {
                let input = directory.join(input);
                self.inputs.push(checked_path(root, &input)?);
            }
        }
        Ok(())
    }

    pub(super) fn display_paths(&self, root: &Path, external: Option<&Path>) -> Self {
        let mut display = self.clone();
        let relative = |path: &Path| {
            if let Ok(path) = path.strip_prefix(root) {
                path.to_path_buf()
            } else if let Some(path) = external.and_then(|root| path.strip_prefix(root).ok()) {
                Path::new("@app-root").join(path)
            } else {
                PathBuf::from("<outside app roots>")
            }
        };
        display.run = relative(&display.run);
        display.build = display.build.as_deref().map(relative);
        display.inputs = display.inputs.iter().map(|path| relative(path)).collect();
        for step in &mut display.prepare {
            step.source = step.source.as_deref().map(relative);
        }
        display
    }
}

pub(super) fn validate_entries<'a>(
    root: &Path,
    external: Option<&Path>,
    entries: impl IntoIterator<Item = &'a AppEntry>,
) -> anyhow::Result<()> {
    let mut seen = BTreeSet::new();
    for entry in entries {
        validate_id(&entry.id)?;
        ensure!(
            matches!(entry.env.as_str(), "qemu" | "board"),
            "invalid app environment `{}`",
            entry.env
        );
        validate_component(&entry.target)?;
        if let Some(variant) = &entry.variant {
            validate_component(variant)?;
        }
        ensure!(
            seen.insert((&entry.env, &entry.target, &entry.id, &entry.variant)),
            "duplicate {} application `{}` on `{}` (variant {:?})",
            entry.env,
            entry.id,
            entry.target,
            entry.variant
        );

        for path in std::iter::once(&entry.run)
            .chain(entry.build.iter())
            .chain(entry.inputs.iter())
            .chain(entry.prepare.iter().filter_map(|step| step.source.as_ref()))
        {
            ensure!(path.is_absolute(), "relative app input: {}", path.display());
            let canonical = path
                .canonicalize()
                .with_context(|| format!("missing application input {}", path.display()))?;
            ensure!(
                canonical.starts_with(root)
                    || external.is_some_and(|root| canonical.starts_with(root)),
                "application input escapes its roots: {}",
                path.display()
            );
        }
        ensure!(
            entry.run.is_file(),
            "missing run configuration {}",
            entry.run.display()
        );
        if let Some(build) = &entry.build {
            ensure!(
                build.is_file(),
                "missing build configuration {}",
                build.display()
            );
        }
        for requirement in &entry.requires {
            validate_capability(requirement)?;
        }
    }
    Ok(())
}

pub(super) fn validate_id(id: &str) -> anyhow::Result<()> {
    id.split('/').try_for_each(validate_component)
}

pub(super) fn validate_capability(capability: &str) -> anyhow::Result<()> {
    capability.split(':').try_for_each(validate_component)
}

pub(super) fn validate_component(component: &str) -> anyhow::Result<()> {
    ensure!(
        !matches!(component, "" | "." | "..")
            && component
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric()
                    || matches!(byte, b'_' | b'-' | b'.' | b'+')),
        "invalid application identifier component `{component}`"
    );
    Ok(())
}

pub(super) fn checked_path(root: &Path, path: &Path) -> anyhow::Result<PathBuf> {
    let canonical = path
        .canonicalize()
        .with_context(|| format!("resolve app input {}", path.display()))?;
    ensure!(
        canonical.starts_with(root),
        "application input escapes {}: {}",
        root.display(),
        path.display()
    );
    Ok(canonical)
}

pub(super) fn read_toml<T: DeserializeOwned>(path: &Path) -> anyhow::Result<T> {
    let contents = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    toml::from_str(&contents).with_context(|| format!("parse {}", path.display()))
}

pub(super) fn has_verdict(runtime: &toml::Table) -> bool {
    let nonempty = |value: Option<&toml::Value>| {
        value
            .and_then(toml::Value::as_array)
            .is_some_and(|patterns| !patterns.is_empty())
    };
    runtime.contains_key("host_http_probe")
        || nonempty(runtime.get("success_regex"))
        || runtime
            .get("shell_check_steps")
            .and_then(toml::Value::as_array)
            .is_some_and(|steps| steps.iter().any(|step| nonempty(step.get("success_regex"))))
}
