use std::{
    fs,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use harness_suite::{
    adapter::{
        Adapter,
        manifest::{AgentManifest, DIMENSIONS},
    },
    core::{
        DimResult, RunOptions, Status, gate::matrix_gate, print_matrix, report::to_agent_json,
        run_agent,
    },
    mock::{json::Json, server::MockServer},
    protocol::{MockReply, ModelRequest, ToolCall, protocol_by_id},
    registry::{Registry, Tier},
};

static SELFTEST_COUNTER: AtomicU64 = AtomicU64::new(0);
static RUN_COUNTER: AtomicU64 = AtomicU64::new(0);

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None | Some("--help" | "-h") => {
            print_usage();
            ExitCode::SUCCESS
        }
        Some("list") => list(&args[1..]),
        Some("selftest") => selftest(&args[1..]),
        Some("run") => run_command(&args[1..]),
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
    println!(
        "  run --agent <id> [--dim <DIM>] [--registry <path>] [--workdir <dir>] [--suite-bin-dir \
         <dir>] [--json-out <path>]  run dimensions and print the matrix"
    );
    println!(
        "  selftest --agent <id> [--registry <path>] [--workdir <dir>]  exercise one adapter \
         against the mock"
    );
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

/// Exercise one adapter: one scripted `write_file` tool call followed by final
/// text, asserting the real file effect.
fn selftest(args: &[String]) -> ExitCode {
    let mut agent_id: Option<String> = None;
    let mut registry_path: Option<PathBuf> = None;
    let mut workdir_base: Option<PathBuf> = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--agent" => {
                index += 1;
                match args.get(index) {
                    Some(id) => agent_id = Some(id.clone()),
                    None => {
                        eprintln!("harness-suite: `--agent` requires an id");
                        return ExitCode::from(2);
                    }
                }
            }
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
            "--workdir" => {
                index += 1;
                match args.get(index) {
                    Some(path) => workdir_base = Some(PathBuf::from(path)),
                    None => {
                        eprintln!("harness-suite: `--workdir` requires a path");
                        return ExitCode::from(2);
                    }
                }
            }
            other => {
                eprintln!("harness-suite: unexpected `selftest` argument `{other}`");
                return ExitCode::from(2);
            }
        }
        index += 1;
    }

    let Some(agent_id) = agent_id else {
        eprintln!("harness-suite: selftest requires `--agent <id>`");
        return ExitCode::from(2);
    };
    let path = registry_path.unwrap_or_else(default_registry_path);

    match run_selftest(&agent_id, &path, workdir_base.as_deref()) {
        Ok(()) => {
            println!("selftest ok: {agent_id}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("harness-suite: selftest failed: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_selftest(
    agent_id: &str,
    registry_path: &Path,
    workdir_base: Option<&Path>,
) -> Result<(), String> {
    let registry = Registry::load(registry_path)?;
    let entry = registry.find(agent_id).ok_or_else(|| {
        format!(
            "agent `{agent_id}` is not registered in {}",
            registry_path.display()
        )
    })?;
    if entry.adapter.is_empty() {
        return Err(format!("agent `{agent_id}` has no adapter path"));
    }

    let registry_dir = registry_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let adapter_path = registry_dir.join(&entry.adapter);
    let adapter_text = fs::read_to_string(&adapter_path)
        .map_err(|err| format!("read adapter {}: {err}", adapter_path.display()))?;
    let adapter_json = Json::parse(&adapter_text)
        .map_err(|err| format!("parse adapter {}: {err}", adapter_path.display()))?;
    let manifest = AgentManifest::parse(&adapter_json)
        .map_err(|err| format!("parse adapter {}: {err}", adapter_path.display()))?;
    if manifest.id != entry.id {
        return Err(format!(
            "adapter {} declares id `{}` but registry entry is `{agent_id}`",
            adapter_path.display(),
            manifest.id
        ));
    }
    let adapter_dir = adapter_path
        .parent()
        .ok_or_else(|| format!("adapter {} has no parent directory", adapter_path.display()))?
        .to_path_buf();
    let suite_bin_dir = std::env::current_exe()
        .map_err(|err| format!("locate runner executable: {err}"))?
        .parent()
        .ok_or_else(|| "runner executable has no parent directory".to_string())?
        .to_path_buf();

    let base = workdir_base
        .map(|path| absolutize(path))
        .unwrap_or_else(std::env::temp_dir);
    let root = unique_selftest_root(&base, agent_id);
    let workdir = root.join("work");
    let home = root.join("home");
    let target = workdir.join("selftest.txt");

    let outcome = run_selftest_session(
        manifest,
        adapter_dir,
        suite_bin_dir,
        &workdir,
        &home,
        &target,
    );
    let _ = fs::remove_dir_all(&root);
    outcome
}

fn run_selftest_session(
    manifest: AgentManifest,
    adapter_dir: PathBuf,
    suite_bin_dir: PathBuf,
    workdir: &Path,
    home: &Path,
    target: &Path,
) -> Result<(), String> {
    let protocol = protocol_by_id(manifest.protocol.as_str()).ok_or_else(|| {
        format!(
            "protocol `{}` is not implemented by the runner",
            manifest.protocol.as_str()
        )
    })?;
    let tool_input = format!(
        "{{\"path\":\"{}\",\"content\":\"harness-suite\"}}",
        Json::quote(target.to_string_lossy().as_ref())
    );
    let mut server = MockServer::start(
        protocol,
        Box::new(move |request: &ModelRequest| {
            if request.request_index == 0 {
                MockReply::Tools(vec![ToolCall {
                    id: "selftest-1".into(),
                    name: "write_file".into(),
                    input_json: tool_input.clone(),
                }])
            } else {
                MockReply::Text("done".into())
            }
        }),
    )
    .map_err(|err| format!("start mock server: {err}"))?;

    let adapter = Adapter::new(
        manifest,
        adapter_dir,
        suite_bin_dir,
        workdir.to_path_buf(),
        home.to_path_buf(),
        server.base_url(),
    );
    adapter.prepare()?;
    let mut process = adapter.launch("write the selftest file")?;
    let status = match process.wait_timeout(Duration::from_secs(30)) {
        Ok(status) => status,
        Err(err) => {
            server.stop();
            return Err(format!(
                "{err}\nagent stdout:\n{}\nagent stderr:\n{}",
                process.stdout, process.stderr
            ));
        }
    };
    server.stop();

    if !status.success() {
        return Err(format!(
            "agent exited with {status}\nagent stdout:\n{}\nagent stderr:\n{}",
            process.stdout, process.stderr
        ));
    }

    let contents = fs::read(target)
        .map_err(|err| format!("agent did not create {}: {err}", target.display()))?;
    if contents != b"harness-suite" {
        return Err(format!(
            "{} contains {:?}, expected \"harness-suite\"",
            target.display(),
            String::from_utf8_lossy(&contents)
        ));
    }
    Ok(())
}

/// Run the suite's dimensions for one registered agent and print the matrix.
///
/// Exit status is 0 when no row failed (SKIP is allowed), 1 on a FAIL or an
/// adapter/registry load error.
fn run_command(args: &[String]) -> ExitCode {
    let mut agent_id: Option<String> = None;
    let mut dim: Option<String> = None;
    let mut registry_path: Option<PathBuf> = None;
    let mut workdir_base: Option<PathBuf> = None;
    let mut suite_bin_dir: Option<PathBuf> = None;
    let mut json_out: Option<PathBuf> = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--agent" => {
                index += 1;
                match args.get(index) {
                    Some(id) => agent_id = Some(id.clone()),
                    None => {
                        eprintln!("harness-suite: `--agent` requires an id");
                        return ExitCode::from(2);
                    }
                }
            }
            "--dim" => {
                index += 1;
                match args.get(index) {
                    Some(id) => dim = Some(id.clone()),
                    None => {
                        eprintln!("harness-suite: `--dim` requires a dimension id");
                        return ExitCode::from(2);
                    }
                }
            }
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
            "--workdir" => {
                index += 1;
                match args.get(index) {
                    Some(path) => workdir_base = Some(PathBuf::from(path)),
                    None => {
                        eprintln!("harness-suite: `--workdir` requires a path");
                        return ExitCode::from(2);
                    }
                }
            }
            "--suite-bin-dir" => {
                index += 1;
                match args.get(index) {
                    Some(path) => suite_bin_dir = Some(PathBuf::from(path)),
                    None => {
                        eprintln!("harness-suite: `--suite-bin-dir` requires a path");
                        return ExitCode::from(2);
                    }
                }
            }
            "--json-out" => {
                index += 1;
                match args.get(index) {
                    Some(path) => json_out = Some(PathBuf::from(path)),
                    None => {
                        eprintln!("harness-suite: `--json-out` requires a path");
                        return ExitCode::from(2);
                    }
                }
            }
            other => {
                eprintln!("harness-suite: unexpected `run` argument `{other}`");
                return ExitCode::from(2);
            }
        }
        index += 1;
    }

    let Some(agent_id) = agent_id else {
        eprintln!("harness-suite: run requires `--agent <id>`");
        return ExitCode::from(2);
    };
    if let Some(dim_id) = dim.as_deref() {
        if !DIMENSIONS.contains(&dim_id) {
            eprintln!(
                "harness-suite: unknown dimension `{dim_id}` (expected one of {})",
                DIMENSIONS.join(", ")
            );
            return ExitCode::from(2);
        }
    }
    let path = registry_path.unwrap_or_else(default_registry_path);

    match run_agent_rows(
        &agent_id,
        &path,
        dim.as_deref(),
        workdir_base.as_deref(),
        suite_bin_dir.as_deref(),
    ) {
        Ok((results, tier, caps)) => {
            if results.is_empty() {
                eprintln!("harness-suite: no dimensions selected; refusing a zero-row matrix");
                return ExitCode::from(2);
            }
            print_matrix(&results, &agent_id);
            // The JSON document is written even when dimensions fail: CI needs
            // the failing rows. The exit code still reflects the failures.
            if let Some(path) = json_out.as_deref() {
                if let Err(err) = write_agent_json(path, &agent_id, tier, &caps, &results) {
                    eprintln!("harness-suite: {err}");
                    return ExitCode::FAILURE;
                }
                println!("HARNESS_JSON_WRITTEN: {}", path.display());
            }
            // Full matrices are gated: #3412 requires D1_FS/D2_SHELL to PASS
            // for `required` agents and every declared capability to PASS.
            // A filtered `--only-dim` run is a one-row view and is not gated.
            let violations = matrix_gate(&results, tier, &caps, dim.is_none());
            for line in &violations {
                eprintln!("harness-suite: {line}");
            }
            if results.iter().any(|result| result.status == Status::Fail) || !violations.is_empty()
            {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(err) => {
            eprintln!("harness-suite: run failed: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Write the per-agent JSON document, creating any missing parent directory.
fn write_agent_json(
    path: &Path,
    agent_id: &str,
    tier: Tier,
    caps: &[String],
    results: &[DimResult],
) -> Result<(), String> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)
            .map_err(|err| format!("cannot create {}: {err}", parent.display()))?;
    }
    fs::write(path, to_agent_json(agent_id, tier, caps, results))
        .map_err(|err| format!("cannot write {}: {err}", path.display()))
}

/// Resolve a possibly-relative workdir base to an absolute path.
///
/// Placeholders such as `{home}` must expand to absolute paths: a relative
/// base nests config seeds inside the workdir and hands agents trust keys
/// that never match their real (absolute) cwd.
fn absolutize(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

fn run_agent_rows(
    agent_id: &str,
    registry_path: &Path,
    dim: Option<&str>,
    workdir_base: Option<&Path>,
    suite_bin_dir: Option<&Path>,
) -> Result<(Vec<DimResult>, Tier, Vec<String>), String> {
    let registry = Registry::load(registry_path)?;
    let entry = registry.find(agent_id).ok_or_else(|| {
        format!(
            "agent `{agent_id}` is not registered in {}",
            registry_path.display()
        )
    })?;
    if entry.adapter.is_empty() {
        return Err(format!("agent `{agent_id}` has no adapter path"));
    }

    let registry_dir = registry_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let adapter_path = registry_dir.join(&entry.adapter);
    let adapter_text = fs::read_to_string(&adapter_path)
        .map_err(|err| format!("read adapter {}: {err}", adapter_path.display()))?;
    let adapter_json = Json::parse(&adapter_text)
        .map_err(|err| format!("parse adapter {}: {err}", adapter_path.display()))?;
    let manifest = AgentManifest::parse(&adapter_json)
        .map_err(|err| format!("parse adapter {}: {err}", adapter_path.display()))?;
    if manifest.id != entry.id {
        return Err(format!(
            "adapter {} declares id `{}` but registry entry is `{agent_id}`",
            adapter_path.display(),
            manifest.id
        ));
    }
    let adapter_dir = adapter_path
        .parent()
        .ok_or_else(|| format!("adapter {} has no parent directory", adapter_path.display()))?
        .to_path_buf();

    let suite_bin_dir = match suite_bin_dir {
        Some(path) => path.to_path_buf(),
        None => std::env::current_exe()
            .map_err(|err| format!("locate runner executable: {err}"))?
            .parent()
            .ok_or_else(|| "runner executable has no parent directory".to_string())?
            .to_path_buf(),
    };
    let base = match workdir_base {
        Some(path) => absolutize(path),
        None => unique_run_root(&std::env::temp_dir(), agent_id),
    };

    Ok((
        run_agent(
            &manifest,
            &RunOptions {
                adapter_dir: &adapter_dir,
                suite_bin_dir: &suite_bin_dir,
                base_workdir: &base,
                only_dim: dim,
            },
        ),
        entry.tier,
        manifest.caps.clone(),
    ))
}

fn unique_run_root(base: &Path, agent_id: &str) -> PathBuf {
    let safe_agent: String = agent_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    base.join(format!(
        "harness-suite-{safe_agent}-{}-{}",
        std::process::id(),
        RUN_COUNTER.fetch_add(1, Ordering::Relaxed)
    ))
}

fn unique_selftest_root(base: &Path, agent_id: &str) -> PathBuf {
    let safe_agent: String = agent_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    base.join(format!(
        "harness-suite-selftest-{safe_agent}-{}-{}",
        std::process::id(),
        SELFTEST_COUNTER.fetch_add(1, Ordering::Relaxed)
    ))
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
