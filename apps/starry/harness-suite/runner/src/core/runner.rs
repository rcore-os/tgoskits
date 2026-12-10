//! Dimension orchestration: isolation, mock lifecycle and capability skips.
//!
//! One dimension is one fresh mock server, one isolated
//! `<base>/<dim>/{work,home}` and one long-lived harness session. The dimension
//! itself only scripts replies and asserts the real side effects; this module
//! owns setup, counters and cleanup.

use std::{
    fs,
    path::Path,
    time::{Duration, Instant},
};

use crate::{
    adapter::{Adapter, manifest::AgentManifest},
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
/// complete. An explicit filter runs only the matching dimension.
pub fn run_agent(manifest: &AgentManifest, options: &RunOptions<'_>) -> Vec<DimResult> {
    dimensions::all()
        .iter()
        .filter(|dim| match options.only_dim {
            Some(only) => dim.id() == only,
            None => true,
        })
        .map(|dim| {
            run_dimension(
                dim.as_ref(),
                manifest,
                options.adapter_dir,
                options.suite_bin_dir,
                options.base_workdir,
                options.only_dim,
            )
        })
        .collect()
}

/// Run one dimension end to end.
///
/// Undeclared capabilities and missing tools produce `SKIP` rows (the detail
/// names the reason). Setup failures produce `FAIL` rows. Protocol counters
/// always come from the mock server, never from the dimension.
///
/// `only_id` is accepted for signature stability with the orchestrator; row
/// selection already happened in [`run_agent`].
pub fn run_dimension(
    dim: &dyn Dimension,
    manifest: &AgentManifest,
    adapter_dir: &Path,
    suite_bin_dir: &Path,
    base_workdir: &Path,
    _only_id: Option<&str>,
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
    if let Err(err) = create_dir(&workdir).and_then(|()| create_dir(&home)) {
        return stamp(
            DimResult::fail(
                dim.id(),
                format!("create dimension workspace {}: {err}", root.display()),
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
    let mut server = match MockServer::start(protocol, dim.script(manifest)) {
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
    server.stop();
    stamp(result, started)
}

fn create_dir(path: &Path) -> std::io::Result<()> {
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
