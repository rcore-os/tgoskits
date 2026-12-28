use std::{
    fs,
    io::{Read, Seek, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, anyhow, bail};
use flate2::read::GzDecoder;
use indicatif::ProgressBar;
use tar::Archive;
use xz2::read::XzDecoder;

use super::{
    config::ImageConfig,
    registry::{ImageEntry, ImageRegistry},
    spec::ImageSpecRef,
};
use crate::support::download::{
    PathLock, acquire_path_lock, download_file_verified_sha256, http_client,
};

pub const REGISTRY_FILENAME: &str = "images.toml";

#[derive(Debug)]
pub struct Storage {
    download_dir: PathBuf,
    extract_dir: PathBuf,
    prebuilt: Option<PathBuf>,
    pub image_registry: ImageRegistry,
}

/// Explicit opt-in. A missing directory must never enable network fallback.
pub(crate) fn prebuilt_assets() -> anyhow::Result<Option<PathBuf>> {
    let Some(value) = std::env::var_os("TGOS_PREBUILT_ASSETS_DIR") else {
        return Ok(None);
    };
    let path = PathBuf::from(value);
    anyhow::ensure!(
        path.is_absolute() && path.is_dir(),
        "invalid TGOS_PREBUILT_ASSETS_DIR: {}",
        path.display()
    );
    Ok(Some(path))
}

/// The archive cache and the extraction directory can outlive each other.
/// Record the source digest on the destination's stable lock, never in a guest
/// image. An interrupted replacement must not make the old output reusable.
struct Extraction {
    lock: PathLock,
    source: String,
    reusable: bool,
}

impl Extraction {
    const PREBUILT: &str = "prebuilt";

    fn begin(mut lock: PathLock, target: &Path, source: &str) -> anyhow::Result<Self> {
        let mut previous = Vec::new();
        if target.try_exists()? {
            (&mut lock.file).take(65).read_to_end(&mut previous)?;
            // The shared archive may have been refreshed by another workspace.
            // It cannot prove which version produced an unmarked local image.
            if previous != b"pending"
                && previous != Self::PREBUILT.as_bytes()
                && !(previous.len() == 64 && previous.iter().all(u8::is_ascii_hexdigit))
            {
                bail!(
                    "unknown image source for {}; move the existing output aside before pulling \
                     again",
                    target.display()
                );
            }
        }
        Ok(Self {
            lock,
            source: source.to_owned(),
            reusable: source != Self::PREBUILT && previous == source.as_bytes(),
        })
    }

    fn record(lock: &mut PathLock, state: &str) -> std::io::Result<()> {
        lock.file.rewind()?;
        lock.file.write_all(state.as_bytes())?;
        lock.file.set_len(state.len() as u64)
    }

    fn publish(mut self, replace: impl FnOnce() -> anyhow::Result<()>) -> anyhow::Result<()> {
        // Staging failures leave both the old output and its identity intact.
        Self::record(&mut self.lock, "pending")?;
        replace()?;
        Self::record(&mut self.lock, &self.source)
            .context("failed to record extracted image digest")
    }
}

impl Storage {
    pub async fn new_from_config(config: &ImageConfig) -> anyhow::Result<Self> {
        if let Some(dir) = prebuilt_assets()? {
            let manifest = dir.join(REGISTRY_FILENAME);
            let contents = fs::read_to_string(&manifest)
                .with_context(|| format!("missing offline catalog {}", manifest.display()))?;
            let image_registry =
                toml::from_str(&contents).context("invalid offline image catalog")?;
            fs::create_dir_all(&config.extract_dir)?;
            return Ok(Self {
                download_dir: config.download_dir.clone(),
                extract_dir: config.extract_dir.clone(),
                prebuilt: Some(dir),
                image_registry,
            });
        }
        fs::create_dir_all(&config.download_dir)
            .with_context(|| format!("failed to create {}", config.download_dir.display()))?;
        fs::create_dir_all(&config.extract_dir)
            .with_context(|| format!("failed to create {}", config.extract_dir.display()))?;

        let client = http_client()?;
        println!("syncing image registry from {}...", config.registry);
        let image_registry = ImageRegistry::fetch_with_includes(&client, &config.registry).await?;
        let registry_filepath = registry_filepath(&config.download_dir);
        let toml_content = toml::to_string_pretty(&image_registry)
            .map_err(|e| anyhow!("Failed to serialize registry: {e}"))?;
        // A reader that already opened the index must keep its complete snapshot.
        let mut temp = tempfile::NamedTempFile::new_in(&config.download_dir)
            .with_context(|| format!("failed to stage {}", registry_filepath.display()))?;
        temp.write_all(toml_content.as_bytes())
            .with_context(|| format!("failed to write {}", registry_filepath.display()))?;
        temp.persist(&registry_filepath)
            .with_context(|| format!("failed to publish {}", registry_filepath.display()))?;

        Ok(Self {
            download_dir: config.download_dir.clone(),
            extract_dir: config.extract_dir.clone(),
            image_registry,
            prebuilt: None,
        })
    }

    pub async fn pull_image(
        &self,
        spec: ImageSpecRef<'_>,
        extract: bool,
    ) -> anyhow::Result<PathBuf> {
        let image = self.resolve_image(spec)?;
        let archive_path = self.download_dir.join(image_archive_filename(image, spec));
        let archive = self.ensure_archive(image, &archive_path).await?;

        if !extract {
            println!("image archive ready at {}", archive_path.display());
            return Ok(archive_path);
        }

        let extract_dir = self.extract_dir.join(image_extract_dir_name(spec));
        let image_lock = acquire_path_lock(&extract_dir).await?;
        let extraction = Extraction::begin(image_lock, &extract_dir, &image.sha256)?;
        if extraction.reusable && extract_dir.is_dir() {
            return Ok(extract_dir);
        }
        extract_archive(&archive_path, archive, &extract_dir, extraction).await?;
        println!("image extracted to {}", extract_dir.display());
        Ok(extract_dir)
    }

    pub async fn pull_rootfs_image(&self, spec: ImageSpecRef<'_>) -> anyhow::Result<PathBuf> {
        self.pull_rootfs_image_with_prepare(spec, |_| Ok(())).await
    }

    /// Prepare a fresh extraction in place before publishing it. Reused images
    /// are returned unchanged. The callback runs under the destination image's
    /// lock and must not acquire that lock again.
    pub(crate) async fn pull_rootfs_image_with_prepare(
        &self,
        spec: ImageSpecRef<'_>,
        prepare_new: impl FnOnce(&Path) -> anyhow::Result<()> + Send + 'static,
    ) -> anyhow::Result<PathBuf> {
        let image = self.resolve_image(spec)?;
        ensure_rootfs_image_name(&image.name)?;
        let rootfs_path = self.extract_dir.join(&image.name);
        if let Some(dir) = &self.prebuilt {
            anyhow::ensure!(
                Path::new(&image.name).components().count() == 1,
                "invalid offline image name"
            );
            let source = dir.join(&image.name);
            let lock = acquire_path_lock(&rootfs_path).await?;
            let destination = rootfs_path.clone();
            tokio::task::spawn_blocking(move || {
                publish_prebuilt_rootfs(lock, &source, &destination, prepare_new)
            })
            .await
            .context("offline rootfs preparation failed")??;
            return Ok(rootfs_path);
        }
        let archive_path = self.download_dir.join(image_archive_filename(image, spec));
        let archive = self.ensure_archive(image, &archive_path).await?;
        let image_lock = acquire_path_lock(&rootfs_path).await?;

        let extraction = Extraction::begin(image_lock, &rootfs_path, &image.sha256)?;
        if extraction.reusable && rootfs_path.is_file() {
            return Ok(rootfs_path);
        }
        extract_rootfs_archive(
            &archive_path,
            archive,
            &rootfs_path,
            &image.name,
            extraction,
            prepare_new,
        )
        .await?;
        println!("image extracted to {}", rootfs_path.display());
        Ok(rootfs_path)
    }

    pub(crate) fn resolve_image<'a>(
        &'a self,
        spec: ImageSpecRef<'_>,
    ) -> anyhow::Result<&'a ImageEntry> {
        self.image_registry.find(spec).ok_or_else(|| {
            anyhow!(
                "image not found: {}. Use `cargo xtask image ls` to view available images",
                spec
            )
        })
    }

    async fn ensure_archive(
        &self,
        image: &ImageEntry,
        archive_path: &Path,
    ) -> anyhow::Result<fs::File> {
        anyhow::ensure!(
            self.prebuilt.is_none(),
            "archive {} unavailable offline",
            image.name
        );
        let client = http_client()?;
        let archive =
            download_file_verified_sha256(&client, &image.url, archive_path, &image.sha256).await?;
        println!("image archive verified at {}", archive_path.display());
        Ok(archive)
    }
}

/// Never mutate a shared image or reuse a copy left by a previous invocation.
fn publish_prebuilt_rootfs(
    lock: PathLock,
    source: &Path,
    destination: &Path,
    prepare: impl FnOnce(&Path) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let extraction = Extraction::begin(lock, destination, Extraction::PREBUILT)?;
    let parent = destination.parent().context("missing rootfs directory")?;
    anyhow::ensure!(
        source
            .canonicalize()
            .with_context(|| format!("missing prebuilt image {}", source.display()))?
            .parent()
            != Some(parent.canonicalize()?.as_path()),
        "offline sources and writable rootfs directory must be distinct"
    );
    let staging = tempfile::tempdir_in(parent)?;
    let name = source.file_name().context("missing prebuilt image name")?;
    let copy = staging.path().join(name);
    crate::execution::case::copy_file_fast(source, &copy)?;
    let sums = fs::read_to_string(source.with_file_name("SHA256SUMS"))?;
    let checksum = sums
        .lines()
        .find_map(|line| {
            let (digest, filename) = line.split_once("  ")?;
            (name == filename).then_some(digest)
        })
        .with_context(|| format!("missing checksum for {}", source.display()))?;
    // The host tool is commonly built in debug mode. Stream multi-GiB disks
    // through the platform's optimized SHA implementation.
    let output = std::process::Command::new("sha256sum")
        .arg(&copy)
        .output()
        .context("failed to run sha256sum for offline rootfs")?;
    anyhow::ensure!(
        output.status.success()
            && String::from_utf8_lossy(&output.stdout)
                .split_whitespace()
                .next()
                == Some(checksum),
        "offline rootfs checksum mismatch for {}",
        source.display()
    );
    prepare(&copy).with_context(|| {
        format!(
            "failed to prepare prebuilt rootfs source {} for publication to {}",
            source.display(),
            destination.display()
        )
    })?;
    extraction.publish(|| replace_extracted_rootfs(&copy, destination))
}

/// Returns the default managed rootfs image filename for a given architecture.
pub(crate) fn default_rootfs_image(arch: &str) -> Option<&'static str> {
    crate::context::default_rootfs_image_for_arch(arch)
}

/// Returns the directory containing mutable, extracted rootfs images.
pub(crate) fn rootfs_dir(workspace_root: &Path, target_dir: &Path) -> anyhow::Result<PathBuf> {
    Ok(ImageConfig::read_config(workspace_root, target_dir)?.extract_dir)
}

/// Resolves a QEMU rootfs reference into the configured extraction directory.
///
/// Checked-in QEMU configs use the default workspace rootfs directory as a
/// portable reference. A configured extraction directory replaces that prefix.
pub(crate) fn resolve_managed_rootfs_path(
    workspace_root: &Path,
    target_dir: &Path,
    path: &Path,
) -> anyhow::Result<Option<PathBuf>> {
    let path = resolve_workspace_path(workspace_root, path);
    let rootfs_dir = rootfs_dir(workspace_root, target_dir)?;
    let default_rootfs_dir = workspace_root.join("target/axbuild/rootfs");
    if !path.starts_with(&rootfs_dir) && !path.starts_with(&default_rootfs_dir) {
        return Ok(None);
    }

    let image_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| anyhow!("invalid managed rootfs path `{}`", path.display()))?;
    ensure_rootfs_image_name(image_name)?;
    rootfs_image_path(workspace_root, target_dir, image_name).map(Some)
}

/// Resolves a user-facing rootfs argument into the image storage path.
///
/// Bare values such as `alpine` or `debian` are expanded into the managed
/// `rootfs-<arch>-<distro>.img` naming scheme. Paths with a directory component
/// are treated as explicit user-managed paths.
pub(crate) fn resolve_rootfs_path(
    workspace_root: &Path,
    target_dir: &Path,
    arch: &str,
    rootfs: PathBuf,
) -> anyhow::Result<PathBuf> {
    let is_bare = rootfs
        .parent()
        .map(|p| p.as_os_str().is_empty())
        .unwrap_or(true);

    if !is_bare {
        return Ok(rootfs);
    }

    let keyword = rootfs.to_string_lossy();
    let distro = match keyword.as_ref() {
        "alpine" => Some("alpine"),
        "busybox" => Some("busybox"),
        "debian" => Some("debian"),
        _ => None,
    };

    let image_name = if let Some(distro) = distro {
        format!("rootfs-{arch}-{distro}.img")
    } else {
        keyword.into_owned()
    };

    rootfs_image_path(workspace_root, target_dir, &image_name)
}

pub(crate) fn resolve_explicit_rootfs(
    workspace_root: &Path,
    target_dir: &Path,
    arch: &str,
    rootfs: PathBuf,
) -> anyhow::Result<PathBuf> {
    resolve_rootfs_path(workspace_root, target_dir, arch, rootfs)
}

pub(crate) fn default_rootfs_path(
    workspace_root: &Path,
    target_dir: &Path,
    arch: &str,
) -> anyhow::Result<PathBuf> {
    let image_name = default_rootfs_image(arch)
        .ok_or_else(|| anyhow!("no managed rootfs image available for arch `{arch}`"))?;
    rootfs_image_path(workspace_root, target_dir, image_name)
}

pub(crate) async fn ensure_rootfs_for_arch(
    workspace_root: &Path,
    target_dir: &Path,
    arch: &str,
) -> anyhow::Result<PathBuf> {
    let image_name = default_rootfs_image(arch)
        .ok_or_else(|| anyhow!("no managed rootfs image available for arch `{arch}`"))?;
    let storage =
        Storage::new_from_config(&ImageConfig::read_config(workspace_root, target_dir)?).await?;
    storage
        .pull_rootfs_image(ImageSpecRef::parse(image_name))
        .await
}

pub(crate) async fn ensure_managed_rootfs(
    workspace_root: &Path,
    target_dir: &Path,
    arch: &str,
    path: &Path,
) -> anyhow::Result<()> {
    if default_rootfs_image(arch).is_none() {
        return Ok(());
    }

    let Some(path) = resolve_managed_rootfs_path(workspace_root, target_dir, path)? else {
        return Ok(());
    };

    let image_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| anyhow!("invalid managed rootfs path `{}`", path.display()))?;
    ensure_rootfs_image_name(image_name)?;
    let storage =
        Storage::new_from_config(&ImageConfig::read_config(workspace_root, target_dir)?).await?;
    // A managed rootfs that is not a registry image but already exists locally was
    // produced on-host (e.g. by a Starry app `prebuild.sh` that bakes its own
    // rootfs into the canonical image-storage path). Accept the prepared file
    // as-is; only registry-backed images are (re)pulled. A non-registry image that
    // is missing locally still falls through to the error path below.
    if storage
        .resolve_image(ImageSpecRef::parse(image_name))
        .is_err()
        && path.is_file()
    {
        return Ok(());
    }
    let prepared = storage
        .pull_rootfs_image(ImageSpecRef::parse(image_name))
        .await?;
    if prepared != path {
        bail!(
            "managed rootfs path mismatch: requested {}, prepared {}",
            path.display(),
            prepared.display()
        );
    }
    Ok(())
}

pub(crate) async fn ensure_optional_managed_rootfs(
    workspace_root: &Path,
    target_dir: &Path,
    arch: &str,
    path: Option<&Path>,
) -> anyhow::Result<()> {
    if let Some(path) = path {
        ensure_managed_rootfs(workspace_root, target_dir, arch, path).await?;
    }
    Ok(())
}

pub(crate) fn image_archive_filename(image: &ImageEntry, spec: ImageSpecRef<'_>) -> String {
    archive_filename_from_url(&image.url).unwrap_or_else(|| match spec.version {
        Some(version) => format!("{}-{}.tar.gz", spec.name, version),
        None => format!("{}.tar.gz", spec.name),
    })
}

pub(crate) fn image_extract_dir_name(spec: ImageSpecRef<'_>) -> String {
    match spec.version {
        Some(version) => format!("{}-{}", spec.name, version),
        None => spec.name.to_string(),
    }
}

fn registry_filepath(storage_path: &Path) -> PathBuf {
    storage_path.join(REGISTRY_FILENAME)
}

async fn extract_archive(
    archive_path: &Path,
    mut archive: fs::File,
    extract_dir: &Path,
    extraction: Extraction,
) -> anyhow::Result<()> {
    let archive_path = archive_path.to_path_buf();
    let extract_dir = extract_dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        // Keep the destination locked through publication, even on cancellation.
        let parent = extract_dir.parent().context("missing extraction parent")?;
        let staged = tempfile::Builder::new()
            .prefix(".image-extract-")
            .tempdir_in(parent)
            .with_context(|| format!("failed to stage {}", extract_dir.display()))?;
        unpack_archive(&archive_path, &mut archive, staged.path())?;
        extraction.publish(|| {
            if extract_dir.is_dir() {
                fs::remove_dir_all(&extract_dir)
                    .with_context(|| format!("failed to remove {}", extract_dir.display()))?;
            } else if extract_dir.exists() {
                fs::remove_file(&extract_dir)
                    .with_context(|| format!("failed to remove {}", extract_dir.display()))?;
            }
            fs::rename(staged.path(), &extract_dir)
                .with_context(|| format!("failed to publish {}", extract_dir.display()))
        })
    })
    .await
    .context("extract task failed")?
}

async fn extract_rootfs_archive(
    archive_path: &Path,
    mut archive_file: fs::File,
    rootfs_path: &Path,
    image_name: &str,
    extraction: Extraction,
    prepare_new: impl FnOnce(&Path) -> anyhow::Result<()> + Send + 'static,
) -> anyhow::Result<()> {
    let archive_path = archive_path.to_path_buf();
    let rootfs_path = rootfs_path.to_path_buf();
    let image_name = image_name.to_string();
    let progress = ProgressBar::new_spinner();
    progress.set_message(format!("extracting {}", archive_path.display()));
    progress.enable_steady_tick(std::time::Duration::from_millis(100));

    let archive_path_for_task = archive_path.clone();
    let rootfs_path_for_task = rootfs_path.clone();
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        // Cancellation of the async caller must not unlock a publication
        // whose extraction and preparation are still running.
        let extract_parent = rootfs_path_for_task.parent().ok_or_else(|| {
            anyhow!(
                "rootfs output path has no parent: {}",
                rootfs_path_for_task.display()
            )
        })?;
        let temp_dir = tempfile::Builder::new()
            .prefix(".rootfs-extract-")
            .tempdir_in(extract_parent)
            .with_context(|| {
                format!(
                    "failed to create temporary extraction directory in {}",
                    extract_parent.display()
                )
            })?;
        unpack_archive(&archive_path_for_task, &mut archive_file, temp_dir.path())?;
        let extracted_rootfs = find_extracted_rootfs_image(temp_dir.path(), &image_name)?;
        prepare_new(&extracted_rootfs).with_context(|| {
            format!(
                "failed to prepare rootfs image `{image_name}` extracted from {}",
                archive_path_for_task.display()
            )
        })?;
        extraction.publish(|| replace_extracted_rootfs(&extracted_rootfs, &rootfs_path_for_task))
    })
    .await
    .context("rootfs extraction task failed")?;

    match result {
        Ok(()) => {
            progress.finish_with_message(format!("extracted {}", rootfs_path.display()));
            Ok(())
        }
        Err(err) => {
            progress.abandon_with_message(format!("failed to extract {}", archive_path.display()));
            Err(err)
        }
    }
}

fn replace_extracted_rootfs(extracted_rootfs: &Path, rootfs_path: &Path) -> anyhow::Result<()> {
    match fs::rename(extracted_rootfs, rootfs_path) {
        Ok(()) => Ok(()),
        Err(_) if rootfs_path.exists() => {
            if rootfs_path.is_dir() {
                fs::remove_dir_all(rootfs_path)
            } else {
                fs::remove_file(rootfs_path)
            }
            .with_context(|| format!("failed to remove {}", rootfs_path.display()))?;
            fs::rename(extracted_rootfs, rootfs_path).with_context(|| {
                format!(
                    "failed to move extracted rootfs to {}",
                    rootfs_path.display()
                )
            })
        }
        Err(err) => Err(err).with_context(|| {
            format!(
                "failed to move extracted rootfs to {}",
                rootfs_path.display()
            )
        }),
    }
}

fn archive_filename_from_url(url: &str) -> Option<String> {
    let path = url.split_once('?').map_or(url, |(path, _)| path);
    let name = path.rsplit('/').next()?.trim();
    (!name.is_empty()).then(|| name.to_string())
}

fn unpack_archive(
    archive_path: &Path,
    archive_file: &mut fs::File,
    extract_dir: &Path,
) -> anyhow::Result<()> {
    let mut magic = [0_u8; 6];
    let read_len = archive_file
        .read(&mut magic)
        .with_context(|| format!("failed to read {}", archive_path.display()))?;
    use std::io::{Seek, SeekFrom};
    archive_file
        .seek(SeekFrom::Start(0))
        .with_context(|| format!("failed to seek {}", archive_path.display()))?;

    if read_len >= 2 && magic[..2] == [0x1f, 0x8b] {
        let decoder = GzDecoder::new(archive_file);
        let mut archive = Archive::new(decoder);
        return archive
            .unpack(extract_dir)
            .with_context(|| format!("failed to extract into {}", extract_dir.display()));
    }

    if read_len >= 6 && magic == [0xfd, b'7', b'z', b'X', b'Z', 0x00] {
        let decoder = XzDecoder::new(archive_file);
        let mut archive = Archive::new(decoder);
        return archive
            .unpack(extract_dir)
            .with_context(|| format!("failed to extract into {}", extract_dir.display()));
    }

    let mut archive = Archive::new(archive_file);
    archive
        .unpack(extract_dir)
        .with_context(|| format!("failed to extract into {}", extract_dir.display()))
}

fn rootfs_image_path(
    workspace_root: &Path,
    target_dir: &Path,
    image_name: &str,
) -> anyhow::Result<PathBuf> {
    ensure_rootfs_image_name(image_name)?;
    let config = ImageConfig::read_config(workspace_root, target_dir)?;
    Ok(config.extract_dir.join(image_name))
}

fn resolve_workspace_path(workspace_root: &Path, path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix("${workspace}/") {
        return workspace_root.join(rest);
    }
    path.to_path_buf()
}

fn ensure_rootfs_image_name(image_name: &str) -> anyhow::Result<()> {
    if image_name.starts_with("rootfs-") && image_name.ends_with(".img") {
        return Ok(());
    }
    bail!("image `{image_name}` is not a managed rootfs image")
}

fn find_extracted_rootfs_image(extract_dir: &Path, image_name: &str) -> anyhow::Result<PathBuf> {
    let mut stack = vec![extract_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)
            .with_context(|| format!("failed to read extracted image dir {}", dir.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if path.file_name().and_then(|name| name.to_str()) == Some(image_name) {
                return Ok(path);
            }
        }
    }

    bail!(
        "extracted image dir {} did not contain expected rootfs image `{image_name}`",
        extract_dir.display()
    )
}

#[cfg(test)]
mod tests;
