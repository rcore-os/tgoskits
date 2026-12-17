use std::time::Instant;

use anyhow::{Context, bail};

use super::{
    ARCEOS_TEST_SUITE_OS,
    args::{ArgsTestQemu, reject_missing_qemu_target, reject_removed_rust_package_filter},
    c_suite::test_c_qemu,
    directory::test_generic_qemu,
    discovery::selected_qemu_test_groups,
    listing::{
        all_qemu_case_groups, list_c_qemu_cases, list_generic_qemu_cases, list_rust_qemu_cases,
    },
    qemu::run_qemu_case,
    rust_suite::test_rust_qemu,
    types::{ArceosQemuBuildGroup, GenericQemuRunOptions, PreparedArceosQemuCase, QemuTestFlow},
};
use crate::{arceos::ArceOS, execution::qemu as qemu_test};

pub(crate) async fn test_qemu(arceos: &mut ArceOS, args: ArgsTestQemu) -> anyhow::Result<()> {
    reject_removed_rust_package_filter(&args)?;

    if args.list && args.arch.is_none() && args.target.is_none() && args.test_group.is_none() {
        let groups = all_qemu_case_groups(arceos, args.test_case.as_deref())?;
        if groups.is_empty() {
            bail!(
                "no ArceOS qemu test cases found under {}",
                arceos
                    .app
                    .workspace_root()
                    .join("test-suit")
                    .join(ARCEOS_TEST_SUITE_OS)
                    .display()
            );
        }
        println!("{}", qemu_test::render_qemu_case_forest("arceos", groups));
        return Ok(());
    }

    if args.list && args.arch.is_none() && args.target.is_none() {
        let groups = selected_qemu_test_groups(arceos.app.workspace_root(), &args)?;
        let allow_rust_case_miss = args.test_group.is_none() && !args.only_rust;
        let mut trees = Vec::new();
        for group in groups {
            match group {
                QemuTestFlow::Rust => trees.extend(list_rust_qemu_cases(
                    arceos,
                    None,
                    args.test_case.as_deref(),
                    allow_rust_case_miss,
                )?),
                QemuTestFlow::C => {
                    trees.extend(list_c_qemu_cases(arceos, None, args.test_case.as_deref())?)
                }
                QemuTestFlow::Generic(ref group) => trees.extend(list_generic_qemu_cases(
                    arceos,
                    None,
                    group,
                    args.test_case.as_deref(),
                )?),
            }
        }
        if trees.is_empty() {
            bail!("no ArceOS qemu test cases found");
        }
        println!("{}", trees.join("\n"));
        return Ok(());
    }

    let selected_case = args.test_case.as_deref();
    // Resolve the group first so the removed directory-style axtest entry
    // gives its migration hint even though legacy callers omit a target.
    let groups = selected_qemu_test_groups(arceos.app.workspace_root(), &args)?;
    reject_missing_qemu_target(&args)?;
    let (arch, target) = qemu_test::parse_test_target(
        &args.arch,
        &args.target,
        "arceos qemu tests",
        &crate::context::supported_arches(),
        &crate::context::supported_targets(),
        crate::context::resolve_arceos_arch_and_target,
    )?;
    if args.plan {
        return match groups.as_slice() {
            [QemuTestFlow::Rust] => {
                super::rust_suite::print_plan(arceos, &arch, &target, selected_case)
            }
            [QemuTestFlow::C] => super::c_suite::print_plan(arceos, &arch, &target, selected_case),
            [QemuTestFlow::Generic(group)] => {
                let manifest = super::declared::manifest_path(arceos.app.workspace_root(), group)?
                    .with_context(|| {
                        format!("--plan requires package.metadata.axbuild.qemu_suite for {group}")
                    })?;
                super::declared::print_plan(arceos, &manifest, &arch, &target, selected_case)
            }
            _ => bail!("--plan requires one test group"),
        };
    }
    let allow_rust_case_miss = args.test_group.is_none() && !args.only_rust;
    if args.list {
        let mut trees = Vec::new();
        for group in groups {
            match group {
                QemuTestFlow::Rust => trees.extend(list_rust_qemu_cases(
                    arceos,
                    Some((&arch, &target)),
                    selected_case,
                    allow_rust_case_miss,
                )?),
                QemuTestFlow::C => trees.extend(list_c_qemu_cases(
                    arceos,
                    Some((&arch, &target)),
                    args.test_case.as_deref(),
                )?),
                QemuTestFlow::Generic(ref group) => trees.extend(list_generic_qemu_cases(
                    arceos,
                    Some((&arch, &target)),
                    group,
                    selected_case,
                )?),
            }
        }
        if trees.is_empty() {
            bail!("no ArceOS qemu test cases found");
        }
        println!("{}", trees.join("\n"));
        return Ok(());
    }

    crate::context::ensure_qemu_system_available(&arch)?;
    let _affinity_guard = qemu_test::HostCpuAffinityGuard::apply(&args.host_cpu_affinity)?;
    for flow in groups {
        match flow {
            QemuTestFlow::Rust => {
                test_rust_qemu(arceos, &arch, &target, selected_case, allow_rust_case_miss).await?
            }
            QemuTestFlow::C => test_c_qemu(arceos, &target, args.test_case.as_deref()).await?,
            QemuTestFlow::Generic(ref group) => {
                test_generic_qemu(
                    arceos,
                    &arch,
                    &target,
                    group,
                    GenericQemuRunOptions {
                        selected_case,
                        allow_empty: args.test_group.is_none(),
                    },
                )
                .await?
            }
        }
    }
    Ok(())
}

pub(crate) async fn run_prepared_qemu_groups(
    arceos: &mut ArceOS,
    build_subject: &str,
    group_label: &str,
    prepared: &[PreparedArceosQemuCase],
) -> anyhow::Result<()> {
    let total = prepared.len();
    let build_groups = group_arceos_qemu_cases_by_build_identity(prepared);
    let suite_started = Instant::now();
    let mut summary = qemu_test::QemuTestSummary::default();
    let mut completed = 0;
    for build_group in &build_groups {
        let build_output = arceos
            .app
            .build(
                build_group.cargo.clone(),
                build_group
                    .request
                    .config_path()
                    .map(std::path::Path::to_path_buf),
            )
            .await
            .with_context(|| {
                let feature = build_group
                    .feature
                    .map(|feature| format!(" with feature `{feature}`"))
                    .unwrap_or_default();
                format!(
                    "failed to build ArceOS {build_subject} qemu test artifact for package \
                     `{}`{feature} in build group `{}` ({})",
                    build_group.package,
                    build_group.build_group,
                    build_group.build_config_path.display()
                )
            })?;
        let map_path = build_output.elf_path().with_extension("axbt");

        for case in &build_group.cases {
            completed += 1;
            let case_name = &case.case.case.name;
            crate::progress::report(case_name, "running", total);
            println!("[{completed}/{total}] {group_label} qemu {case_name}");
            let case_started = Instant::now();
            let result = run_qemu_case(arceos, case, &map_path)
                .await
                .with_context(|| format!("{group_label} qemu test failed for case `{case_name}`"));
            let duration = case_started.elapsed();
            match result {
                Ok(()) => {
                    crate::progress::report(case_name, "passed", total);
                    println!("ok: {case_name} ({duration:.2?})");
                    summary.pass_with_detail(case_name, format!("{duration:.2?}"));
                }
                Err(err) => {
                    crate::progress::report(case_name, "failed", total);
                    eprintln!("failed: {case_name}: {err:#}");
                    summary.fail_with_detail(case_name, format!("{duration:.2?}"));
                }
            }
        }
    }
    let total_duration = format!("{:.2?}", suite_started.elapsed());
    summary.finish_with_total_detail(group_label, "case", Some(total_duration.as_str()))
}

pub(crate) fn group_arceos_qemu_cases_by_build_identity(
    cases: &[PreparedArceosQemuCase],
) -> Vec<ArceosQemuBuildGroup<'_>> {
    let mut groups = Vec::<ArceosQemuBuildGroup<'_>>::new();
    for case in cases {
        if let Some(group) = groups.iter_mut().find(|group| {
            group.build_config_path == case.case.build_config_path
                && group.package == case.case.package
                && group.features == case.case.features.as_slice()
                && group.cargo.env == case.cargo.env
        }) {
            group.cases.push(case);
            continue;
        }

        groups.push(ArceosQemuBuildGroup {
            build_group: &case.case.build_group,
            build_config_path: &case.case.build_config_path,
            package: &case.case.package,
            feature: case.case.feature.as_deref(),
            features: &case.case.features,
            request: case.request.clone(),
            cargo: case.cargo.clone(),
            cases: vec![case],
        });
    }
    groups
}

#[cfg(test)]
pub(crate) fn parse_target(
    arch: &Option<String>,
    target: &Option<String>,
) -> anyhow::Result<(String, String)> {
    qemu_test::parse_test_target(
        arch,
        target,
        "arceos qemu tests",
        &crate::context::supported_arches(),
        &crate::context::supported_targets(),
        crate::context::resolve_arceos_arch_and_target,
    )
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use ostool::{build::config::Cargo, run::qemu::QemuConfig};

    use super::*;
    use crate::{
        arceos::test::{ARCEOS_RUST_TEST_PACKAGE, types::ArceosQemuCase},
        context::ResolvedBuildRequest,
        execution::case::TestQemuCase,
    };

    #[test]
    fn rejects_unsupported_targets() {
        let rejected_target = "mips64-unknown-none".to_string();
        let err = parse_target(&None, &Some(rejected_target.clone())).unwrap_err();
        assert!(err.to_string().contains(&rejected_target));
    }

    #[test]
    fn arceos_qemu_build_identity_includes_feature() {
        let build_config = PathBuf::from("/tmp/arceos/build-x86_64-unknown-none.toml");
        let cases = vec![
            prepared_arceos_qemu_case("one", "feature-one", &build_config),
            prepared_arceos_qemu_case("two", "feature-two", &build_config),
            prepared_arceos_qemu_case("one/again", "feature-one", &build_config),
        ];

        let groups = group_arceos_qemu_cases_by_build_identity(&cases);

        assert_eq!(groups[0].package, ARCEOS_RUST_TEST_PACKAGE);
        assert_eq!(groups[0].feature, Some("feature-one"));
        assert_eq!(groups[1].package, ARCEOS_RUST_TEST_PACKAGE);
        assert_eq!(groups[1].feature, Some("feature-two"));

        let mut single = cases[0].clone();
        single
            .cargo
            .env
            .insert("AX_CPU_TEST_CASE".to_owned(), "one".to_owned());
        let selections = [cases[0].clone(), single, cases[0].clone()];
        let groups = group_arceos_qemu_cases_by_build_identity(&selections);
        assert_eq!(
            groups.len(),
            2,
            "different generated call selections must not share a build"
        );
        assert_eq!(groups[0].cases.len(), 2);
        assert_eq!(groups[1].cases.len(), 1);
    }

    fn prepared_arceos_qemu_case(
        name: &str,
        feature: &str,
        build_config_path: &Path,
    ) -> PreparedArceosQemuCase {
        PreparedArceosQemuCase {
            verify_pcm_output: true,
            case: ArceosQemuCase {
                case: TestQemuCase {
                    name: name.to_string(),
                    display_name: name.to_string(),
                    case_dir: PathBuf::from(format!("/tmp/{name}")),
                    qemu_config_path: PathBuf::from(format!("/tmp/{name}/qemu-x86_64.toml")),
                    test_commands: Vec::new(),
                    grouped_command_selection: Default::default(),
                    host_http_server: None,
                    subcases: Vec::new(),
                    grouped_subcase_filter: None,
                    ltp_case_id: None,
                },
                build_group: "std".to_string(),
                build_config_path: build_config_path.to_path_buf(),
                package: ARCEOS_RUST_TEST_PACKAGE.to_string(),
                feature: Some(feature.to_string()),
                features: vec![feature.to_string()],
            },
            request: ResolvedBuildRequest {
                package: ARCEOS_RUST_TEST_PACKAGE.to_string(),
                arch: "x86_64".to_string(),
                target: "x86_64-unknown-none".to_string(),
                smp: None,
                debug: false,
                qemu_config: None,
                uboot_config: None,
                ..crate::context::test_support::arceos_request(
                    build_config_path,
                    ARCEOS_RUST_TEST_PACKAGE,
                    "x86_64",
                    "x86_64-unknown-none",
                )
            },
            cargo: Cargo {
                env: Default::default(),
                target: "x86_64-unknown-none".to_string(),
                package: ARCEOS_RUST_TEST_PACKAGE.to_string(),
                features: vec![feature.to_string()],
                log: None,
                extra_config: None,
                profile: None,
                disable_someboot_build_config: true,
                args: Vec::new(),
                pre_build_cmds: Vec::new(),
                post_build_cmds: Vec::new(),
                to_bin: false,
                bin: None,
                test: None,
            },
            qemu: QemuConfig::default(),
        }
    }
}
