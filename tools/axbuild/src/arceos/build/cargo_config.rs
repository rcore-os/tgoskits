use anyhow::bail;
use ostool::build::config::Cargo;

use super::info::config_with_makefile_features;
use crate::{
    build,
    context::{ResolvedBuildRequest, WorkspaceContext},
};

pub(crate) fn load_cargo_config(
    request: &ResolvedBuildRequest,
    workspace: &WorkspaceContext,
) -> anyhow::Result<Cargo> {
    let (cargo, files) = resolve_cargo_config(request, workspace)?;
    files.materialize()?;
    Ok(cargo)
}

pub(crate) fn load_test_cargo_config(
    request: &ResolvedBuildRequest,
    workspace: &WorkspaceContext,
    include_default_features: bool,
) -> anyhow::Result<Cargo> {
    let (cargo, files) =
        resolve_cargo_config_with_defaults(request, workspace, include_default_features)?;
    files.materialize()?;
    Ok(cargo)
}

pub(crate) fn resolve_cargo_config(
    request: &ResolvedBuildRequest,
    workspace: &WorkspaceContext,
) -> anyhow::Result<(Cargo, build::BuildFiles)> {
    let (mut cargo, files) = resolve_cargo_config_with_defaults(request, workspace, true)?;
    select_platform_application(&mut cargo, workspace.metadata());
    Ok((cargo, files))
}

fn resolve_cargo_config_with_defaults(
    request: &ResolvedBuildRequest,
    workspace: &WorkspaceContext,
    include_default_features: bool,
) -> anyhow::Result<(Cargo, build::BuildFiles)> {
    let mut files = build::BuildFiles::default();
    let metadata = workspace.metadata();
    let axbuild_dir = workspace.axbuild_artifact_dir();
    let config = config_with_makefile_features(request, &[])?;
    if config.app_c.is_some() {
        bail!(
            "ArceOS build input {:?} uses `app-c`; use the C app build path",
            request.source
        );
    }
    let to_bin = config.to_bin;
    let build_info = config.common;
    let mut cargo = if config.freestanding {
        build::into_prepared_no_std_cargo_config_with_metadata_and_defaults(
            build_info,
            &request.package,
            &request.target,
            metadata,
            build::BareKernelLinkMode::Pie,
            include_default_features,
            request.runtime,
        )?
    } else {
        build::resolve_std_cargo_config(
            build_info,
            build::StdBuildInput {
                package: &request.package,
                target: &request.target,
                metadata,
                axbuild_dir: &axbuild_dir,
                include_default_features,
                runtime: request.runtime,
            },
            &mut files,
        )?
    };
    cargo.env.insert("AX_BOOT_PRODUCT".into(), "ArceOS".into());
    cargo.to_bin |= to_bin;
    Ok((cargo, files))
}

pub(crate) fn load_c_app_cargo_config(
    request: &ResolvedBuildRequest,
    workspace: &WorkspaceContext,
) -> anyhow::Result<Cargo> {
    let metadata = workspace.metadata();
    let config = config_with_makefile_features(request, &[])?;
    let to_bin = config.to_bin;
    let mut build_info = config.common;
    build_info.validate()?;
    build::resolve_c_app_features(&mut build_info)?;
    let mut cargo = build::into_prepared_no_std_cargo_config_with_metadata(
        build_info,
        &request.package,
        &request.target,
        metadata,
        build::BareKernelLinkMode::Default,
        request.runtime,
    )?;
    cargo.env.insert("AX_BOOT_PRODUCT".into(), "ArceOS".into());
    cargo.to_bin = to_bin;
    Ok(cargo)
}

// The CLI selects an application. A workspace can opt into the official image
// by declaring an app feature on its platform package. Independently supplied
// binaries, test harnesses and C links keep their own target.
pub(crate) fn select_platform_application(cargo: &mut Cargo, metadata: &cargo_metadata::Metadata) {
    let app = &cargo.package;
    let selector = format!("app-{app}");
    let Some(platform) = metadata
        .workspace_packages()
        .into_iter()
        .find(|p| p.name == super::PLATFORM)
    else {
        return;
    };
    if !platform.features.contains_key(&selector) {
        return;
    }
    let mut features = vec![selector];
    let selects_host_display = cargo.features.iter().any(|feature| {
        let (owner, name) = feature.split_once('/').unwrap_or(("", feature.as_str()));
        matches!(name, "boot-splash" | "local-terminal")
            && (owner.is_empty() || owner == "ax-std" || owner == app)
    });
    for feature in &cargo.features {
        match feature.as_str() {
            "arceos" | "ax-std" => continue,
            "ax-std/efi" | "ax-std/efi-handoff" | "ax-std/fp-simd" | "ax-std/rtc" => {
                // The runtime and the platform must agree on these hardware capabilities.
                let capability = feature.trim_start_matches("ax-std/");
                if capability == "efi-handoff" {
                    features.push("axplat-dyn/efi".into());
                }
                features.push(format!("axplat-dyn/{capability}"));
                features.push(feature.clone());
            }
            other if other.contains('/') => features.push(feature.clone()),
            other => features.push(format!("{app}/{other}")),
        }
    }
    if selects_host_display {
        features.push("axplat-dyn/boot-display".to_owned());
    }
    features.sort();
    features.dedup();
    cargo.features = features;
    cargo.package = super::PLATFORM.into();
    if !cargo.args.iter().any(|arg| arg == "--no-default-features") {
        cargo.args.push("--no-default-features".into());
    }
    cargo.bin = Some("arceos".into());
}
