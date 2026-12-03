use std::path::{Path, PathBuf};

use anyhow::Context;
use clap::{Parser, Subcommand};
use claude_code::{
    agent::{AgentConfig, run_task},
    api::{
        ClaudeApi,
        http::HttpApi,
        mock::{DEFAULT_MOCK_TEXT, MockApi},
    },
    history::{HistoryEntry, append as history_append},
    tools::ToolSet,
    tui,
};

/// Offline Claude Code harness skeleton for StarryOS.
#[derive(Parser)]
#[command(name = "claude-code", version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    /// Force the offline mock API even when ANTHROPIC_API_KEY is set.
    #[arg(long, global = true)]
    mock: bool,

    /// Conversation history JSONL file (default: $HOME/.claude-code/history.jsonl).
    #[arg(long, global = true)]
    history: Option<PathBuf>,
}

#[derive(Subcommand)]
enum Command {
    /// Run one task non-interactively and print the final answer.
    Run {
        /// Task prompt handed to the model.
        prompt: String,

        /// Maximum model turns for the tool loop.
        #[arg(long, default_value_t = 10)]
        max_turns: usize,

        /// Working directory for tools (defaults to the current directory).
        #[arg(long)]
        workdir: Option<PathBuf>,
    },

    /// Start the interactive TUI session (requires a terminal).
    Tui {
        /// Working directory for tools (defaults to the current directory).
        #[arg(long)]
        workdir: Option<PathBuf>,
    },
}

fn main() {
    let cli = Cli::parse();
    match run(cli) {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            eprintln!("error: {error:#}");
            std::process::exit(1);
        }
    }
}

fn run(cli: Cli) -> anyhow::Result<i32> {
    let history_path = cli.history.clone().unwrap_or_else(default_history_path);
    let current_dir =
        std::env::current_dir().context("failed to determine the current working directory")?;

    match &cli.command {
        Some(Command::Run {
            prompt,
            max_turns,
            workdir,
        }) => {
            let tools = ToolSet::new(workdir.clone().unwrap_or_else(|| current_dir.clone()));
            let mut api = make_api(cli.mock)?;
            let config = AgentConfig {
                max_turns: *max_turns,
                ..AgentConfig::default()
            };
            let outcome = run_task(&mut *api, &tools, &config, prompt)?;
            for entry in &outcome.tool_log {
                let state = if entry.is_error { "failed" } else { "ok" };
                eprintln!("tool: {} {state}", entry.name);
            }
            save_history(
                &history_path,
                &[
                    HistoryEntry::now("user", prompt),
                    HistoryEntry::now("assistant", &outcome.final_text),
                ],
            );
            println!("{}", outcome.final_text);
            Ok(0)
        }
        Some(Command::Tui { workdir }) => {
            let tools = ToolSet::new(workdir.clone().unwrap_or_else(|| current_dir.clone()));
            let mut api = make_api(cli.mock)?;
            tui::run(&mut *api, &tools, &history_path)?;
            Ok(0)
        }
        None => {
            // No subcommand defaults to the interactive session, mirroring
            // the classic Claude Code entry point.
            let tools = ToolSet::new(current_dir);
            let mut api = make_api(cli.mock)?;
            tui::run(&mut *api, &tools, &history_path)?;
            Ok(0)
        }
    }
}

/// Pick the API transport: explicit `--mock`, no key (offline default), or
/// the plaintext HTTP transport configured through the environment.
fn make_api(force_mock: bool) -> anyhow::Result<Box<dyn ClaudeApi>> {
    if force_mock {
        return Ok(Box::new(MockApi::fixed_text(DEFAULT_MOCK_TEXT)));
    }
    if std::env::var_os("ANTHROPIC_API_KEY").is_none() {
        eprintln!(
            "claude-code: ANTHROPIC_API_KEY not set, using the offline mock API (pass --mock to \
             silence this notice)"
        );
        return Ok(Box::new(MockApi::fixed_text(DEFAULT_MOCK_TEXT)));
    }
    Ok(Box::new(HttpApi::from_env()?))
}

fn default_history_path() -> PathBuf {
    let base = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join(".claude-code").join("history.jsonl")
}

fn save_history(path: &Path, entries: &[HistoryEntry]) {
    for entry in entries {
        if let Err(error) = history_append(path, entry) {
            eprintln!(
                "warning: history not saved to {}: {error:#}",
                path.display()
            );
        }
    }
}
