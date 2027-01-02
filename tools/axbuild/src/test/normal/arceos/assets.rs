use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::Context;

use super::{ARCEOS_C_TEST_GROUP, ARCEOS_RUST_TEST_GROUP, ARCEOS_TEST_SUITE_OS};
use crate::{
    arceos::ArceOS,
    context::{BuildCliArgs, RequestEnvironment, ResolvedBuildRequest},
    execution::{qemu as qemu_test, suite as test_suite},
};

/// Resolve an explicit test config against the environment captured for this suite.
pub(super) fn prepare_test_request(
    arceos: &ArceOS,
    cli: BuildCliArgs,
    qemu_config: Option<PathBuf>,
    environment: &RequestEnvironment,
) -> anyhow::Result<ResolvedBuildRequest> {
    let input = crate::build::load_config_input::<crate::arceos::config::ArceosConfig>(
        arceos.app.workspace_root(),
        cli.config.as_deref(),
        cli.preset.as_deref(),
    )?;
    let (request, _) = arceos.app.prepare_arceos_request_from_input(
        cli,
        input,
        environment.clone(),
        qemu_config,
        None,
    )?;
    Ok(request)
}

pub(crate) fn test_build_args(package: &str, target: &str, config: &Path) -> BuildCliArgs {
    BuildCliArgs {
        preset: None,
        config: Some(config.to_path_buf()),
        package: Some(package.to_string()),
        arch: None,
        target: Some(target.to_string()),
        smp: None,
        debug: false,
    }
}

pub(crate) fn arceos_rust_test_dir(arceos: &ArceOS) -> PathBuf {
    qemu_test_group_dir(arceos.app.workspace_root(), ARCEOS_RUST_TEST_GROUP)
}

pub(crate) fn arceos_c_test_dir(arceos: &ArceOS) -> PathBuf {
    qemu_test_group_dir(arceos.app.workspace_root(), ARCEOS_C_TEST_GROUP)
}

pub(super) fn arceos_test_root(workspace_root: &Path) -> PathBuf {
    test_suite::suite_root(workspace_root, ARCEOS_TEST_SUITE_OS)
}

pub(super) fn legacy_test_group(name: &str) -> bool {
    !matches!(
        name,
        "qemu" | "board" | "common" | super::ARCEOS_AXTEST_GROUP
    )
}

pub(super) fn qemu_test_group_dir(workspace_root: &Path, group: &str) -> PathBuf {
    let root = arceos_test_root(workspace_root);
    let dir = root.join("qemu").join(group);
    if dir.is_dir() { dir } else { root.join(group) }
}

pub(crate) fn read_manifest_package_name(path: &Path) -> anyhow::Result<String> {
    let contents =
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
    let value: toml::Value =
        toml::from_str(&contents).with_context(|| format!("failed to parse {}", path.display()))?;
    value
        .get("package")
        .and_then(toml::Value::as_table)
        .and_then(|package| package.get("name"))
        .and_then(toml::Value::as_str)
        .map(str::to_string)
        .with_context(|| format!("missing package.name in {}", path.display()))
}

pub(crate) fn arceos_test_suit_qemu_archs(root: &Path) -> anyhow::Result<Vec<String>> {
    let mut archs = Vec::new();
    for entry in fs::read_dir(root).with_context(|| format!("failed to read {}", root.display()))? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() || path.extension().is_none_or(|ext| ext != "toml") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        if let Some(arch) = stem.strip_prefix("qemu-")
            && !arch.starts_with("base-")
        {
            archs.push(arch.to_string());
        }
    }
    archs.sort();
    Ok(archs)
}

pub(crate) fn qemu_config_path(
    root: &Path,
    arch: &str,
    suite_name: &str,
) -> anyhow::Result<PathBuf> {
    let path = root.join(qemu_test::qemu_config_name(arch));
    if path.is_file() {
        return Ok(path);
    }
    anyhow::bail!("{suite_name} must provide {}", path.display())
}

pub(crate) fn build_config_path(
    root: &Path,
    target: &str,
    suite_name: &str,
) -> anyhow::Result<PathBuf> {
    let path = root.join(format!("build-{target}.toml"));
    if path.is_file() {
        return Ok(path);
    }
    anyhow::bail!("{suite_name} must provide {}", path.display())
}
