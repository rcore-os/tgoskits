#![cfg_attr(not(any(windows, unix)), no_std)]
#![cfg(any(windows, unix))]

mod app;
pub mod arceos;
pub mod axloader;
pub mod axvisor;
mod build;
mod checks;
mod cli;
pub mod context;
mod execution;
pub mod image;
mod profiling;
mod rootfs;
pub mod starry;
mod support;
mod test;
mod tools;

pub(crate) use cli::{ClippyArgs, SyncLintArgs};
pub use cli::{command, run, run_from, run_with_systems};
pub use test::suite::{SuiteRecord, check_test_catalog};

/// Validate application configurations and declared inputs relative to an explicit workspace root.
/// This check does not build, prepare assets, start QEMU, or contact a board service.
pub fn check_app_catalog(root: &std::path::Path) -> anyhow::Result<()> {
    app::check_catalog(root)
}

/// Return the accepted input schema without resolving files or starting a target.
pub fn input_schema(kind: &str) -> anyhow::Result<serde_json::Value> {
    let schema = match kind {
        "arceos" => arceos::config::ArceosConfig::input_schema()?,
        "starry" => starry::config::StarryConfig::input_schema()?,
        "axvisor" => axvisor::config::AxvisorConfig::input_schema()?,
        "board" => schemars::schema_for!(ostool::board::config::BoardRunConfig),
        "qemu" => schemars::schema_for!(ostool::run::qemu::QemuConfig),
        _ => anyhow::bail!("unknown configuration type {kind}"),
    };
    Ok(schema.to_value())
}

mod progress;
