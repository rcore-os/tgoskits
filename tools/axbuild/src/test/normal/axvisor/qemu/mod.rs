use std::{
    collections::BTreeMap,
    io::{self, Write},
    path::{Path, PathBuf},
    time::Instant,
};

use anyhow::Context;
use ostool::{build::config::Cargo, run::qemu::QemuConfig};

use super::{
    AxvisorQemuCase,
    assets::axvisor_case_asset_config,
    discovery::{
        CaseSource, RuntimeKind, discover_qemu_cases, discover_test_group_names,
        list_all_qemu_cases, list_all_qemu_cases_with_archs, suite_roots_label,
    },
    initramfs::prepare_configured_busybox_initramfs,
    parse_target,
    types::PreparedAxvisorQemuCase,
};
use crate::{
    axvisor::{ArgsTestQemu, Axvisor, build, rootfs},
    context::{AxvisorCliArgs, ResolvedAxvisorRequest, SnapshotPersistence},
    execution::{case as test_case, qemu as test_qemu},
    support::fingerprint::sha256_hex,
};

const VCPU_RUNTIME_ERROR: &str = r"VM\[\d+\] run VCpu\[\d+\] get error";

impl Axvisor {
    pub(crate) async fn test_qemu(&mut self, args: ArgsTestQemu) -> anyhow::Result<()> {
        let root = args
            .test_root
            .as_ref()
            .map(|path| path.canonicalize())
            .transpose()?;
        let source = root
            .as_deref()
            .map_or(CaseSource::Tests, CaseSource::External);
        self.run_qemu_cases(args, source).await
    }

    pub(crate) async fn run_qemu_cases(
        &mut self,
        args: ArgsTestQemu,
        source: CaseSource<'_>,
    ) -> anyhow::Result<()> {
        let selectors: Vec<Option<&str>> = if args.test_case.is_empty() {
            vec![None]
        } else {
            args.test_case
                .iter()
                .map(|case| Some(case.as_str()))
                .collect()
        };
        if args.list && args.arch.is_none() && args.target.is_none() && args.test_group.is_none() {
            let mut groups = Vec::new();
            for selector in &selectors {
                let mut selected_groups = Vec::new();
                for group in
                    discover_test_group_names(source, self.app.workspace_root(), RuntimeKind::Qemu)?
                {
                    let case_names = list_all_qemu_cases_with_archs(
                        source,
                        self.app.workspace_root(),
                        &group,
                        *selector,
                    )?;
                    if !case_names.is_empty() {
                        selected_groups.push((group, case_names));
                    }
                }
                if selected_groups.is_empty() {
                    anyhow::bail!("no Axvisor qemu cases match {:?}", selector);
                }
                groups.extend(selected_groups);
            }
            if groups.is_empty() {
                anyhow::bail!(
                    "no Axvisor qemu test cases found under {}",
                    suite_roots_label(source, self.app.workspace_root())
                );
            }
            println!(
                "{}",
                test_qemu::render_qemu_case_forest(source.label(), groups)
            );
            return Ok(());
        }

        let test_group = args.test_group.as_deref().unwrap_or(source.default_group());
        if args.list && args.arch.is_none() && args.target.is_none() {
            let mut case_names = std::collections::BTreeSet::new();
            for selector in &selectors {
                case_names.extend(list_all_qemu_cases(
                    source,
                    self.app.workspace_root(),
                    test_group,
                    *selector,
                )?);
            }
            println!(
                "{}",
                test_qemu::render_case_tree(
                    if test_group == "." {
                        source.label()
                    } else {
                        test_group
                    },
                    case_names
                )
            );
            return Ok(());
        }

        let (arch, target) = parse_target(&args.arch, &args.target)?;
        let mut cases = Vec::new();
        for selected in selectors {
            for case in discover_qemu_cases(
                source,
                self.app.workspace_root(),
                test_group,
                &arch,
                &target,
                selected,
            )? {
                if let Some(existing) = cases.iter_mut().find(|existing: &&mut AxvisorQemuCase| {
                    existing.case.qemu_config_path == case.case.qemu_config_path
                }) {
                    match (&mut existing.selected_checks, case.selected_checks) {
                        (Some(left), Some(right)) => {
                            for name in right {
                                if !left.contains(&name) {
                                    left.push(name);
                                }
                            }
                        }
                        (left, _) => *left = None,
                    }
                } else {
                    cases.push(case);
                }
            }
        }
        if args.list {
            let mut case_names = Vec::new();
            for case in &cases {
                case_names.push(case.case.name.clone());
                let members = case.selected_checks.clone().unwrap_or(
                    crate::axvisor::test::checks::runtime_check_names(&case.case.qemu_config_path)?,
                );
                case_names.extend(
                    members
                        .into_iter()
                        .map(|name| format!("{}/{name}", case.case.name)),
                );
            }
            println!(
                "{}",
                test_qemu::render_case_tree(
                    if test_group == "." {
                        source.label()
                    } else {
                        test_group
                    },
                    case_names
                )
            );
            return Ok(());
        }

        self.execute_qemu_cases(source.label(), &arch, &target, cases, false)
            .await
    }

    pub(crate) async fn execute_qemu_cases(
        &mut self,
        label: &str,
        arch: &str,
        target: &str,
        cases: Vec<AxvisorQemuCase>,
        continue_on_failure: bool,
    ) -> anyhow::Result<()> {
        let total = cases.len();
        println!("running {label} qemu cases for arch: {arch} (target: {target}, cases: {total})");
        let suite_started = Instant::now();
        let mut summary = test_qemu::QemuTestSummary::default();
        let cases = self
            .prepare_qemu_guests(cases, continue_on_failure, &mut summary)
            .await?;
        if continue_on_failure && cases.is_empty() {
            return summary.finish_with_total_detail(label, "case", None);
        }
        let request = self.prepare_request(
            axvisor_qemu_test_build_args(arch, None),
            None,
            None,
            SnapshotPersistence::Discard,
        )?;
        let request = Self::qemu_test_request(request);
        let cases = self
            .prepare_qemu_cases(&request, cases, continue_on_failure, &mut summary)
            .await
            .context("failed to load Axvisor qemu test cases")?;
        if continue_on_failure && cases.is_empty() {
            return summary.finish_with_total_detail(label, "case", None);
        }
        self.app.set_debug_mode(request.debug)?;
        let asset_config = axvisor_case_asset_config();

        let build_groups = test_qemu::prepare_case_build_groups(&cases, |build_config_path| {
            let prepared = cases
                .iter()
                .find(|case| case.case.build_config_path.as_path() == build_config_path)
                .with_context(|| {
                    format!(
                        "missing prepared Axvisor input {}",
                        build_config_path.display()
                    )
                })?;
            Ok((prepared.request.clone(), prepared.cargo.clone()))
        })?;
        // The dashboard bundle depends only on the frontend sources, so build
        // it once for the first group that enables the feature; Phase 2 then
        // packs it into every such case's initramfs.
        let mut web_ui_dist = Ok(None);
        for build_group in &build_groups {
            if crate::axvisor::web_ui::enabled(&build_group.cargo.features) {
                match crate::axvisor::web_ui::build_dist(
                    &build_group.cargo.features,
                    &request.axvisor_dir,
                    self.app.target_dir(),
                ) {
                    Ok(path) => web_ui_dist = Ok(path),
                    Err(error) if continue_on_failure => web_ui_dist = Err(error),
                    Err(error) => return Err(error),
                }
                break;
            }
        }
        let artifact_parent = self.app.target_dir().to_path_buf();
        std::fs::create_dir_all(&artifact_parent).with_context(|| {
            format!(
                "failed to create Axvisor qemu artifact parent {}",
                artifact_parent.display()
            )
        })?;
        let artifact_directory = tempfile::Builder::new()
            .prefix("axvisor-qemu-artifacts-")
            .tempdir_in(&artifact_parent)
            .context("failed to create temporary Axvisor qemu artifact directory")?;
        let mut build_artifacts = Vec::with_capacity(build_groups.len());

        // Phase 1: Build all build groups first so compilation errors surface
        // before any QEMU time is spent. Preserve each executable immediately:
        // Cargo can reuse output paths for different feature groups; retain
        // each executable until its cases have finished.
        for (index, build_group) in build_groups.iter().enumerate() {
            let result = async {
                let output = self
                    .app
                    .build(
                        build_group.cargo.clone(),
                        build_group.request.config_path().map(Path::to_path_buf),
                    )
                    .await?;
                preserve_qemu_build_artifact(output.elf_path(), artifact_directory.path(), index)
            }
            .await
            .with_context(|| {
                format!(
                    "failed to build Axvisor qemu test artifact for build group `{}` ({})",
                    build_group.group.build_group,
                    build_group.group.build_config_path.display()
                )
            });
            match result {
                Ok(path) => build_artifacts.push(Ok(path)),
                Err(error) if continue_on_failure => build_artifacts.push(Err(error)),
                Err(error) => return Err(error),
            }
        }

        // Phase 2: Run all QEMU tests now that every artifact is available.
        let case_groups = build_groups
            .iter()
            .map(|build_group| build_group.group.cases.as_slice())
            .collect::<Vec<_>>();
        let mut case_artifacts =
            plan_qemu_case_artifacts(&case_groups, &build_artifacts, |case| case.qemu.to_bin)?;
        if continue_on_failure {
            let positions = cases
                .iter()
                .enumerate()
                .map(|(index, case)| (&case.case.case.qemu_config_path, index))
                .collect::<BTreeMap<_, _>>();
            case_artifacts.sort_by_key(|item| positions[&item.case.case.case.qemu_config_path]);
        }
        let mut completed = total - cases.len();
        for case_artifact in case_artifacts {
            completed += 1;
            let build_group = &build_groups[case_artifact.build_group_index];
            let case = case_artifact.case;
            let case_name = &case.case.case.name;
            let build_artifact = match case_artifact.build_artifact {
                Ok(path) => path,
                Err(error) => {
                    record_qemu_failure(&mut summary, case_name, error);
                    continue;
                }
            };
            let web_ui_dist = match &web_ui_dist {
                Ok(path) => path.as_deref(),
                Err(error) if crate::axvisor::web_ui::enabled(&build_group.cargo.features) => {
                    record_qemu_failure(&mut summary, case_name, error);
                    continue;
                }
                Err(_) => None,
            };
            crate::progress::report(case_name, "running", total);
            println!("[{completed}/{total}] axvisor qemu {case_name}");

            let case_started = Instant::now();
            let result = async {
                self.app
                    .prepare_elf_artifact(build_artifact.to_path_buf(), case_artifact.to_bin)
                    .await
                    .with_context(|| {
                        format!("failed to activate Axvisor qemu artifact for case `{case_name}`")
                    })?;
                let inputs = crate::axvisor::bundle::case_inputs(&case.case.case.case_dir)?;
                // Kernel reuse does not replace this case's typed packaging inputs.
                let case_request = Self::qemu_case_runtime_request(
                    case,
                    inputs.vm_configs.as_deref(),
                    self.app.workspace_context(),
                )?;
                if crate::rootfs::qemu::has_host_rootfs_wiring(&case.qemu.args) {
                    rootfs::ensure_qemu_assets_ready(
                        &case_request,
                        self.app.workspace_root(),
                        self.app.target_dir(),
                        None,
                    )
                    .await?;
                } else {
                    rootfs::ensure_guest_image_bundles(
                        &case_request,
                        self.app.workspace_root(),
                        self.app.target_dir(),
                    )
                    .await?;
                }
                prepare_configured_busybox_initramfs(
                    &case_request,
                    &inputs,
                    &build_group.cargo,
                    self.app.workspace_root(),
                    self.app.target_dir(),
                )
                .await?;
                let digest = sha256_hex(&std::fs::read(build_artifact)?);
                println!("Axvisor kernel sha256={digest} case={case_name}");
                self.run_qemu_case(
                    &case_request,
                    &build_group.cargo,
                    case,
                    build_artifact,
                    &asset_config,
                    web_ui_dist,
                )
                .await
            }
            .await
            .with_context(|| format!("axvisor qemu test failed for case `{case_name}`"));
            let duration = case_started.elapsed();
            match result {
                Ok(()) => {
                    crate::progress::report(case_name, "passed", total);
                    println!("ok: {case_name} ({duration:.2?})");
                    summary.pass_with_detail(case_name, format!("{duration:.2?}"));
                }
                Err(err) => {
                    crate::progress::report(case_name, "failed", total);
                    eprintln!("failed: {}: {err:#}", case_name);
                    summary.fail_with_detail(case_name, format!("{duration:.2?}"));
                }
            }
        }

        let total_duration = format!("{:.2?}", suite_started.elapsed());
        summary.finish_with_total_detail(label, "case", Some(total_duration.as_str()))
    }

    async fn prepare_qemu_guests(
        &mut self,
        cases: Vec<AxvisorQemuCase>,
        continue_on_failure: bool,
        summary: &mut test_qemu::QemuTestSummary,
    ) -> anyhow::Result<Vec<AxvisorQemuCase>> {
        let mut runnable = Vec::with_capacity(cases.len());
        for case in cases {
            let result =
                crate::axvisor::guest_build::prepare(&mut self.app, &case.case.qemu_config_path)
                    .await;
            match result {
                Ok(()) => runnable.push(case),
                Err(error) if continue_on_failure => {
                    record_qemu_failure(summary, &case.case.name, &error);
                }
                Err(error) => return Err(error),
            }
        }
        Ok(runnable)
    }

    async fn prepare_qemu_cases(
        &mut self,
        request: &ResolvedAxvisorRequest,
        cases: Vec<AxvisorQemuCase>,
        continue_on_failure: bool,
        summary: &mut test_qemu::QemuTestSummary,
    ) -> anyhow::Result<Vec<PreparedAxvisorQemuCase>> {
        let mut prepared = Vec::with_capacity(cases.len());
        let mut contexts_by_build_config = BTreeMap::new();
        for case in cases {
            let name = case.case.name.clone();
            let result = self
                .prepare_qemu_case(request, case, &mut contexts_by_build_config)
                .await;
            match result {
                Ok(case) => prepared.push(case),
                Err(error) if continue_on_failure => record_qemu_failure(summary, &name, &error),
                Err(error) => return Err(error),
            }
        }
        Ok(prepared)
    }

    async fn prepare_qemu_case(
        &mut self,
        request: &ResolvedAxvisorRequest,
        case: AxvisorQemuCase,
        contexts_by_build_config: &mut BTreeMap<PathBuf, (ResolvedAxvisorRequest, Cargo)>,
    ) -> anyhow::Result<PreparedAxvisorQemuCase> {
        let (case_request, cargo) = Self::qemu_case_build_context(
            request,
            &case.build_config_path,
            contexts_by_build_config,
            self.app.workspace_context(),
        )?;
        let expanded = crate::axvisor::test::checks::materialize_selected_runtime_checks(
            &case.case.qemu_config_path,
            &self.app.target_dir().join("axbuild/runtime-configs"),
            case.selected_checks.as_deref(),
        )?;
        let runtime_path = expanded
            .as_ref()
            .map_or(case.case.qemu_config_path.as_path(), |file| file.path());
        let mut qemu = self
            .app
            .read_qemu_config_from_path_for_cargo(&cargo, runtime_path)
            .await
            .with_context(|| {
                format!(
                    "failed to read Axvisor qemu config for case `{}`",
                    case.case.display_name
                )
            })?;
        test_qemu::prepare_host_initramfs(
            self.app.workspace_root(),
            self.app.target_dir(),
            &case.case.case_dir,
            &request.arch,
            &mut qemu,
        )?;
        Ok(PreparedAxvisorQemuCase {
            case,
            qemu,
            request: case_request,
            cargo,
        })
    }

    fn qemu_case_build_context(
        request: &ResolvedAxvisorRequest,
        build_config_path: &Path,
        contexts_by_build_config: &mut BTreeMap<PathBuf, (ResolvedAxvisorRequest, Cargo)>,
        workspace: &crate::context::WorkspaceContext,
    ) -> anyhow::Result<(ResolvedAxvisorRequest, Cargo)> {
        if let Some(context) = contexts_by_build_config.get(build_config_path) {
            return Ok(context.clone());
        }

        let mut request = request.clone();
        let input = crate::build::load_config_input::<crate::axvisor::config::AxvisorConfig>(
            workspace.root(),
            Some(build_config_path),
            None,
        )?;
        if let Some(target) = input.config.common.target.as_deref()
            && target != request.target
        {
            anyhow::bail!(
                "Axvisor test build config {} selects target `{target}`, expected `{}`",
                build_config_path.display(),
                request.target
            );
        }
        request.replace_config_input(input)?;
        let cargo = build::load_cargo_config(&request, workspace)?;
        contexts_by_build_config.insert(
            build_config_path.to_path_buf(),
            (request.clone(), cargo.clone()),
        );
        Ok((request, cargo))
    }

    fn qemu_case_runtime_request(
        case: &PreparedAxvisorQemuCase,
        explicit_vmconfigs: Option<&[PathBuf]>,
        workspace: &crate::context::WorkspaceContext,
    ) -> anyhow::Result<ResolvedAxvisorRequest> {
        let mut request = case.request.clone();
        request.vmconfigs = match explicit_vmconfigs {
            Some(paths) => build::resolve_vmconfigs(paths, workspace)?,
            None => build::load_vmconfigs(&request, workspace)?,
        };
        Ok(request)
    }

    pub(crate) fn qemu_test_request(mut request: ResolvedAxvisorRequest) -> ResolvedAxvisorRequest {
        request.smp = None;
        request.vmconfigs.clear();
        request
    }

    async fn load_qemu_case_config(
        &mut self,
        request: &ResolvedAxvisorRequest,
        case: &PreparedAxvisorQemuCase,
        asset_config: &test_case::CaseAssetConfig,
        web_ui_dist: Option<&Path>,
    ) -> anyhow::Result<(QemuConfig, test_case::PreparedCaseAssets)> {
        let mut qemu = case.qemu.clone();
        let inputs = crate::axvisor::bundle::case_inputs(&case.case.case.case_dir)?;
        let bundle_path = self
            .app
            .target_dir()
            .join("axbuild/axvisor/host-initramfs")
            .join(&request.arch)
            .join(format!("{}.cpio", case.case.case.name.replace('/', "-")));
        crate::axvisor::bundle::attach(
            &request.vmconfigs,
            inputs.vm_configs.is_some(),
            web_ui_dist,
            &bundle_path,
            &mut qemu.boot.initramfs,
        )?;
        test_qemu::apply_timeout_scale(&mut qemu);
        if !qemu
            .fail_regex
            .iter()
            .any(|pattern| pattern == VCPU_RUNTIME_ERROR)
        {
            qemu.fail_regex.push(VCPU_RUNTIME_ERROR.to_string());
        }

        let rootfs_path = rootfs::qemu_rootfs_path(
            request,
            self.app.workspace_root(),
            self.app.target_dir(),
            None,
        )?;
        let prepared_assets = test_case::prepare_case_assets(
            self.app.target_dir(),
            &request.arch,
            &request.target,
            &case.case.case,
            rootfs_path,
            asset_config.clone(),
        )
        .await?;
        if !rootfs::diskless_explicit_qemu(&qemu, true, false) {
            rootfs::patch_qemu_rootfs_path(
                &mut qemu,
                &prepared_assets.rootfs_path,
                crate::rootfs::qemu::RootfsWritePolicy::Discard,
            )?;
        }
        Ok((qemu, prepared_assets))
    }

    async fn run_qemu_case(
        &mut self,
        request: &ResolvedAxvisorRequest,
        cargo: &Cargo,
        case: &PreparedAxvisorQemuCase,
        kernel: &Path,
        asset_config: &test_case::CaseAssetConfig,
        web_ui_dist: Option<&Path>,
    ) -> anyhow::Result<()> {
        let prepare_started = Instant::now();
        let (mut qemu, prepared_assets) = self
            .load_qemu_case_config(request, case, asset_config, web_ui_dist)
            .await?;
        let symbol_initramfs = crate::execution::qemu::prepare_qemu_initramfs_with_symbols(
            &qemu,
            &kernel.with_extension("axbt"),
            &request.target,
        )?;

        // Optional host->guest TCP probe over QEMU user-mode networking. When
        // `[host_http_probe]` is configured, the host acts as a *client* that
        // dials a management API inside the guest through a hostfwd port and
        // asserts the responses entirely host-side. The concrete requests,
        // fixtures, and assertions live with the tests/system case as an
        // executable probe asset (default `http_probe.py` in the case
        // directory); axbuild only orchestrates: forward the port, execute the
        // asset, collect its exit code, and report the result. The guard must
        // live for the whole run, so it is spawned here and dropped at scope
        // end (after QEMU exits).
        //
        // The guard also ends the run: after it stores its verdict it connects
        // to a QMP monitor socket and sends `quit`, so a successful run ends
        // on the probe result instead of the serial-timeout path. The runner
        // owns the QEMU child, so a `quit` QEMU ignores degrades to the case
        // timeout and fails the run (no `/__probe_result` relay inside the
        // guest).
        let host_checks = super::host_checks::prepare(&mut qemu, &case.case)?;
        if let Some(archive) = &symbol_initramfs {
            qemu.boot.initramfs = Some(archive.path().to_string_lossy().into_owned());
        }
        // Both conditions must hold for a probe case: QEMU must run cleanly (a
        // fail_regex match, terminal timeout, or spawn/exit error fails the run
        // even when the probe passed), and the HTTP probe verdict must be
        // `Ok`. For non-probe cases the serial-success path in
        // `run_qemu_with_prepared_case_assets` still applies unchanged.
        let qemu_result = test_case::run_qemu_with_prepared_case_assets(
            &mut self.app,
            cargo,
            qemu,
            &case.case.case,
            prepared_assets,
            test_case::RunPreparedQemuCaseOptions {
                prepare_elapsed: prepare_started.elapsed(),
                qemu_timing_fields: None,
            },
        )
        .await;

        // Join the ordered host checks only after the one QEMU lifetime ends.
        let probe_configured = host_checks.is_configured();
        let probe_outcome = host_checks.finish();
        let probe_result = match probe_outcome {
            Some(outcome) => {
                replay_probe_output(&outcome.output)?;
                Some(outcome.verdict)
            }
            None => None,
        };

        combine_results(qemu_result, probe_configured, probe_result)
    }
}

fn record_qemu_failure(
    summary: &mut test_qemu::QemuTestSummary,
    name: &str,
    error: &anyhow::Error,
) {
    eprintln!("failed before boot: {name}: {error:#}");
    summary.fail_with_detail(name, "not booted".to_string());
}

fn replay_probe_output(output: &[u8]) -> anyhow::Result<()> {
    let mut stdout = io::stdout().lock();
    stdout
        .write_all(output)
        .context("failed to replay host HTTP probe output")?;
    stdout
        .flush()
        .context("failed to flush host HTTP probe output")
}

/// Combine the QEMU runner result and the HTTP probe verdict into the final
/// case result. Both conditions must succeed: `qemu_result` first, then the
/// probe verdict. A fail_regex match, terminal timeout, or QEMU spawn/exit
/// failure therefore fails the run even when the probe passed — the probe may
/// only contribute its verdict once QEMU has run cleanly (e.g. exited via the
/// probe's QMP `quit`).
fn combine_results(
    qemu_result: anyhow::Result<()>,
    probe_configured: bool,
    probe_result: Option<anyhow::Result<()>>,
) -> anyhow::Result<()> {
    qemu_result?;

    match (probe_configured, probe_result) {
        (false, _) => Ok(()),
        (true, Some(result)) => result,
        (true, None) => anyhow::bail!("host http probe produced no verdict"),
    }
}

/// Pick a free loopback port for the QEMU hostfwd listen, then release it so
/// QEMU can bind it. A freshly-assigned ephemeral port avoids stale-port
/// collisions from CI runner reuse (the same ports are never parked on a
/// previous run's leftover QEMU). A small bind-release-bind TOCTOU window
/// exists but is acceptable for a local test harness.
fn axvisor_qemu_test_build_args(arch: &str, config: Option<PathBuf>) -> AxvisorCliArgs {
    AxvisorCliArgs {
        preset: None,
        config,
        arch: Some(arch.to_string()),
        target: None,
        smp: None,
        debug: false,
        vmconfigs: Vec::new(),
    }
}

pub(crate) fn preserve_qemu_build_artifact(
    source: &Path,
    artifact_directory: &Path,
    build_group_index: usize,
) -> anyhow::Result<PathBuf> {
    crate::execution::qemu::preserve_build_artifact(source, artifact_directory, build_group_index)
}

#[derive(Debug)]
pub(crate) struct QemuCaseArtifact<'case, 'artifact, T, A> {
    pub(crate) build_group_index: usize,
    pub(crate) case: &'case T,
    pub(crate) build_artifact: &'artifact A,
    pub(crate) to_bin: bool,
}

pub(crate) fn plan_qemu_case_artifacts<'case, 'artifact, T, A>(
    case_groups: &[&[&'case T]],
    build_artifacts: &'artifact [A],
    to_bin: impl Fn(&T) -> bool,
) -> anyhow::Result<Vec<QemuCaseArtifact<'case, 'artifact, T, A>>> {
    anyhow::ensure!(
        case_groups.len() == build_artifacts.len(),
        "Axvisor qemu build-group count ({}) does not match preserved artifact count ({})",
        case_groups.len(),
        build_artifacts.len()
    );
    Ok(case_groups
        .iter()
        .zip(build_artifacts)
        .enumerate()
        .flat_map(|(build_group_index, (cases, build_artifact))| {
            cases.iter().map({
                let to_bin = &to_bin;
                move |case| QemuCaseArtifact {
                    build_group_index,
                    case: *case,
                    build_artifact,
                    to_bin: to_bin(*case),
                }
            })
        })
        .collect())
}

#[cfg(test)]
mod tests;
