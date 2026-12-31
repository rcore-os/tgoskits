//! Unified performance benchmark selection, planning, and dispatch.

use std::{
    ffi::OsString,
    fs,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, bail, ensure};
use axbuild::starry::{
    Starry,
    app::{ArgsAppBoard, ArgsAppQemu, QemuBenchmark},
};
use clap::{
    ArgMatches, Command, CommandFactory, FromArgMatches, Parser, ValueEnum, error::ErrorKind,
};

mod catalog;

use catalog::{BenchmarkEntry, BenchmarkKind, BenchmarkSpec, for_os};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum BenchOs {
    Arceos,
    Axvisor,
    Starry,
    Linux,
}

impl BenchOs {
    const ALL: [Self; 4] = [Self::Arceos, Self::Axvisor, Self::Starry, Self::Linux];

    const fn as_str(self) -> &'static str {
        match self {
            Self::Arceos => "arceos",
            Self::Axvisor => "axvisor",
            Self::Starry => "starry",
            Self::Linux => "linux",
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "benchmark",
    about = "Run or plan canonical TGOSKits performance benchmarks"
)]
struct BenchCli {
    /// Benchmark operating system
    #[arg(long, value_enum, value_name = "OS")]
    os: Option<BenchOs>,

    /// Benchmark case name without the benchmark/ prefix
    #[arg(long, value_name = "NAME")]
    test: Option<String>,

    /// List available benchmark cases without acquiring resources
    #[arg(short = 'l', long)]
    list: bool,

    /// Print the resolved execution plan without acquiring resources
    #[arg(long)]
    plan: bool,

    /// Override the StarryOS or Linux QEMU architecture
    #[arg(long, value_name = "ARCH")]
    arch: Option<String>,

    /// Override the StarryOS or Linux QEMU config, relative to the case or workspace
    #[arg(long = "qemu-config", value_name = "PATH")]
    qemu_config: Option<PathBuf>,

    /// Override the StarryOS or Linux board config, relative to the case or workspace
    #[arg(long = "board-config", value_name = "PATH")]
    board_config: Option<PathBuf>,

    /// Override the StarryOS or Linux board type
    #[arg(long = "board-type", value_name = "TYPE")]
    board_type: Option<String>,

    /// Explicit Linux kernel image for QEMU baseline runs
    #[arg(long = "linux-kernel", value_name = "PATH")]
    linux_kernel: Option<PathBuf>,
}

#[derive(Debug)]
pub(crate) enum BenchCommand {
    List { os: Option<BenchOs> },
    Plan(BenchmarkPlan),
    Execute(BenchmarkPlan),
}

impl BenchCommand {
    pub(crate) fn needs_private_qemu_service(&self) -> bool {
        matches!(self, Self::Execute(plan) if plan.entry.spec.uses_private_qemu_service())
    }
}

#[derive(Debug)]
pub(crate) struct BenchmarkPlan {
    os: BenchOs,
    entry: &'static BenchmarkEntry,
    backend: BenchmarkBackend,
}

#[derive(Debug)]
enum BenchmarkBackend {
    Axbuild(Vec<&'static str>),
    Script {
        program: &'static str,
        args: Vec<OsString>,
    },
    StarryQemu {
        args: ArgsAppQemu,
        target: QemuBenchmark,
    },
    StarryBoard(ArgsAppBoard),
}

#[derive(Debug, Default)]
struct Overrides {
    arch: Option<String>,
    qemu_config: Option<PathBuf>,
    board_config: Option<PathBuf>,
    board_type: Option<String>,
    linux_kernel: Option<PathBuf>,
}

impl Overrides {
    fn parse(cli: &BenchCli) -> anyhow::Result<Self> {
        Ok(Self {
            arch: cli
                .arch
                .as_deref()
                .map(validate_arch)
                .transpose()?
                .map(str::to_owned),
            qemu_config: checked_path("--qemu-config", cli.qemu_config.as_deref(), false)?,
            board_config: checked_path("--board-config", cli.board_config.as_deref(), false)?,
            board_type: cli
                .board_type
                .as_deref()
                .map(validate_board_type)
                .transpose()?
                .map(str::to_owned),
            linux_kernel: checked_path("--linux-kernel", cli.linux_kernel.as_deref(), true)?,
        })
    }

    fn override_kinds(&self) -> (bool, bool) {
        (
            self.arch.is_some() || self.qemu_config.is_some() || self.linux_kernel.is_some(),
            self.board_config.is_some() || self.board_type.is_some(),
        )
    }

    fn is_empty(&self) -> bool {
        matches!(self.override_kinds(), (false, false))
    }

    fn validate_for(&self, entry: &BenchmarkEntry) -> anyhow::Result<()> {
        let (has_qemu, has_board) = self.override_kinds();
        if matches!(entry.spec, BenchmarkSpec::ArceosRuntimeMemory) {
            ensure!(
                !has_board && self.arch.is_none() && self.qemu_config.is_none(),
                "`--linux-kernel` is the only supported override for the runtime-memory benchmark"
            );
            return Ok(());
        }
        if !entry.spec.paired_with_linux() {
            ensure!(self.is_empty(), "this benchmark does not accept overrides");
            return Ok(());
        }
        let (valid, message) = match entry.kind() {
            BenchmarkKind::Qemu => (
                !has_board,
                "`--board-config` and `--board-type` require a board benchmark",
            ),
            BenchmarkKind::Board => (
                !has_qemu,
                "`--arch`, `--qemu-config`, and `--linux-kernel` require a QEMU benchmark",
            ),
        };
        ensure!(valid, message);
        Ok(())
    }
}

pub(crate) fn command_tree() -> Command {
    BenchCli::command()
}

pub(crate) fn parse(argv: &[String]) -> Result<BenchCommand, clap::Error> {
    resolve_cli(BenchCli::try_parse_from(argv.iter().cloned())?)
}

pub(crate) fn from_root_matches(matches: &ArgMatches) -> Result<BenchCommand, clap::Error> {
    let Some(("benchmark", matches)) = matches.subcommand() else {
        return Err(clap::Error::raw(
            ErrorKind::InvalidSubcommand,
            "expected the `benchmark` subcommand",
        ));
    };
    resolve_cli(BenchCli::from_arg_matches(matches)?)
}

fn discover_workspace_root() -> anyhow::Result<PathBuf> {
    let cwd = std::env::current_dir().context("failed to determine the current directory")?;
    Ok(cwd
        .ancestors()
        .map(Path::to_path_buf)
        .find(|root| root.join("tools/axbuild/Cargo.toml").is_file())
        .unwrap_or(cwd))
}

fn resolve_cli(cli: BenchCli) -> Result<BenchCommand, clap::Error> {
    let workspace_root = discover_workspace_root()
        .map_err(|error| clap::Error::raw(ErrorKind::ValueValidation, format!("{error:#}")))?;
    cli.resolve(&workspace_root)
        .map_err(|error| clap::Error::raw(ErrorKind::ValueValidation, format!("{error:#}")))
}

pub(crate) fn should_record(args: &[String]) -> bool {
    matches!(parse(args), Ok(BenchCommand::Execute(_)))
}

pub(crate) fn command_requests_private_qemu_service(args: &[String]) -> bool {
    parse(args).is_ok_and(|command| command.needs_private_qemu_service())
}

pub(crate) async fn run(workspace_root: &Path, command: BenchCommand) -> anyhow::Result<i32> {
    match command {
        BenchCommand::List { os } => {
            print_list(os);
            Ok(0)
        }
        BenchCommand::Plan(plan) => {
            println!("{}", render_plan(&plan));
            Ok(0)
        }
        BenchCommand::Execute(plan) => execute(workspace_root, plan).await,
    }
}

impl BenchCli {
    fn resolve(self, workspace_root: &Path) -> anyhow::Result<BenchCommand> {
        let overrides = Overrides::parse(&self)?;
        if self.list {
            ensure!(
                self.test.is_none() && !self.plan && overrides.is_empty(),
                "`--list` cannot be combined with `--test`, `--plan`, or benchmark overrides"
            );
            return Ok(BenchCommand::List { os: self.os });
        }

        let os = self
            .os
            .context("`--os` is required unless `--list` is used")?;
        let test = self
            .test
            .as_deref()
            .context("`--test` is required unless `--list` is used")?;
        ensure!(!test.trim().is_empty(), "`--test` must not be empty");
        let entry = catalog::find(os, test).ok_or_else(|| {
            anyhow::anyhow!(
                "unknown benchmark case `{test}` for --os {}; run `cargo xtask benchmark --list \
                 --os {}`",
                os.as_str(),
                os.as_str()
            )
        })?;
        overrides.validate_for(entry)?;
        let plan = resolve_plan(os, entry, overrides, workspace_root)?;
        if self.plan {
            Ok(BenchCommand::Plan(plan))
        } else {
            Ok(BenchCommand::Execute(plan))
        }
    }
}

fn resolve_plan(
    os: BenchOs,
    entry: &'static BenchmarkEntry,
    mut overrides: Overrides,
    workspace_root: &Path,
) -> anyhow::Result<BenchmarkPlan> {
    let backend = match entry.spec {
        BenchmarkSpec::QemuScript => BenchmarkBackend::Script {
            program: "sh",
            args: vec![format!("{}/run.sh", entry.case_path).into()],
        },
        BenchmarkSpec::ArceosTask => BenchmarkBackend::Axbuild(vec![
            "arceos",
            "qemu",
            "--package",
            "arceos-scheduler-latency-bench",
            "--arch",
            "x86_64",
            "--smp",
            "1",
            "--qemu-config",
            "tests/benchmarks/arceos/scheduler-latency-bench/qemu-x86_64.toml",
        ]),
        BenchmarkSpec::ArceosComponent(mode) => BenchmarkBackend::Script {
            program: "tests/benchmarks/arceos/component-bench/run.sh",
            args: ["board", mode, "--raw"]
                .into_iter()
                .map(OsString::from)
                .collect(),
        },
        BenchmarkSpec::ArceosRuntimeMemory => {
            let mut args = vec![OsString::from(
                "tests/benchmarks/arceos/runtime-memory/benchmark.sh",
            )];
            if let Some(kernel) = overrides.linux_kernel.take() {
                args.push(OsString::from("--linux-kernel"));
                args.push(kernel.into_os_string());
            }
            BenchmarkBackend::Script {
                program: "bash",
                args,
            }
        }
        BenchmarkSpec::AxVisorIvshmem => BenchmarkBackend::Axbuild(vec![
            "axvisor",
            "test",
            "board",
            "--board",
            "orangepi-5-plus",
            "--test-case",
            "ivshmem-benchmark",
        ]),
        BenchmarkSpec::AxVisorKtest {
            test,
            config,
            board_config,
        } => BenchmarkBackend::Axbuild(vec![
            "ktest",
            "board",
            "--package",
            "axvm",
            "--test",
            test,
            "--board",
            "orangepi-5-plus",
            "--config",
            config,
            "--board-config",
            board_config,
        ]),
        BenchmarkSpec::StarryQemu {
            default_arch,
            default_qemu_config,
            only_default_qemu_config,
        } => resolve_starry_qemu(
            workspace_root,
            entry,
            os,
            default_arch,
            default_qemu_config,
            only_default_qemu_config,
            overrides,
        )?,
        BenchmarkSpec::StarryBoard {
            default_board_config,
            default_board_type,
            only_default_board_config,
        } => resolve_starry_board(
            workspace_root,
            entry,
            default_board_config,
            default_board_type,
            only_default_board_config,
            overrides,
        )?,
    };
    Ok(BenchmarkPlan { os, entry, backend })
}

fn resolve_starry_qemu(
    workspace_root: &Path,
    entry: &BenchmarkEntry,
    os: BenchOs,
    default_arch: &str,
    default_qemu_config: Option<&str>,
    only_default_qemu_config: bool,
    overrides: Overrides,
) -> anyhow::Result<BenchmarkBackend> {
    let Overrides {
        arch,
        qemu_config,
        linux_kernel,
        ..
    } = overrides;
    let target = match os {
        BenchOs::Linux => QemuBenchmark::Linux {
            kernel: linux_kernel,
        },
        BenchOs::Starry => {
            ensure!(
                linux_kernel.is_none(),
                "`--linux-kernel` requires `--os linux` for this benchmark"
            );
            QemuBenchmark::Starry
        }
        _ => bail!("unsupported OS for StarryOS/Linux QEMU benchmark"),
    };
    validate_config_choice(
        workspace_root,
        entry,
        "--qemu-config",
        qemu_config.as_deref(),
        default_qemu_config,
        only_default_qemu_config,
        "qemu-",
    )?;
    let (arch, qemu_config) =
        resolve_qemu_variant(default_arch, default_qemu_config, arch, qemu_config)?;
    Ok(BenchmarkBackend::StarryQemu {
        args: ArgsAppQemu {
            test_case: Some(starry_selector(entry)?),
            arch: Some(arch),
            qemu_config,
            ..ArgsAppQemu::default()
        },
        target,
    })
}

fn resolve_qemu_variant(
    default_arch: &str,
    default_config: Option<&str>,
    arch_override: Option<String>,
    config_override: Option<PathBuf>,
) -> anyhow::Result<(String, Option<PathBuf>)> {
    match (arch_override, config_override) {
        (Some(arch), Some(config)) => {
            if let Some(config_arch) = qemu_config_arch(&config) {
                ensure!(
                    config_arch == arch.as_str(),
                    "`--qemu-config` `{}` targets {config_arch}, conflicting with `--arch {arch}`",
                    config.display()
                );
            }
            Ok((arch, Some(config)))
        }
        (Some(arch), None) => {
            let config = match default_config {
                Some(default) => {
                    let target_arch = qemu_config_arch(Path::new(default)).unwrap_or(default_arch);
                    ensure!(
                        target_arch == arch.as_str(),
                        "`--arch {arch}` conflicts with the benchmark's default QEMU config \
                         `{default}`; pass `--qemu-config`"
                    );
                    Some(PathBuf::from(default))
                }
                None => None,
            };
            Ok((arch, config))
        }
        (None, Some(config)) => {
            let arch =
                qemu_config_arch(&config).map_or_else(|| default_arch.to_owned(), str::to_owned);
            Ok((arch, Some(config)))
        }
        (None, None) => Ok((default_arch.to_owned(), default_config.map(PathBuf::from))),
    }
}

fn resolve_starry_board(
    workspace_root: &Path,
    entry: &BenchmarkEntry,
    default_board_config: Option<&str>,
    default_board_type: Option<&str>,
    only_default_board_config: bool,
    overrides: Overrides,
) -> anyhow::Result<BenchmarkBackend> {
    let Overrides {
        board_config,
        board_type,
        ..
    } = overrides;
    validate_config_choice(
        workspace_root,
        entry,
        "--board-config",
        board_config.as_deref(),
        default_board_config,
        only_default_board_config,
        "board-",
    )?;
    let mut board_config = board_config;
    let mut board_type = board_type;
    if board_config.is_none() && board_type.is_none() {
        board_config = default_board_config.map(PathBuf::from);
        board_type = default_board_type.map(str::to_owned);
    } else if board_config.is_none()
        && (only_default_board_config
            || board_type
                .as_deref()
                .is_some_and(|value| default_board_type == Some(value)))
    {
        board_config = default_board_config.map(PathBuf::from);
    }
    Ok(BenchmarkBackend::StarryBoard(ArgsAppBoard {
        test_case: starry_selector(entry)?,
        board_config,
        board_type,
        server: None,
        port: None,
        debug: false,
        linux_stage: false,
    }))
}

fn validate_config_choice(
    workspace_root: &Path,
    entry: &BenchmarkEntry,
    flag: &str,
    explicit: Option<&Path>,
    default: Option<&str>,
    only_default: bool,
    prefix: &str,
) -> anyhow::Result<()> {
    if explicit.is_none() && !only_default {
        return Ok(());
    }
    let case_dir = workspace_root.join(entry.case_path);
    let canonical_case = fs::canonicalize(&case_dir).with_context(|| {
        format!(
            "failed to resolve benchmark case directory `{}`",
            case_dir.display()
        )
    })?;
    let default_path = if only_default {
        Some(canonical_default_config(
            &canonical_case,
            entry,
            flag,
            default,
        )?)
    } else {
        None
    };
    let Some(path) = explicit else {
        return Ok(());
    };

    let case_candidate = case_dir.join(path);
    let repo_candidate = workspace_root.join(path);
    let selected = if case_candidate.is_file() {
        case_candidate
    } else if repo_candidate.is_file() {
        repo_candidate
    } else if case_candidate.exists() || repo_candidate.exists() {
        bail!(
            "{flag} `{}` is not a file for benchmark `{}`",
            path.display(),
            entry.name
        );
    } else {
        bail!(
            "{flag} `{}` does not exist for benchmark `{}`; looked for `{}` and `{}`",
            path.display(),
            entry.name,
            case_candidate.display(),
            repo_candidate.display()
        );
    };
    let selected = fs::canonicalize(&selected)
        .with_context(|| format!("failed to resolve {flag} `{}`", path.display()))?;
    ensure!(
        selected.starts_with(&canonical_case),
        "{flag} `{}` does not belong to benchmark case `{}`",
        path.display(),
        entry.name
    );
    let file_name = selected
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    ensure!(
        file_name.starts_with(prefix) && file_name.ends_with(".toml"),
        "{flag} `{}` must name a `{prefix}*.toml` config for benchmark `{}`",
        path.display(),
        entry.name
    );
    if let Some(default_path) = default_path {
        ensure!(
            selected == default_path,
            "{flag} `{}` is not a performance config for benchmark `{}`; only the default \
             performance config `{}` is allowed",
            path.display(),
            entry.name,
            default.unwrap_or_default()
        );
    }
    Ok(())
}

// axbuild discovers Starry cases by logical name, independently of the CLI's source paths.
fn starry_selector(entry: &BenchmarkEntry) -> anyhow::Result<String> {
    let relative = entry
        .case_path
        .strip_prefix("tests/benchmarks/starry/")
        .with_context(|| {
            format!(
                "benchmark `{}` does not have a tests/benchmarks/starry case directory",
                entry.name
            )
        })?;
    Ok(format!("benchmark/{relative}"))
}

fn canonical_default_config(
    case_dir: &Path,
    entry: &BenchmarkEntry,
    flag: &str,
    default: Option<&str>,
) -> anyhow::Result<PathBuf> {
    let default = default.with_context(|| {
        format!(
            "benchmark `{}` has no default configuration for {flag}",
            entry.name
        )
    })?;
    let path = case_dir.join(default);
    ensure!(
        path.is_file(),
        "default performance config `{default}` for benchmark `{}` does not exist",
        entry.name
    );
    fs::canonicalize(&path)
        .with_context(|| format!("failed to resolve default config `{}`", path.display()))
}

fn qemu_config_arch(path: &Path) -> Option<&str> {
    let stem = path.file_stem()?.to_str()?;
    let arch = stem.strip_prefix("qemu-")?.split('-').next()?;
    is_supported_arch(arch).then_some(arch)
}

fn is_supported_arch(arch: &str) -> bool {
    matches!(arch, "aarch64" | "x86_64" | "riscv64" | "loongarch64")
}

fn validate_arch(arch: &str) -> anyhow::Result<&str> {
    ensure!(!arch.is_empty(), "`--arch` must not be empty");
    ensure!(
        is_supported_arch(arch),
        "unknown StarryOS architecture `{arch}`"
    );
    Ok(arch)
}

fn validate_board_type(board_type: &str) -> anyhow::Result<&str> {
    ensure!(
        !board_type.is_empty()
            && board_type
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')),
        "invalid board type `{board_type}`"
    );
    Ok(board_type)
}

fn checked_path(
    flag: &str,
    path: Option<&Path>,
    allow_absolute: bool,
) -> anyhow::Result<Option<PathBuf>> {
    let Some(path) = path else {
        return Ok(None);
    };
    ensure!(!path.as_os_str().is_empty(), "{flag} must not be empty");
    let mut has_normal = false;
    for component in path.components() {
        match component {
            Component::Normal(_) => has_normal = true,
            Component::CurDir => {}
            Component::RootDir | Component::Prefix(_) if allow_absolute => {}
            Component::ParentDir => {
                bail!(
                    "{flag} must not contain parent traversal: `{}`",
                    path.display()
                )
            }
            _ => {
                bail!(
                    "{flag} must be relative to the case or workspace: `{}`",
                    path.display()
                )
            }
        }
    }
    ensure!(has_normal, "{flag} must name a file: `{}`", path.display());
    Ok(Some(path.to_path_buf()))
}

fn print_list(filter: Option<BenchOs>) {
    for os in BenchOs::ALL
        .into_iter()
        .filter(|os| filter.is_none_or(|selected| selected == *os))
    {
        for entry in for_os(os) {
            println!(
                "{}\t{}\t{}\t{}",
                os.as_str(),
                entry.name,
                entry.kind().as_str(),
                entry.case_path
            );
        }
    }
}

fn path_text(path: Option<&Path>, default: &str) -> String {
    path.map(|path| path.display().to_string())
        .unwrap_or_else(|| default.to_owned())
}

fn render_script_args(args: &[OsString]) -> String {
    args.iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

fn render_plan(plan: &BenchmarkPlan) -> String {
    let summary = format!(
        "os={} test={} kind={} case={}",
        plan.os.as_str(),
        plan.entry.name,
        plan.entry.kind().as_str(),
        plan.entry.case_path
    );
    let backend = match &plan.backend {
        BenchmarkBackend::Axbuild(args) => format!("backend=axbuild args={}", args.join(" ")),
        BenchmarkBackend::Script { program, args } => {
            format!(
                "backend=script program={program} args={}",
                render_script_args(args)
            )
        }
        BenchmarkBackend::StarryQemu { args, target } => {
            let config = args
                .qemu_config
                .as_deref()
                .map(|path| path.display().to_string())
                .or_else(|| args.arch.as_ref().map(|arch| format!("qemu-{arch}.toml")))
                .unwrap_or_else(|| "case-default".to_owned());
            let arch = args.arch.as_deref().unwrap_or("auto");
            let mut description = format!("backend=starry-qemu arch={arch} qemu_config={config}");
            if let QemuBenchmark::Linux { kernel } = target {
                description.push_str(&format!(
                    " linux_kernel={}",
                    path_text(kernel.as_deref(), "default")
                ));
            }
            description
        }
        BenchmarkBackend::StarryBoard(args) => format!(
            "backend=starry-board board_config={} board_type={}",
            path_text(args.board_config.as_deref(), "case-default"),
            args.board_type.as_deref().unwrap_or("case-default"),
        ),
    };
    let runs = match plan.os {
        BenchOs::Arceos if matches!(plan.entry.spec, BenchmarkSpec::ArceosRuntimeMemory) => {
            "linux,arceos"
        }
        other => other.as_str(),
    };
    format!("{summary}\n{backend}\nruns={runs}")
}

async fn execute(workspace_root: &Path, plan: BenchmarkPlan) -> anyhow::Result<i32> {
    match plan.backend {
        BenchmarkBackend::Axbuild(args) => {
            axbuild::run_from(std::iter::once("tg-xtask").chain(args.iter().copied())).await?;
            Ok(0)
        }
        BenchmarkBackend::Script { program, args } => {
            run_script(workspace_root, program, &args).await
        }
        BenchmarkBackend::StarryQemu { args, target } => {
            if let QemuBenchmark::Linux { kernel: Some(path) } = &target {
                ensure!(
                    path.is_file(),
                    "`--linux-kernel` `{}` is not an existing file",
                    path.display()
                );
            }
            let mut starry = Starry::new()?;
            starry.benchmark_qemu(args, target).await?;
            Ok(0)
        }
        BenchmarkBackend::StarryBoard(args) => {
            let mut starry = Starry::new()?;
            // A comparison job shares one fresh file across the two independent commands.
            let binding = std::env::var_os("TG_BENCH_BOARD_ID_FILE").map(PathBuf::from);
            match plan.os {
                BenchOs::Linux => {
                    let id = starry.benchmark_linux_board(args).await?;
                    if let Some(path) = binding {
                        fs::write(&path, id).with_context(|| {
                            format!("cannot save board ID to {}", path.display())
                        })?;
                    }
                }
                BenchOs::Starry => {
                    let id = if let Some(path) = binding {
                        let id = fs::read_to_string(&path).with_context(|| {
                            format!("cannot read Linux board ID from {}", path.display())
                        })?;
                        ensure!(
                            !id.trim().is_empty(),
                            "missing Linux board ID in {}",
                            path.display()
                        );
                        Some(id)
                    } else {
                        None
                    };
                    starry.benchmark_starry_board(args, id).await?;
                }
                _ => bail!("unsupported OS for StarryOS/Linux board benchmark"),
            }
            Ok(0)
        }
    }
}

async fn run_script(
    workspace_root: &Path,
    program: &str,
    args: &[OsString],
) -> anyhow::Result<i32> {
    let executable = if program.contains('/') {
        workspace_root.join(program)
    } else {
        PathBuf::from(program)
    };
    let status = tokio::process::Command::new(&executable)
        .args(args.iter().map(OsString::as_os_str))
        .current_dir(workspace_root)
        .status()
        .await
        .with_context(|| format!("failed to launch benchmark program `{program}`"))?;
    if let Some(code) = status.code() {
        Ok(code)
    } else {
        bail!("benchmark program `{program}` terminated by signal")
    }
}

#[cfg(test)]
mod tests;
