use anyhow::bail;
use cargo_metadata::{Metadata, TargetKind};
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
    build::apply_default_smp_features(&mut cargo, &request.target, workspace.metadata())?;
    build::validate_final_cargo_atomic_smp(
        &request.target,
        &request.config.common,
        workspace.metadata(),
        &cargo,
    )?;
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
    if request.debug {
        build::enable_dev_debuginfo(&mut cargo.args);
    }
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
    if request.debug {
        build::enable_dev_debuginfo(&mut cargo.args);
    }
    cargo.env.insert("AX_BOOT_PRODUCT".into(), "ArceOS".into());
    cargo.to_bin = to_bin;
    Ok(cargo)
}

// The CLI selects an application library. Its `app-` feature on an entry
// package opts into that image without relying on a repository layout.
pub(crate) fn select_platform_application(cargo: &mut Cargo, metadata: &Metadata) {
    if cargo.bin.is_some() || cargo.test.is_some() {
        return;
    }
    let app = &cargo.package;
    let packages = metadata.workspace_packages();
    let app_package = packages.iter().find(|package| package.name == app.as_str());
    if app_package.is_some_and(|package| {
        package
            .targets
            .iter()
            .any(|target| target.kind.contains(&TargetKind::Bin))
    }) {
        return;
    }
    let selector = format!("app-{app}");
    let Some((entry, bin)) = [super::PLATFORM, super::APP_RUNNER]
        .into_iter()
        .find_map(|name| {
            let package = packages
                .iter()
                .find(|package| package.name == name && package.features.contains_key(&selector))?;
            let bin = package
                .targets
                .iter()
                .find(|target| target.kind.contains(&TargetKind::Bin))?;
            Some((name, &bin.name))
        })
    else {
        return;
    };
    let mut features = vec![selector];
    let selects_host_display = cargo.features.iter().any(|feature| {
        let (owner, name) = feature.split_once('/').unwrap_or(("", feature.as_str()));
        matches!(name, "boot-splash" | "local-terminal")
            && (owner.is_empty() || owner == "ax-std" || owner == app)
    });
    for feature in &cargo.features {
        let platform_capability = match feature.as_str() {
            "ax-std/efi" | "ax-std/efi-handoff" | "ax-std/fp-simd" | "ax-std/rtc" => {
                feature.strip_prefix("ax-std/")
            }
            // Standard-library preparation strips `ax-std/` from these names.
            name @ ("efi" | "efi-handoff")
                if !app_package.is_some_and(|package| package.features.contains_key(name)) =>
            {
                Some(name)
            }
            _ => None,
        };
        if let Some(capability) = platform_capability {
            // The runtime and platform must agree on these hardware capabilities.
            if capability == "efi-handoff" {
                features.push("axplat-dyn/efi".into());
            }
            features.push(format!("axplat-dyn/{capability}"));
            features.push(format!("ax-std/{capability}"));
            continue;
        }
        match feature.as_str() {
            "arceos" | "ax-std" => continue,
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
    cargo.package = entry.into();
    if !cargo.args.iter().any(|arg| arg == "--no-default-features") {
        cargo.args.push("--no-default-features".into());
    }
    cargo.bin = Some(bin.clone());
}
