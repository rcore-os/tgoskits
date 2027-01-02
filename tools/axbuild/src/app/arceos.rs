use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, ensure};
use ostool::{board::RunBoardOptions, run::qemu::QemuConfig};
use serde::Deserialize;

use super::{
    Candidate, Runtime,
    catalog::{AppEntry, Preparation, checked_path, has_verdict, read_toml},
};
use crate::{
    arceos::{ArceOS, config::ArceosConfig},
    build::{ConfigInput, load_config_input},
    context::{AppContext, BuildCliArgs, RequestEnvironment, resolve_arceos_arch_and_target},
};

pub(super) struct AppBuild {
    package: String,
    input: ConfigInput<ArceosConfig>,
}

#[derive(Deserialize)]
struct CargoManifest {
    package: CargoPackage,
}

#[derive(Deserialize)]
struct CargoPackage {
    name: String,
}

#[derive(Default, Deserialize)]
struct AppScenarios {
    #[serde(default)]
    variant: Vec<Variant>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Variant {
    name: String,
    env: String,
    target: String,
    run: PathBuf,
    build: Option<PathBuf>,
    blocked: Option<String>,
}

pub(super) fn catalog(root: &Path) -> anyhow::Result<Vec<Candidate>> {
    let scope = root.join("apps/arceos");
    if !scope.try_exists()? {
        return Ok(Vec::new());
    }
    let scope = checked_path(root, &scope)?;
    let mut apps = Vec::new();
    for directory in walkdir::WalkDir::new(&scope).sort_by_file_name() {
        let directory = directory?;
        if !directory.file_type().is_dir() || directory.path() == scope {
            continue;
        }
        let path = directory.path();
        let manifest = path.join("Cargo.toml");
        if manifest.is_file() {
            discover_package(root, &scope, path, &manifest, &mut apps)?;
        }
    }
    Ok(apps)
}

pub(super) async fn execute(
    root: &Path,
    entry: &AppEntry,
    build: AppBuild,
    options: &RunBoardOptions,
) -> anyhow::Result<()> {
    let mut arceos = ArceOS {
        app: AppContext::from_workspace_root(root, None)?,
    };
    let qemu = entry.env == "qemu";
    let (request, _) = arceos.app.prepare_arceos_request_from_input(
        BuildCliArgs {
            arch: qemu.then(|| entry.target.clone()),
            package: Some(build.package),
            ..Default::default()
        },
        build.input,
        RequestEnvironment::capture()?,
        qemu.then(|| entry.run.clone()),
        None,
    )?;
    if qemu {
        arceos.run_app_qemu_request(request).await
    } else {
        arceos
            .run_board_request(
                request,
                Some(entry.run.clone()),
                RunBoardOptions {
                    board_type: options.board_type.clone(),
                    server: options.server.clone(),
                    port: options.port,
                },
            )
            .await
    }
}

fn discover_package(
    root: &Path,
    scope: &Path,
    directory: &Path,
    manifest: &Path,
    apps: &mut Vec<Candidate>,
) -> anyhow::Result<()> {
    let manifest = checked_path(root, manifest)?;
    let policy_path = directory.join("app.toml");
    let scenarios: AppScenarios = if policy_path.try_exists()? {
        read_toml(&checked_path(root, &policy_path)?)?
    } else {
        AppScenarios::default()
    };
    let id = directory
        .strip_prefix(scope)?
        .to_str()
        .context("non-UTF-8 app ID")?
        .replace('\\', "/");
    let mut configs = Vec::new();
    for file in fs::read_dir(directory)? {
        let path = file?.path();
        if path.extension().is_none_or(|ext| ext != "toml")
            || scenarios
                .variant
                .iter()
                .any(|variant| directory.join(&variant.run) == path)
        {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let (env, target) = if let Some(arch) = stem.strip_prefix("qemu-")
            && crate::context::supported_arches().contains(&arch)
        {
            ("qemu", arch)
        } else if let Some(board) = stem.strip_prefix("board-") {
            ("board", board)
        } else {
            // Specialized QEMU names must be mapped explicitly, not parsed as architectures.
            continue;
        };
        configs.push(Variant {
            name: String::new(),
            env: env.into(),
            target: target.into(),
            run: path,
            build: None,
            blocked: None,
        });
    }
    configs.extend(scenarios.variant);
    if configs.is_empty() {
        return Ok(());
    }
    let package = read_toml::<CargoManifest>(&manifest)?.package.name;
    for config in configs {
        apps.push(resolve_app(
            root, scope, directory, &id, &manifest, &package, config,
        )?);
    }
    Ok(())
}

fn resolve_app(
    root: &Path,
    scope: &Path,
    directory: &Path,
    id: &str,
    manifest: &Path,
    package: &str,
    config: Variant,
) -> anyhow::Result<Candidate> {
    let run = checked_path(directory, &directory.join(&config.run))?;
    let variant = (!config.name.is_empty()).then_some(config.name);
    let (env, target) = (config.env, config.target);
    let build = if let Some(build) = config.build {
        checked_path(directory, &directory.join(build))?
    } else {
        find_build_config(scope, directory, &env, &target)?
    };
    let mut build_input = load_config_input::<ArceosConfig>(root, Some(&build), None)?;
    ensure!(
        build_input
            .config
            .package
            .as_deref()
            .is_none_or(|declared| declared == package),
        "app `{id}` package `{package}` disagrees with {}",
        build.display()
    );
    let build_config = &mut build_input.config;
    ensure!(
        build_config.app_c.is_none(),
        "Cargo app `{id}` cannot use an app-c build wrapper"
    );
    build_config.package = Some(package.into());
    let runtime = read_toml::<toml::Table>(&run)?;
    let blockers = config.blocked.into_iter().collect::<Vec<_>>();
    let mut inputs = vec![manifest.to_path_buf()];
    let mut prepare = Vec::new();
    match env.as_str() {
        "qemu" => {
            let (_, resolved) = resolve_arceos_arch_and_target(
                Some(target.clone()),
                build_config.common.target.clone(),
            )?;
            build_config.common.target = Some(resolved);
            let firmware = plan_qemu(root, &run, &runtime, &mut inputs, &mut prepare)?;
            prepare.push(host_step(
                "arceos-build",
                Some(build.clone()),
                "application ELF",
            ));
            if firmware {
                prepare.push(host_step("qemu-firmware", None, "UEFI boot firmware"));
            }
        }
        "board" => {
            prepare.push(host_step(
                "arceos-build",
                Some(build.clone()),
                "application ELF",
            ));
            ensure!(
                build_config.common.target.is_some(),
                "board build has no target: {}",
                build.display()
            );
            runtime
                .clone()
                .try_into::<ostool::board::config::BoardRunConfig>()
                .with_context(|| format!("invalid board config {}", run.display()))?;
            if let Some(dtb) = runtime.get("dtb_file").and_then(toml::Value::as_str) {
                inputs.push(checked_path(root, &root.join(dtb))?);
            }
        }
        _ => anyhow::bail!("invalid ArceOS app environment `{env}` in {id}"),
    }
    build_config
        .validate()
        .with_context(|| format!("invalid ArceOS build {}", build.display()))?;
    let automatic =
        env == "qemu" && variant.is_none() && blockers.is_empty() && has_verdict(&runtime);
    let mut entry = AppEntry {
        id: id.into(),
        env,
        target,
        variant,
        automatic,
        requires: Vec::new(),
        build: Some(build),
        run,
        inputs,
        prepare,
    };
    entry.apply_policy(root, scope, automatic)?;
    Ok(Candidate {
        entry,
        blockers,
        runtime: Runtime::Arceos(Box::new(AppBuild {
            package: package.into(),
            input: build_input,
        })),
    })
}

fn find_build_config(
    scope: &Path,
    directory: &Path,
    env: &str,
    target: &str,
) -> anyhow::Result<PathBuf> {
    let build_key = if env == "qemu" {
        resolve_arceos_arch_and_target(Some(target.into()), None)?.1
    } else {
        target.into()
    };
    for directory in directory
        .ancestors()
        .take_while(|dir| dir.starts_with(scope))
    {
        for path in [
            directory.join(format!("build-{build_key}.toml")),
            directory.join("build.toml"),
        ] {
            if path.try_exists()? {
                return checked_path(scope, &path);
            }
        }
    }
    anyhow::bail!(
        "no compatible ArceOS build config for `{target}` at {}",
        directory.display()
    );
}

fn plan_qemu(
    root: &Path,
    run: &Path,
    runtime: &toml::Table,
    inputs: &mut Vec<PathBuf>,
    prepare: &mut Vec<Preparation>,
) -> anyhow::Result<bool> {
    let qemu: QemuConfig = runtime
        .clone()
        .try_into()
        .with_context(|| format!("invalid QEMU config {}", run.display()))?;
    if crate::arceos::rootfs::qemu_fat32_rootfs_images(&qemu)
        .iter()
        .any(|path| path.starts_with("${workspace}/tmp/axbuild/runtime-assets"))
    {
        prepare.insert(
            0,
            host_step("fat32-rootfs", None, "fresh per-run FAT32 image"),
        );
    }
    let sidecar = run.with_file_name("host-initramfs.toml");
    if sidecar.try_exists()? {
        let sidecar = checked_path(root, &sidecar)?;
        inputs.push(sidecar.clone());
        prepare.insert(
            0,
            host_step("host-initramfs", Some(sidecar), "host CPIO archive"),
        );
    }
    if runtime.contains_key("host_http_server") {
        crate::execution::qemu::load_qemu_case_host_http_server(run)?;
        prepare.push(host_step(
            "host-http-fixture",
            Some(run.to_path_buf()),
            "temporary HTTP fixture",
        ));
    }
    Ok(qemu.uefi)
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
    use super::*;

    #[test]
    fn arceos_catalog_keeps_the_real_run_config_and_ignores_a_build_only_tool() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let scope = root.join("apps/arceos");
        let hello = scope.join("helloworld");
        let helper = scope.join("runner");
        let manifest = "[package]\nname = 'arceos-helloworld'\n";
        let config = "features = []\nmax_cpu_num = 1\n";
        fs::create_dir_all(&hello).unwrap();
        fs::create_dir_all(&helper).unwrap();
        fs::write(hello.join("Cargo.toml"), manifest).unwrap();
        fs::write(helper.join("Cargo.toml"), "[package]\nname = 'runner'\n").unwrap();
        let build = scope.join("build-riscv64gc-unknown-none-elf.toml");
        fs::write(&build, config).unwrap();
        fs::write(helper.join("build.toml"), config).unwrap();
        let run = hello.join("qemu-riscv64.toml");
        fs::write(&run, r#"
args = ["-drive", "if=none,id=disk0,file=${workspace}/tmp/axbuild/runtime-assets/helloworld/disk.img"]
uefi = false
fail_regex = ["panic"]

[[shell_check_steps]]
success_regex = ["Hello, world!"]
"#).unwrap();
        fs::write(
            hello.join("qemu-initramfs-riscv64.toml"),
            "not a declared scenario",
        )
        .unwrap();

        let apps = catalog(&root).unwrap();
        let [app] = apps.as_slice() else {
            panic!("only the real QEMU app should be discoverable")
        };
        assert_eq!(app.entry.id, "helloworld");
        assert_eq!(app.entry.target, "riscv64");
        assert_eq!(app.entry.run, run);
        assert_eq!(app.entry.build.as_deref(), Some(build.as_path()));
        assert!(app.entry.automatic);
        assert_eq!(app.entry.prepare[0].kind, "fat32-rootfs");
        assert!(!root.join("target").exists());
        assert!(!root.join("tmp").exists());
    }
}
