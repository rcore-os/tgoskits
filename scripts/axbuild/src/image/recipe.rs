//! Runtime image recipes belong to the consuming workspace, not the axbuild package.
use std::{collections::BTreeMap, fs, path::PathBuf};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use crate::context::{AppContext, starry_target_for_arch_checked};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Recipes {
    pub targets: BTreeMap<String, LiveTarget>,
    pub ubuntu: Ubuntu,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LiveTarget {
    pub boot: Boot,
    pub kernel: PathBuf,
    pub efi: String,
    pub pe_machine: u16,
    pub elf_machine: u16,
    pub busybox: String,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Boot {
    DirectEfi,
    Axloader,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Ubuntu {
    pub variant: String,
    pub version: String,
    pub installer_arch: String,
    media: BTreeMap<String, Media>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Media {
    url: String,
    sha256: String,
}

impl Recipes {
    pub fn load(app: &AppContext) -> Result<Self> {
        let path = app.workspace_root().join("scripts/images/recipes.toml");
        let contents =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let recipes: Self =
            toml::from_str(&contents).with_context(|| format!("parsing {}", path.display()))?;
        ensure!(
            !recipes.targets.is_empty(),
            "no Live targets in {}",
            path.display()
        );
        for (arch, target) in &recipes.targets {
            starry_target_for_arch_checked(arch)?;
            ensure!(
                target.efi.starts_with("BOOT")
                    && target.efi.ends_with(".EFI")
                    && target
                        .efi
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || c == b'.'),
                "invalid EFI filename for {arch}"
            );
            ensure!(
                !target.busybox.is_empty()
                    && !target.busybox.contains(['/', '\\'])
                    && target.busybox != "..",
                "invalid BusyBox member for {arch}"
            );
        }
        for value in [&recipes.ubuntu.version, &recipes.ubuntu.variant] {
            ensure!(
                !value.is_empty()
                    && value != "."
                    && value != ".."
                    && value
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b)),
                "invalid Ubuntu recipe component: {value}"
            );
        }
        for (arch, media) in &recipes.ubuntu.media {
            ensure!(
                recipes.targets.contains_key(arch),
                "unknown Ubuntu architecture {arch}"
            );
            ensure!(
                media.url.starts_with("https://")
                    && media.url.ends_with(".iso")
                    && media.sha256.len() == 64
                    && media.sha256.bytes().all(|c| c.is_ascii_hexdigit()),
                "invalid Ubuntu media for {arch}"
            );
        }
        recipes
            .ubuntu
            .media_digest(&recipes.ubuntu.installer_arch)?;
        Ok(recipes)
    }

    pub fn target(&self, arch: &str) -> Result<&LiveTarget> {
        self.targets
            .get(arch)
            .with_context(|| format!("unsupported Live architecture {arch}, see images starry ls"))
    }
}

impl Ubuntu {
    pub fn check_version(&self, requested: Option<&str>) -> Result<()> {
        if let Some(version) = requested {
            ensure!(
                version == self.version,
                "unsupported Ubuntu version {version}, expected {}",
                self.version
            );
        }
        Ok(())
    }

    pub fn supports(&self, arch: &str) -> bool {
        self.media.contains_key(arch)
    }

    pub fn media_digest(&self, arch: &str) -> Result<&str> {
        self.media
            .get(arch)
            .map(|media| media.sha256.as_str())
            .with_context(|| format!("no Ubuntu Desktop recipe for {arch}"))
    }
}
