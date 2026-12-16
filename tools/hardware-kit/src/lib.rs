//! Linux host entry point for project plans, evidence and the local dashboard.
#![cfg(target_os = "linux")]

mod device;
mod instance;
mod jobs;
mod plan;
mod report;
mod server;
mod store;
mod workspace;

use std::{fs, path::PathBuf};

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};
use serde_json::{Value, json};
use uuid::Uuid;
use workspace::Workspace;

#[derive(Parser)]
struct Cli {
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Manage the local dashboard for this checkout.
    Studio(instance::Options),
    /// Manage adaptation plans and interactive jobs.
    #[command(subcommand)]
    Hardware(Hardware),
    #[command(hide = true)]
    Serve(instance::Options),
}

#[derive(Subcommand)]
enum Hardware {
    Doctor,
    Inspect {
        #[arg(long)]
        preset: String,
    },
    #[command(subcommand)]
    Plan(PlanCommand),
    #[command(subcommand)]
    Node(NodeCommand),
    Context {
        reference: String,
    },
    Export {
        #[arg(long)]
        output: PathBuf,
        #[arg(long, value_enum, default_value = "zip")]
        format: Format,
    },
    Run {
        #[arg(long)]
        plan: PathBuf,
        #[arg(long,value_parser=["qt-calc-interactive"])]
        profile: String,
        #[arg(long, required = true)]
        detach: bool,
    },
    Report {
        run_id: Uuid,
    },
    Replay {
        run_id: Uuid,
    },
}
#[derive(Subcommand)]
enum PlanCommand {
    Check {
        plan: PathBuf,
    },
    Create {
        #[arg(long)]
        file: PathBuf,
    },
    Apply {
        #[arg(long)]
        file: PathBuf,
    },
    List,
}
#[derive(ValueEnum, Clone, Copy)]
enum Format {
    Json,
    Md,
    Zip,
}

#[derive(clap::Args)]
struct Node {
    #[arg(long)]
    plan: String,
    #[arg(long)]
    node: String,
}
#[derive(ValueEnum, Clone, Copy)]
enum Status {
    Pending,
    Running,
    Waiting,
    Blocked,
    Verifying,
    Completed,
    Failed,
    Skipped,
    Superseded,
}

#[derive(Subcommand)]
enum NodeCommand {
    Update {
        #[command(flatten)]
        target: Node,
        #[arg(long)]
        status: Status,
        #[arg(long)]
        message: String,
    },
    Attach {
        #[command(flatten)]
        target: Node,
        #[command(flatten)]
        source: Attachment,
    },
}
#[derive(clap::Args)]
#[group(required = true, multiple = false)]
struct Attachment {
    #[arg(long)]
    run: Option<Uuid>,
    #[arg(long)]
    file: Option<PathBuf>,
}

/// Parse the host command and execute it in the current checkout.
/// The private server process owns its runtime until stopped.
pub fn run() -> Result<()> {
    let cli = Cli::parse();
    let ws = Workspace::open()?;
    let response = match cli.command {
        Command::Serve(options) => return instance::serve(ws, options),
        Command::Studio(options) => instance::manage(&ws, options)?,
        Command::Hardware(action) => hardware(&ws, action)?,
    };
    if cli.json {
        println!("{response}")
    } else {
        println!("{}", serde_json::to_string_pretty(&response)?)
    }
    Ok(())
}

fn hardware(ws: &Workspace, action: Hardware) -> Result<Value> {
    use Hardware::*;
    match action {
        Doctor => jobs::doctor(),
        Inspect { preset } => jobs::inspect(ws, &preset),
        Run { plan, profile, .. } => jobs::run(ws, &plan, &profile),
        Report { run_id } => jobs::report(ws, run_id),
        Replay { run_id } => jobs::replay(ws, run_id),
        Plan(PlanCommand::Check { plan }) => {
            let checked = plan::Plan::load(&fs::read(plan)?)?;
            Ok(
                json!({"plan_id":checked.plan_id,"revision":checked.revision,"blocked":checked.blocked()?}),
            )
        }
        Plan(PlanCommand::List) => ws.read(|db| store::snapshot(db, ws.id)),
        Plan(command) => {
            let create = matches!(command, PlanCommand::Create { .. });
            let file = match command {
                PlanCommand::Create { file } | PlanCommand::Apply { file } => file,
                _ => unreachable!(),
            };
            let plan = plan::Plan::load(&fs::read(file)?)?;
            ws.write(|db| store::apply(db, &plan, create))?;
            Ok(json!({"plan":plan.plan_id,"revision":plan.revision}))
        }
        Node(command) => store::change(ws, command),
        Context { reference } => ws.read(|db| store::context(db, ws, &reference)),
        Export { format, output } => {
            let bytes = ws.read(|db| report::export(db, ws, format))?;
            fs::write(&output, bytes)?;
            Ok(json!({"path":output}))
        }
    }
}
