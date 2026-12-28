mod features;
mod metadata;
mod vm_config;

#[cfg(test)]
mod tests;

use std::path::PathBuf;

pub use ax_config::CommonConfig;

pub use super::config::AxvisorConfig;
pub const AXVISOR_PACKAGE: &str = "axplat-dyn-axvisor";
pub(crate) const AXVISOR_BIN: &str = "axvisor";
pub(crate) const AXVISOR_PLATFORM_DIR: &str = "platforms/axplat-dyn/bin/axvisor";
use ostool::build::config::Cargo;

use self::metadata::platform_feature_names;
pub(crate) use self::{
    features::reject_unsupported_nested_platform_features,
    vm_config::expand_env_default_placeholders,
};
pub use crate::build::LogLevel;
use crate::context::{ResolvedAxvisorRequest, WorkspaceContext};

fn resolve_platform_features(
    config: &AxvisorConfig,
    metadata: &cargo_metadata::Metadata,
) -> Result<Vec<String>, ax_config::ConfigError> {
    reject_unsupported_nested_platform_features(
        &config.common.features,
        &platform_feature_names(metadata),
    )?;
    features::forward_platform_features(&config.common.features, metadata)
}

/// Validate feature forwarding before a resolved build selection is persisted.
pub(crate) fn validate_workspace_features(
    config: &AxvisorConfig,
    metadata: &cargo_metadata::Metadata,
) -> Result<(), ax_config::ConfigError> {
    resolve_platform_features(config, metadata).map(|_| ())
}

pub(crate) fn load_cargo_config(
    request: &ResolvedAxvisorRequest,
    workspace: &WorkspaceContext,
) -> anyhow::Result<Cargo> {
    load_cargo_config_with_makefile_features(request, workspace, &[])
}

fn load_cargo_config_with_makefile_features(
    request: &ResolvedAxvisorRequest,
    workspace: &WorkspaceContext,
    makefile_features: &[String],
) -> anyhow::Result<Cargo> {
    to_cargo_config(
        request.config.clone(),
        request,
        workspace,
        makefile_features,
    )
}

fn to_cargo_config(
    mut config: AxvisorConfig,
    request: &ResolvedAxvisorRequest,
    workspace: &WorkspaceContext,
    makefile_features: &[String],
) -> anyhow::Result<Cargo> {
    config.validate()?;
    crate::build::apply_makefile_features(&mut config.common, makefile_features)?;
    let features = resolve_platform_features(&config, workspace.metadata())?;
    config.common.features.clone_from(&features);
    if config
        .common
        .features
        .iter()
        .any(|feature| features::is_host_display_feature(feature))
    {
        anyhow::ensure!(
            config.vm_configs.is_empty() && request.vmconfigs.is_empty(),
            "boot-splash requires a host-only display configuration without builtin guests"
        );
    }
    let mut cargo = crate::build::into_prepared_std_cargo_config_with_metadata(
        config.common,
        &request.package,
        &request.target,
        workspace.metadata(),
        &workspace.axbuild_artifact_dir(),
        request.runtime,
    )?;
    // The std helper prepares the target, linker and MMU flags. Its generic
    // application feature forwarding assumes a direct ax-std dependency.
    cargo.features = features;
    if request.debug {
        crate::build::enable_dev_debuginfo(&mut cargo.args);
    }
    patch_axvisor_cargo_config(&mut cargo, request);
    Ok(cargo)
}

fn patch_axvisor_cargo_config(cargo: &mut Cargo, request: &ResolvedAxvisorRequest) {
    cargo.env.insert("AX_BOOT_PRODUCT".into(), "Axvisor".into());
    cargo.package = request.package.clone();
    cargo.bin = Some(AXVISOR_BIN.to_owned());
    cargo
        .env
        .insert("AX_ARCH".to_string(), request.arch.clone());
    cargo
        .env
        .insert("AX_TARGET".to_string(), request.target.clone());
    if request.arch == "x86_64" {
        // The x86_64 std target disables every vector ISA (kernel policy: host
        // task switches do not save XMM state). httparse otherwise compiles its
        // SSE4.2 module for any std x86_64 build and LLVM cannot legalize the
        // 128-bit vectors, so take the crate's documented no-SIMD switch. The
        // build script only re-reads this on a fresh run; flipping it requires
        // `cargo clean -p httparse` once on machines with cached artifacts.
        cargo.env.insert(
            "CARGO_CFG_HTTPARSE_DISABLE_SIMD".to_string(),
            "1".to_string(),
        );
    }
}

/// Resolves bundle inputs independently of Cargo's compilation identity.
pub(crate) fn load_vmconfigs(
    request: &ResolvedAxvisorRequest,
    workspace: &WorkspaceContext,
) -> anyhow::Result<Vec<PathBuf>> {
    let paths = if request.vmconfigs.is_empty() {
        &request.config.vm_configs
    } else {
        &request.vmconfigs
    };
    resolve_vmconfigs(paths, workspace)
}

pub(crate) fn resolve_vmconfigs(
    paths: &[PathBuf],
    workspace: &WorkspaceContext,
) -> anyhow::Result<Vec<PathBuf>> {
    vm_config::resolve_vmconfigs(paths, workspace)
}
