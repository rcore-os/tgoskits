//! Dimension orchestration: isolation, mock lifecycle and capability skips.
//!
//! One dimension is one fresh mock server, one isolated
//! `<base>/<dim>/{work,home}` and one long-lived harness session. The dimension
//! itself only scripts replies and asserts the real side effects; this module
//! owns setup, counters and cleanup.

use std::{
    fs, io,
    path::Path,
    time::{Duration, Instant},
};

use crate::{
    adapter::{
        Adapter,
        manifest::{AgentManifest, DIMENSIONS},
    },
    core::dimension::{DimCtx, DimResult, Dimension},
    dimensions,
    mock::server::{MockServer, MockStats},
    protocol::protocol_by_id,
};

/// Inputs for running a whole agent: where its adapter and binaries live, and
/// which dimension (if any) to select.
pub struct RunOptions<'a> {
    /// Directory the adapter manifest lives in (config-template base).
    pub adapter_dir: &'a Path,
    /// Directory holding the runner's side binaries (`fake-agent`, ...).
    pub suite_bin_dir: &'a Path,
    /// Base directory; each dimension gets `<base>/<id>/{work,home}`.
    pub base_workdir: &'a Path,
    /// When set, only the dimension with this id runs.
    pub only_dim: Option<&'a str>,
}

/// Run the selected dimensions in suite order (D1..D6).
///
/// With no filter every implemented dimension produces a row: ones the
/// manifest does not declare still appear as `SKIP` so the matrix stays
/// complete. An explicit filter runs only the matching dimension; a known but
/// not-yet-implemented id yields an explicit `SKIP` row instead of an empty
/// matrix. Unknown ids return no rows (the CLI rejects them before calling).
pub fn run_agent(manifest: &AgentManifest, options: &RunOptions<'_>) -> Vec<DimResult> {
    let dims = dimensions::all();

    match options.only_dim {
        Some(only) => {
            if let Some(dim) = dims.iter().find(|dim| dim.id() == only) {
                vec![run_dimension(
                    dim.as_ref(),
                    manifest,
                    options.adapter_dir,
                    options.suite_bin_dir,
                    options.base_workdir,
                )]
            } else if let Some(id) = DIMENSIONS.iter().copied().find(|id| *id == only) {
                vec![DimResult::skip(id, "dimension not implemented")]
            } else {
                Vec::new()
            }
        }
        None => dims
            .iter()
            .map(|dim| {
                run_dimension(
                    dim.as_ref(),
                    manifest,
                    options.adapter_dir,
                    options.suite_bin_dir,
                    options.base_workdir,
                )
            })
            .collect(),
    }
}

/// Run one dimension end to end.
///
/// Undeclared capabilities and missing tools produce `SKIP` rows (the detail
/// names the reason). Setup failures produce `FAIL` rows. Protocol counters
/// always come from the mock server, never from the dimension.
pub fn run_dimension(
    dim: &dyn Dimension,
    manifest: &AgentManifest,
    adapter_dir: &Path,
    suite_bin_dir: &Path,
    base_workdir: &Path,
) -> DimResult {
    let started = Instant::now();

    if !manifest.supports(dim.id()) {
        return stamp(DimResult::skip(dim.id(), "not declared"), started);
    }
    if let Some(missing) = dim
        .required_tools()
        .iter()
        .find(|key| !has_tool(manifest, key))
    {
        return stamp(
            DimResult::skip(dim.id(), format!("missing tool {missing}")),
            started,
        );
    }

    let root = base_workdir.join(dim.id());
    let workdir = root.join("work");
    let home = root.join("home");
    // Reset both directories: a reused --workdir must not let a stale artifact
    // (e.g. D2's `hello` binary) satisfy this run's assertions.
    if let Err(err) = reset_dir(&workdir).and_then(|()| reset_dir(&home)) {
        return stamp(
            DimResult::fail(
                dim.id(),
                format!("reset dimension workspace {}: {err}", root.display()),
            ),
            started,
        );
    }

    let protocol = match protocol_by_id(manifest.protocol.as_str()) {
        Some(protocol) => protocol,
        None => {
            return stamp(
                DimResult::fail(
                    dim.id(),
                    format!(
                        "protocol `{}` is not implemented by the runner",
                        manifest.protocol.as_str()
                    ),
                ),
                started,
            );
        }
    };
    // The scripted handler speaks abstract tool keys and inputs (path/old/new);
    // translate each call into the concrete agent's tool names and input
    // shapes before it reaches the wire.
    let bindings = crate::adapter::manifest::tool_bindings(manifest);
    let tool_result = manifest.tool_result.clone();
    let body_shape = manifest.body_shape.clone();
    let mut inner_script = dim.script(manifest);
    let script = Box::new(move |req: &crate::protocol::ModelRequest| {
        // Fold concrete tool results into the abstract shape before the
        // scenario sees them (codex wraps stdout in exec_command metadata).
        let mut req = req.clone();
        for result in &mut req.tool_results {
            tool_result.normalize(result);
        }
        // Same fold for the user body: claude-code wraps the typed line in
        // runtime-injected `<system-reminder>` blocks.
        req.prompt = body_shape.normalize(&req.prompt);
        match inner_script(&req) {
            crate::protocol::MockReply::Tools(calls) => crate::protocol::MockReply::Tools(
                crate::adapter::manifest::translate_calls(&bindings, calls),
            ),
            other => other,
        }
    });
    let mut server = match MockServer::start(protocol, script) {
        Ok(server) => server,
        Err(err) => {
            return stamp(
                DimResult::fail(dim.id(), format!("start mock server: {err}")),
                started,
            );
        }
    };

    let mock_url = server.base_url();
    let adapter = Adapter::new(
        manifest.clone(),
        adapter_dir,
        suite_bin_dir,
        &workdir,
        &home,
        mock_url.as_str(),
    );
    if let Err(err) = adapter.prepare() {
        let mut result = DimResult::fail(dim.id(), err);
        merge_stats(&mut result, server.stats());
        dump_evidence(&root, &server);
        server.stop();
        return stamp(result, started);
    }

    let mut ctx = DimCtx {
        workdir: &workdir,
        home: &home,
        manifest,
        mock_url: &mock_url,
        adapter: &adapter,
        timeout: Duration::from_millis(manifest.timeouts.default_ms),
    };
    let mut result = dim.run(&mut ctx);
    merge_stats(&mut result, server.stats());
    dump_evidence(&root, &server);
    server.stop();
    stamp(result, started)
}

/// Write the mock's request-level evidence log beside the dimension workspace
/// (`<base>/<dim>/event.log`) so runs leave citable tool-loop evidence even
/// though the server itself is torn down at the end of the dimension.
fn dump_evidence(root: &Path, server: &MockServer) {
    let mut body = server.event_log().join("\n");
    body.push('\n');
    let path = root.join("event.log");
    if let Err(err) = fs::write(&path, body) {
        eprintln!("harness-suite: write evidence {}: {err}", path.display());
    }
}

/// Remove `path` if present, then recreate it empty.
fn reset_dir(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    fs::create_dir_all(path)
}

fn has_tool(manifest: &AgentManifest, key: &str) -> bool {
    matches!(manifest.tools.get(key), Some(Some(_)))
}

fn stamp(mut result: DimResult, started: Instant) -> DimResult {
    result.elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    result
}

fn merge_stats(result: &mut DimResult, stats: MockStats) {
    result.requests = clamp_u32(stats.total_requests);
    result.tool_calls = clamp_u32(stats.tool_calls_emitted);
    result.tool_results = clamp_u32(stats.tool_results_received);
    result.tool_errors = clamp_u32(stats.tool_errors_received);
}

fn clamp_u32(value: u64) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}
