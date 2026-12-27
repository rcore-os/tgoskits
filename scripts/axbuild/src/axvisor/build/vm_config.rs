use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

use anyhow::{Context, anyhow};
use ostool::variables::{VariableScope, expand_path_variables};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

use crate::context::ResolvedAxvisorRequest;

pub(super) fn resolve_vmconfigs(
    request: &ResolvedAxvisorRequest,
    configured_paths: &[PathBuf],
    workspace: &crate::context::WorkspaceContext,
) -> anyhow::Result<Vec<PathBuf>> {
    let workspace_root = workspace.root().to_path_buf();
    let scope = VariableScope::new(
        workspace_root.clone(),
        request.axvisor_dir.clone(),
        std::env::temp_dir(),
    );
    let output_dir = workspace
        .axbuild_artifact_dir()
        .join("axvisor/resolved-vm-configs");

    configured_paths
        .iter()
        .map(|path| {
            let source = crate::context::resolve_axbuild_artifact_path(
                &workspace_root,
                workspace.target_dir(),
                &workspace_root.join(path),
            );
            resolve_vmconfig(
                &source,
                &scope,
                &output_dir,
                &workspace_root,
                workspace.target_dir(),
            )
        })
        .collect()
}

fn resolve_vmconfig(
    source: &Path,
    scope: &VariableScope,
    output_dir: &Path,
    workspace_root: &Path,
    target_dir: &Path,
) -> anyhow::Result<PathBuf> {
    let content = fs::read_to_string(source)
        .with_context(|| format!("failed to read VM config {}", source.display()))?;
    let mut document = content
        .parse::<toml::Table>()
        .with_context(|| format!("failed to parse VM config {}", source.display()))?;
    let Some(kernel) = document.get("kernel").and_then(toml::Value::as_table) else {
        return Ok(source.to_path_buf());
    };

    let mut paths = Vec::new();

    for field in axvmconfig::BOOT_IMAGE_PATH_FIELDS {
        let Some(value) = kernel.get(field) else {
            continue;
        };
        let value = value.as_str().ok_or_else(|| {
            anyhow!(
                "VM config {} field kernel.{field} must be a string",
                source.display()
            )
        })?;
        let value = expand_env_default_placeholders(value);
        let expanded = expand_path_variables(Path::new(&value), scope).with_context(|| {
            format!(
                "failed to expand VM config {} field kernel.{field}",
                source.display()
            )
        })?;
        let expanded = if expanded.is_absolute() {
            expanded
        } else {
            source
                .parent()
                .with_context(|| format!("VM config path has no parent: {}", source.display()))?
                .join(expanded)
        };
        let resolved =
            crate::context::resolve_axbuild_artifact_path(workspace_root, target_dir, &expanded);
        paths.push((field, resolved));
    }

    let kernel = document
        .get_mut("kernel")
        .and_then(toml::Value::as_table_mut)
        .expect("kernel table was validated above");
    for (field, path) in paths {
        kernel.insert(
            field.to_string(),
            toml::Value::String(path.to_string_lossy().into_owned()),
        );
    }

    let resolved = toml::to_string_pretty(&document)
        .context("failed to serialize resolved Axvisor VM config")?;
    install_resolved_config(source, output_dir, &resolved)
}

/// Expands `${env:NAME:-DEFAULT}` placeholders using the process environment,
/// falling back to `DEFAULT` when `NAME` is unset or empty. Plain `${env:NAME}`
/// placeholders without `:-` are left untouched for `ostool` to resolve strictly.
pub(crate) fn expand_env_default_placeholders(input: &str) -> String {
    expand_env_default_placeholders_with(input, |name| std::env::var(name).ok())
}

fn expand_env_default_placeholders_with(
    input: &str,
    lookup: impl Fn(&str) -> Option<String>,
) -> String {
    let mut output = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("${env:") {
        output.push_str(&rest[..start]);
        let after_prefix = &rest[start + "${env:".len()..];
        let Some(end) = after_prefix.find('}') else {
            output.push_str(&rest[start..]);
            return output;
        };
        let body = &after_prefix[..end];
        if let Some((name, default)) = body.split_once(":-") {
            match lookup(name).filter(|value| !value.is_empty()) {
                Some(value) => output.push_str(&value),
                None => output.push_str(default),
            }
        } else {
            output.push_str(&rest[start..start + "${env:".len() + end + 1]);
        }
        rest = &after_prefix[end + 1..];
    }
    output.push_str(rest);
    output
}

fn install_resolved_config(
    source: &Path,
    output_dir: &Path,
    resolved: &str,
) -> anyhow::Result<PathBuf> {
    let digest = Sha256::digest(source.as_os_str().as_encoded_bytes());
    let output = output_dir.join(format!("{digest:x}.toml"));
    if fs::read_to_string(&output).is_ok_and(|current| current == resolved) {
        return Ok(output);
    }

    fs::create_dir_all(output_dir).with_context(|| {
        format!(
            "failed to create resolved VM config directory {}",
            output_dir.display()
        )
    })?;
    let mut temporary = NamedTempFile::new_in(output_dir).with_context(|| {
        format!(
            "failed to create temporary VM config in {}",
            output_dir.display()
        )
    })?;
    temporary
        .write_all(resolved.as_bytes())
        .with_context(|| format!("failed to write resolved VM config {}", output.display()))?;
    temporary
        .persist(&output)
        .map_err(|error| error.error)
        .with_context(|| format!("failed to install resolved VM config {}", output.display()))?;
    Ok(output)
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;
    use crate::context::WorkspaceContext;

    #[test]
    fn resolves_all_image_paths_from_one_variable_scope() {
        let root = tempdir().unwrap();
        let workspace = root.path();
        let package = workspace.join("os/axvisor");
        fs::write(workspace.join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();
        let custom_target = workspace.join("custom-target");
        let context = WorkspaceContext::from_root(workspace, Some(&custom_target)).unwrap();
        let source_dir = custom_target.join("axbuild/guests");
        fs::create_dir_all(&package).unwrap();
        fs::create_dir_all(&source_dir).unwrap();
        let source = source_dir.join("guest.toml");
        fs::write(
            &source,
            r#"
[kernel]
kernel_path = "${workspace}/tmp/kernel"
dtb_path = "${tmpDir}/guest.dtb"
bios_path = "firmware/bios.fd"
uefi_firmware_path = "${package}/firmware/uefi.fd"
ramdisk_path = "../images/initramfs.cpio"
"#,
        )
        .unwrap();
        let request = ResolvedAxvisorRequest {
            source: crate::build::ConfigSource::Custom,
            package: "axvisor".into(),
            axvisor_dir: package.clone(),
            arch: "aarch64".into(),
            target: "aarch64-unknown-none-softfloat".into(),
            smp: None,
            debug: false,
            config: crate::axvisor::config::AxvisorConfig::default(),
            runtime: ax_config::resolve_runtime(
                None,
                ax_config::RuntimeOptions::default(),
                &ax_config::RuntimeEnv::default(),
            )
            .unwrap(),
            runtime_env: ax_config::RuntimeEnv::default(),
            environment_features: Vec::new(),
            qemu_config: None,
            uboot_config: None,
            vmconfigs: vec![],
        };
        let outputs = resolve_vmconfigs(
            &request,
            &[PathBuf::from("target/axbuild/guests/guest.toml")],
            &context,
        )
        .unwrap();
        let output = &outputs[0];
        let resolved = fs::read_to_string(output)
            .unwrap()
            .parse::<toml::Table>()
            .unwrap();
        let kernel = resolved["kernel"].as_table().unwrap();
        let expected = [
            ("kernel_path", workspace.join("tmp/kernel")),
            ("dtb_path", std::env::temp_dir().join("guest.dtb")),
            ("bios_path", source_dir.join("firmware/bios.fd")),
            ("uefi_firmware_path", package.join("firmware/uefi.fd")),
            ("ramdisk_path", source_dir.join("../images/initramfs.cpio")),
        ];

        for (field, path) in expected {
            assert_eq!(
                kernel[field].as_str(),
                Some(path.to_string_lossy().as_ref())
            );
        }
    }

    #[test]
    fn env_default_placeholders_use_env_or_fallback_and_preserve_strict_env() {
        let lookup = |name: &str| match name {
            "SET_VAR" => Some("/custom/assets".to_string()),
            "EMPTY_VAR" => Some(String::new()),
            _ => None,
        };
        assert_eq!(
            expand_env_default_placeholders_with("${env:SET_VAR:-/default}/linux", lookup),
            "/custom/assets/linux"
        );
        assert_eq!(
            expand_env_default_placeholders_with("${env:EMPTY_VAR:-/default}/linux", lookup),
            "/default/linux"
        );
        assert_eq!(
            expand_env_default_placeholders_with("${env:MISSING_VAR:-/default}/linux", lookup),
            "/default/linux"
        );
        assert_eq!(
            expand_env_default_placeholders_with("${env:STRICT_VAR}/linux", lookup),
            "${env:STRICT_VAR}/linux"
        );
    }
}
