use std::path::{Path, PathBuf};

use anyhow::{Context, ensure};
use ostool::{board::RunBoardOptions, run::qemu::QemuConfig};

use super::super::{
    Candidate, Request, Runtime as AppRuntime,
    catalog::{AppEntry, Preparation, checked_path, has_verdict},
};
use crate::{
    axvisor::{
        Axvisor, bundle,
        config::AxvisorConfig,
        guest_build,
        test::{
            AxvisorQemuCase, BoardTestGroup, boot_group, checks,
            discovery::{CaseSource, discover_board_app_groups, discover_qemu_cases},
        },
    },
    build::load_config_input,
    context::{AppContext, resolve_axvisor_arch_and_target, supported_arches},
};

pub(in crate::app) enum Runtime {
    Qemu(Box<AxvisorQemuCase>),
    Board(BoardTestGroup),
}

pub(in crate::app) fn catalog(
    root: &Path,
    external: Option<&Path>,
    group: Option<&str>,
) -> anyhow::Result<Vec<Candidate>> {
    let namespace = external.map_or_else(|| root.join("apps/axvisor"), Path::to_path_buf);
    if external.is_none() && group.is_none() && !namespace.try_exists()? {
        return Ok(Vec::new());
    }
    let namespace = checked_path(external.unwrap_or(root), &namespace)?;
    let source = external.map_or(CaseSource::Apps, CaseSource::ExternalApps);
    let group = group.unwrap_or(source.default_group());
    if group != "." {
        super::super::catalog::validate_component(group)?;
    }
    let scope = checked_path(&namespace, &namespace.join(group))?;
    // Board discovery follows directory symlinks. Check the namespace before handing it off.
    for item in walkdir::WalkDir::new(&scope) {
        let item = item?;
        ensure!(
            !item.file_type().is_symlink(),
            "symlinks are not allowed in an AxVisor application group: {}",
            item.path().display()
        );
    }

    let mut apps = Vec::new();
    for arch in supported_arches() {
        let (_, target) = resolve_axvisor_arch_and_target(Some(arch.into()), None)?;
        for mut case in discover_qemu_cases(source, root, group, arch, &target, None)? {
            let run = &case.case.qemu_config_path;
            let variant = run
                .file_stem()
                .and_then(|stem| stem.to_str())
                .and_then(|stem| stem.strip_prefix(&format!("qemu-{arch}-")))
                .map(str::to_owned);
            if case.case.name.is_empty() {
                case.case.name = scope
                    .file_name()
                    .and_then(|name| name.to_str())
                    .context("AxVisor root application has no UTF-8 name")?
                    .into();
            }
            apps.push(resolve_app(
                root,
                AppScope {
                    directory: &scope,
                    external,
                },
                Runtime::Qemu(Box::new(case)),
                arch,
                variant,
            )?);
        }
    }
    for mut case in discover_board_app_groups(source, root, group)? {
        if case.name.is_empty() {
            case.name = scope
                .file_name()
                .and_then(|name| name.to_str())
                .context("AxVisor root application has no UTF-8 name")?
                .into();
        }
        let board = case.board_name.clone();
        apps.push(resolve_app(
            root,
            AppScope {
                directory: &scope,
                external,
            },
            Runtime::Board(case),
            &board,
            None,
        )?);
    }
    Ok(apps)
}

pub(in crate::app) async fn execute(
    root: &Path,
    request: &Request,
    selected: Vec<Candidate>,
) -> anyhow::Result<()> {
    ensure!(!selected.is_empty(), "empty AxVisor application execution");
    let mut axvisor = Axvisor {
        app: AppContext::from_workspace_root(root, None)?,
    };
    if request.env == "qemu" {
        let cases = selected
            .into_iter()
            .map(|candidate| {
                let AppRuntime::Axvisor(Runtime::Qemu(case)) = candidate.runtime else {
                    anyhow::bail!("invalid AxVisor QEMU application selection");
                };
                Ok(*case)
            })
            .collect::<anyhow::Result<_>>()?;
        let (arch, target) = resolve_axvisor_arch_and_target(Some(request.target.clone()), None)?;
        axvisor
            .execute_qemu_cases("axvisor app", &arch, &target, cases, false)
            .await
    } else {
        let groups = selected
            .into_iter()
            .map(|candidate| {
                let AppRuntime::Axvisor(Runtime::Board(group)) = candidate.runtime else {
                    anyhow::bail!("invalid AxVisor board application selection");
                };
                Ok(group)
            })
            .collect::<anyhow::Result<_>>()?;
        axvisor
            .execute_board_groups(
                "axvisor app",
                groups,
                RunBoardOptions {
                    board_type: request.board_options.board_type.clone(),
                    server: request.board_options.server.clone(),
                    port: request.board_options.port,
                },
            )
            .await
    }
}

pub(in crate::app) fn repository_groups(root: &Path) -> anyhow::Result<Vec<String>> {
    let namespace = root.join("apps/axvisor");
    if !namespace.try_exists()? {
        return Ok(Vec::new());
    }
    crate::execution::suite::discover_group_names_in_root(&checked_path(root, &namespace)?)
}

struct AppScope<'a> {
    directory: &'a Path,
    external: Option<&'a Path>,
}

fn resolve_app(
    root: &Path,
    scope: AppScope<'_>,
    runtime: Runtime,
    target: &str,
    variant: Option<String>,
) -> anyhow::Result<Candidate> {
    let (id, env, run, build) = match &runtime {
        Runtime::Qemu(case) => (
            &case.case.name,
            "qemu",
            &case.case.qemu_config_path,
            &case.build_config_path,
        ),
        Runtime::Board(case) => (
            &case.name,
            "board",
            &case.board_test_config_path,
            &case.build_config,
        ),
    };
    let run = checked_path(scope.directory, run)?;
    let build = checked_path(
        scope
            .external
            .filter(|external| build.starts_with(external))
            .unwrap_or(root),
        build,
    )?;
    let plan = checks::load_runtime_checks(&run)?;
    if env == "qemu" {
        plan.runtime
            .clone()
            .try_into::<QemuConfig>()
            .with_context(|| format!("invalid AxVisor QEMU runtime {}", run.display()))?;
    }
    let id = if boot_group::is_manifest(&run) {
        plan.references
            .id
            .as_ref()
            .context("AxVisor boot group has no ID")?
    } else {
        id
    };
    let automatic = env == "qemu"
        && scope.external.is_none()
        && variant.is_none()
        && !plan.references.standalone
        && has_verdict(&plan.runtime);
    let target = if env == "board" {
        plan.runtime
            .get("board_type")
            .and_then(toml::Value::as_str)
            .filter(|board| !board.is_empty())
            .context("AxVisor board app must declare a board type")?
            .to_ascii_lowercase()
    } else {
        target.into()
    };
    let mut entry = AppEntry {
        id: id.clone(),
        env: env.into(),
        target,
        variant,
        automatic,
        requires: Vec::new(),
        build: Some(build.clone()),
        run,
        inputs: plan.checks.into_iter().map(|check| check.path).collect(),
        prepare: Vec::new(),
    };
    if let Some(dtb) = plan.runtime.get("dtb_file").and_then(toml::Value::as_str) {
        entry.inputs.push(checked_path(root, &root.join(dtb))?);
    }
    plan_guest_inputs(root, scope.external, &mut entry, &build)?;
    entry.apply_policy(scope.external.unwrap_or(root), scope.directory, automatic)?;
    Ok(Candidate {
        entry,
        blockers: Vec::new(),
        runtime: AppRuntime::Axvisor(runtime),
    })
}

fn plan_guest_inputs(
    root: &Path,
    external: Option<&Path>,
    entry: &mut AppEntry,
    build: &Path,
) -> anyhow::Result<()> {
    let directory = entry
        .run
        .parent()
        .context("AxVisor run configuration has no directory")?;
    let case_inputs = if entry.env == "qemu" {
        bundle::case_inputs(directory)?
    } else {
        bundle::ResourceInputs::default()
    };
    let mut config = load_config_input::<AxvisorConfig>(root, Some(build), None)?.config;
    if entry.env == "qemu" {
        let (_, target) = resolve_axvisor_arch_and_target(Some(entry.target.clone()), None)?;
        ensure!(
            config
                .common
                .target
                .as_deref()
                .is_none_or(|declared| declared == target),
            "{} does not build for `{target}`",
            build.display()
        );
        config.common.target = Some(target);
    }
    config
        .validate()
        .with_context(|| format!("invalid AxVisor build {}", build.display()))?;
    let guests_generated =
        if let Some(preparation) = guest_build::describe_app_preparation(root, &entry.run)? {
            entry.inputs.push(preparation.manifest.clone());
            if preparation.host_prepare {
                entry.prepare.push(host_step(
                    "guest-host-prepare",
                    Some(preparation.manifest),
                    "declared guest assets",
                ));
            }
            for source in preparation.builds {
                entry.inputs.push(source.clone());
                entry
                    .prepare
                    .push(host_step("guest-build", Some(source), "guest ELF"));
            }
            preparation.host_prepare
        } else {
            false
        };
    let host_initramfs = directory.join("host-initramfs.toml");
    if entry.env == "qemu" && host_initramfs.is_file() {
        entry.inputs.push(host_initramfs.clone());
        let sidecar = super::super::catalog::read_toml::<toml::Table>(&host_initramfs)?;
        if sidecar.contains_key("source") || sidecar.contains_key("init_project") {
            entry.prepare.push(host_step(
                "host-initramfs",
                Some(host_initramfs.clone()),
                "host CPIO archive",
            ));
        }
    }
    entry.prepare.push(host_step(
        "axvisor-build",
        Some(build.to_path_buf()),
        "AxVisor ELF",
    ));
    if let Some(output) = case_inputs.busybox_initramfs {
        let output = if Path::new(&output).is_absolute() {
            "BusyBox guest CPIO archive"
        } else {
            &output
        };
        entry.prepare.push(host_step(
            "busybox-initramfs",
            Some(host_initramfs.clone()),
            output,
        ));
    }
    if case_inputs.ovmf_firmware.is_some() {
        let source = directory.join("host-initramfs.toml");
        entry.inputs.push(source.clone());
        entry.prepare.push(host_step(
            "qemu-firmware",
            Some(source),
            "guest OVMF firmware",
        ));
    }
    let vm_configs = case_inputs.vm_configs.unwrap_or(config.vm_configs);
    let mut vm_sources = Vec::new();
    for file in vm_configs {
        // The declared host command produces these configurations before the bundle is read.
        if guests_generated && file.starts_with("target") {
            continue;
        }
        let file = root.join(file);
        let allowed = external
            .filter(|external| !file.starts_with(root) && file.starts_with(external))
            .unwrap_or(root);
        vm_sources.push(checked_path(allowed, &file)?);
    }
    if !vm_sources.is_empty() || guests_generated {
        let source = if entry.env == "qemu" && host_initramfs.is_file() {
            host_initramfs
        } else {
            build.to_path_buf()
        };
        entry.inputs.extend(vm_sources);
        entry.prepare.push(host_step(
            "guest-bundle",
            Some(source),
            "AxVisor host initramfs with guest configurations",
        ));
    }
    Ok(())
}

fn host_step(kind: &str, source: Option<PathBuf>, output: &str) -> Preparation {
    Preparation {
        kind: kind.into(),
        environment: "host".into(),
        source,
        output: output.into(),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn explicit_axvisor_group_keeps_its_guest_inputs_without_preparing_them() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let external = root.join("external");
        let directory = external.join("team/timer/gic");
        fs::create_dir_all(&directory).unwrap();
        let build = directory
            .parent()
            .unwrap()
            .join("build-aarch64-unknown-none-softfloat.toml");
        fs::write(&build, "features = []\n").unwrap();
        let run = directory.join("qemu-aarch64.toml");
        fs::write(
            &run,
            r#"
args = ["-nographic"]
uefi = false
fail_regex = ["panic"]
timeout = 30

[[shell_check_steps]]
success_regex = ["TIMER_PASSED"]
"#,
        )
        .unwrap();
        let sidecar = directory.join("host-initramfs.toml");
        let guest = root.join("guest.toml");
        fs::write(&guest, "[base]\nid = 1\n").unwrap();
        fs::write(
            &sidecar,
            r#"
vm_configs = ["guest.toml"]
busybox_initramfs = "tmp/guest.cpio.gz"
"#,
        )
        .unwrap();

        let apps = catalog(&root, Some(&external), Some("team")).unwrap();
        let [app] = apps.as_slice() else {
            panic!("expected one runtime, not a guest application")
        };
        assert_eq!(app.entry.id, "timer/gic");
        assert!(!app.entry.automatic);
        assert_eq!(app.entry.run, run);
        assert_eq!(app.entry.build.as_deref(), Some(build.as_path()));
        assert!(app.entry.inputs.contains(&guest));
        assert!(app.entry.inputs.contains(&sidecar));
        assert!(
            app.entry
                .prepare
                .iter()
                .any(|step| step.kind == "busybox-initramfs")
        );
        assert!(!root.join("target").exists());
        assert!(!root.join("tmp").exists());
    }
}
