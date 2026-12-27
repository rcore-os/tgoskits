//! UEFI Live image recipes. All mutable inputs are staged privately.
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand, ValueEnum};

use super::{
    ConfigOverrides, ImageConfig, ImageSpecRef, Storage, copy_root, file_sha256,
    input::{Input, InputArgs},
    publish,
    recipe::{Boot, LiveTarget, Recipes},
    staging_dir, storage, ubuntu,
};
use crate::{
    axloader,
    context::{AppContext, SnapshotPersistence, StarryCliArgs},
    starry::Starry,
    support::process::ProcessExt,
};

#[derive(Subcommand)]
pub enum StarryCommand {
    /// List implemented image recipes without contacting the registry.
    Ls,
    /// Build a UEFI Live ISO without an external root disk.
    Build(IsoArgs),
}

#[derive(Clone, Copy, ValueEnum)]
pub(super) enum Rootfs {
    Busybox,
    Ubuntu,
}

#[derive(Clone, Copy, ValueEnum)]
enum Format {
    Iso,
}

#[derive(Args)]
pub struct IsoArgs {
    #[arg(long, default_value = "x86_64")]
    arch: String,
    #[arg(long, value_enum, default_value = "iso")]
    format: Format,
    /// User space for the Live ISO. Without --input, Ubuntu reuses the cached
    /// memory root or prepares it from the official ISO.
    #[arg(long, value_enum)]
    rootfs: Rootfs,
    #[command(flatten)]
    source: InputArgs,
    /// BusyBox registry version or Ubuntu release series (e.g. 26.04).
    #[arg(long, conflicts_with = "local_input")]
    version: Option<String>,
    /// New ISO file. Existing files are never replaced.
    #[arg(short, long)]
    output: Option<PathBuf>,
}

pub(super) async fn starry(
    app: AppContext,
    overrides: &ConfigOverrides,
    command: StarryCommand,
) -> Result<()> {
    let recipes = Recipes::load(&app)?;
    let StarryCommand::Build(args) = command else {
        println!("ARCH         FORMAT ROOTFS       BOOT");
        for (arch, target) in &recipes.targets {
            let boot = match target.boot {
                Boot::DirectEfi => "direct-efi",
                Boot::Axloader => "axloader",
            };
            println!("{arch:<12} iso    busybox      {boot}");
            if recipes.ubuntu.supports(arch) {
                println!("{arch:<12} iso    ubuntu       {boot}");
            }
        }
        return Ok(());
    };
    let arch = &args.arch;
    let target = recipes.target(arch)?;
    let name = match args.rootfs {
        Rootfs::Busybox => "busybox",
        Rootfs::Ubuntu => {
            recipes.ubuntu.media_digest(arch)?;
            recipes.ubuntu.check_version(args.version.as_deref())?;
            "ubuntu-live"
        }
    };
    let output = args.output.unwrap_or_else(|| {
        app.target_dir().join(format!(
            "axbuild/starry/iso/{arch}/{name}/starry-{name}-{arch}.iso"
        ))
    });
    let work = staging_dir(&output)?;
    let root = work.path().join("initramfs.cpio");
    match (args.rootfs, args.source.resolve()) {
        (Rootfs::Ubuntu, None) => ubuntu::prepared_root(&app, &recipes, arch, &output, &root)?,
        (Rootfs::Busybox, None) => {
            busybox(&app, overrides, target, args.version.as_deref(), &root).await?;
            super::initramfs::check(&root, args.rootfs, target.elf_machine)?;
        }
        (rootfs, Some(input)) => {
            match (rootfs, input) {
                (_, Input::Initramfs(path)) => copy_root(&path, &root)?,
                (Rootfs::Busybox, _) => anyhow::bail!("busybox only accepts initramfs:PATH"),
                (Rootfs::Ubuntu, Input::Iso(path)) => {
                    ubuntu::extract_live(&app, arch, Some(&path), &root)?
                }
                (Rootfs::Ubuntu, Input::Raw(path)) => {
                    ubuntu::export_disk(&app, arch, Some(&path), &root)?
                }
            }
            super::initramfs::check(&root, rootfs, target.elf_machine)?;
        }
    }
    let helper = app.workspace_root().join("os/StarryOS/scripts/live_iso.py");
    build_efi(app, arch, target, work.path()).await?;
    Command::new("python3")
        .arg(helper)
        .arg(name)
        .arg(arch)
        .arg(work.path())
        .arg(&target.efi)
        .arg(target.pe_machine.to_string())
        .exec()?;
    publish(&work.path().join("disc.iso"), &output)
}

async fn busybox(
    app: &AppContext,
    overrides: &ConfigOverrides,
    target: &LiveTarget,
    version: Option<&str>,
    dest: &Path,
) -> Result<()> {
    let spec = ImageSpecRef {
        name: &target.busybox,
        version,
    };
    let mut config = ImageConfig::read_config(app.workspace_root(), app.target_dir())?;
    overrides.apply_on(app.workspace_root(), &mut config);
    let storage = Storage::new_from_config(&config).await?;
    let entry = storage.resolve_image(spec)?;
    let archive = storage.pull_image(spec, false).await?;
    let work = tempfile::tempdir_in(dest.parent().context("missing staging directory")?)?;
    let private = work.path().join("download");
    fs::copy(archive, &private)?;
    ensure!(
        file_sha256(&private)? == entry.sha256,
        "archive checksum mismatch"
    );
    println!("using {}:{}", entry.name, entry.version);
    let extracted = work.path().join("extracted");
    fs::create_dir(&extracted)?;
    storage::unpack_archive(&private, &mut fs::File::open(&private)?, &extracted)?;
    copy_root(&extracted.join(spec.name), dest)
}

async fn build_efi(app: AppContext, arch: &str, target: &LiveTarget, work: &Path) -> Result<()> {
    let config = app.workspace_root().join(&target.kernel);
    let mut starry = Starry { app };
    let args = StarryCliArgs {
        config: Some(config),
        ..Default::default()
    };
    let request = starry.prepare_request(args, None, None, SnapshotPersistence::Discard)?;
    ensure!(
        request.arch == arch,
        "kernel configuration targets {}, expected {arch}",
        request.arch
    );
    let elf = starry.build_kernel(request).await?;
    let dest = work.join("kernel.efi");
    match target.boot {
        Boot::DirectEfi => Command::new("rust-objcopy")
            .args(["--strip-all", "-O", "binary"])
            .arg(elf)
            .arg(dest)
            .exec(),
        Boot::Axloader => {
            // The ESP loader resolves efi_pe_entry from the kernel symbol table.
            let kernel = work.join("kernel.elf");
            Command::new("rust-objcopy")
                .arg("--strip-debug")
                .arg(elf)
                .arg(&kernel)
                .exec()?;
            ensure_efi_entry(&kernel)?;
            let loader = axloader::run_loader_build(
                starry.app.workspace_root(),
                starry.app.target_dir(),
                &format!("{arch}-unknown-uefi"),
                true,
                false,
            )?;
            fs::copy(loader, dest)?;
            Ok(())
        }
    }
}

fn ensure_efi_entry(kernel: &Path) -> Result<()> {
    use object::{Object, ObjectSymbol};

    let bytes = fs::read(kernel)?;
    let elf = object::File::parse(bytes.as_slice())?;
    ensure!(
        elf.symbol_by_name("efi_pe_entry")
            .is_some_and(|symbol| symbol.is_definition()),
        "missing axloader entry efi_pe_entry in {}",
        kernel.display()
    );
    Ok(())
}
