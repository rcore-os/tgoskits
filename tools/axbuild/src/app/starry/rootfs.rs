use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, ensure};
use tempfile::TempDir;

use super::{
    host_prebuild::HostPrebuild,
    types::{AppOwnedRootfsPreparation, RootfsPreparation, StarryAppCase},
};
use crate::{execution::case::copy_file_fast, rootfs::inject, starry::rootfs};

#[derive(Debug)]
pub(crate) struct PreparedAppRootfs {
    pub(crate) path: PathBuf,
    pub(crate) cleanup_dir: Option<PathBuf>,
}

impl PreparedAppRootfs {
    fn borrowed(path: PathBuf) -> Self {
        Self {
            path,
            cleanup_dir: None,
        }
    }
}

#[derive(Debug)]
struct DefaultAppRootfsRun {
    directory: RunDirectory,
    rootfs_path: PathBuf,
    staging_root: PathBuf,
    overlay_dir: PathBuf,
}

impl DefaultAppRootfsRun {
    fn finish(self) -> PreparedAppRootfs {
        PreparedAppRootfs {
            path: self.rootfs_path,
            cleanup_dir: Some(self.directory.keep()),
        }
    }
}

pub(crate) async fn prepare_qemu_app_rootfs(
    workspace_root: &Path,
    target_dir: &Path,
    app: &StarryAppCase,
    arch: &str,
    target: &str,
    configured_rootfs: Option<&Path>,
    preparation: &RootfsPreparation,
) -> anyhow::Result<PreparedAppRootfs> {
    match preparation {
        RootfsPreparation::Default(config) => {
            prepare_default_qemu_app_rootfs(
                workspace_root,
                target_dir,
                app,
                arch,
                target,
                configured_rootfs,
                config.min_free_mib,
            )
            .await
        }
        RootfsPreparation::AppOwned(config) => {
            prepare_app_owned_qemu_rootfs(
                workspace_root,
                app,
                arch,
                target,
                configured_rootfs,
                config,
            )
            .await
        }
    }
}

async fn prepare_default_qemu_app_rootfs(
    workspace_root: &Path,
    target_dir: &Path,
    app: &StarryAppCase,
    arch: &str,
    target: &str,
    configured_rootfs: Option<&Path>,
    min_free_mib: u64,
) -> anyhow::Result<PreparedAppRootfs> {
    let host_prebuild = app
        .prebuild_path
        .as_deref()
        .map(HostPrebuild::check)
        .transpose()?;
    let reserve_bytes = min_free_mib
        .checked_mul(1024 * 1024)
        .with_context(|| format!("min_free_mib is too large: {min_free_mib}"))?;
    let default_rootfs_path =
        crate::image::storage::default_rootfs_path(workspace_root, target_dir, arch)?;
    let rootfs_path = configured_rootfs.unwrap_or(&default_rootfs_path);
    if app.prebuild_path.is_none() && rootfs_path != default_rootfs_path {
        crate::image::storage::ensure_optional_managed_rootfs(
            workspace_root,
            target_dir,
            arch,
            Some(rootfs_path),
        )
        .await?;
        if !rootfs::app_rootfs_network_needs_update(rootfs_path)? {
            return Ok(PreparedAppRootfs::borrowed(rootfs_path.to_path_buf()));
        }
        let run = create_default_app_rootfs_run(workspace_root, app, rootfs_path, rootfs_path)?;
        rootfs::ensure_image_journal_recovered(&run.rootfs_path)?;
        rootfs::ensure_apk_region_in_rootfs(&run.rootfs_path)?;
        return Ok(run.finish());
    }

    let config = crate::image::config::ImageConfig::read_config(workspace_root, target_dir)?;
    let run = {
        let (base, _lock) =
            rootfs::pull_default_app_locked_rootfs(workspace_root, arch, target, &config).await?;
        let run = create_default_app_rootfs_run(workspace_root, app, &base, rootfs_path)?;
        // Cover cache hits where Storage reused an existing cached image without
        // running the prepare callback. Refuse before the first offline write:
        // the cached base is only reported here, never repaired or deleted.
        rootfs::ensure_image_journal_recovered(&run.rootfs_path).with_context(|| {
            format!(
                "cached image {} copied to run copy {}",
                base.display(),
                run.rootfs_path.display()
            )
        })?;
        run
    };
    // Both host prebuilds and guest-only apps need the selected mirror.
    rootfs::prepare_app_rootfs_image(workspace_root, &run.rootfs_path)?;
    if let Some(prebuild) = host_prebuild {
        inject::set_directory_owner_and_mode(&run.rootfs_path, "/root", 0, 0, 0o700)?;
        run_host_overlay(&prebuild, workspace_root, app, arch, target, &run).await?;
        inject::ensure_overlay_fits(&run.rootfs_path, &run.overlay_dir, reserve_bytes)?;
        inject::inject_overlay(&run.rootfs_path, &run.overlay_dir)?;
    }
    Ok(run.finish())
}

async fn run_host_overlay(
    prebuild: &HostPrebuild,
    workspace_root: &Path,
    app: &StarryAppCase,
    arch: &str,
    target: &str,
    run: &DefaultAppRootfsRun,
) -> anyhow::Result<()> {
    for dir in [
        &run.staging_root,
        &run.overlay_dir,
        &run.directory.path().join("tmp"),
    ] {
        fs::create_dir(dir).with_context(|| format!("failed to create {}", dir.display()))?;
    }
    prebuild
        .run(
            &app.case_dir,
            &[
                ("STARRY_APP_DIR", &app.case_dir),
                ("STARRY_WORKSPACE", workspace_root),
                ("STARRY_ROOTFS", &run.rootfs_path),
                ("STARRY_BASE_ROOTFS", &run.rootfs_path),
                ("STARRY_STAGING_ROOT", &run.staging_root),
                ("STARRY_OVERLAY_DIR", &run.overlay_dir),
                ("TMPDIR", &run.directory.path().join("tmp")),
            ],
            &[
                ("STARRY_APP_NAME", &app.name),
                ("STARRY_ARCH", arch),
                ("STARRY_TARGET", target),
            ],
        )
        .await?;
    ensure_run_image(&run.rootfs_path)?;
    ensure!(
        fs::symlink_metadata(&run.overlay_dir)?.is_dir()
            && fs::read_dir(&run.overlay_dir)?
                .next()
                .transpose()?
                .is_some(),
        "Starry host prebuild did not produce a private non-empty overlay"
    );
    Ok(())
}

fn create_default_app_rootfs_run(
    workspace_root: &Path,
    app: &StarryAppCase,
    default_rootfs: &Path,
    configured_rootfs: &Path,
) -> anyhow::Result<DefaultAppRootfsRun> {
    let directory = create_run_directory(workspace_root, app)?;
    let image_name = configured_rootfs.file_name().with_context(|| {
        format!(
            "rootfs path has no file name: {}",
            configured_rootfs.display()
        )
    })?;
    let rootfs_path = directory.path().join(image_name);
    copy_file_fast(default_rootfs, &rootfs_path)?;

    Ok(DefaultAppRootfsRun {
        staging_root: directory.path().join("staging-root"),
        overlay_dir: directory.path().join("overlay"),
        directory,
        rootfs_path,
    })
}

async fn prepare_app_owned_qemu_rootfs(
    workspace_root: &Path,
    app: &StarryAppCase,
    arch: &str,
    target: &str,
    configured_rootfs: Option<&Path>,
    config: &AppOwnedRootfsPreparation,
) -> anyhow::Result<PreparedAppRootfs> {
    ensure!(
        config.target_arch == arch,
        "app-owned rootfs for `{}` targets `{}` but QEMU requested `{arch}`",
        app.name,
        config.target_arch
    );
    let builder = HostPrebuild::check(&config.builder_path)?;
    let configured_rootfs = configured_rootfs.with_context(|| {
        format!(
            "app-owned rootfs for `{}` requires a managed rootfs drive in its QEMU config",
            app.name
        )
    })?;
    let image_name = configured_rootfs
        .file_name()
        .context("app-owned rootfs has no file name")?;
    let directory = create_run_directory(workspace_root, app)?;
    let image = directory.path().join(image_name);
    let tmp = directory.path().join("tmp");
    fs::create_dir(&tmp)?;

    // Explicit Nix reuse preserves the builder's existing manifest validation,
    // but the published image and its manifest are strictly read-only inputs.
    if app.name == "nixos"
        && std::env::var_os("STARRY_NIXOS_REUSE_ROOTFS").as_deref()
            == Some(std::ffi::OsStr::new("1"))
    {
        copy_file_fast(configured_rootfs, &image)?;
        copy_file_fast(&image_manifest(configured_rootfs), &image_manifest(&image))?;
    }
    builder
        .run(
            &app.case_dir,
            &[
                ("STARRY_APP_DIR", &app.case_dir),
                ("STARRY_WORKSPACE", workspace_root),
                ("STARRY_ROOTFS", &image),
                ("STARRY_BASE_ROOTFS", &image),
                ("TMPDIR", &tmp),
            ],
            &[
                ("STARRY_APP_NAME", &app.name),
                ("STARRY_ARCH", arch),
                ("STARRY_TARGET", target),
            ],
        )
        .await?;
    ensure_run_image(&image).with_context(|| {
        format!(
            "app-owned rootfs builder {} did not publish a private non-empty image at {}",
            config.builder_path.display(),
            image.display()
        )
    })?;
    Ok(PreparedAppRootfs {
        path: image,
        cleanup_dir: Some(directory.keep()),
    })
}

fn create_run_directory(
    workspace_root: &Path,
    app: &StarryAppCase,
) -> anyhow::Result<RunDirectory> {
    let runs_dir = workspace_root
        .join("tmp/axbuild/starry-app")
        .join(&app.name)
        .join("runs");
    fs::create_dir_all(&runs_dir)
        .with_context(|| format!("failed to create {}", runs_dir.display()))?;
    tempfile::Builder::new()
        .prefix("rootfs-")
        .tempdir_in(&runs_dir)
        .map(|dir| RunDirectory(Some(dir)))
        .with_context(|| format!("failed to create a run directory in {}", runs_dir.display()))
}

#[derive(Debug)]
struct RunDirectory(Option<TempDir>);

impl RunDirectory {
    fn path(&self) -> &Path {
        self.0.as_ref().expect("run directory still owned").path()
    }

    fn keep(mut self) -> PathBuf {
        self.0.take().expect("run directory still owned").keep()
    }
}

impl Drop for RunDirectory {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            let path = dir.path().to_path_buf();
            if let Err(error) = dir.close()
                && error.kind() != std::io::ErrorKind::NotFound
            {
                eprintln!(
                    "failed to remove Starry app run directory {}: {error}",
                    path.display()
                );
            }
        }
    }
}

fn image_manifest(image: &Path) -> PathBuf {
    let mut name = image.as_os_str().to_os_string();
    name.push(".manifest");
    PathBuf::from(name)
}

fn ensure_run_image(image: &Path) -> anyhow::Result<()> {
    let metadata = fs::symlink_metadata(image)?;
    ensure!(
        metadata.is_file() && metadata.len() > 0,
        "invalid private image {}",
        image.display()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            metadata.nlink() == 1,
            "run image {} has external hard links",
            image.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn failed_host_prebuild_leaves_no_artifacts_for_the_next_run() {
        let workspace = tempfile::tempdir().unwrap();
        let source = workspace.path().join("rootfs-aarch64-alpine.img");
        fs::write(&source, b"pristine-rootfs").unwrap();
        let configured = workspace.path().join("rootfs-aarch64-dropbear.img");
        let app = StarryAppCase {
            name: "dropbear".to_string(),
            case_dir: workspace.path().to_path_buf(),
            prebuild_path: Some(workspace.path().join("prebuild.sh")),
        };
        let script = app.prebuild_path.as_deref().unwrap();
        fs::write(
            script,
            r#"set -eu
printf 'partial image' >"$STARRY_ROOTFS"
printf 'partial overlay' >"$STARRY_OVERLAY_DIR/payload"
exit 23
"#,
        )
        .unwrap();
        let prebuild = HostPrebuild::check(script).unwrap();

        let first =
            create_default_app_rootfs_run(workspace.path(), &app, &source, &configured).unwrap();
        let first_dir = first.directory.path().to_path_buf();
        let error = run_host_overlay(
            &prebuild,
            workspace.path(),
            &app,
            "aarch64",
            "aarch64-unknown-none-softfloat",
            &first,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("23"));
        assert_eq!(fs::read(&first.rootfs_path).unwrap(), b"partial image");
        assert!(first.overlay_dir.join("payload").is_file());

        let second =
            create_default_app_rootfs_run(workspace.path(), &app, &source, &configured).unwrap();
        let second_dir = second.directory.path().to_path_buf();

        assert_ne!(first.rootfs_path, second.rootfs_path);
        assert!(!second.overlay_dir.exists());
        assert_eq!(fs::read(&second.rootfs_path).unwrap(), b"pristine-rootfs");
        assert_eq!(fs::read(&source).unwrap(), b"pristine-rootfs");

        drop(first);
        drop(second);
        assert!(!first_dir.exists());
        assert!(!second_dir.exists());
    }
}
