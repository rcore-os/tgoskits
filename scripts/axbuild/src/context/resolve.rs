use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow};
use ax_config::{RuntimeEnv, RuntimeValues, resolve_runtime};

use super::{
    AppContext, ArceosCommandSnapshot, AxvisorCliArgs, AxvisorCommandSnapshot, BuildCliArgs,
    QemuSnapshot, RequestEnvironment, ResolvedAxvisorRequest, ResolvedBuildRequest,
    ResolvedStarryRequest, STARRY_PACKAGE, StarryCliArgs, StarryCommandSnapshot, UbootSnapshot,
    resolve_arceos_arch_and_target, resolve_axvisor_arch_and_target,
    resolve_starry_arch_and_target,
};
use crate::{
    arceos::{cbuild::AX_LIBC_PACKAGE, config::ArceosConfig},
    axvisor::config::AxvisorConfig,
    build::{BuildConfiguration, ConfigInput, FileFields, load_config_input},
    starry::config::StarryConfig,
};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ResolvedCommandPaths {
    qemu_config: Option<PathBuf>,
    uboot_config: Option<PathBuf>,
}

impl ResolvedCommandPaths {
    fn to_snapshots(&self, workspace_root: &Path) -> (QemuSnapshot, UbootSnapshot) {
        (
            QemuSnapshot {
                qemu_config: self
                    .qemu_config
                    .as_deref()
                    .map(|path| snapshot_path_value(workspace_root, path)),
            },
            UbootSnapshot {
                uboot_config: self
                    .uboot_config
                    .as_deref()
                    .map(|path| snapshot_path_value(workspace_root, path)),
            },
        )
    }
}

struct CommonCliSelectors<'a> {
    preset: Option<&'a str>,
    config: Option<&'a Path>,
    arch: Option<&'a str>,
    target: Option<&'a str>,
    smp: Option<usize>,
}

struct SavedSelectors<'a> {
    preset: Option<&'a str>,
    config: Option<&'a Path>,
    arch: Option<&'a str>,
    target: Option<&'a str>,
    smp: Option<usize>,
}

struct CommonResolvedInput<T> {
    input: ConfigInput<T>,
    arch: String,
    target: String,
    smp: Option<usize>,
    runtime_env: RuntimeEnv,
    environment_features: Vec<String>,
    inherit: bool,
}

type ArchTargetResolver = fn(Option<String>, Option<String>) -> anyhow::Result<(String, String)>;

#[derive(Clone, Copy)]
enum ArceosDefault {
    RequireApplication,
    QemuHello,
}

impl AppContext {
    pub(crate) fn prepare_arceos_request(
        &self,
        cli: BuildCliArgs,
        qemu_config: Option<PathBuf>,
        uboot_config: Option<PathBuf>,
    ) -> anyhow::Result<(ResolvedBuildRequest, ArceosCommandSnapshot)> {
        self.resolve_arceos_request(
            cli,
            None,
            qemu_config,
            uboot_config,
            ArceosDefault::RequireApplication,
            |_, _| Ok(()),
        )
    }

    pub(crate) fn prepare_arceos_qemu_request(
        &self,
        cli: BuildCliArgs,
        qemu_config: Option<PathBuf>,
    ) -> anyhow::Result<(ResolvedBuildRequest, ArceosCommandSnapshot)> {
        self.resolve_arceos_request(
            cli,
            None,
            qemu_config,
            None,
            ArceosDefault::QemuHello,
            |_, _| Ok(()),
        )
    }

    pub(crate) fn prepare_arceos_request_with_input_check(
        &self,
        cli: BuildCliArgs,
        qemu_config: Option<PathBuf>,
        uboot_config: Option<PathBuf>,
        input_check: impl FnOnce(&ArceosConfig, FileFields) -> anyhow::Result<()>,
    ) -> anyhow::Result<(ResolvedBuildRequest, ArceosCommandSnapshot)> {
        self.resolve_arceos_request(
            cli,
            None,
            qemu_config,
            uboot_config,
            ArceosDefault::RequireApplication,
            input_check,
        )
    }

    pub(crate) fn prepare_arceos_request_from_input(
        &self,
        cli: BuildCliArgs,
        input: ConfigInput<ArceosConfig>,
        environment: RequestEnvironment,
        qemu_config: Option<PathBuf>,
        uboot_config: Option<PathBuf>,
    ) -> anyhow::Result<(ResolvedBuildRequest, ArceosCommandSnapshot)> {
        self.resolve_arceos_request(
            cli,
            Some((input, environment)),
            qemu_config,
            uboot_config,
            ArceosDefault::RequireApplication,
            |_, _| Ok(()),
        )
    }

    fn resolve_common_input<T: BuildConfiguration>(
        &self,
        cli: CommonCliSelectors<'_>,
        saved: SavedSelectors<'_>,
        allow_inherit: bool,
        provided: Option<(ConfigInput<T>, RequestEnvironment)>,
        resolve_arch_target: ArchTargetResolver,
        input_check: impl FnOnce(&T, FileFields) -> anyhow::Result<()>,
    ) -> anyhow::Result<CommonResolvedInput<T>> {
        let (provided, environment) = match provided {
            Some((input, environment)) => (Some(input), environment),
            None => (None, RequestEnvironment::capture()?),
        };
        let inherit = allow_inherit
            && provided.is_none()
            && cli.preset.is_none()
            && cli.config.is_none()
            && cli.arch.is_none()
            && cli.target.is_none();
        let path = cli
            .config
            .or_else(|| inherit.then_some(saved.config).flatten());
        let preset = cli
            .preset
            .or_else(|| inherit.then_some(saved.preset).flatten());
        let input: ConfigInput<T> = match provided {
            Some(input) => {
                input.check_preset(cli.preset)?;
                input
            }
            None => self.load_request_input(path, preset)?,
        };
        input_check(&input.config, input.file_fields)?;
        input.check_selectors(cli.target, cli.arch)?;
        let (arch, target) = resolve_arch_target(
            cli.arch.map(str::to_owned).or_else(|| {
                (inherit && cli.target.is_none() && input.config.common().target.is_none())
                    .then(|| saved.arch.map(str::to_owned))
                    .flatten()
            }),
            cli.target
                .map(str::to_owned)
                .or_else(|| input.config.common().target.clone())
                .or_else(|| {
                    (inherit && cli.arch.is_none())
                        .then(|| saved.target.map(str::to_owned))
                        .flatten()
                }),
        )?;
        let smp = cli.smp.or_else(|| inherit.then_some(saved.smp).flatten());
        Ok(CommonResolvedInput {
            input,
            arch,
            target,
            smp,
            runtime_env: environment.runtime,
            environment_features: environment.features,
            inherit,
        })
    }

    fn resolve_arceos_request(
        &self,
        cli: BuildCliArgs,
        provided: Option<(ConfigInput<ArceosConfig>, RequestEnvironment)>,
        qemu_config: Option<PathBuf>,
        uboot_config: Option<PathBuf>,
        default: ArceosDefault,
        input_check: impl FnOnce(&ArceosConfig, FileFields) -> anyhow::Result<()>,
    ) -> anyhow::Result<(ResolvedBuildRequest, ArceosCommandSnapshot)> {
        let saved = ArceosCommandSnapshot::load(self.workspace_root())?;
        let mut common = self.resolve_common_input(
            CommonCliSelectors {
                preset: cli.preset.as_deref(),
                config: cli.config.as_deref(),
                arch: cli.arch.as_deref(),
                target: cli.target.as_deref(),
                smp: cli.smp,
            },
            SavedSelectors {
                preset: saved.preset.as_deref(),
                config: saved.config.as_deref(),
                arch: saved.arch.as_deref(),
                target: saved.target.as_deref(),
                smp: saved.smp,
            },
            cli.package.is_none(),
            provided,
            resolve_arceos_arch_and_target,
            input_check,
        )?;

        let package = cli
            .package
            .clone()
            .or(common.input.config.package.clone())
            .or_else(|| common.inherit.then(|| saved.package.clone()).flatten());
        if package.is_none()
            && common.input.config.app_c.is_none()
            && matches!(default, ArceosDefault::QemuHello)
        {
            common.input.select_default_qemu(&common.target)?;
        }
        let package = package
            .or(common.input.config.package.clone())
            .or_else(|| {
                common
                    .input
                    .config
                    .app_c
                    .as_ref()
                    .map(|_| AX_LIBC_PACKAGE.to_owned())
            })
            .ok_or_else(|| {
                anyhow!(
                    "missing ArceOS package; pass `--package`, select `--preset`, or set \
                     `package` in a custom TOML"
                )
            })?;
        let paths = self.resolve_runtime_paths(
            qemu_config,
            common
                .inherit
                .then_some(saved.qemu.qemu_config.as_ref())
                .flatten(),
            uboot_config,
            common
                .inherit
                .then_some(saved.uboot.uboot_config.as_ref())
                .flatten(),
        );
        let mut config = common.input.config;
        config.package = Some(package.clone());
        apply_common_overrides(
            &mut config.common,
            &common.target,
            &common.environment_features,
            common.smp,
        )?;
        config.validate()?;
        if let Some(app_c) = &config.app_c {
            let base = if common.input.file_fields.app_c {
                common
                    .input
                    .source
                    .path()
                    .and_then(Path::parent)
                    .context("app-c file source has no parent")?
            } else {
                self.workspace_root()
            };
            let app_c = std::path::absolute(base.join(app_c))?;
            config.app_c = Some(crate::arceos::build::resolve_app_c_dir(&app_c)?);
        }
        crate::build::validate_features(&config.common)?;
        let runtime = resolve_common_runtime(&config.common, &common.runtime_env)?;
        let (qemu, uboot) = paths.to_snapshots(self.workspace_root());
        let snapshot = ArceosCommandSnapshot {
            preset: common.input.selection_preset,
            config: common
                .input
                .source
                .path()
                .map(|path| snapshot_path_value(self.workspace_root(), path)),
            package: Some(package.clone()),
            arch: Some(common.arch.clone()),
            target: Some(common.target.clone()),
            smp: common.smp,
            qemu,
            uboot,
        };
        let request = ResolvedBuildRequest {
            package,
            arch: common.arch,
            target: common.target,
            smp: common.smp,
            debug: cli.debug,
            source: common.input.source,
            config,
            runtime,
            runtime_env: common.runtime_env,
            environment_features: common.environment_features,
            qemu_config: paths.qemu_config,
            uboot_config: paths.uboot_config,
        };
        Ok((request, snapshot))
    }

    pub(crate) fn store_arceos_snapshot(
        &self,
        snapshot: &ArceosCommandSnapshot,
    ) -> anyhow::Result<PathBuf> {
        snapshot.store(self.workspace_root())
    }

    pub(crate) fn prepare_starry_request(
        &self,
        cli: StarryCliArgs,
        qemu_config: Option<PathBuf>,
        uboot_config: Option<PathBuf>,
    ) -> anyhow::Result<(ResolvedStarryRequest, StarryCommandSnapshot)> {
        self.resolve_starry_request(cli, None, qemu_config, uboot_config)
    }

    pub(crate) fn prepare_starry_request_from_input(
        &self,
        cli: StarryCliArgs,
        input: ConfigInput<StarryConfig>,
        environment: RequestEnvironment,
        qemu_config: Option<PathBuf>,
        uboot_config: Option<PathBuf>,
    ) -> anyhow::Result<(ResolvedStarryRequest, StarryCommandSnapshot)> {
        self.resolve_starry_request(cli, Some((input, environment)), qemu_config, uboot_config)
    }

    fn resolve_starry_request(
        &self,
        cli: StarryCliArgs,
        provided: Option<(ConfigInput<StarryConfig>, RequestEnvironment)>,
        qemu_config: Option<PathBuf>,
        uboot_config: Option<PathBuf>,
    ) -> anyhow::Result<(ResolvedStarryRequest, StarryCommandSnapshot)> {
        let saved = StarryCommandSnapshot::load(self.workspace_root())?;
        let mut common = self.resolve_common_input(
            CommonCliSelectors {
                preset: cli.preset.as_deref(),
                config: cli.config.as_deref(),
                arch: cli.arch.as_deref(),
                target: cli.target.as_deref(),
                smp: cli.smp,
            },
            SavedSelectors {
                preset: saved.preset.as_deref(),
                config: saved.config.as_deref(),
                arch: saved.arch.as_deref(),
                target: saved.target.as_deref(),
                smp: saved.smp,
            },
            true,
            provided,
            resolve_starry_arch_and_target,
            |_, _| Ok(()),
        )?;
        common.input.select_default_qemu(&common.target)?;
        let paths = self.resolve_runtime_paths(
            qemu_config,
            common
                .inherit
                .then_some(saved.qemu.qemu_config.as_ref())
                .flatten(),
            uboot_config,
            common
                .inherit
                .then_some(saved.uboot.uboot_config.as_ref())
                .flatten(),
        );
        let mut config = common.input.config;
        apply_common_overrides(
            &mut config.common,
            &common.target,
            &common.environment_features,
            common.smp,
        )?;
        config.validate()?;
        crate::build::validate_features(&config.common)?;
        config.validate_resources(self.workspace_root())?;
        let runtime = resolve_common_runtime(&config.common, &common.runtime_env)?;
        let (qemu, uboot) = paths.to_snapshots(self.workspace_root());
        let snapshot = StarryCommandSnapshot {
            preset: common.input.selection_preset,
            config: common
                .input
                .source
                .path()
                .map(|path| snapshot_path_value(self.workspace_root(), path)),
            arch: Some(common.arch.clone()),
            target: Some(common.target.clone()),
            smp: common.smp,
            qemu,
            uboot,
        };
        let request = ResolvedStarryRequest {
            package: STARRY_PACKAGE.to_owned(),
            arch: common.arch,
            target: common.target,
            smp: common.smp,
            debug: cli.debug,
            source: common.input.source,
            config,
            runtime,
            runtime_env: common.runtime_env,
            environment_features: common.environment_features,
            qemu_config: paths.qemu_config,
            uboot_config: paths.uboot_config,
        };
        Ok((request, snapshot))
    }

    pub(crate) fn store_starry_snapshot(
        &self,
        snapshot: &StarryCommandSnapshot,
    ) -> anyhow::Result<PathBuf> {
        snapshot.store(self.workspace_root())
    }

    pub(crate) fn prepare_axvisor_request(
        &self,
        cli: AxvisorCliArgs,
        qemu_config: Option<PathBuf>,
        uboot_config: Option<PathBuf>,
    ) -> anyhow::Result<(ResolvedAxvisorRequest, AxvisorCommandSnapshot)> {
        let saved = AxvisorCommandSnapshot::load(self.workspace_root())?;
        let mut common = self.resolve_common_input::<AxvisorConfig>(
            CommonCliSelectors {
                preset: cli.preset.as_deref(),
                config: cli.config.as_deref(),
                arch: cli.arch.as_deref(),
                target: cli.target.as_deref(),
                smp: cli.smp,
            },
            SavedSelectors {
                preset: saved.preset.as_deref(),
                config: saved.config.as_deref(),
                arch: saved.arch.as_deref(),
                target: saved.target.as_deref(),
                smp: saved.smp,
            },
            true,
            None,
            resolve_axvisor_arch_and_target,
            |_, _| Ok(()),
        )?;
        common.input.select_default_qemu(&common.target)?;
        let inherit_runtime = common.inherit && cli.vmconfigs.is_empty();
        let paths = self.resolve_runtime_paths(
            qemu_config,
            inherit_runtime
                .then_some(saved.qemu.qemu_config.as_ref())
                .flatten(),
            uboot_config,
            inherit_runtime
                .then_some(saved.uboot.uboot_config.as_ref())
                .flatten(),
        );
        let vmconfigs = if !cli.vmconfigs.is_empty() {
            self.resolve_workspace_paths(cli.vmconfigs.iter())
        } else if inherit_runtime {
            self.resolve_workspace_paths(saved.vmconfigs.iter())
        } else {
            Vec::new()
        };
        let mut config = common.input.config;
        if !vmconfigs.is_empty() {
            config.vm_configs.clone_from(&vmconfigs);
        }
        apply_common_overrides(
            &mut config.common,
            &common.target,
            &common.environment_features,
            common.smp,
        )?;
        config.validate()?;
        crate::axvisor::build::validate_workspace_features(&config, self.workspace_metadata())?;
        crate::build::validate_features(&config.common)?;
        let runtime = resolve_common_runtime(&config.common, &common.runtime_env)?;
        let (qemu, uboot) = paths.to_snapshots(self.workspace_root());
        let snapshot = AxvisorCommandSnapshot {
            preset: common.input.selection_preset,
            config: common
                .input
                .source
                .path()
                .map(|path| snapshot_path_value(self.workspace_root(), path)),
            arch: Some(common.arch.clone()),
            target: Some(common.target.clone()),
            smp: common.smp,
            vmconfigs: vmconfigs
                .iter()
                .map(|path| snapshot_path_value(self.workspace_root(), path))
                .collect(),
            qemu,
            uboot,
        };
        let request = ResolvedAxvisorRequest {
            package: crate::axvisor::build::AXVISOR_PACKAGE.to_owned(),
            axvisor_dir: self.workspace_root().join("os/axvisor"),
            arch: common.arch,
            target: common.target,
            smp: common.smp,
            debug: cli.debug,
            source: common.input.source,
            config,
            runtime,
            runtime_env: common.runtime_env,
            environment_features: common.environment_features,
            qemu_config: paths.qemu_config,
            uboot_config: paths.uboot_config,
            vmconfigs,
        };
        Ok((request, snapshot))
    }

    pub(crate) fn store_axvisor_snapshot(
        &self,
        snapshot: &AxvisorCommandSnapshot,
    ) -> anyhow::Result<PathBuf> {
        snapshot.store(self.workspace_root())
    }

    fn load_request_input<T: BuildConfiguration>(
        &self,
        path: Option<&Path>,
        preset: Option<&str>,
    ) -> anyhow::Result<ConfigInput<T>> {
        load_config_input(self.workspace_root(), path, preset).with_context(|| {
            "resolve build selection; use `--preset <name>` or explicit `defconfig <name>` to \
             replace an obsolete saved template"
        })
    }

    fn resolve_runtime_paths(
        &self,
        qemu_config: Option<PathBuf>,
        snapshot_qemu: Option<&PathBuf>,
        uboot_config: Option<PathBuf>,
        snapshot_uboot: Option<&PathBuf>,
    ) -> ResolvedCommandPaths {
        ResolvedCommandPaths {
            qemu_config: qemu_config
                .or_else(|| resolve_snapshot_path(self.workspace_root(), snapshot_qemu)),
            uboot_config: uboot_config
                .or_else(|| resolve_snapshot_path(self.workspace_root(), snapshot_uboot)),
        }
    }

    fn resolve_workspace_paths<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a PathBuf>,
    ) -> Vec<PathBuf> {
        paths
            .into_iter()
            .map(|path| self.workspace_root().join(path))
            .collect()
    }
}

fn apply_common_overrides(
    common: &mut ax_config::CommonConfig,
    target: &str,
    environment_features: &[String],
    smp: Option<usize>,
) -> anyhow::Result<()> {
    common.target = Some(target.to_owned());
    crate::build::apply_makefile_features(common, environment_features)?;
    if let Some(smp) = smp {
        common.max_cpu_num = Some(smp);
    }
    Ok(())
}

fn resolve_common_runtime(
    common: &ax_config::CommonConfig,
    runtime_env: &RuntimeEnv,
) -> anyhow::Result<RuntimeValues> {
    Ok(resolve_runtime(
        common.max_cpu_num,
        common.runtime,
        runtime_env,
    )?)
}

pub(crate) fn resolve_snapshot_path(root: &Path, path: Option<&PathBuf>) -> Option<PathBuf> {
    path.map(|path| root.join(path))
}

pub(crate) fn snapshot_path_value(root: &Path, path: &Path) -> PathBuf {
    path.strip_prefix(root)
        .map(PathBuf::from)
        .unwrap_or_else(|_| path.to_path_buf())
}
