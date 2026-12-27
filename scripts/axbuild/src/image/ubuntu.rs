//! Ubuntu Desktop memory roots shared by standalone export and ISO assembly.
use std::{
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, bail, ensure};
use clap::Args;

use super::{
    input::{Input, InputArgs},
    publish,
    recipe::Recipes,
    staging_dir, to_absolute_path,
};
use crate::{context::AppContext, support::process::ProcessExt};

#[derive(Args)]
pub struct RootfsArgs {
    #[arg(long)]
    arch: String,
    #[arg(long, value_parser = ["ubuntu"])]
    distro: String,
    /// Check the selected desktop variant against the workspace recipe.
    #[arg(long)]
    variant: Option<String>,
    /// Ubuntu release series from the workspace recipe.
    #[arg(long)]
    version: Option<String>,
    /// Use the configured KVM demo disk instead of extracting the official ISO.
    #[arg(long, conflicts_with = "local_input")]
    installer: bool,
    #[command(flatten)]
    source: InputArgs,
    #[arg(long, hide = true, conflicts_with_all = ["local_input", "installer"])]
    rootfs: Option<PathBuf>,
    /// New zstd-compressed newc file.
    #[arg(short, long)]
    output: Option<PathBuf>,
}

pub(super) fn rootfs(app: &AppContext, args: RootfsArgs) -> Result<()> {
    let recipes = Recipes::load(app)?;
    let ubuntu = &recipes.ubuntu;
    let cache = live_cache(app, &recipes, &args.arch)?;
    if let Some(variant) = args.variant {
        ensure!(
            variant == ubuntu.variant,
            "unsupported Ubuntu variant {variant}, expected {}",
            ubuntu.variant
        );
    }
    ubuntu.check_version(args.version.as_deref())?;
    let input = args
        .source
        .resolve()
        .or_else(|| args.rootfs.map(Input::Raw));
    let output = args.output.unwrap_or_else(|| {
        if args.installer {
            cache.with_file_name("installer.cpio.zst")
        } else if matches!(input, Some(Input::Raw(_))) {
            cache.with_file_name("raw.cpio.zst")
        } else {
            cache.clone()
        }
    });
    let work = staging_dir(&output)?;
    if args.installer || matches!(input, Some(Input::Raw(_))) {
        reject_cache_output(&output, &cache)?;
    }
    let staged = work.path().join("initramfs.cpio");
    match input {
        Some(Input::Initramfs(_)) => bail!("rootfs build accepts iso:PATH or raw:PATH"),
        Some(Input::Raw(path)) => export_disk(app, &args.arch, Some(&path), &staged)?,
        Some(Input::Iso(path)) => extract_live(app, &args.arch, Some(&path), &staged)?,
        None if args.installer => {
            ensure!(
                args.arch == ubuntu.installer_arch,
                "--installer requires {}",
                ubuntu.installer_arch
            );
            prepare(app)
                .arg("ensure")
                .exec()
                .context("preparing Ubuntu Desktop disk")?;
            export_disk(app, &args.arch, None, &staged)?;
        }
        None => extract_live(app, &args.arch, None, &staged)?,
    }
    validate(&recipes, &args.arch, &staged)?;
    publish(&staged, &output)
}

fn live_cache(app: &AppContext, recipes: &Recipes, arch: &str) -> Result<PathBuf> {
    let ubuntu = &recipes.ubuntu;
    let digest = ubuntu.media_digest(arch)?;
    let exporter = crate::support::download::file_sha256(
        &app.workspace_root()
            .join("scripts/images/ubuntu/export_live.py"),
    )?;
    Ok(app
        .target_dir()
        .join("axbuild/rootfs/ubuntu")
        .join(&ubuntu.version)
        .join(&ubuntu.variant)
        .join(arch)
        .join(format!("live-{digest}-{exporter}.cpio.zst")))
}

fn reject_cache_output(output: &Path, cache: &Path) -> Result<()> {
    if output.file_name() == cache.file_name() {
        let output = to_absolute_path(output)?;
        let dir = output.parent().context("missing output directory")?;
        let cache_dir = cache.parent().context("missing cache directory")?;
        ensure!(
            !cache_dir.try_exists()? || dir.canonicalize()? != cache_dir.canonicalize()?,
            "output conflicts with the official Ubuntu memory root: {}",
            cache.display()
        );
    }
    Ok(())
}

fn validate(recipes: &Recipes, arch: &str, path: &Path) -> Result<()> {
    super::initramfs::check(
        path,
        super::live::Rootfs::Ubuntu,
        recipes.target(arch)?.elf_machine,
    )
}

pub(super) fn prepared_root(
    app: &AppContext,
    recipes: &Recipes,
    arch: &str,
    iso_output: &Path,
    dest: &Path,
) -> Result<()> {
    let path = live_cache(app, recipes, arch)?;
    if path.try_exists()? {
        super::copy_root(&path, dest)?;
        return validate(recipes, arch, dest);
    }
    reject_cache_output(iso_output, &path)?;
    let work = staging_dir(&path)?;
    println!("Preparing Ubuntu {arch} memory root from the official Live ISO");
    let staged = work.path().join("initramfs.cpio");
    extract_live(app, arch, None, &staged)?;
    validate(recipes, arch, &staged)?;
    publish(&staged, &path)?;
    super::copy_root(&staged, dest)
}

fn prepare(app: &AppContext) -> Command {
    let mut command = Command::new("bash");
    command.arg(
        app.workspace_root()
            .join("scripts/images/ubuntu/prepare.sh"),
    );
    command
}

pub(super) fn extract_live(
    app: &AppContext,
    arch: &str,
    iso: Option<&Path>,
    dest: &Path,
) -> Result<()> {
    let mut command = prepare(app);
    if let Some(path) = iso {
        ensure!(path.is_file(), "missing Ubuntu ISO: {}", path.display());
        command.env("UBUNTU_DESKTOP_ISO", to_absolute_path(path)?);
    }
    command
        .args(["live", arch])
        .arg(dest)
        .exec()
        .context("extracting Ubuntu Desktop from the official ISO")
}

pub(super) fn export_disk(
    app: &AppContext,
    arch: &str,
    source: Option<&Path>,
    dest: &Path,
) -> Result<()> {
    Command::new("python3")
        .env_remove("UBUNTU_DESKTOP_PASSWORD")
        .arg("-B")
        .arg(
            app.workspace_root()
                .join("scripts/images/ubuntu/export_live.py"),
        )
        .arg(arch)
        .arg(dest)
        .args(source)
        .exec()
        .context("exporting Ubuntu memory root")
}
