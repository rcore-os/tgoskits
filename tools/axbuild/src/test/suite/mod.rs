//! Target-oriented system tests. Discovery returns both printable records and
//! the typed inputs needed to execute them; a plan never reparses CLI commands.
mod catalog;
pub(super) mod companion;
pub(crate) mod environment;
mod plan;
pub(crate) mod policy;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
pub use catalog::{SuiteRecord, check_test_catalog};
use clap::Subcommand;
use plan::Plan;
use serde::Serialize;

use super::normal::{arceos, axvisor, starry};
use crate::test::std::{StdTestArgs, run_std_test_command};

#[derive(clap::Args)]
#[command(args_conflicts_with_subcommands = true)]
pub(crate) struct Args {
    #[command(flatten)]
    host: StdTestArgs,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run the selected OS's QEMU suite, including its companion tests
    Qemu {
        #[arg(long)]
        arch: String,
        #[command(flatten)]
        selection: Selection,
    },
    /// Run a system suite on a specific board (never inferred from an architecture)
    Board {
        #[arg(long)]
        board: String,
        #[command(flatten)]
        selection: Selection,
    },
    /// Validate product suite inputs and host profiles without running targets
    Check,
}

#[derive(clap::Args, Default)]
struct Selection {
    #[arg(long)]
    os: String,
    /// Limit execution to a stable case ID or group prefix (repeatable)
    #[arg(long = "case", value_delimiter = ',')]
    cases: Vec<String>,
    /// Select only portable main-tier QEMU cases\n    #[arg(long, conflicts_with = "resource")]\n    portable: bool,\n    /// Restrict the suite to one runner/resource class
    #[arg(long)]
    resource: Option<String>,
    #[arg(long, default_value = "main", value_parser = ["main", "nightly", "manual"])]
    tier: String,
    /// Narrow the validated suite to affected cases since this Git ref
    #[arg(long, value_name = "REF")]
    since: Option<String>,
    /// List IDs, capabilities and skip reasons, without running
    #[arg(long, conflicts_with = "plan")]
    list: bool,
    /// Show execution batches, variants and configuration sources, without running
    #[arg(long)]
    plan: bool,
    /// Emit versioned JSON with --list or --plan
    #[arg(long)]
    json: bool,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) struct Target {
    pub(crate) os: String,
    pub(crate) env: String,
    pub(crate) name: String,
}

/// One selectable unit. A shared batch has one startup, not one per record.
#[derive(Clone, Debug, Default, Serialize)]
pub(crate) struct Case {
    pub(crate) id: String,
    pub(crate) variant: String,
    pub(crate) batch: String,
    pub(crate) build: Option<PathBuf>,
    pub(crate) run: Option<PathBuf>,
    pub(crate) inputs: Vec<PathBuf>,
    pub(crate) members: Vec<String>,
    /// Excluded from automatic tiers even though it has an automated verdict.
    #[serde(skip)]
    pub(crate) explicit_only: bool,
    #[serde(skip)]
    pub(crate) missing_verdict: bool,
    #[serde(skip)]
    pub(crate) adapter_verdict: bool,
    pub(crate) skip: Option<String>,
    #[serde(skip)]
    pub(crate) host_cpu_affinity: Vec<usize>,
    #[serde(skip)]
    pub(crate) host_files: Vec<PathBuf>,
    #[serde(skip)]
    pub(crate) resolved_policy: Option<policy::Policy>,
}

pub(crate) struct Entry<T> {
    pub(crate) case: Case,
    pub(crate) payload: T,
}

enum Jobs {
    Arceos(Vec<Entry<arceos::catalog::Payload>>),
    Starry(Vec<Entry<starry::catalog::Payload>>),
    Axvisor(Vec<Entry<axvisor::catalog::Payload>>),
    Companion(Vec<Entry<companion::Payload>>),
}

pub(crate) async fn run(args: Args, root: &Path, systems: &[&str]) -> Result<()> {
    let Some(command) = args.command else {
        return run_std_test_command(&args.host);
    };
    validate_systems(systems)?;
    let root = root
        .canonicalize()
        .with_context(|| format!("resolving workspace {}", root.display()))?;
    let (env, name, selection) = match command {
        Command::Check => {
            let records = check_test_catalog(&root, systems)?;
            println!(
                "Validated {} system test records and host test profiles",
                records.len()
            );
            return Ok(());
        }
        Command::Qemu { arch, selection } => ("qemu", arch, selection),
        Command::Board { board, selection } => ("board", board, selection),
    };
    ensure!(
        !selection.json || selection.list || selection.plan,
        "--json requires --list or --plan"
    );
    ensure!(
        !selection.portable || (env == "qemu" && selection.tier == "main"),
        "--portable only selects QEMU main cases"
    );
    ensure!(
        systems.contains(&selection.os.as_str()),
        "unregistered system {:?}",
        selection.os
    );
    let target = Target {
        os: selection.os.clone(),
        env: env.into(),
        name,
    };
    let host = environment::HostEvidence::capture(&target);
    let jobs = discover(&root, &target)?;
    let mut plan = Plan::new(&root, &target, &jobs)?;
    plan.select(&root, &selection, &host)?;
    if selection.list || selection.plan {
        return plan.print(&selection);
    }
    plan.preflight()?;
    execute(&root, &target, &plan, jobs).await
}

fn validate_systems(systems: &[&str]) -> Result<()> {
    let mut registered = std::collections::BTreeSet::new();
    for &os in systems {
        ensure!(
            matches!(os, "arceos" | "starry" | "axvisor"),
            "unsupported system {os:?}"
        );
        ensure!(registered.insert(os), "duplicate system {os:?}");
    }
    Ok(())
}

fn discover(root: &Path, target: &Target) -> Result<Vec<Jobs>> {
    let mut jobs = discover_normal(root, target)?;
    if target.env == "qemu" {
        jobs.push(Jobs::Companion(companion::discover(root, target)?));
    }
    Ok(jobs)
}

fn discover_normal(root: &Path, target: &Target) -> Result<Vec<Jobs>> {
    let dir = target.dir(root);
    ensure!(
        valid_name(&target.name),
        "{}: invalid target {:?}",
        dir.display(),
        target.name
    );
    if !dir.try_exists()? {
        return Ok(Vec::new());
    }
    let normal = match target.os.as_str() {
        "arceos" => arceos::catalog::discover(root, target).map(Jobs::Arceos),
        "starry" => starry::catalog::discover(root, target).map(Jobs::Starry),
        "axvisor" => axvisor::catalog::discover(root, target).map(Jobs::Axvisor),
        os => bail!("{}: unsupported system {os}", dir.display()),
    }
    .with_context(|| format!("discovering {} in {}", target.name, dir.display()))?;
    Ok(vec![normal])
}

impl Target {
    pub(crate) fn dir(&self, root: &Path) -> PathBuf {
        root.join("tests/system").join(&self.os).join(&self.env)
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && !id.contains(['@', '\\'])
        && !id.chars().any(char::is_whitespace)
        && id.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

async fn execute(root: &Path, target: &Target, plan: &Plan<'_>, jobs: Vec<Jobs>) -> Result<()> {
    let mut failures = Vec::new();
    let mut pending = plan.decisions();
    for job in jobs {
        let selected = pending
            .by_ref()
            .take(job.cases().count())
            .collect::<Vec<_>>();
        if !selected.iter().any(|&run| run) {
            continue;
        }
        let result = match job {
            Jobs::Arceos(items) => {
                arceos::catalog::run(root, target, filter(items, selected)).await
            }
            Jobs::Starry(items) => {
                starry::catalog::run(root, target, filter(items, selected)).await
            }
            Jobs::Axvisor(items) => {
                axvisor::catalog::run(root, target, filter(items, selected)).await
            }
            Jobs::Companion(items) => companion::run(root, target, filter(items, selected)).await,
        };
        if let Err(error) = result {
            failures.push(format!("{error:#}"));
        }
    }
    ensure!(
        failures.is_empty(),
        "{} {} failed:\n{}",
        target.os,
        target.name,
        failures.join("\n")
    );
    Ok(())
}

impl Jobs {
    fn cases(&self) -> Box<dyn Iterator<Item = &Case> + '_> {
        match self {
            Self::Arceos(entries) => Box::new(entries.iter().map(|entry| &entry.case)),
            Self::Starry(entries) => Box::new(entries.iter().map(|entry| &entry.case)),
            Self::Axvisor(entries) => Box::new(entries.iter().map(|entry| &entry.case)),
            Self::Companion(entries) => Box::new(entries.iter().map(|entry| &entry.case)),
        }
    }
}

fn filter<T>(items: Vec<Entry<T>>, selected: Vec<bool>) -> Vec<Entry<T>> {
    items
        .into_iter()
        .zip(selected)
        .filter_map(|(item, run)| run.then_some(item))
        .collect()
}
