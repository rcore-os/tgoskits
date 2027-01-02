use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, ensure};
use serde::Deserialize;

use super::{
    StarryAppQemuCase,
    build_config::load_selected_build_config,
    discovery::owner_prepare_source,
    preparation::APP_ROOTFS,
    rootfs::prepare_qemu_app_rootfs,
    types::{
        AppOwnedRootfsPreparation, DEFAULT_ROOTFS_MIN_FREE_MIB, DefaultRootfsPreparation,
        RootfsPreparation, RootfsPreparationConfig, RootfsPreparationMode, StarryAppCase,
    },
};
use crate::{
    app::catalog::AppEntry,
    context::starry_target_for_arch_checked,
    execution::{
        case::TestQemuCase,
        qemu::{self as qemu_test},
    },
};

pub(crate) mod linux_qemu;

#[derive(Debug)]
struct LoadedQemuAppCaseFields {
    test_case: TestQemuCase,
    rootfs_path: Option<PathBuf>,
    rootfs_preparation: RootfsPreparation,
    write_policy: crate::rootfs::qemu::RootfsWritePolicy,
}

#[derive(Debug, Default, Deserialize)]
struct QemuAppConfig {
    #[serde(default)]
    rootfs_preparation: RootfsPreparationConfig,
}

pub(super) async fn prepare_selected_qemu_case(
    workspace_root: &Path,
    target_dir: &Path,
    app: &StarryAppCase,
    entry: &AppEntry,
) -> anyhow::Result<StarryAppQemuCase> {
    let target = starry_target_for_arch_checked(&entry.target)?;
    let build_input = entry
        .build
        .as_deref()
        .map(|path| load_selected_build_config(workspace_root, path).map(|(input, _)| input))
        .transpose()?;
    let LoadedQemuAppCaseFields {
        test_case,
        rootfs_path,
        rootfs_preparation,
        write_policy,
    } = load_qemu_app_case_fields(workspace_root, target_dir, app, &entry.run)?;
    let planned_builder = owner_prepare_source(entry, APP_ROOTFS);
    match &rootfs_preparation {
        RootfsPreparation::AppOwned(config) => {
            ensure!(
                planned_builder == Some(config.builder_path.as_path()),
                "app-owned image builder changed after planning {}",
                entry.run.display()
            );
        }
        RootfsPreparation::Default(_) => {
            ensure!(
                planned_builder.is_none(),
                "rootfs preparation changed since planning"
            );
        }
    }
    let rootfs = prepare_qemu_app_rootfs(
        workspace_root,
        target_dir,
        app,
        &entry.target,
        target,
        rootfs_path.as_deref(),
        &rootfs_preparation,
    )
    .await?;

    Ok(StarryAppQemuCase {
        arch: entry.target.clone(),
        target: target.to_owned(),
        build_input,
        test_case,
        rootfs_path: rootfs.path,
        rootfs_cleanup_dir: rootfs.cleanup_dir,
        rootfs_write_policy: write_policy,
    })
}

fn load_qemu_app_case_fields(
    workspace_root: &Path,
    target_dir: &Path,
    app: &StarryAppCase,
    qemu_config_path: &Path,
) -> anyhow::Result<LoadedQemuAppCaseFields> {
    let (test_case, write_policy) = qemu_test::load_qemu_case_fields_with_write_policy(
        app.name.clone(),
        app.name.clone(),
        app.case_dir.clone(),
        qemu_config_path.to_path_buf(),
        "Starry app",
        true,
    )?;
    let rootfs_path = qemu_app_config_rootfs_path(workspace_root, target_dir, qemu_config_path)?;
    let rootfs_preparation = qemu_app_rootfs_preparation(&app.case_dir, qemu_config_path)?;

    Ok(LoadedQemuAppCaseFields {
        test_case,
        rootfs_path,
        rootfs_preparation,
        write_policy,
    })
}

pub(super) fn qemu_app_rootfs_preparation(
    case_dir: &Path,
    qemu_config_path: &Path,
) -> anyhow::Result<RootfsPreparation> {
    let content = fs::read_to_string(qemu_config_path)
        .with_context(|| format!("failed to read {}", qemu_config_path.display()))?;
    let config = toml::from_str::<QemuAppConfig>(&content)
        .with_context(|| format!("failed to parse {}", qemu_config_path.display()))?
        .rootfs_preparation;

    match config.mode {
        RootfsPreparationMode::Default => {
            ensure!(
                config.builder.is_none() && config.target_arch.is_none(),
                "default rootfs preparation in {} must not declare a builder or target_arch",
                qemu_config_path.display()
            );
            Ok(RootfsPreparation::Default(DefaultRootfsPreparation {
                min_free_mib: config.min_free_mib.unwrap_or(DEFAULT_ROOTFS_MIN_FREE_MIB),
            }))
        }
        RootfsPreparationMode::AppOwned => {
            ensure!(
                config.min_free_mib.is_none(),
                "app-owned rootfs preparation in {} must not declare min_free_mib; its builder \
                 owns the image size",
                qemu_config_path.display()
            );
            let builder = config.builder.with_context(|| {
                format!(
                    "app-owned rootfs preparation in {} requires `builder`",
                    qemu_config_path.display()
                )
            })?;
            ensure!(
                !builder.is_absolute()
                    && builder
                        .components()
                        .all(|component| matches!(component, std::path::Component::Normal(_))),
                "app-owned rootfs builder `{}` must be relative to the app directory",
                builder.display()
            );
            let builder_path = case_dir.join(&builder);
            ensure!(
                builder_path.is_file(),
                "app-owned rootfs builder `{}` does not exist",
                builder_path.display()
            );
            let target_arch = config.target_arch.with_context(|| {
                format!(
                    "app-owned rootfs preparation in {} requires `target_arch`",
                    qemu_config_path.display()
                )
            })?;
            ensure!(
                !target_arch.trim().is_empty() && target_arch == target_arch.trim(),
                "app-owned rootfs target_arch must be non-empty and trimmed"
            );
            Ok(RootfsPreparation::AppOwned(AppOwnedRootfsPreparation {
                builder_path,
                target_arch,
            }))
        }
    }
}

fn qemu_app_config_rootfs_path(
    workspace_root: &Path,
    target_dir: &Path,
    qemu_config_path: &Path,
) -> anyhow::Result<Option<PathBuf>> {
    let qemu = read_qemu_app_config(qemu_config_path)?;
    Ok(
        qemu_app_managed_rootfs_paths(workspace_root, target_dir, &qemu)?
            .into_iter()
            .next(),
    )
}

fn read_qemu_app_config(qemu_config_path: &Path) -> anyhow::Result<ostool::run::qemu::QemuConfig> {
    let content = fs::read_to_string(qemu_config_path)
        .with_context(|| format!("failed to read {}", qemu_config_path.display()))?;
    toml::from_str(&content)
        .with_context(|| format!("failed to parse {}", qemu_config_path.display()))
}

fn qemu_app_managed_rootfs_paths(
    workspace_root: &Path,
    target_dir: &Path,
    qemu: &ostool::run::qemu::QemuConfig,
) -> anyhow::Result<Vec<PathBuf>> {
    crate::rootfs::qemu::drive_file_paths(qemu)
        .into_iter()
        .filter_map(|path| {
            crate::image::storage::resolve_managed_rootfs_path(workspace_root, target_dir, &path)
                .transpose()
        })
        .collect()
}

#[cfg(test)]
#[path = "tests/qemu.rs"]
mod tests;
// weave: run 'weave explain tools/axbuild/src/starry/app/qemu.rs' for per-hunk detail, 'weave check' to verify your resolution
