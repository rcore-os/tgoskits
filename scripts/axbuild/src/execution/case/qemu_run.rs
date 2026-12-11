use std::path::Path;

use ostool::{build::config::Cargo, run::qemu::QemuConfig};

use super::types::{PreparedCaseAssets, RunPreparedQemuCaseOptions};
use crate::{context::AppContext, execution::timing};

pub(crate) async fn run_qemu_with_prepared_case_assets(
    app: &mut AppContext,
    cargo: &Cargo,
    qemu: QemuConfig,
    qemu_config_path: &Path,
    prepared_assets: PreparedCaseAssets,
    options: RunPreparedQemuCaseOptions,
) -> anyhow::Result<()> {
    println!(
        "  prepare assets: {:.2?} (pipeline={}, cache={})",
        options.prepare_elapsed,
        prepared_assets.pipeline.as_str(),
        if prepared_assets.cache_hit {
            "hit"
        } else {
            "miss"
        }
    );
    println!(
        "  qemu config: {} (timeout={})",
        qemu_config_path.display(),
        super::super::qemu::qemu_timeout_summary(&qemu)
    );
    println!("  rootfs: {}", prepared_assets.rootfs_path.display());

    let qemu_started = std::time::Instant::now();
    let mut qemu = qemu;
    let checks = super::super::qemu::checks::prepare_serial_groups(&mut qemu, qemu_config_path)?;
    let result = if options.kexec_qemu {
        app.run_qemu_with_profile(cargo, qemu, true).await
    } else {
        app.run_qemu_with_axtest_coverage(cargo, qemu).await
    };
    let check_result = checks.map(|guard| guard.finish()).transpose();
    let qemu_elapsed = qemu_started.elapsed();
    println!("  qemu run: {:.2?}", qemu_elapsed);
    if let Some(mut fields) = options.qemu_timing_fields {
        fields.push(("phase", "qemu-run".to_string()));
        timing::print_timing_line("qemu-case", &fields, qemu_elapsed);
    }

    drop(prepared_assets);
    result?;
    check_result?;
    Ok(())
}
