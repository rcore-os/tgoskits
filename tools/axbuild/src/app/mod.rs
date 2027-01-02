use std::path::{Path, PathBuf};

use anyhow::{bail, ensure};
use clap::{Args, Subcommand, ValueEnum};
use ostool::board::RunBoardOptions;
use serde::Serialize;

use self::catalog::{AppEntry, validate_component, validate_entries, validate_id};

mod arceos;
pub mod axvisor;
pub(crate) mod catalog;
pub mod starry;

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Discover, plan, or run applications in QEMU
    Qemu(QemuArgs),
    /// Discover, plan, or explicitly run one application on a real board
    Board(BoardArgs),
    /// Check application identities, configurations, and inputs without running them
    Check,
}

#[derive(Args)]
pub(crate) struct QemuArgs {
    #[command(flatten)]
    selection: Selection,
    /// QEMU architecture
    #[arg(long)]
    arch: String,
    /// Run the automatic smoke applications only
    #[arg(long, conflicts_with_all = ["app", "app_root", "group"])]
    all: bool,
}

#[derive(Args)]
pub(crate) struct BoardArgs {
    #[command(flatten)]
    selection: Selection,
    /// Exact board model
    #[arg(long)]
    board: String,
    /// Start Starry through the board's Linux staging workflow
    #[arg(long)]
    linux_stage: bool,
    /// Board service address, if not using the configured service
    #[arg(long)]
    server: Option<String>,
    /// Board service port
    #[arg(long)]
    port: Option<u16>,
}

#[derive(Args)]
struct Selection {
    /// Operating system that owns the application
    #[arg(long, value_enum)]
    os: Os,
    /// Exact relative application ID
    #[arg(long, value_name = "ID")]
    app: Option<String>,
    /// Select a named variant of the explicit application
    #[arg(long, requires = "app")]
    variant: Option<String>,
    /// Acknowledge a declared application capability (repeatable)
    #[arg(long, value_name = "CAPABILITY")]
    cap: Vec<String>,
    /// AxVisor application root containing groups
    #[arg(long, value_name = "PATH")]
    app_root: Option<PathBuf>,
    /// AxVisor group within the application root
    #[arg(long)]
    group: Option<String>,
    /// List choices and restrictions without preparing or running anything
    #[arg(long, conflicts_with = "plan")]
    list: bool,
    /// Show the resolved execution plan without preparing or running anything
    #[arg(long)]
    plan: bool,
    /// Print versioned JSON for --list or --plan
    #[arg(long)]
    json: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
enum Os {
    Arceos,
    Axvisor,
    Starry,
}

struct Request {
    selection: Selection,
    env: &'static str,
    target: String,
    all: bool,
    linux_stage: bool,
    board_options: RunBoardOptions,
}

struct Candidate {
    entry: AppEntry,
    blockers: Vec<String>,
    runtime: Runtime,
}

enum Runtime {
    Arceos(Box<arceos::AppBuild>),
    Axvisor(axvisor::Runtime),
    Starry,
}

#[derive(Serialize)]
struct Plan<'a> {
    schema_version: u8,
    os: Os,
    env: &'a str,
    target: &'a str,
    linux_stage: bool,
    applications: Vec<PlannedApp>,
}

#[derive(Serialize)]
struct PlannedApp {
    batch: PathBuf,
    #[serde(flatten)]
    entry: AppEntry,
    blockers: Vec<String>,
}

pub(crate) async fn run(root: &Path, command: Command) -> anyhow::Result<()> {
    let request = match command {
        Command::Check => {
            check_catalog(root)?;
            println!("Application catalog is valid");
            return Ok(());
        }
        Command::Qemu(args) => Request {
            selection: args.selection,
            env: "qemu",
            target: args.arch,
            all: args.all,
            linux_stage: false,
            board_options: RunBoardOptions {
                board_type: None,
                server: None,
                port: None,
            },
        },
        Command::Board(args) => Request {
            selection: args.selection,
            env: "board",
            target: args.board,
            all: false,
            linux_stage: args.linux_stage,
            board_options: RunBoardOptions {
                board_type: None,
                server: args.server,
                port: args.port,
            },
        },
    };
    run_request(&root.canonicalize()?, request).await
}

pub(crate) fn check_catalog(root: &Path) -> anyhow::Result<()> {
    let root = root.canonicalize()?;
    discover(&root, Os::Arceos, None, None)?;
    for group in axvisor::repository_groups(&root)? {
        discover(&root, Os::Axvisor, None, Some(&group))?;
    }
    discover(&root, Os::Starry, None, None)?;
    Ok(())
}

async fn run_request(root: &Path, request: Request) -> anyhow::Result<()> {
    request.validate()?;
    let selection = &request.selection;
    let external = selection
        .app_root
        .as_deref()
        .map(Path::canonicalize)
        .transpose()?;
    let candidates = discover(
        root,
        selection.os,
        external.as_deref(),
        selection.group.as_deref(),
    )?;
    let (mut selected, skipped) = request.select(candidates)?;
    if selection.list || selection.plan {
        return render_plan(root, external.as_deref(), &request, &selected);
    }
    for candidate in &selected {
        let blockers = request.blockers(candidate);
        ensure!(
            blockers.is_empty(),
            "application `{}` is blocked: {}",
            candidate.entry.id,
            blockers.join("; ")
        );
    }
    if selection.os == Os::Axvisor {
        return axvisor::execute(root, &request, selected).await;
    }
    if !request.all {
        let Some(candidate) = selected.pop() else {
            bail!("no application selected")
        };
        ensure!(selected.is_empty(), "expected exactly one application");
        return run_one(root, &request, candidate).await;
    }
    run_batch(root, &request, selected, skipped).await
}

async fn run_one(root: &Path, request: &Request, candidate: Candidate) -> anyhow::Result<()> {
    let entry = &candidate.entry;
    match candidate.runtime {
        Runtime::Arceos(build) => {
            arceos::execute(root, entry, *build, &request.board_options).await
        }
        Runtime::Starry => {
            starry::execute_entry(entry, &request.selection.cap, request.linux_stage).await
        }
        Runtime::Axvisor(_) => bail!("expected a grouped AxVisor execution"),
    }
}

async fn run_batch(
    root: &Path,
    request: &Request,
    selected: Vec<Candidate>,
    skipped: usize,
) -> anyhow::Result<()> {
    // A failed preparation stops that application, not independent smoke jobs.
    let mut summary = crate::execution::qemu::QemuTestSummary::default();
    let total = selected.len();
    for (index, candidate) in selected.into_iter().enumerate() {
        let name = candidate.entry.id.clone();
        println!("RUN [{}/{total}] {name} ({})", index + 1, request.target);
        match run_one(root, request, candidate).await {
            Ok(()) => summary.pass_with_detail(name, &request.target),
            Err(error) => {
                eprintln!("failed: {name}: {error:#}");
                summary.fail_with_detail(name, format!("{error:#}"));
            }
        }
    }
    summary.finish_with_total_detail(
        &format!("{} apps", request.selection.os.name()),
        "app",
        Some(&format!("selected={} skipped={skipped}", total + skipped)),
    )
}

fn discover(
    root: &Path,
    os: Os,
    external: Option<&Path>,
    group: Option<&str>,
) -> anyhow::Result<Vec<Candidate>> {
    let mut apps = match os {
        Os::Arceos => arceos::catalog(root)?,
        Os::Axvisor => axvisor::catalog(root, external, group)?,
        Os::Starry => starry::catalog(root)?
            .into_iter()
            .map(|entry| Candidate {
                entry,
                blockers: Vec::new(),
                runtime: Runtime::Starry,
            })
            .collect(),
    };
    validate_entries(root, external, apps.iter().map(|app| &app.entry))?;
    for app in &mut apps {
        app.entry.inputs.sort();
        app.entry.inputs.dedup();
        app.entry.requires.sort();
        app.entry.requires.dedup();
    }
    apps.sort_by(|left, right| {
        (&left.entry.id, &left.entry.variant, &left.entry.run).cmp(&(
            &right.entry.id,
            &right.entry.variant,
            &right.entry.run,
        ))
    });
    Ok(apps)
}

fn render_plan(
    root: &Path,
    external: Option<&Path>,
    request: &Request,
    apps: &[Candidate],
) -> anyhow::Result<()> {
    let plan = Plan {
        schema_version: 1,
        os: request.selection.os,
        env: request.env,
        target: &request.target,
        linux_stage: request.linux_stage,
        applications: apps
            .iter()
            .map(|app| {
                let entry = app.entry.display_paths(root, external);
                PlannedApp {
                    batch: entry.run.clone(),
                    entry,
                    blockers: request.blockers(app),
                }
            })
            .collect(),
    };
    if request.selection.json {
        println!("{}", serde_json::to_string_pretty(&plan)?);
        return Ok(());
    }
    println!("{} · {} · {} · app", plan.os.name(), plan.env, plan.target);
    if plan.applications.is_empty() {
        println!("  No applications for this selection");
    }
    for app in plan.applications {
        let entry = app.entry;
        let variant = entry
            .variant
            .map(|variant| format!(" (--variant {variant})"))
            .unwrap_or_default();
        let policy = if entry.automatic {
            "automatic"
        } else {
            "explicit only"
        };
        println!("  {}{variant}  [{policy}]", entry.id);
        for blocker in app.blockers {
            println!("    blocked: {blocker}");
        }
        if request.selection.plan {
            println!("    boot batch: {}", app.batch.display());
            println!("    run: {}", entry.run.display());
            if let Some(build) = entry.build {
                println!("    build: {}", build.display());
            }
            for input in entry.inputs {
                println!("    input: {}", input.display());
            }
            for step in entry.prepare {
                let source = step
                    .source
                    .map(|path| format!(" {}", path.display()))
                    .unwrap_or_default();
                println!(
                    "    prepare: {} ({}){source} -> {}",
                    step.kind, step.environment, step.output
                );
            }
        }
    }
    Ok(())
}

impl Request {
    fn validate(&self) -> anyhow::Result<()> {
        let selection = &self.selection;
        validate_component(&self.target)?;
        ensure!(
            !selection.json || selection.list || selection.plan,
            "--json requires --list or --plan"
        );
        if self.env == "qemu" {
            ensure!(
                crate::context::supported_arches().contains(&self.target.as_str()),
                "unsupported QEMU architecture `{}`",
                self.target
            );
        }
        if let Some(app) = &selection.app {
            validate_id(app)?;
        }
        if let Some(variant) = &selection.variant {
            validate_id(variant)?;
        }
        for capability in &selection.cap {
            catalog::validate_capability(capability)?;
        }
        ensure!(
            selection.os == Os::Starry || !self.linux_stage,
            "--linux-stage is a Starry board option"
        );
        ensure!(
            selection.os == Os::Axvisor
                || (selection.app_root.is_none() && selection.group.is_none()),
            "--app-root and --group are AxVisor options"
        );
        ensure!(
            selection.os != Os::Starry
                || (self.board_options.server.is_none() && self.board_options.port.is_none()),
            "Starry board service settings are managed by its board runner"
        );
        ensure!(
            selection.list || selection.plan || selection.app.is_some() || self.all,
            "no application selected; specify --app <ID>{} (use --list to see choices)",
            if self.env == "qemu" { " or --all" } else { "" }
        );
        Ok(())
    }

    fn select(&self, candidates: Vec<Candidate>) -> anyhow::Result<(Vec<Candidate>, usize)> {
        let mut selected: Vec<_> = candidates
            .into_iter()
            .filter(|app| {
                let entry = &app.entry;
                entry.env == self.env
                    && (entry.target == self.target
                        || matches!(&app.runtime, Runtime::Axvisor(axvisor::Runtime::Board(group)) if group.board_name == self.target))
                    && self.selection.app.as_ref().is_none_or(|id| &entry.id == id)
                    && (!self.all || entry.automatic)
            })
            .collect();
        if self.selection.app.is_some() {
            self.select_variant(&mut selected)?;
        }
        let total = selected.len();
        if self.all && !(self.selection.plan || self.selection.list) {
            selected.retain(|app| {
                let blockers = self.blockers(app);
                if !blockers.is_empty() {
                    println!("SKIP\t{}\t{}", app.entry.id, blockers.join("; "));
                }
                blockers.is_empty()
            });
        }
        if let Some(id) = &self.selection.app {
            ensure!(
                !selected.is_empty(),
                "unknown {} {} application `{id}` on `{}` with variant {:?}; use --list",
                self.selection.os.name(),
                self.env,
                self.target,
                self.selection.variant
            );
        } else if !(self.selection.list || self.selection.plan) {
            ensure!(
                !selected.is_empty(),
                "no runnable automatic apps on `{}`; use --list or --plan",
                self.target
            );
        }
        let skipped = total - selected.len();
        Ok((selected, skipped))
    }

    fn select_variant(&self, selected: &mut Vec<Candidate>) -> anyhow::Result<()> {
        if let Some(variant) = &self.selection.variant {
            selected.retain(|app| app.entry.variant.as_ref() == Some(variant));
        } else if !self.selection.list {
            if selected.iter().any(|app| app.entry.variant.is_none()) {
                selected.retain(|app| app.entry.variant.is_none());
            } else if !selected.is_empty() {
                selected.retain(|app| app.entry.automatic);
                ensure!(
                    selected.len() == 1,
                    "application has no unambiguous default; specify --variant <NAME> (use --list \
                     to see choices)"
                );
            }
        }
        Ok(())
    }

    fn blockers(&self, candidate: &Candidate) -> Vec<String> {
        let mut blockers = candidate.blockers.clone();
        blockers.extend(
            candidate
                .entry
                .requires
                .iter()
                .filter(|requirement| !self.selection.cap.contains(requirement))
                .map(|requirement| format!("requires capability `{requirement}`")),
        );
        blockers
    }
}

impl Os {
    fn name(self) -> &'static str {
        match self {
            Self::Arceos => "arceos",
            Self::Axvisor => "axvisor",
            Self::Starry => "starry",
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use clap::Parser;

    use super::*;

    #[derive(Parser)]
    struct AppCli {
        #[command(subcommand)]
        command: Command,
    }

    #[test]
    fn application_selection_does_not_promote_explicit_or_blocked_workloads() {
        let mut needs_cap = candidate("needs-cap", None, true);
        needs_cap.entry.requires.push("nix".into());
        let apps = vec![
            candidate("smoke", None, true),
            candidate("timer/diagnostic", None, false),
            candidate("smoke", Some("debug"), false),
            candidate("needs-cap", None, true),
        ];
        let mut apps = apps;
        apps[3].entry.requires.clone_from(&needs_cap.entry.requires);
        let request = qemu(&["--all"]);
        let (selected, skipped) = request.select(apps).unwrap();
        assert_eq!(skipped, 1);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].entry.id, "smoke");
        assert!(selected[0].entry.variant.is_none());

        let smoke = candidate("smoke", None, true);
        let variant = candidate("smoke", Some("debug"), false);
        let timer = candidate("timer/diagnostic", None, false);
        let request = qemu(&["--app", "smoke", "--variant", "debug"]);
        let (selected, _) = request.select(vec![variant, smoke]).unwrap();
        assert_eq!(selected[0].entry.variant.as_deref(), Some("debug"));
        assert!(qemu(&["--app", "timer"]).select(vec![timer]).is_err());

        assert!(
            !qemu(&["--app", "needs-cap"])
                .blockers(&needs_cap)
                .is_empty()
        );
        assert!(
            qemu(&["--app", "needs-cap", "--cap", "nix"])
                .blockers(&needs_cap)
                .is_empty()
        );
    }

    #[test]
    fn query_only_requests_can_omit_app_but_board_runs_cannot() {
        assert!(qemu(&[]).validate().is_err());
        assert!(
            qemu(&["--app", "web", "--variant", "phase/phase20"])
                .validate()
                .is_ok()
        );
        assert!(
            qemu(&["--app", "web", "--variant", "phase/../debug"])
                .validate()
                .is_err()
        );
        assert!(
            qemu(&["--list", "--cap", "board:OrangePi-5-Plus"])
                .validate()
                .is_ok()
        );
        assert!(qemu(&["--list", "--cap", "board:.."]).validate().is_err());
        assert!(qemu(&["--plan", "--json"]).validate().is_ok());
        assert!(AppCli::try_parse_from(["app", "qemu", "--arch", "aarch64", "--list"]).is_err());
        assert!(
            AppCli::try_parse_from([
                "app", "board", "--os", "axvisor", "--board", "robot", "--all"
            ])
            .is_err()
        );
        let cli = AppCli::try_parse_from(["app", "board", "--os", "axvisor", "--board", "robot"])
            .unwrap();
        let Command::Board(args) = cli.command else {
            unreachable!()
        };
        let request = Request {
            selection: args.selection,
            env: "board",
            target: args.board,
            all: false,
            linux_stage: false,
            board_options: RunBoardOptions {
                board_type: None,
                server: None,
                port: None,
            },
        };
        assert!(request.validate().is_err());
    }

    fn qemu(extra: &[&str]) -> Request {
        let command = AppCli::try_parse_from(
            ["app", "qemu", "--os", "starry", "--arch", "aarch64"]
                .into_iter()
                .chain(extra.iter().copied()),
        )
        .unwrap()
        .command;
        let Command::Qemu(args) = command else {
            unreachable!()
        };
        Request {
            selection: args.selection,
            env: "qemu",
            target: args.arch,
            all: args.all,
            linux_stage: false,
            board_options: RunBoardOptions {
                board_type: None,
                server: None,
                port: None,
            },
        }
    }

    fn candidate(id: &str, variant: Option<&str>, automatic: bool) -> Candidate {
        Candidate {
            entry: AppEntry {
                id: id.into(),
                env: "qemu".into(),
                target: "aarch64".into(),
                variant: variant.map(str::to_owned),
                automatic,
                requires: Vec::new(),
                build: None,
                run: PathBuf::from("unused-by-selection.toml"),
                inputs: Vec::new(),
                prepare: Vec::new(),
            },
            blockers: Vec::new(),
            runtime: Runtime::Starry,
        }
    }
}
