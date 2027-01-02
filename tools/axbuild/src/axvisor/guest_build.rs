//! Build source guests and prepare case resources before running the host.
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, bail, ensure};
use ostool::build::config::Cargo;
use serde::Deserialize;

use crate::context::{AppContext, BuildCliArgs, StarryCliArgs};

const GUEST_BUILDS_FILE: &str = "guest-builds.toml";
const PREPARE_FILE: &str = "prepare.toml";
/// Environment variable carrying the absolute build target directory to
/// `host_prepare`.
const TARGET_DIR_ENV: &str = "AXBUILD_TARGET_DIR";

/// Declarative ArceOS guest build entry in `guest-builds.toml` / `prepare.toml`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ArceosBuildSpec {
    config: PathBuf,
    #[serde(default)]
    package: Option<String>,
    #[serde(default)]
    smp: Option<usize>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    env_defaults: BTreeMap<String, String>,
    #[serde(default)]
    output_bin: Option<String>,
    /// Embed the same-architecture ELF in an ArceOS QEMU build via this variable.
    output_elf_env: Option<String>,
}

/// Declarative Starry guest build entry in `guest-builds.toml` / `prepare.toml`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StarryBuildSpec {
    config: PathBuf,
    #[serde(default)]
    smp: Option<usize>,
}

/// Optional per-case preparation declared next to a run configuration.
///
/// All sections are optional: a case may declare source ArceOS/Starry guests,
/// shared host resource preparation, or neither.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GuestBuilds {
    #[serde(default)]
    arceos_build_configs: Vec<PathBuf>,
    #[serde(default)]
    arceos_builds: Vec<ArceosBuildSpec>,
    #[serde(default)]
    starry_builds: Vec<StarryBuildSpec>,
    /// Resource preparation command, as an argv without a shell. It runs from
    /// the workspace root with [`TARGET_DIR_ENV`] pointing at the build target
    /// directory, and later steps only read its outputs after it succeeded.
    #[serde(default)]
    host_prepare: Option<Vec<String>>,
    /// Environment variables removed before invoking `host_prepare`.
    #[serde(default)]
    host_prepare_unset_env: Vec<String>,
    /// Optional environment variable name that skips `host_prepare` when set
    /// to a non-empty, non-zero value.
    #[serde(default)]
    host_prepare_skip_env: Option<String>,
}

/// Bind generated paths before computing the consumer's build identity. No
/// artifacts or command snapshots are written during planning.
pub(crate) fn resolve_arceos_qemu(
    app: &AppContext,
    run_config: &Path,
    arch: &str,
    consumer: &mut Cargo,
) -> anyhow::Result<Option<GuestBuilds>> {
    let Some(builds) = load_guest_builds(run_config)? else {
        return Ok(None);
    };
    for spec in &builds.arceos_builds {
        let Some(key) = &spec.output_elf_env else {
            continue;
        };
        ensure!(
            spec.output_bin.is_none(),
            "choose output_bin or output_elf_env"
        );
        let mut bytes = key.bytes();
        ensure!(
            bytes
                .next()
                .is_some_and(|b| b == b'_' || b.is_ascii_alphabetic())
                && bytes.all(|b| b == b'_' || b.is_ascii_alphanumeric()),
            "invalid output_elf_env `{key}`"
        );
        let directory = run_config
            .parent()
            .context("missing case directory")?
            .canonicalize()?;
        let case = directory
            .strip_prefix(app.workspace_root())
            .context("case escapes workspace")?;
        let path = app
            .workspace_context()
            .axbuild_artifact_dir()
            .join(case)
            .join(arch)
            .join(format!("{key}.elf"));
        let path = path
            .into_os_string()
            .into_string()
            .map_err(|_| anyhow::anyhow!("guest ELF path is not UTF-8"))?;
        ensure!(
            consumer.env.insert(key.clone(), path).is_none(),
            "duplicate build environment variable `{key}`"
        );
    }
    Ok(Some(builds))
}

pub(crate) async fn prepare(app: &mut AppContext, run_config: &Path) -> anyhow::Result<()> {
    prepare_with_env(app, run_config, &[]).await
}

pub(crate) async fn prepare_with_env(
    app: &mut AppContext,
    run_config: &Path,
    extra_env: &[(&str, String)],
) -> anyhow::Result<()> {
    let Some(builds) = load_guest_builds(run_config)? else {
        return Ok(());
    };
    prepare_builds(app, run_config, extra_env, builds, None).await
}

pub(crate) async fn prepare_builds(
    app: &mut AppContext,
    run_config: &Path,
    extra_env: &[(&str, String)],
    builds: GuestBuilds,
    consumer: Option<(&str, &Cargo)>,
) -> anyhow::Result<()> {
    let directory = run_config
        .parent()
        .context("run configuration has no directory")?;
    run_host_prepare(
        app.workspace_root(),
        app.target_dir(),
        builds.host_prepare.as_deref(),
        &builds.host_prepare_unset_env,
        builds.host_prepare_skip_env.as_deref(),
        extra_env,
    )?;
    for path in builds.arceos_build_configs {
        let config = resolve_workspace_config(directory, app.workspace_root(), &path)?;
        let (request, _) = app.prepare_arceos_request_with_input_check(
            BuildCliArgs {
                config: Some(config),
                ..Default::default()
            },
            None,
            None,
            |_, fields| {
                ensure!(
                    fields.package && fields.target,
                    "test guest config must declare package and target"
                );
                Ok(())
            },
        )?;
        let cargo = crate::arceos::build::load_cargo_config(&request, app.workspace_context())?;
        ensure!(cargo.to_bin, "source guest build must enable to_bin");
        println!("prepare source guest: {}", request.package);
        crate::arceos::build::build_application(app, &request, cargo).await?;
    }
    for spec in builds.arceos_builds {
        let config = resolve_workspace_config(directory, app.workspace_root(), &spec.config)?;
        let (arch, output_elf) = if let Some(key) = &spec.output_elf_env {
            let (arch, host) = consumer.context("output_elf_env requires an ArceOS QEMU test")?;
            let path = host
                .env
                .get(key)
                .with_context(|| format!("missing ELF binding `{key}`"))?;
            (Some(arch.to_owned()), Some(Path::new(path)))
        } else {
            (None, None)
        };
        let (request, _) = app.prepare_arceos_request_with_input_check(
            BuildCliArgs {
                config: Some(config),
                package: spec.package.clone(),
                arch,
                smp: spec.smp,
                ..Default::default()
            },
            None,
            None,
            |_, fields| {
                ensure!(
                    (fields.package || spec.package.is_some())
                        && (fields.target || output_elf.is_some()),
                    "test guest config must declare package and target"
                );
                Ok(())
            },
        )?;
        let mut cargo = crate::arceos::build::load_cargo_config(&request, app.workspace_context())?;
        ensure!(
            output_elf.is_some() || cargo.to_bin,
            "source guest build must enable to_bin"
        );
        apply_build_env(&mut cargo.env, &spec.env, &spec.env_defaults);
        println!("prepare source guest: {}", request.package);
        let elf = crate::arceos::build::build_application(app, &request, cargo).await?;
        if let Some(destination) = output_elf {
            let metadata = elf
                .metadata()
                .with_context(|| format!("missing guest ELF {}", elf.display()))?;
            ensure!(
                metadata.is_file() && metadata.len() > 0,
                "invalid guest ELF {}",
                elf.display()
            );
            fs::create_dir_all(
                destination
                    .parent()
                    .context("missing ELF output directory")?,
            )?;
            crate::arceos::build::publish_artifact(&elf, destination)?;
        }
        if let Some(output_bin) = &spec.output_bin {
            let source_bin = elf.with_extension("bin");
            ensure!(
                source_bin.is_file(),
                "expected built guest binary at {}",
                source_bin.display()
            );
            let destination =
                expand_prepare_path(output_bin, app.workspace_root(), app.target_dir());
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent).with_context(|| {
                    format!("failed to create output directory {}", parent.display())
                })?;
            }
            if source_bin != destination {
                fs::copy(&source_bin, &destination).with_context(|| {
                    format!(
                        "failed to copy guest binary {} to {}",
                        source_bin.display(),
                        destination.display()
                    )
                })?;
            }
        }
    }
    for spec in builds.starry_builds {
        let config = resolve_workspace_config(directory, app.workspace_root(), &spec.config)?;
        let (request, _) = app.prepare_starry_request(
            StarryCliArgs {
                config: Some(config),
                smp: spec.smp,
                ..Default::default()
            },
            None,
            None,
        )?;
        let cargo = crate::starry::build::load_cargo_config(&request, app.workspace_context())?;
        println!("prepare starry guest: {}", request.target);
        let output = app
            .build(cargo.clone(), request.config_path().map(Path::to_path_buf))
            .await?;
        app.prepare_elf_artifact(output.elf_path().to_path_buf(), true)
            .await?;
        crate::starry::build::postprocess_starry_artifact(
            app.workspace_root(),
            &request,
            &cargo,
            &output,
        )?;
    }
    Ok(())
}

fn resolve_workspace_config(
    case_dir: &Path,
    workspace_root: &Path,
    path: &Path,
) -> anyhow::Result<PathBuf> {
    let candidate = if case_dir.join(path).exists() {
        case_dir.join(path)
    } else {
        workspace_root.join(path)
    };
    let config = candidate
        .canonicalize()
        .with_context(|| format!("failed to resolve guest config {}", candidate.display()))?;
    ensure!(
        config.starts_with(workspace_root),
        "guest config escapes workspace"
    );
    Ok(config)
}

fn apply_build_env(
    target: &mut std::collections::HashMap<String, String>,
    explicit: &BTreeMap<String, String>,
    defaults: &BTreeMap<String, String>,
) {
    for (key, value) in defaults {
        let inherited = std::env::var(key).ok().filter(|v| !v.is_empty());
        target.insert(key.clone(), inherited.unwrap_or_else(|| value.clone()));
    }
    for (key, value) in explicit {
        target.insert(key.clone(), value.clone());
    }
}

fn expand_prepare_path(raw: &str, workspace_root: &Path, target_dir: &Path) -> PathBuf {
    let expanded = raw
        .replace("${workspace}", &workspace_root.to_string_lossy())
        .replace("${target_dir}", &target_dir.to_string_lossy());
    let path = PathBuf::from(expanded);
    if path.is_absolute() {
        path
    } else {
        workspace_root.join(path)
    }
}

pub(crate) struct AppGuestPreparation {
    pub(crate) manifest: PathBuf,
    pub(crate) host_prepare: bool,
    pub(crate) builds: Vec<PathBuf>,
}

/// Resolve the source files of declared preparation without running it.
pub(crate) fn describe_app_preparation(
    workspace_root: &Path,
    run_config: &Path,
) -> anyhow::Result<Option<AppGuestPreparation>> {
    let Some((manifest, builds)) = read_guest_build_manifest(run_config)? else {
        return Ok(None);
    };
    let directory = manifest
        .parent()
        .context("guest build manifest has no directory")?;
    if let Some(argv) = &builds.host_prepare {
        ensure!(
            argv.first().is_some_and(|program| !program.is_empty()),
            "{}: empty host_prepare",
            manifest.display()
        );
    }
    let build_configs = builds
        .arceos_build_configs
        .iter()
        .chain(builds.arceos_builds.iter().map(|spec| &spec.config))
        .chain(builds.starry_builds.iter().map(|spec| &spec.config))
        .map(|path| resolve_workspace_config(directory, workspace_root, path))
        .collect::<anyhow::Result<_>>()?;
    Ok(Some(AppGuestPreparation {
        manifest,
        host_prepare: builds.host_prepare.is_some(),
        builds: build_configs,
    }))
}

/// Reads `guest-builds.toml` or `prepare.toml` next to a run configuration.
///
/// A case without either file declares no preparation, so the caller continues
/// with the build configuration alone.
/// A preparation command can materialize VM configurations in the output tree.
/// Catalog queries must not run that command or require its outputs.
pub(crate) fn has_host_prepare(run_config: &Path) -> anyhow::Result<bool> {
    let Some(argv) = load_guest_builds(run_config)?.and_then(|builds| builds.host_prepare) else {
        return Ok(false);
    };
    ensure!(
        argv.first().is_some_and(|program| !program.is_empty()),
        "{}: empty host_prepare",
        run_config.display()
    );
    Ok(true)
}

fn load_guest_builds(run_config: &Path) -> anyhow::Result<Option<GuestBuilds>> {
    Ok(read_guest_build_manifest(run_config)?.map(|(_, builds)| builds))
}

fn read_guest_build_manifest(run_config: &Path) -> anyhow::Result<Option<(PathBuf, GuestBuilds)>> {
    let directory = run_config
        .parent()
        .context("run configuration has no directory")?;
    let guest_path = directory.join(GUEST_BUILDS_FILE);
    let prepare_path = directory.join(PREPARE_FILE);
    ensure!(
        !(guest_path.is_file() && prepare_path.is_file()),
        "case directory {} must not define both {GUEST_BUILDS_FILE} and {PREPARE_FILE}",
        directory.display()
    );
    let path = if guest_path.is_file() {
        guest_path
    } else if prepare_path.is_file() {
        prepare_path
    } else {
        return Ok(None);
    };
    let contents =
        fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    toml::from_str(&contents)
        .with_context(|| format!("invalid guest build list {}", path.display()))
        .map(|builds| Some((path, builds)))
}

/// Runs the resource preparation command a case declared, if any.
///
/// `None` means the case declared no preparation. The argv is spawned directly
/// from the workspace root, never through a shell, with
/// [`TARGET_DIR_ENV`] pointing at the absolute build target directory. A
/// non-zero exit status is an error, so a partially written resource directory
/// never reaches the kernel build or the boot payload.
fn run_host_prepare(
    workspace_root: &Path,
    target_dir: &Path,
    host_prepare: Option<&[String]>,
    unset_env: &[String],
    skip_env: Option<&str>,
    extra_env: &[(&str, String)],
) -> anyhow::Result<()> {
    let Some(argv) = host_prepare else {
        return Ok(());
    };
    if let Some(var) = skip_env
        && std::env::var(var)
            .ok()
            .is_some_and(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false"))
    {
        println!("skip host_prepare: {var} is set");
        return Ok(());
    }
    let (program, args) = argv
        .split_first()
        .context("host_prepare must contain a program and its arguments")?;
    ensure!(!program.is_empty(), "host_prepare program is empty");
    let target_dir = std::path::absolute(target_dir)
        .with_context(|| format!("failed to resolve target dir {}", target_dir.display()))?;
    println!("prepare case resources: {program}");
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(workspace_root)
        .env(TARGET_DIR_ENV, &target_dir);
    for key in unset_env {
        command.env_remove(key);
    }
    for (key, value) in extra_env {
        command.env(key, value);
    }
    let status = command
        .status()
        .with_context(|| format!("failed to run host_prepare `{program}`"))?;
    if !status.success() {
        bail!("host_prepare `{program}` failed with status {status}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::*;

    #[cfg(unix)]
    fn write_script(directory: &Path, name: &str, body: &str) -> (PathBuf, fs::File) {
        use std::os::unix::fs::PermissionsExt;

        let path = directory.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        // Model a writer retained by another child between fork and exec.
        // Executing this fresh inode directly then deterministically hits
        // ETXTBSY on Linux, even though its contents are already complete. Use
        // the existing shell as the executable and keep the fixture as data.
        let writer = fs::OpenOptions::new().write(true).open(&path).unwrap();
        (path, writer)
    }

    #[tokio::test]
    async fn case_preparation_checks_declared_guest_inputs_before_building() {
        let root = tempdir().unwrap();
        let run_config = root.path().join("qemu-aarch64.toml");

        assert!(load_guest_builds(&run_config).unwrap().is_none());
        run_host_prepare(root.path(), root.path(), None, &[], None, &[]).unwrap();
        assert!(
            fs::read_dir(root.path()).unwrap().next().is_none(),
            "a case that declares nothing must not run anything"
        );

        fs::create_dir(root.path().join("src")).unwrap();
        fs::write(root.path().join("src/lib.rs"), "").unwrap();
        fs::write(
            root.path().join("Cargo.toml"),
            "[package]\nname = 'guest-fixture'\nversion = '0.1.0'\nedition = '2024'\n[workspace]\n",
        )
        .unwrap();
        let target_dir = root.path().join("build-output");
        let mut app = AppContext::from_workspace_root(root.path(), Some(&target_dir)).unwrap();
        let snapshot_path =
            crate::context::axbuild_tmp_dir(root.path()).join(crate::context::ARCEOS_SNAPSHOT_FILE);
        fs::create_dir_all(snapshot_path.parent().unwrap()).unwrap();
        let snapshot = b"package = 'guest-fixture'\ntarget = 'aarch64-unknown-none-softfloat'\n";
        fs::write(&snapshot_path, snapshot).unwrap();
        fs::write(
            root.path().join(GUEST_BUILDS_FILE),
            "arceos_build_configs = ['guest.toml']\n",
        )
        .unwrap();
        for input in [
            "package = 'guest-fixture'\nto_bin = true\n",
            "target = 'aarch64-unknown-none-softfloat'\nto_bin = true\n",
            "preset = 'qemu-aarch64'\nto_bin = true\n",
        ] {
            fs::write(root.path().join("guest.toml"), input).unwrap();
            let error = prepare(&mut app, &run_config).await.unwrap_err();
            assert!(
                format!("{error:#}").contains("test guest config must declare package and target"),
                "{error:#}"
            );
            assert_eq!(fs::read(&snapshot_path).unwrap(), snapshot.to_vec());
            assert!(
                !target_dir.exists(),
                "invalid guest input must not start Cargo"
            );
        }

        // A stale destination cannot satisfy an incompatible guest build.
        fs::write(
            root.path().join(GUEST_BUILDS_FILE),
            "[[arceos_builds]]\nconfig='guest.toml'\npackage='guest-fixture'\noutput_elf_env='\
             IMAGE'\n",
        )
        .unwrap();
        fs::write(
            root.path().join("guest.toml"),
            "target='aarch64-unknown-none-softfloat'\n",
        )
        .unwrap();
        let mut first = Cargo::default();
        resolve_arceos_qemu(&app, &run_config, "aarch64", &mut first).unwrap();
        let mut second = Cargo::default();
        let builds = resolve_arceos_qemu(&app, &run_config, "riscv64", &mut second)
            .unwrap()
            .unwrap();
        let previous = Path::new(&second.env["IMAGE"]);
        assert_ne!(first.env["IMAGE"], second.env["IMAGE"]);
        assert!(previous.starts_with(&target_dir) && !target_dir.exists());
        fs::create_dir_all(previous.parent().unwrap()).unwrap();
        fs::write(previous, b"stale").unwrap();
        let error = prepare_builds(
            &mut app,
            &run_config,
            &[],
            builds,
            Some(("riscv64", &second)),
        )
        .await
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("riscv64gc-unknown-none-elf"),
            "{error:#}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn declared_preparation_runs_from_the_workspace_root_with_the_absolute_target_dir() {
        let root = tempdir().unwrap();
        let workspace = root.path().join("workspace");
        let target_dir = root.path().join("workspace/target");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(&target_dir).unwrap();
        let (script, _writer) = write_script(
            &workspace,
            "prepare.sh",
            concat!(
                "printf '%s' \"$AXBUILD_TARGET_DIR\" > target-dir.txt\n",
                "printf '%s' \"$PWD\" > pwd.txt\n",
                "printf '%s' \"$1\" > arg.txt\n",
            ),
        );
        // Declaring only `host_prepare` keeps the other sidecar field optional.
        fs::write(
            workspace.join(GUEST_BUILDS_FILE),
            format!(
                "host_prepare = [\"/bin/sh\", \"{}\", \"extra\"]\n",
                script.display()
            ),
        )
        .unwrap();
        let run_config = workspace.join("qemu-aarch64.toml");
        let builds = load_guest_builds(&run_config).unwrap().unwrap();

        run_host_prepare(
            &workspace,
            &target_dir,
            builds.host_prepare.as_deref(),
            &builds.host_prepare_unset_env,
            builds.host_prepare_skip_env.as_deref(),
            &[],
        )
        .unwrap();

        assert_eq!(
            fs::read_to_string(workspace.join("target-dir.txt")).unwrap(),
            target_dir.display().to_string()
        );
        // The shell reports the resolved working directory, which may differ
        // from the temporary directory spelling on hosts with symlinked
        // temporary roots.
        assert_eq!(
            fs::read_to_string(workspace.join("pwd.txt")).unwrap(),
            fs::canonicalize(&workspace).unwrap().display().to_string()
        );
        assert_eq!(
            fs::read_to_string(workspace.join("arg.txt")).unwrap(),
            "extra"
        );
    }

    #[cfg(unix)]
    #[test]
    fn failed_preparation_is_reported_instead_of_reading_partial_resources() {
        let root = tempdir().unwrap();
        let workspace = root.path().join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let (script, _writer) = write_script(
            &workspace,
            "prepare.sh",
            "printf 'partial' > resources.bin\nexit 3\n",
        );
        fs::write(
            workspace.join(GUEST_BUILDS_FILE),
            format!("host_prepare = [\"/bin/sh\", \"{}\"]\n", script.display()),
        )
        .unwrap();
        let run_config = workspace.join("qemu-aarch64.toml");
        let builds = load_guest_builds(&run_config).unwrap().unwrap();

        let error = run_host_prepare(
            &workspace,
            &workspace.join("target"),
            builds.host_prepare.as_deref(),
            &builds.host_prepare_unset_env,
            builds.host_prepare_skip_env.as_deref(),
            &[],
        )
        .unwrap_err();

        assert!(error.to_string().contains("/bin/sh"));
        assert!(error.to_string().contains("exit status: 3"));
        assert_eq!(
            fs::read(workspace.join("resources.bin")).unwrap(),
            b"partial"
        );
    }

    #[test]
    fn load_guest_builds_accepts_prepare_toml_and_rejects_both_files() {
        let root = tempdir().unwrap();
        let run_config = root.path().join("qemu-aarch64.toml");
        fs::write(
            root.path().join(PREPARE_FILE),
            "host_prepare = [\"true\"]\nhost_prepare_unset_env = [\"CC\"]\n",
        )
        .unwrap();
        let builds = load_guest_builds(&run_config).unwrap().unwrap();
        assert_eq!(
            builds.host_prepare.as_deref(),
            Some(&["true".to_string()][..])
        );
        assert_eq!(builds.host_prepare_unset_env, vec!["CC"]);

        fs::write(
            root.path().join(GUEST_BUILDS_FILE),
            "arceos_build_configs = []\n",
        )
        .unwrap();
        let err = load_guest_builds(&run_config).unwrap_err();
        assert!(err.to_string().contains("must not define both"));
    }

    #[test]
    fn expand_prepare_path_substitutes_workspace_and_target_dir() {
        let ws = Path::new("/ws");
        let target = Path::new("/ws/custom-target");
        assert_eq!(
            expand_prepare_path("${target_dir}/foo.bin", ws, target),
            PathBuf::from("/ws/custom-target/foo.bin")
        );
        assert_eq!(
            expand_prepare_path("${workspace}/bar.bin", ws, target),
            PathBuf::from("/ws/bar.bin")
        );
    }
}
