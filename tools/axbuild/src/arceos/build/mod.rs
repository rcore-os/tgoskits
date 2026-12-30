mod c_app;
mod cargo_config;
mod info;
#[cfg(test)]
mod tests;
mod types;

use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::Context;
pub use ax_config::{CommonConfig, LogLevel};
pub(crate) use c_app::{arceos_build_mode, resolve_app_c_dir};
pub(crate) use cargo_config::{
    load_c_app_cargo_config, load_cargo_config, load_test_cargo_config, resolve_cargo_config,
    select_platform_application,
};
use ostool::build::config::Cargo;
pub(crate) use types::ArceosBuildMode;

pub use super::config::ArceosConfig;
use crate::context::{AppContext, ResolvedBuildRequest};

const PLATFORM: &str = "axplat-dyn-arceos";
const APP_RUNNER: &str = "arceos-app-runner";

// Cargo names routed applications after their shared entry binary. Keep the
// application paths used by bootloaders and by multi-guest configurations
// across sequential builds of different applications on the same platform.
pub(crate) async fn build_application(
    app: &mut AppContext,
    request: &ResolvedBuildRequest,
    cargo: Cargo,
) -> anyhow::Result<PathBuf> {
    let selected =
        matches!(cargo.package.as_str(), PLATFORM | APP_RUNNER) && cargo.package != request.package;
    let to_bin = cargo.to_bin;
    let output = app
        .build(cargo, request.config_path().map(Path::to_path_buf))
        .await?;
    let elf = output.elf_path();
    if !selected {
        return Ok(elf.to_path_buf());
    }
    let application = elf.with_file_name(&request.package);
    for extension in ["axbt", "axks"] {
        publish_artifact(
            &elf.with_extension(extension),
            &application.with_extension(extension),
        )?;
    }
    if to_bin {
        publish_artifact(
            &elf.with_extension("bin"),
            &application.with_extension("bin"),
        )?;
    }
    publish_artifact(elf, &application)?;
    println!("[axbuild] application elf={}", application.display());
    Ok(application)
}

pub(crate) fn publish_artifact(source: &Path, destination: &Path) -> anyhow::Result<()> {
    // Replace the directory entry, even if the old path was a Cargo hard link.
    let directory = destination
        .parent()
        .context("application output has no directory")?;
    let temporary = tempfile::NamedTempFile::new_in(directory)?;
    fs::copy(source, temporary.path()).with_context(|| format!("copy {}", source.display()))?;
    temporary
        .persist(destination)
        .with_context(|| format!("publish {}", destination.display()))?;
    Ok(())
}
