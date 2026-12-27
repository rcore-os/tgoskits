//! Normalize local image sources once, keeping old flags as aliases.
use std::{path::PathBuf, str::FromStr};

use clap::Args;

#[derive(Clone, Debug)]
pub(super) enum Input {
    Iso(PathBuf),
    Raw(PathBuf),
    Initramfs(PathBuf),
}

impl FromStr for Input {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.split_once(':') {
            Some((kind, path)) if !path.is_empty() => match kind {
                "iso" => Ok(Self::Iso(path.into())),
                "raw" => Ok(Self::Raw(path.into())),
                "initramfs" => Ok(Self::Initramfs(path.into())),
                _ => Err(format!(
                    "unsupported input kind {kind}, use iso, raw or initramfs"
                )),
            },
            _ => Err("expected KIND:PATH with a non-empty path".into()),
        }
    }
}

#[derive(Args)]
#[group(id = "local_input", multiple = false)]
pub(super) struct InputArgs {
    /// Local source: iso:PATH, raw:PATH or (for StarryOS) initramfs:PATH.
    #[arg(long, value_name = "KIND:PATH")]
    input: Option<Input>,
    #[arg(long, hide = true)]
    live_iso: Option<PathBuf>,
    #[arg(long = "source", hide = true)]
    raw: Option<PathBuf>,
    #[arg(long, hide = true)]
    initramfs: Option<PathBuf>,
}

impl InputArgs {
    pub fn resolve(self) -> Option<Input> {
        self.input
            .or_else(|| self.live_iso.map(Input::Iso))
            .or_else(|| self.raw.map(Input::Raw))
            .or_else(|| self.initramfs.map(Input::Initramfs))
    }
}
