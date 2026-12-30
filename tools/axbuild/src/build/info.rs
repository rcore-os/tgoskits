use std::collections::VecDeque;

use anyhow::bail;

use super::*;

pub(crate) fn env_truthy(env: &HashMap<String, String>, key: &str) -> bool {
    env.get(key).is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "y" | "yes" | "1" | "true" | "on"
        )
    })
}

pub(crate) fn toolchain_rustflags(env: &HashMap<String, String>) -> Vec<String> {
    let mut flags = Vec::new();
    let dwarf = env_truthy(env, "DWARF");
    let backtrace = env_truthy(env, "BACKTRACE") || dwarf;

    if dwarf {
        flags.push("-Cdebuginfo=2".to_string());
        flags.push("-Cstrip=none".to_string());
    }

    if backtrace {
        flags.push("-Cforce-frame-pointers=yes".to_string());
    }

    flags
}

enum FeatureResolutionEvent {
    ActivatePackage {
        package: String,
        include_default: bool,
        features: Vec<String>,
    },
    EnableDependency {
        owner: String,
        dependency: String,
        feature: Option<String>,
    },
    EnableFeature {
        package: String,
        feature: String,
    },
}

fn dependency_for<'a>(package: &'a Package, name: &str) -> Option<&'a cargo_metadata::Dependency> {
    package.dependencies.iter().find(|dependency| {
        dependency.kind == cargo_metadata::DependencyKind::Normal
            && (dependency.name == name
                || dependency.rename.as_deref() == Some(name)
                || (name == "axlibc" && dependency.name == "ax-libc"))
    })
}

fn dependency_package_name(
    metadata: &Metadata,
    dependency: &cargo_metadata::Dependency,
) -> Option<String> {
    let candidates = [
        dependency.name.as_str(),
        dependency.rename.as_deref().unwrap_or(""),
    ];
    candidates.into_iter().find_map(|candidate| {
        metadata
            .packages
            .iter()
            .find(|package| {
                metadata.workspace_members.contains(&package.id) && package.name == candidate
            })
            .map(|package| package.name.to_string())
    })
}

fn feature_resolution_reaches(
    package: &str,
    metadata: &Metadata,
    requested_features: &[String],
    include_default_features: bool,
    mut matches: impl FnMut(&str, &str) -> bool,
) -> anyhow::Result<bool> {
    let mut events = VecDeque::from([FeatureResolutionEvent::ActivatePackage {
        package: package.to_string(),
        include_default: include_default_features,
        features: requested_features.to_vec(),
    }]);
    let mut activated_packages = HashSet::new();
    let mut activated_dependencies = HashSet::new();
    let mut visited_features = HashSet::new();

    while let Some(event) = events.pop_front() {
        match event {
            FeatureResolutionEvent::ActivatePackage {
                package,
                include_default,
                features,
            } => {
                let package_info = workspace_package(metadata, &package)?;
                if activated_packages.insert(package.clone()) {
                    if include_default && package_info.features.contains_key("default") {
                        events.push_back(FeatureResolutionEvent::EnableFeature {
                            package: package.clone(),
                            feature: "default".to_string(),
                        });
                    }
                    for dependency in package_info.dependencies.iter().filter(|dependency| {
                        dependency.kind == cargo_metadata::DependencyKind::Normal
                            && !dependency.optional
                    }) {
                        events.push_back(FeatureResolutionEvent::EnableDependency {
                            owner: package.clone(),
                            dependency: dependency.name.clone(),
                            feature: None,
                        });
                    }
                }
                for feature in features {
                    if package_info.features.contains_key(&feature) {
                        events.push_back(FeatureResolutionEvent::EnableFeature {
                            package: package.clone(),
                            feature,
                        });
                    } else if let Some((dependency, feature)) = feature.split_once('/') {
                        events.push_back(FeatureResolutionEvent::EnableDependency {
                            owner: package.clone(),
                            dependency: dependency.to_string(),
                            feature: Some(feature.to_string()),
                        });
                    } else if dependency_for(package_info, &feature).is_some() {
                        events.push_back(FeatureResolutionEvent::EnableDependency {
                            owner: package.clone(),
                            dependency: feature,
                            feature: None,
                        });
                    }
                }
            }
            FeatureResolutionEvent::EnableDependency {
                owner,
                dependency,
                feature,
            } => {
                let owner_info = workspace_package(metadata, &owner)?;
                let optional_feature = dependency.ends_with('?');
                let dependency_name = dependency.trim_end_matches('?');
                let Some(dependency_info) = dependency_for(owner_info, dependency_name) else {
                    continue;
                };
                let dependency_key = (owner.clone(), dependency_name.to_string());
                if optional_feature && !activated_dependencies.contains(&dependency_key) {
                    continue;
                }
                let Some(dependency_package) = dependency_package_name(metadata, dependency_info)
                else {
                    continue;
                };
                if activated_dependencies.insert(dependency_key) {
                    events.push_back(FeatureResolutionEvent::ActivatePackage {
                        package: dependency_package.clone(),
                        include_default: dependency_info.uses_default_features,
                        features: dependency_info.features.clone(),
                    });
                }
                if let Some(feature) = feature {
                    events.push_back(FeatureResolutionEvent::EnableFeature {
                        package: dependency_package,
                        feature,
                    });
                }
            }
            FeatureResolutionEvent::EnableFeature { package, feature } => {
                if matches(&package, &feature) {
                    return Ok(true);
                }
                if !visited_features.insert((package.clone(), feature.clone())) {
                    continue;
                }
                let package_info = workspace_package(metadata, &package)?;
                let Some(values) = package_info.features.get(&feature) else {
                    continue;
                };
                for value in values {
                    if let Some(dependency) = value.strip_prefix("dep:") {
                        events.push_back(FeatureResolutionEvent::EnableDependency {
                            owner: package.clone(),
                            dependency: dependency.to_string(),
                            feature: None,
                        });
                    } else if let Some((dependency, feature)) = value.split_once('/') {
                        events.push_back(FeatureResolutionEvent::EnableDependency {
                            owner: package.clone(),
                            dependency: dependency.to_string(),
                            feature: Some(feature.to_string()),
                        });
                    } else if package_info.features.contains_key(value) {
                        events.push_back(FeatureResolutionEvent::EnableFeature {
                            package: package.clone(),
                            feature: value.clone(),
                        });
                    } else if dependency_for(package_info, value).is_some() {
                        events.push_back(FeatureResolutionEvent::EnableDependency {
                            owner: package.clone(),
                            dependency: value.clone(),
                            feature: None,
                        });
                    }
                }
            }
        }
    }
    Ok(false)
}

/// Returns whether Cargo's default and requested package features select an MMU-backed
/// ArceOS dependency. This closes the gap between Cargo's feature resolver and the
/// explicit `CommonConfig.features` list used to construct rustflags.
pub(crate) fn package_enables_mmu(
    package: &str,
    metadata: &Metadata,
    requested_features: &[String],
) -> anyhow::Result<bool> {
    package_enables_mmu_with_defaults(package, metadata, requested_features, true)
}

pub(crate) fn package_enables_mmu_with_defaults(
    package: &str,
    metadata: &Metadata,
    requested_features: &[String],
    include_default_features: bool,
) -> anyhow::Result<bool> {
    package_enables_feature(
        package,
        metadata,
        requested_features,
        include_default_features,
        "ax-runtime",
        "paging",
    )
}

/// Returns whether the resolved package feature graph enables `package/feature`.
pub(crate) fn package_enables_feature(
    package: &str,
    metadata: &Metadata,
    requested_features: &[String],
    include_default_features: bool,
    target_package: &str,
    target_feature: &str,
) -> anyhow::Result<bool> {
    feature_resolution_reaches(
        package,
        metadata,
        requested_features,
        include_default_features,
        |candidate_package, candidate_feature| {
            candidate_package == target_package && candidate_feature == target_feature
        },
    )
}

/// Returns whether the selected package feature graph enables the MMU provider.
pub(crate) fn package_mmu_enabled(
    package: &str,
    metadata: &Metadata,
    features: &[String],
    include_default_features: bool,
) -> anyhow::Result<bool> {
    package_enables_mmu_with_defaults(package, metadata, features, include_default_features)
}

fn package_mmu_feature_marker(
    package: &str,
    metadata: &Metadata,
) -> anyhow::Result<Option<String>> {
    let package = workspace_package(metadata, package)?;
    if package.features.contains_key("paging") {
        return Ok(Some("paging".to_string()));
    }
    for dependency in ["arceos", "ax-std", "ax-runtime", "ax-libc", "axlibc"] {
        if package
            .dependencies
            .iter()
            .any(|candidate| candidate.name == dependency)
        {
            return Ok(Some(format!("{dependency}/paging")));
        }
    }
    Ok(None)
}

pub(crate) fn toolchain_rustflags_for_mmu(
    env: &HashMap<String, String>,
    mmu_enabled: bool,
) -> Vec<String> {
    let mut flags = toolchain_rustflags(env);
    if mmu_enabled {
        flags.push("-Zstack-protector=strong".to_string());
    }
    flags
}

/// Appends rustc arguments without changing Cargo's active rustflags source.
///
/// Environment sources stay environment sources. Target-specific config stays
/// target-specific so linker, relocation, and platform flags continue to merge
/// with command-specific test, coverage, or profiling arguments.
pub(crate) fn append_cargo_rustflags(cargo: &mut Cargo, flags: &[&str]) {
    append_cargo_rustflags_from(cargo, flags, None);
}

pub(crate) fn append_cargo_rustflags_with_files(
    cargo: &mut Cargo,
    flags: &[&str],
    files: &BuildFiles,
) {
    let source = cargo
        .extra_config
        .as_deref()
        .and_then(|path| files.contents(Path::new(path)))
        .map(str::to_owned);
    append_cargo_rustflags_from(cargo, flags, source.as_deref());
}

fn append_cargo_rustflags_from(cargo: &mut Cargo, flags: &[&str], source: Option<&str>) {
    const ENCODED_KEY: &str = "CARGO_ENCODED_RUSTFLAGS";
    const PLAIN_KEY: &str = "RUSTFLAGS";
    const BUILD_KEY: &str = "CARGO_BUILD_RUSTFLAGS";

    if flags.is_empty() {
        return;
    }

    // Cargo selects exactly one rustflags source. Extend the active environment
    // source when one exists; otherwise remain in the target-specific config
    // source so linker and platform flags continue to participate.
    if let Some(mut value) = effective_cargo_env(cargo, ENCODED_KEY) {
        append_encoded_rustflag_sequence(&mut value, flags);
        cargo.env.insert(ENCODED_KEY.to_string(), value);
        return;
    }

    if let Some(value) = effective_cargo_env(cargo, PLAIN_KEY) {
        let mut active_flags = value.split_whitespace().map(ToOwned::to_owned).collect();
        append_rustflag_sequence(&mut active_flags, flags);
        cargo.env.remove(PLAIN_KEY);
        cargo
            .env
            .insert(ENCODED_KEY.to_string(), active_flags.join("\x1f"));
        return;
    }

    // Some host-side preparation tests and tools intentionally leave target
    // resolution to a later stage. Without a concrete target, a target config
    // key would be invalid; retain the legacy encoded-environment fallback.
    if cargo.target.is_empty() {
        let mut value = String::new();
        append_encoded_rustflag_sequence(&mut value, flags);
        cargo.env.insert(ENCODED_KEY.to_string(), value);
        return;
    }

    let target_key = cargo_target_key(cargo);
    let target_scope = RustflagsScope::Target(&target_key);
    if append_inline_rustflags(cargo, target_scope, flags) {
        return;
    }

    let target_env = cargo_target_rustflags_env(&target_key);
    if append_plain_env_rustflags(cargo, &target_env, target_scope, flags) {
        return;
    }

    if let Some(active) = extra_config_rustflags(cargo, target_scope, source) {
        append_config_rustflags_overlay(cargo, target_scope, Some(active), flags);
        return;
    }

    if append_plain_env_rustflags(cargo, BUILD_KEY, RustflagsScope::Build, flags) {
        return;
    }

    let build_scope = RustflagsScope::Build;
    if append_inline_rustflags(cargo, build_scope, flags) {
        return;
    }

    if let Some(active) = extra_config_rustflags(cargo, build_scope, source) {
        append_config_rustflags_overlay(cargo, build_scope, Some(active), flags);
        return;
    }

    append_config_rustflags_overlay(cargo, target_scope, None, flags);
}

fn effective_cargo_env(cargo: &Cargo, key: &str) -> Option<String> {
    cargo
        .env
        .get(key)
        .cloned()
        .or_else(|| std::env::var(key).ok())
}

fn cargo_target_key(cargo: &Cargo) -> String {
    Path::new(&cargo.target)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(&cargo.target)
        .to_string()
}

fn cargo_target_rustflags_env(target_key: &str) -> String {
    let target_key = target_key
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect::<String>();
    format!("CARGO_TARGET_{target_key}_RUSTFLAGS")
}

fn append_plain_env_rustflags(
    cargo: &mut Cargo,
    key: &str,
    scope: RustflagsScope<'_>,
    flags: &[&str],
) -> bool {
    let Some(value) = effective_cargo_env(cargo, key) else {
        return false;
    };
    let mut active_flags = value.split_whitespace().map(ToOwned::to_owned).collect();
    if !append_rustflag_sequence(&mut active_flags, flags) {
        return true;
    }
    if flags
        .iter()
        .any(|flag| flag.is_empty() || flag.chars().any(char::is_whitespace))
    {
        // Cargo's target/build environment variables are whitespace-split.
        // Keep a rustc argument containing spaces intact in a merging config
        // array rather than corrupting it while rewriting the environment.
        append_config_rustflags_overlay(cargo, scope, None, flags);
    } else {
        cargo.env.insert(key.to_string(), active_flags.join(" "));
    }
    true
}

#[derive(Clone, Copy)]
enum RustflagsScope<'a> {
    Target(&'a str),
    Build,
}

impl RustflagsScope<'_> {
    fn find(self, table: &toml::Table) -> Option<&toml::Value> {
        match self {
            Self::Target(target_key) => table
                .get("target")?
                .as_table()?
                .get(target_key)?
                .as_table()?
                .get("rustflags"),
            Self::Build => table.get("build")?.as_table()?.get("rustflags"),
        }
    }

    fn assignment_key(self) -> String {
        match self {
            Self::Target(target_key) => {
                let target_key = toml::Value::String(target_key.to_string());
                format!("target.{target_key}.rustflags")
            }
            Self::Build => "build.rustflags".to_string(),
        }
    }
}

fn append_inline_rustflags(cargo: &mut Cargo, scope: RustflagsScope<'_>, flags: &[&str]) -> bool {
    for index in (0..cargo.args.len()).rev() {
        if let Some(assignment) = cargo.args[index].strip_prefix("--config=") {
            let Some(updated) = append_rustflags_assignment(assignment, scope, flags) else {
                continue;
            };
            cargo.args[index] = format!("--config={updated}");
            return true;
        }

        if index == 0 || cargo.args[index - 1] != "--config" {
            continue;
        }
        let Some(updated) = append_rustflags_assignment(&cargo.args[index], scope, flags) else {
            continue;
        };
        cargo.args[index] = updated;
        return true;
    }

    false
}

fn append_rustflags_assignment(
    assignment: &str,
    scope: RustflagsScope<'_>,
    flags: &[&str],
) -> Option<String> {
    let (raw_key, _) = assignment.split_once('=')?;
    let table = toml::from_str::<toml::Table>(assignment).ok()?;
    let mut rustflags = RustflagsValue::parse(scope.find(&table)?)?;
    append_rustflag_sequence(&mut rustflags.flags, flags);
    let value = rustflags.render();
    Some(format!("{}={value}", raw_key.trim()))
}

#[derive(Clone, Copy)]
enum RustflagsFormat {
    Array,
    String,
}

struct RustflagsValue {
    flags: Vec<String>,
    format: RustflagsFormat,
}

impl RustflagsValue {
    fn parse(value: &toml::Value) -> Option<Self> {
        match value {
            toml::Value::Array(rustflags) => Some(Self {
                flags: rustflags
                    .iter()
                    .map(|flag| flag.as_str().map(ToOwned::to_owned))
                    .collect::<Option<Vec<_>>>()?,
                format: RustflagsFormat::Array,
            }),
            toml::Value::String(rustflags) => Some(Self {
                flags: rustflags
                    .split_whitespace()
                    .map(ToOwned::to_owned)
                    .collect(),
                format: RustflagsFormat::String,
            }),
            _ => None,
        }
    }

    fn render(self) -> toml::Value {
        match self.format {
            RustflagsFormat::Array => {
                toml::Value::Array(self.flags.into_iter().map(toml::Value::String).collect())
            }
            RustflagsFormat::String => toml::Value::String(self.flags.join(" ")),
        }
    }
}

fn extra_config_rustflags(
    cargo: &Cargo,
    scope: RustflagsScope<'_>,
    source: Option<&str>,
) -> Option<RustflagsValue> {
    let config = cargo.extra_config.as_deref()?;
    if config.starts_with("http://") || config.starts_with("https://") {
        return None;
    }
    let source = source
        .map(str::to_owned)
        .or_else(|| fs::read_to_string(config).ok())?;
    let table = toml::from_str::<toml::Table>(&source).ok()?;
    RustflagsValue::parse(scope.find(&table)?)
}

fn append_config_rustflags_overlay(
    cargo: &mut Cargo,
    scope: RustflagsScope<'_>,
    active: Option<RustflagsValue>,
    flags: &[&str],
) {
    let value = match active {
        Some(mut active) => {
            if !append_rustflag_sequence(&mut active.flags, flags) {
                return;
            }
            match active.format {
                // Cargo merges rustflags arrays from multiple config layers,
                // so repeat only the new sequence in the command-line layer.
                RustflagsFormat::Array => RustflagsValue {
                    flags: flags.iter().map(|flag| (*flag).to_string()).collect(),
                    format: RustflagsFormat::Array,
                }
                .render(),
                // Strings replace rather than merge; carry the active value
                // forward when adding the command-line override.
                RustflagsFormat::String => active.render(),
            }
        }
        None => RustflagsValue {
            flags: flags.iter().map(|flag| (*flag).to_string()).collect(),
            format: RustflagsFormat::Array,
        }
        .render(),
    };
    cargo.args.push("--config".to_string());
    cargo
        .args
        .push(format!("{}={value}", scope.assignment_key()));
}

fn append_encoded_rustflag_sequence(value: &mut String, flags: &[&str]) {
    let mut active_flags = if value.is_empty() {
        Vec::new()
    } else {
        value.split('\x1f').map(ToOwned::to_owned).collect()
    };
    if append_rustflag_sequence(&mut active_flags, flags) {
        *value = active_flags.join("\x1f");
    }
}

fn append_rustflag_sequence(active_flags: &mut Vec<String>, flags: &[&str]) -> bool {
    if active_flags
        .windows(flags.len())
        .any(|window| window.iter().map(String::as_str).eq(flags.iter().copied()))
    {
        return false;
    }
    active_flags.extend(flags.iter().map(|flag| (*flag).to_string()));
    true
}

pub(super) const TARGET_JSON_ROOT: &str = "tools/targets";
pub(super) const PIE_TARGET_DIR: &str = "pie";
pub(crate) const ARCEOS_LINKER_SCRIPT: &str = "linker.x";
pub(super) const STD_TARGET_DIR: &str = "std";
pub(super) const AXSTD_STD_PACKAGE: &str = "ax-std";

/// Link contract for freestanding kernels built without Rust `std`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BareKernelLinkMode {
    /// Use the target's default relocation and linker policy.
    Default,
    /// Produce a position-independent executable with the kernel linker script.
    Pie,
}

impl BareKernelLinkMode {
    fn rustflags(self, target: &str) -> Vec<String> {
        match self {
            Self::Default => Vec::new(),
            Self::Pie => {
                let mut flags = vec![
                    "-Crelocation-model=pic".to_string(),
                    "-Clink-args=-pie".to_string(),
                ];
                if target.starts_with("riscv") {
                    flags.push("-Clink-args=--no-relax".to_string());
                }
                flags.extend([
                    "-Clink-args=--gc-sections".to_string(),
                    "-Clink-args=-znorelro".to_string(),
                    "-Clink-args=-znostart-stop-gc".to_string(),
                    "-Clink-args=-Tlinker.x".to_string(),
                    "-Clink-args=-u _head".to_string(),
                ]);
                flags
            }
        }
    }
}

/// Converts the shared log level to the runner's configuration contract.
pub(crate) fn runner_log_level(log: LogLevel) -> ostool::build::config::LogLevel {
    match log {
        LogLevel::Trace => ostool::build::config::LogLevel::Trace,
        LogLevel::Debug => ostool::build::config::LogLevel::Debug,
        LogLevel::Info => ostool::build::config::LogLevel::Info,
        LogLevel::Warn => ostool::build::config::LogLevel::Warn,
        LogLevel::Error => ostool::build::config::LogLevel::Error,
    }
}

pub(crate) fn into_base_cargo_config(
    config: CommonConfig,
    package: String,
    target: String,
    mut args: Vec<String>,
    runtime: RuntimeValues,
) -> Cargo {
    if config.no_default_features {
        args.push("--no-default-features".to_owned());
    }
    let mut env: HashMap<_, _> = config.env.into_iter().collect();
    env.insert("AX_LOG".into(), format!("{:?}", config.log).to_lowercase());
    env.insert("SMP".into(), runtime.cpu_capacity.to_string());
    env.insert(
        "AX_TASK_STACK_SIZE".into(),
        runtime.task_stack_size.to_string(),
    );
    env.insert(
        "AX_SCHEDULER_TICK_MS".into(),
        runtime.scheduler_tick_ms.to_string(),
    );
    env.insert("AX_NOHZ_FULL".into(), runtime.nohz_full.to_string());
    env.insert(
        "AX_EXCLUSIVE_CPU_POOL".into(),
        runtime.exclusive_cpu_pool.to_string(),
    );
    env.insert(
        "AX_HOUSEKEEPING_CPUS".into(),
        runtime.housekeeping_cpus.to_string(),
    );
    Cargo {
        env,
        target,
        package,
        features: config.features,
        log: Some(runner_log_level(config.log)),
        extra_config: None,
        profile: None,
        disable_someboot_build_config: true,
        args,
        pre_build_cmds: vec![],
        post_build_cmds: vec![],
        to_bin: false,
        bin: None,
        test: None,
    }
}

pub(crate) fn into_prepared_base_cargo_config_with_metadata(
    config: CommonConfig,
    package: &str,
    target: &str,
    metadata: &Metadata,
    axbuild_dir: &Path,
    runtime: RuntimeValues,
) -> anyhow::Result<Cargo> {
    into_prepared_base_cargo_config_with_metadata_and_defaults(
        config,
        package,
        target,
        metadata,
        axbuild_dir,
        true,
        runtime,
    )
}

pub(crate) fn into_prepared_base_cargo_config_with_metadata_and_defaults(
    config: CommonConfig,
    package: &str,
    target: &str,
    metadata: &Metadata,
    axbuild_dir: &Path,
    include_default_features: bool,
    runtime: RuntimeValues,
) -> anyhow::Result<Cargo> {
    let mut files = BuildFiles::default();
    let cargo = resolve_std_cargo_config(
        config,
        StdBuildInput {
            package,
            target,
            metadata,
            axbuild_dir,
            include_default_features,
            runtime,
        },
        &mut files,
    )?;
    files.materialize()?;
    Ok(cargo)
}

pub(crate) struct StdBuildInput<'a> {
    pub(crate) package: &'a str,
    pub(crate) target: &'a str,
    pub(crate) metadata: &'a Metadata,
    pub(crate) axbuild_dir: &'a Path,
    pub(crate) include_default_features: bool,
    pub(crate) runtime: RuntimeValues,
}

pub(crate) fn resolve_std_cargo_config(
    mut config: CommonConfig,
    input: StdBuildInput<'_>,
    files: &mut BuildFiles,
) -> anyhow::Result<Cargo> {
    let StdBuildInput {
        package,
        target,
        metadata,
        axbuild_dir,
        include_default_features,
        runtime,
    } = input;
    normalize_mmu_feature_aliases(&mut config, package, metadata)?;
    let include_default_features = include_default_features && !config.no_default_features;
    let mmu_enabled = package_mmu_enabled(
        package,
        metadata,
        &config.features,
        include_default_features,
    )?;
    config.validate()?;
    validate_features(&config)?;
    let app_features = package_feature_names(package, metadata)?;
    let axstd_features = package_feature_names(AXSTD_STD_PACKAGE, metadata)?;
    config.features = resolved_std_build_features(&config, &app_features, &axstd_features)?;
    let std_target = std_build_target_for(target)?;
    let fake_lib_dir = std_fake_lib_dir(axbuild_dir, &std_target.target_name, files);
    let wrapper =
        std_linker_wrapper_path(axbuild_dir, &std_target.target_name, &fake_lib_dir, files)?;
    // Mark target links in the active rustflags source, even when an
    // environment override supersedes the generated target configuration.
    validate_manual_atomic_rustflags(&config)?;
    let mut extra_rustflags = std::mem::take(&mut config.rustflags);
    extra_rustflags.insert(0, format!("-Clink-args=-T{ARCEOS_LINKER_SCRIPT}"));
    apply_atomic_mode_rustflags(
        &config,
        package,
        metadata,
        target,
        AtomicBuildScope::ArceosStd {
            effective_target: &std_target.target_name,
        },
        include_default_features,
        &mut extra_rustflags,
    )?;
    let mut cargo = into_base_cargo_config(
        config,
        package.to_string(),
        std_target.target.clone(),
        std_target.cargo_args,
        runtime,
    );
    cargo.env.extend(std_target.env);
    // The std target wrapper needs the original kernel target. This is
    // build context, not a Cargo feature or platform selection.
    cargo
        .env
        .insert("AX_TARGET".to_string(), target.to_string());
    cargo.pre_build_cmds.push(
        std_fake_lib_prebuild_script_path(
            axbuild_dir,
            &std_target.target_name,
            &fake_lib_dir,
            &cargo.env,
            files,
        )
        .display()
        .to_string(),
    );
    let rustflags = toolchain_rustflags_for_mmu(&cargo.env, mmu_enabled);
    cargo.extra_config = Some(
        std_cargo_config_path(
            axbuild_dir,
            &std_target.target_name,
            &wrapper,
            &rustflags,
            files,
        )?
        .display()
        .to_string(),
    );
    append_cargo_rustflags_with_files(
        &mut cargo,
        &extra_rustflags
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        files,
    );
    Ok(cargo)
}

/// Builds a Rust-`std` kernel through the musl PIE target and linker wrapper.
pub(crate) fn into_prepared_std_cargo_config_with_metadata(
    config: CommonConfig,
    package: &str,
    target: &str,
    metadata: &Metadata,
    axbuild_dir: &Path,
    runtime: RuntimeValues,
) -> anyhow::Result<Cargo> {
    into_prepared_base_cargo_config_with_metadata(
        config,
        package,
        target,
        metadata,
        axbuild_dir,
        runtime,
    )
}

/// Builds a freestanding kernel against only `core` and `alloc`.
pub(crate) fn into_prepared_no_std_cargo_config_with_metadata(
    config: CommonConfig,
    package: &str,
    target: &str,
    metadata: &Metadata,
    link_mode: BareKernelLinkMode,
    runtime: RuntimeValues,
) -> anyhow::Result<Cargo> {
    into_prepared_no_std_cargo_config_with_metadata_and_defaults(
        config, package, target, metadata, link_mode, true, runtime,
    )
}

pub(crate) fn into_prepared_no_std_cargo_config_with_metadata_and_defaults(
    mut config: CommonConfig,
    package: &str,
    target: &str,
    metadata: &Metadata,
    link_mode: BareKernelLinkMode,
    include_default_features: bool,
    runtime: RuntimeValues,
) -> anyhow::Result<Cargo> {
    normalize_mmu_feature_aliases(&mut config, package, metadata)?;
    let include_default_features = include_default_features && !config.no_default_features;
    let mmu_enabled = package_mmu_enabled(
        package,
        metadata,
        &config.features,
        include_default_features,
    )?;
    config.validate()?;
    validate_features(&config)?;
    reject_freestanding_std_compat(&config)?;
    enable_package_smp_feature(&mut config, package, metadata)?;

    let build_env = config
        .env
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let mut rustflags = toolchain_rustflags_for_mmu(&build_env, mmu_enabled);
    validate_manual_atomic_rustflags(&config)?;
    let mut extra_rustflags = std::mem::take(&mut config.rustflags);
    apply_atomic_mode_rustflags(
        &config,
        package,
        metadata,
        target,
        AtomicBuildScope::Bare,
        include_default_features,
        &mut extra_rustflags,
    )?;
    rustflags.extend(link_mode.rustflags(target));
    let bare_target = freestanding_build_target_for(target);
    let args = build_cargo_args(target, &rustflags);
    let mut cargo = into_base_cargo_config(
        config,
        package.to_string(),
        bare_target.target,
        args,
        runtime,
    );
    cargo.env.extend(bare_target.env);
    cargo
        .env
        .insert("AX_TARGET".to_string(), target.to_string());
    cargo.to_bin = bare_target_requires_bin(target);
    append_cargo_rustflags(
        &mut cargo,
        &extra_rustflags
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
    );
    Ok(cargo)
}

const ATOMIC_MODE_CFG: &str = "ax_atomic_mode";
const RISCV_PRIVILEGE_CFG: &str = "ax_riscv_privilege";
const REMOVED_ATOMIC_CFGS: &[&str] = &[
    "ax_atomic_riscv32_smode",
    "portable_atomic_unsafe_assume_single_core",
    "portable_atomic_unsafe_assume_privileged",
    "portable_atomic_s_mode",
];

/// Derives the final image's CPU privilege and atomic mode from the explicit
/// `riscv_privilege` and injects their cfgs.
///
/// Native 64-bit atomic targets receive no atomic cfg. Targets without native
/// 64-bit atomics select hosted fallback or an explicit RISC-V bare/ArceOS
/// S-mode backend; ambiguous configurations are rejected instead of granting
/// a single-hart backend by default. Requesting machine mode fails until the
/// M-mode CPU backend exists.
fn apply_atomic_mode_rustflags(
    config: &CommonConfig,
    package: &str,
    metadata: &Metadata,
    capability_target: &str,
    scope: AtomicBuildScope<'_>,
    include_default_features: bool,
    rustflags: &mut Vec<String>,
) -> anyhow::Result<Option<AtomicMode>> {
    validate_manual_atomic_rustflags(config)?;
    let capabilities = target_atomic_capabilities(metadata, capability_target)?;
    let selection = select_atomic_mode(
        &capabilities,
        config,
        package,
        metadata,
        scope,
        include_default_features,
    )?;
    if let Some(privilege) = selection.privilege {
        rustflags.push("--cfg".to_string());
        rustflags.push(format!("{RISCV_PRIVILEGE_CFG}=\"{}\"", privilege.as_str()));
    }
    if let Some(mode) = selection.atomic_mode {
        rustflags.push("--cfg".to_string());
        rustflags.push(format!("{ATOMIC_MODE_CFG}=\"{}\"", mode.cfg_value()));
    }
    Ok(selection.atomic_mode)
}

/// Rejects explicit rustflags that would compete with the selected atomic mode.
fn validate_manual_atomic_rustflags(config: &CommonConfig) -> anyhow::Result<()> {
    let mut active = Vec::new();
    active.extend(config.rustflags.iter().cloned());
    collect_atomic_rustflags_from_env(&mut active, &config.env);
    for key in [
        "RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
        "CARGO_BUILD_RUSTFLAGS",
    ] {
        if let Ok(value) = std::env::var(key) {
            push_atomic_rustflags_env(&mut active, key, &value);
        }
    }
    for (key, value) in std::env::vars() {
        if key.starts_with("CARGO_TARGET_") && key.ends_with("_RUSTFLAGS") {
            push_atomic_rustflags_env(&mut active, &key, &value);
        }
    }
    for argument in active {
        for token in argument.split_whitespace() {
            let token = token
                .strip_prefix("--cfg=")
                .or_else(|| token.strip_prefix("--cfg"))
                .unwrap_or(token)
                .trim();
            let name = token.split('=').next().unwrap_or(token);
            if name == ATOMIC_MODE_CFG || name == RISCV_PRIVILEGE_CFG {
                bail!(
                    "rustflags must not set `{name}` manually; axbuild derives the privilege and \
                     atomic mode from the final image configuration"
                );
            }
            if REMOVED_ATOMIC_CFGS.contains(&name) {
                bail!(
                    "rustflags control `{name}` was removed; configure `riscv_privilege`, \
                     `max_cpu_num` and the target instead"
                );
            }
        }
    }
    Ok(())
}

fn collect_atomic_rustflags_from_env(
    active: &mut Vec<String>,
    env: &std::collections::BTreeMap<String, String>,
) {
    for (key, value) in env {
        if key == "RUSTFLAGS"
            || key == "CARGO_ENCODED_RUSTFLAGS"
            || key == "CARGO_BUILD_RUSTFLAGS"
            || (key.starts_with("CARGO_TARGET_") && key.ends_with("_RUSTFLAGS"))
        {
            push_atomic_rustflags_env(active, key, value);
        }
    }
}

fn push_atomic_rustflags_env(active: &mut Vec<String>, key: &str, value: &str) {
    if key == "CARGO_ENCODED_RUSTFLAGS" {
        active.extend(value.split('\x1f').map(ToOwned::to_owned));
    } else {
        active.extend(value.split_whitespace().map(ToOwned::to_owned));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ImageModeSelection {
    privilege: Option<RiscvPrivilege>,
    atomic_mode: Option<AtomicMode>,
}

/// Maps an explicit RISC-V privilege to its atomic cfg contract.
///
/// This pure mapping stays available so T1 can verify the M-mode atomic
/// contract independently of full image generation, which rejects M until
/// #3613 adds the CPU backend.
pub(super) fn mapped_atomic_mode(
    privilege: RiscvPrivilege,
    scope: AtomicBuildScope<'_>,
) -> Option<AtomicMode> {
    match (scope, privilege) {
        (AtomicBuildScope::Bare, RiscvPrivilege::Supervisor) => Some(AtomicMode::BareS),
        (AtomicBuildScope::Bare, RiscvPrivilege::Machine) => Some(AtomicMode::BareM),
        (AtomicBuildScope::ArceosStd { .. }, RiscvPrivilege::Supervisor) => {
            Some(AtomicMode::ArceosRv32MuslS)
        }
        (AtomicBuildScope::ArceosStd { .. }, RiscvPrivilege::Machine) => None,
    }
}

/// Selects the CPU privilege cfg and atomic mode cfg from target capability,
/// build environment and explicitly declared RISC-V privilege.
fn select_atomic_mode(
    capabilities: &TargetAtomicCapabilities,
    config: &CommonConfig,
    package: &str,
    metadata: &Metadata,
    scope: AtomicBuildScope<'_>,
    include_default_features: bool,
) -> anyhow::Result<ImageModeSelection> {
    let target = capabilities.target.as_str();
    let include_default_features = include_default_features && !config.no_default_features;
    if let Some(privilege) = config.riscv_privilege {
        // Hosted targets reject kernel privilege before the native-atomic fast path.
        if capabilities.is_hosted_user() {
            reject_hosted_privilege(config, target)?;
        }
        if !capabilities.is_riscv() {
            bail!(
                "target `{target}` is not a RISC-V kernel target; riscv_privilege = \"{}\" only \
                 selects a RISC-V execution privilege",
                privilege.as_str()
            );
        }
        if privilege == RiscvPrivilege::Machine {
            if matches!(scope, AtomicBuildScope::ArceosStd { .. })
                && capabilities.is_riscv32()
                && capabilities.is_bare()
            {
                bail!(
                    "target `{target}` builds the riscv32gc-unknown-linux-musl supervisor kernel \
                     ABI; riscv_privilege = \"m\" cannot select a machine-mode kernel image"
                );
            }
            bail!(
                "target `{target}` requests riscv_privilege = \"m\", but the RISC-V M-mode CPU \
                 backend is not provided before #3613; only supervisor kernel images can be \
                 generated"
            );
        }
    }
    let privilege = config.riscv_privilege;
    if capabilities.has_native_atomic_64() {
        return Ok(ImageModeSelection {
            privilege,
            atomic_mode: None,
        });
    }
    if capabilities.is_hosted_user() {
        return Ok(ImageModeSelection {
            privilege: None,
            atomic_mode: None,
        });
    }
    match scope {
        AtomicBuildScope::ArceosStd { effective_target } => {
            if !(capabilities.is_bare() && capabilities.is_riscv32()) {
                return unsupported_bare_atomic_target(capabilities);
            }
            if effective_target != "riscv32gc-unknown-linux-musl" {
                bail!(
                    "target `{effective_target}` is not the supported ArceOS riscv32 Linux/musl \
                     ABI"
                );
            }
        }
        AtomicBuildScope::Bare => {
            if !capabilities.is_riscv32() || !capabilities.is_bare() {
                return unsupported_bare_atomic_target(capabilities);
            }
        }
    }
    validate_single_hart_atomic(
        config,
        package,
        metadata,
        target,
        &config.features,
        include_default_features,
    )?;
    let privilege = required_riscv_privilege(config, target)?;
    let Some(atomic_mode) = mapped_atomic_mode(privilege, scope) else {
        bail!(
            "target `{target}` builds the riscv32gc-unknown-linux-musl supervisor ABI; \
             riscv_privilege = \"{}\" has no matching atomic backend",
            privilege.as_str()
        );
    };
    Ok(ImageModeSelection {
        privilege: Some(privilege),
        atomic_mode: Some(atomic_mode),
    })
}

fn reject_hosted_privilege(config: &CommonConfig, target: &str) -> anyhow::Result<()> {
    if config.riscv_privilege.is_some() {
        bail!(
            "target `{target}` is a hosted Linux/Android target; it must not configure \
             `riscv_privilege` for a kernel image"
        );
    }
    Ok(())
}

fn unsupported_bare_atomic_target<T>(capabilities: &TargetAtomicCapabilities) -> anyhow::Result<T> {
    bail!(
        "target `{}` (arch {}, os {}) lacks native 64-bit atomics and has no supported atomic \
         backend; this change supports hosted fallback and single-hart RISC-V 32 bare kernels only",
        capabilities.target,
        capabilities.arch,
        capabilities.os
    )
}

fn validate_single_hart_atomic(
    config: &CommonConfig,
    package: &str,
    metadata: &Metadata,
    target: &str,
    features: &[String],
    include_default_features: bool,
) -> anyhow::Result<()> {
    match config.max_cpu_num {
        Some(1) => {}
        Some(cpus) => bail!(
            "target `{target}` lacks native 64-bit atomics and this change supports only \
             single-hart kernels; max_cpu_num={cpus} requires a multi-hart atomic backend"
        ),
        None => bail!(
            "target `{target}` lacks native 64-bit atomics; set `max_cpu_num = 1` explicitly \
             instead of relying on a default single-hart configuration"
        ),
    }
    reject_image_smp_features(
        target,
        package,
        metadata,
        features,
        include_default_features,
    )
}

fn reject_image_smp_features(
    target: &str,
    package: &str,
    metadata: &Metadata,
    features: &[String],
    include_default_features: bool,
) -> anyhow::Result<()> {
    let requests_smp = features
        .iter()
        .any(|feature| feature.rsplit('/').next() == Some("smp"))
        || package_enables_feature(
            package,
            metadata,
            features,
            include_default_features,
            "ax-task",
            "smp",
        )?;
    if requests_smp {
        bail!(
            "target `{target}` enables the scheduling SMP feature; the single-hart atomic backend \
             cannot be combined with SMP"
        );
    }
    Ok(())
}

fn target_uses_single_hart_atomic(metadata: &Metadata, target: &str) -> anyhow::Result<bool> {
    let capabilities = target_atomic_capabilities(metadata, target)?;
    Ok(capabilities.is_riscv32() && capabilities.is_bare() && !capabilities.has_native_atomic_64())
}

fn cargo_includes_default_features(cargo: &Cargo) -> bool {
    !cargo
        .args
        .iter()
        .any(|argument| argument == "--no-default-features")
}

/// Applies the target's historical SMP feature defaults to the selected image.
///
/// Single-hart RV32 atomic images must not enable SMP. Other targets keep the
/// platform and scheduler features that their manifests previously forced.
pub(crate) fn apply_default_smp_features(
    cargo: &mut Cargo,
    target: &str,
    metadata: &Metadata,
) -> anyhow::Result<()> {
    if target_uses_single_hart_atomic(metadata, target)? {
        return Ok(());
    }
    let package = workspace_package(metadata, &cargo.package)?;
    if package.features.contains_key("smp")
        && !cargo.features.iter().any(|feature| feature == "smp")
    {
        cargo.features.push("smp".to_string());
        cargo.features.sort();
    }
    Ok(())
}

/// Revalidates the single-hart atomic/SMP contract against the final Cargo
/// package and feature graph, after platform and test feature selection.
pub(crate) fn validate_final_cargo_atomic_smp(
    target: &str,
    config: &CommonConfig,
    metadata: &Metadata,
    cargo: &Cargo,
) -> anyhow::Result<()> {
    if !target_uses_single_hart_atomic(metadata, target)? {
        return Ok(());
    }
    validate_single_hart_atomic(
        config,
        &cargo.package,
        metadata,
        target,
        &cargo.features,
        cargo_includes_default_features(cargo),
    )
}

fn required_riscv_privilege(config: &CommonConfig, target: &str) -> anyhow::Result<RiscvPrivilege> {
    config.riscv_privilege.ok_or_else(|| {
        anyhow::anyhow!(
            "target `{target}` lacks native 64-bit atomics and requires an explicit \
             `riscv_privilege = \"s\"` declaration; M-mode kernel images are not available in \
             this change"
        )
    })
}

fn target_atomic_capabilities(
    metadata: &Metadata,
    target: &str,
) -> anyhow::Result<TargetAtomicCapabilities> {
    if let Some(path) = target_spec_path(metadata, target) {
        let source = fs::read_to_string(&path)
            .with_context(|| format!("failed to read target specification {}", path.display()))?;
        let value: serde_json::Value = serde_json::from_str(&source)
            .with_context(|| format!("invalid target specification {}", path.display()))?;
        let arch = json_string(&value, "arch").unwrap_or_else(|| triple_arch(target));
        let os = json_string(&value, "os").unwrap_or_else(|| "none".to_string());
        let target_pointer_width = json_u32(&value, "target-pointer-width").unwrap_or(32);
        let max_atomic_width = json_u32(&value, "max-atomic-width").unwrap_or(target_pointer_width);
        return Ok(TargetAtomicCapabilities {
            target: target.to_string(),
            arch,
            os,
            max_atomic_width,
        });
    }
    Ok(TargetAtomicCapabilities::from_triple(target))
}

fn target_spec_path(metadata: &Metadata, target: &str) -> Option<PathBuf> {
    let direct = Path::new(target);
    if direct.is_file() {
        return Some(direct.to_path_buf());
    }
    let root = metadata.workspace_root.as_std_path();
    if let Some(spec) = bare_build_target_for(target) {
        let path = root.join(&spec.target);
        if path.is_file() {
            return Some(path);
        }
    }
    for dir in [STD_TARGET_DIR, "std/pie"] {
        let path = root
            .join(TARGET_JSON_ROOT)
            .join(dir)
            .join(format!("{target}.json"));
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

fn json_string(value: &serde_json::Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(|value| value.as_str())
        .map(ToOwned::to_owned)
}

fn json_u32(value: &serde_json::Value, key: &str) -> Option<u32> {
    let value = value.get(key)?;
    value
        .as_u64()
        .and_then(|value| u32::try_from(value).ok())
        .or_else(|| value.as_str().and_then(|value| value.parse().ok()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AtomicBuildScope<'a> {
    ArceosStd { effective_target: &'a str },
    Bare,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AtomicMode {
    BareM,
    BareS,
    ArceosRv32MuslS,
}

impl AtomicMode {
    pub(super) const fn cfg_value(self) -> &'static str {
        match self {
            Self::BareM => "bare_m_single",
            Self::BareS => "bare_s_single",
            Self::ArceosRv32MuslS => "arceos_rv32_musl_s_single",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TargetAtomicCapabilities {
    target: String,
    arch: String,
    os: String,
    max_atomic_width: u32,
}

impl TargetAtomicCapabilities {
    fn from_triple(target: &str) -> Self {
        let arch = triple_arch(target);
        let parts: Vec<&str> = target.split('-').collect();
        let os = parts
            .iter()
            .copied()
            .find(|part| {
                matches!(
                    *part,
                    "linux"
                        | "android"
                        | "none"
                        | "uefi"
                        | "windows"
                        | "macos"
                        | "freebsd"
                        | "wasi"
                )
            })
            .unwrap_or("none")
            .to_string();
        let target_pointer_width = if arch.contains("64") { 64 } else { 32 };
        let max_atomic_width = match arch.as_str() {
            "riscv32" | "wasm32" | "armv6" | "thumbv6m" | "avr" | "msp430" => 32,
            _ => target_pointer_width,
        };
        Self {
            target: target.to_string(),
            arch,
            os,
            max_atomic_width,
        }
    }

    fn has_native_atomic_64(&self) -> bool {
        self.max_atomic_width >= 64
    }

    fn is_riscv(&self) -> bool {
        matches!(self.arch.as_str(), "riscv32" | "riscv64")
    }

    fn is_riscv32(&self) -> bool {
        self.arch == "riscv32"
    }

    fn is_bare(&self) -> bool {
        self.os == "none"
    }

    fn is_hosted_user(&self) -> bool {
        matches!(self.os.as_str(), "linux" | "android")
    }
}

fn triple_arch(target: &str) -> String {
    target
        .split('-')
        .next()
        .unwrap_or(target)
        .to_ascii_lowercase()
}

/// Validates that the configured build and QEMU hart counts match the
/// single-hart atomic backend selected for a bare RISC-V 32 kernel.
pub(crate) fn validate_qemu_atomic_smp(
    target: &str,
    config: &CommonConfig,
    metadata: &Metadata,
    cargo: &Cargo,
    cli_smp: Option<usize>,
    qemu_smp: Option<usize>,
) -> anyhow::Result<()> {
    validate_manual_atomic_rustflags(config)?;
    let capabilities = target_atomic_capabilities(metadata, target)?;
    if capabilities.has_native_atomic_64() || !capabilities.is_riscv32() || !capabilities.is_bare()
    {
        return Ok(());
    }
    if config.riscv_privilege == Some(RiscvPrivilege::Machine) {
        bail!(
            "target `{target}` requests riscv_privilege = \"m\", but the RISC-V M-mode CPU \
             backend is not provided before #3613"
        );
    }
    required_riscv_privilege(config, target)?;
    if let Some(cpus) = cli_smp
        && cpus != 1
    {
        bail!("target `{target}` uses the single-hart RV32 atomic backend; --smp {cpus} must be 1");
    }
    if let Some(cpus) = config.max_cpu_num
        && cpus != 1
    {
        bail!(
            "target `{target}` uses the single-hart RV32 atomic backend; max_cpu_num={cpus} must \
             be 1"
        );
    }
    if cli_smp.is_none() && config.max_cpu_num.is_none() {
        bail!(
            "target `{target}` uses the single-hart RV32 atomic backend; pass --smp 1 or set \
             max_cpu_num = 1"
        );
    }
    // CLI --smp overrides the configured QEMU argument before launch.
    let effective_qemu = cli_smp.or(qemu_smp);
    if let Some(qemu_cpus) = effective_qemu
        && qemu_cpus != 1
    {
        bail!(
            "QEMU -smp {qemu_cpus} conflicts with the single-hart RV32 atomic backend for target \
             `{target}`; use -smp 1"
        );
    }
    reject_image_smp_features(
        target,
        &cargo.package,
        metadata,
        &cargo.features,
        cargo_includes_default_features(cargo),
    )
}

fn reject_freestanding_std_compat(config: &CommonConfig) -> anyhow::Result<()> {
    if let Some(feature) = config
        .features
        .iter()
        .find(|feature| feature.rsplit('/').next() == Some("std-compat"))
    {
        bail!("freestanding no_std build cannot enable `{feature}`");
    }
    Ok(())
}

fn enable_package_smp_feature(
    config: &mut CommonConfig,
    package: &str,
    metadata: &Metadata,
) -> anyhow::Result<()> {
    if !config
        .max_cpu_num
        .is_some_and(|max_cpu_num| max_cpu_num > 1)
    {
        return Ok(());
    }
    if package_feature_names(package, metadata)?
        .iter()
        .any(|feature| feature == "smp")
    {
        config.features.push("smp".to_string());
        config.features.sort();
        config.features.dedup();
    }
    Ok(())
}

fn normalize_mmu_feature_aliases(
    config: &mut CommonConfig,
    package: &str,
    metadata: &Metadata,
) -> anyhow::Result<()> {
    if !config
        .features
        .iter()
        .any(|feature| feature == "axlibc/paging")
    {
        return Ok(());
    }

    let marker = package_mmu_feature_marker(package, metadata)?.ok_or_else(|| {
        anyhow::anyhow!(
            "feature `axlibc/paging` cannot be normalized for package `{package}`; use a package \
             with a paging capability"
        )
    })?;
    for feature in &mut config.features {
        if feature == "axlibc/paging" {
            *feature = marker.clone();
        }
    }
    Ok(())
}

pub(crate) fn resolve_c_app_features(config: &mut CommonConfig) -> anyhow::Result<()> {
    validate_features(config)?;
    // `max_cpu_num` is an explicit C build setting; expose the matching ax-std
    // capability only when the caller requested more than one CPU.
    if config
        .max_cpu_num
        .is_some_and(|max_cpu_num| max_cpu_num > 1)
    {
        config.features.push("ax-std/smp".to_string());
    }
    config.features.sort();
    config.features.dedup();
    Ok(())
}

/// Reject compatibility aliases and removed platform controls instead of silently changing
/// the build contract selected by the caller.
pub(crate) fn validate_features(config: &CommonConfig) -> anyhow::Result<()> {
    let selects_mode = |mode: &str| {
        config
            .features
            .iter()
            .any(|feature| feature.rsplit('/').next() == Some(mode))
    };
    if selects_mode("uspace") && selects_mode("tls") {
        bail!("features `uspace` and `tls` select incompatible CPU-local register ownership modes");
    }
    for feature in &config.features {
        validate_feature(feature)?;
    }
    Ok(())
}

pub(crate) fn validate_feature(feature: &str) -> anyhow::Result<()> {
    if feature == "axstd" || feature.starts_with("axstd/") {
        bail!(
            "feature `{feature}` uses the removed `axstd` alias; use the declared Cargo feature \
             name instead"
        );
    }
    if is_removed_dynamic_platform_feature(feature) {
        bail!(
            "feature `{feature}` is no longer supported; dynamic platform selection is automatic, \
             remove the feature from the selected configuration"
        );
    }
    if is_removed_stack_hardening_feature(feature) {
        bail!(
            "feature `{feature}` was removed; enable the canonical `paging` capability \
             (`ax-std/paging` for system builds) instead"
        );
    }
    Ok(())
}

pub(crate) fn build_cargo_args(target: &str, extra_rustflags: &[String]) -> Vec<String> {
    let bare_target = freestanding_build_target_for(target);
    let mut args = bare_target.cargo_args;
    let mut rustflags = bare_target.rustflags;
    rustflags.extend_from_slice(extra_rustflags);
    args.extend(rustflags_cargo_args(&bare_target.target, &rustflags));
    args
}

fn rustflags_cargo_args(target: &str, extra_rustflags: &[String]) -> Vec<String> {
    let mut args = Vec::new();
    let target_key = Path::new(target)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(target);

    let rustflags = extra_rustflags.to_vec();

    if !rustflags.is_empty() {
        args.push("--config".to_string());
        let rustflags_toml =
            toml::Value::Array(rustflags.into_iter().map(toml::Value::String).collect())
                .to_string();
        args.push(format!("target.{target_key}.rustflags={rustflags_toml}"));
    }
    args
}
fn bare_target_requires_bin(target: &str) -> bool {
    target.starts_with("aarch64-") || target.starts_with("riscv")
}

/// Resolves features identically for suite planning and real std builds.
pub(crate) fn resolved_std_build_features(
    config: &CommonConfig,
    app_features: &[String],
    axstd_features: &[String],
) -> anyhow::Result<Vec<String>> {
    config.validate()?;
    let mut features = config.features.clone();
    if config.max_cpu_num.is_some_and(|cpus| cpus > 1) {
        features.push("smp".to_owned());
    }
    pass_std_build_nested_features(&mut features, app_features, axstd_features);
    Ok(features)
}
