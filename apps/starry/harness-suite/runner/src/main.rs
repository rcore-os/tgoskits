use std::{path::PathBuf, process::ExitCode};

use harness_suite::registry::Registry;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None | Some("--help" | "-h") => {
            print_usage();
            ExitCode::SUCCESS
        }
        Some("list") => list(&args[1..]),
        Some(other) => {
            eprintln!("harness-suite: unknown command `{other}`");
            eprintln!("usage: harness-suite <run|list|selftest> [options]");
            ExitCode::from(2)
        }
    }
}

fn print_usage() {
    println!("harness-suite: StarryOS harness test runner");
    println!("usage: harness-suite <run|list|selftest> [options]");
    println!("  list [--json] [--registry <path>]  list registered agents");
}

fn list(args: &[String]) -> ExitCode {
    let mut json = false;
    let mut registry_path: Option<PathBuf> = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--json" => json = true,
            "--registry" => {
                index += 1;
                match args.get(index) {
                    Some(path) => registry_path = Some(PathBuf::from(path)),
                    None => {
                        eprintln!("harness-suite: `--registry` requires a path");
                        return ExitCode::from(2);
                    }
                }
            }
            other => {
                eprintln!("harness-suite: unexpected `list` argument `{other}`");
                return ExitCode::from(2);
            }
        }
        index += 1;
    }

    let path = registry_path.unwrap_or_else(default_registry_path);

    if json {
        // `--json` echoes the registry verbatim so CI can consume it as-is.
        return match std::fs::read_to_string(&path) {
            Ok(text) => {
                print!("{text}");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("harness-suite: cannot read {}: {err}", path.display());
                ExitCode::FAILURE
            }
        };
    }

    match Registry::load(&path) {
        Ok(registry) => {
            for agent in &registry.agents {
                println!(
                    "{}\t{}\t{}\t{}",
                    agent.id,
                    agent.protocol.as_str(),
                    agent.tier.as_str(),
                    agent.status.as_str()
                );
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("harness-suite: cannot load {}: {err}", path.display());
            ExitCode::FAILURE
        }
    }
}

fn default_registry_path() -> PathBuf {
    if let Ok(path) = std::env::var("HARNESS_SUITE_REGISTRY") {
        if !path.is_empty() {
            return PathBuf::from(path);
        }
    }
    let installed = PathBuf::from("/usr/share/harness-suite/agents.json");
    if installed.is_file() {
        return installed;
    }
    PathBuf::from("agents.json")
}
