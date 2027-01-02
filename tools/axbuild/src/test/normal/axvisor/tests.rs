use std::{
    fs,
    path::{Path, PathBuf},
};

use tempfile::tempdir;

use super::{
    discovery::{CaseSource, RuntimeKind},
    *,
};

/// Applications and functional tests have independent configuration namespaces.
const TEST_SUIT_ROOT: &str = "tests/system/axvisor";
const MIGRATED_SUITE_ROOT: &str = "apps/axvisor";

fn write_qemu_config(root: &Path, case: &str, arch: &str, body: &str) -> PathBuf {
    write_qemu_config_in_group(root, ".", "default", case, arch, body)
}

fn write_qemu_config_in_group(
    root: &Path,
    group: &str,
    build_group: &str,
    case: &str,
    arch: &str,
    body: &str,
) -> PathBuf {
    write_qemu_config_in_suite_root(root, TEST_SUIT_ROOT, group, build_group, case, arch, body)
}

fn write_qemu_config_in_suite_root(
    root: &Path,
    suite_root: &str,
    group: &str,
    build_group: &str,
    case: &str,
    arch: &str,
    body: &str,
) -> PathBuf {
    let dir = root
        .join(suite_root)
        .join(group)
        .join(build_group)
        .join(case);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("qemu-{arch}.toml"));
    fs::write(&path, body).unwrap();
    path
}

fn write_qemu_build_config(root: &Path, group: &str, build_group: &str, target: &str) -> PathBuf {
    write_qemu_build_config_in_suite_root(root, TEST_SUIT_ROOT, group, build_group, target)
}

fn write_qemu_build_config_in_suite_root(
    root: &Path,
    suite_root: &str,
    group: &str,
    build_group: &str,
    target: &str,
) -> PathBuf {
    let dir = root.join(suite_root).join(group).join(build_group);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("build-{target}.toml"));
    fs::write(
        &path,
        format!("target = \"{target}\"\nfeatures = []\nlog = \"Info\"\nvm_configs = []\n"),
    )
    .unwrap();
    path
}

fn write_board_build_config(root: &Path, build_group: &str) -> PathBuf {
    write_qemu_build_config_in_suite_root(
        root,
        TEST_SUIT_ROOT,
        ".",
        build_group,
        "aarch64-unknown-none-softfloat",
    )
}

fn write_board_config(root: &Path, case: &str, name: &str, body: &str) -> PathBuf {
    write_board_config_in_group(root, ".", "default", case, name, body)
}

fn write_board_config_in_group(
    root: &Path,
    group: &str,
    build_group: &str,
    case: &str,
    name: &str,
    body: &str,
) -> PathBuf {
    write_board_config_in_suite_root(root, TEST_SUIT_ROOT, group, build_group, case, name, body)
}

fn write_board_config_in_suite_root(
    root: &Path,
    suite_root: &str,
    group: &str,
    build_group: &str,
    case: &str,
    name: &str,
    body: &str,
) -> PathBuf {
    let dir = root
        .join(suite_root)
        .join(group)
        .join(build_group)
        .join(case);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("board-{name}.toml"));
    fs::write(&path, body).unwrap();
    path
}

#[test]
fn rejects_unsupported_arches() {
    let err = parse_target(&Some("mips64".to_string()), &None).unwrap_err();
    let err = err.to_string();

    assert!(err.contains("mips64"));
    assert!(err.contains("aarch64"));
    assert!(err.contains("loongarch64"));
    assert!(err.contains("riscv64"));
    assert!(err.contains("x86_64"));
}

#[test]
fn discovers_only_cases_with_matching_qemu_config() {
    let root = tempdir().unwrap();
    let build_config = write_qemu_build_config(
        root.path(),
        ".",
        "default",
        "aarch64-unknown-none-softfloat",
    );
    write_qemu_build_config(root.path(), ".", "default", "x86_64-unknown-none");
    write_qemu_config(
        root.path(),
        "smoke",
        "aarch64",
        "shell_check_steps = [{ shell_prefix = \"~ #\", shell_cmd = \"pwd\" }]\nsuccess_regex = \
         []\nfail_regex = []\n",
    );
    write_qemu_config(
        root.path(),
        "x86-only",
        "x86_64",
        "shell_check_steps = [{ shell_prefix = \">>\", shell_cmd = \"hello_world\" }]\nfail_regex \
         = []\n",
    );
    let profiles = root.path().join(TEST_SUIT_ROOT).join("qemu/profiles");
    fs::create_dir_all(&profiles).unwrap();
    fs::write(profiles.join("qemu-aarch64-template.toml"), "args = []\n").unwrap();

    let cases = discover_qemu_cases(
        root.path(),
        ".",
        "aarch64",
        "aarch64-unknown-none-softfloat",
        None,
    )
    .unwrap();

    assert_eq!(
        cases
            .iter()
            .map(|case| case.case.name.as_str())
            .collect::<Vec<_>>(),
        vec!["smoke"]
    );
    assert_eq!(cases[0].build_config_path, build_config);
}

#[test]
fn rejects_test_commands_during_axvisor_case_discovery() {
    for steps in [
        "",
        "[[shell_check_steps]]\nshell_prefix = \"guest#\"\nshell_cmd = \
         \"run-tests\"\nsuccess_regex = [\"PASSED\"]\n",
    ] {
        let root = tempdir().unwrap();
        write_qemu_build_config(
            root.path(),
            ".",
            "default",
            "aarch64-unknown-none-softfloat",
        );
        let path = write_qemu_config(
            root.path(),
            "unsupported",
            "aarch64",
            &format!("test_commands = [\"/usr/bin/test-a\"]\n{steps}"),
        );
        let error = discover_qemu_cases(
            root.path(),
            ".",
            "aarch64",
            "aarch64-unknown-none-softfloat",
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("test_commands"), "{error}");
        assert!(error.contains("shell_check_steps"), "{error}");
        assert!(error.contains(&path.display().to_string()), "{error}");
    }
}

#[test]
fn selected_case_requires_matching_qemu_config() {
    let root = tempdir().unwrap();
    write_qemu_build_config(
        root.path(),
        ".",
        "default",
        "aarch64-unknown-none-softfloat",
    );
    write_qemu_build_config(root.path(), ".", "default", "x86_64-unknown-none");
    write_qemu_config(
        root.path(),
        "smoke",
        "x86_64",
        "shell_check_steps = [{ shell_prefix = \">>\", shell_cmd = \"hello_world\" }]\nfail_regex \
         = []\n",
    );

    let err = discover_qemu_cases(
        root.path(),
        ".",
        "aarch64",
        "aarch64-unknown-none-softfloat",
        Some("smoke"),
    )
    .unwrap_err();

    assert!(err.to_string().contains("none provide `qemu-aarch64.toml`"));
}

#[test]
fn selected_qemu_case_skips_non_qemu_case_with_same_name() {
    let root = tempdir().unwrap();
    write_qemu_build_config(
        root.path(),
        ".",
        "board-orangepi-5-plus",
        "aarch64-unknown-none-softfloat",
    );
    write_qemu_build_config(root.path(), ".", "qemu", "aarch64-unknown-none-softfloat");
    write_board_config_in_group(
        root.path(),
        ".",
        "board-orangepi-5-plus",
        "smoke",
        "orangepi-5-plus",
        "board_type = \"OrangePi-5-Plus\"\n",
    );
    write_qemu_config_in_group(
        root.path(),
        ".",
        "qemu",
        "smoke",
        "aarch64",
        "shell_check_steps = [{ shell_prefix = \"~ #\", shell_cmd = \"pwd\" }]\nsuccess_regex = \
         []\nfail_regex = []\n",
    );

    let cases = discover_qemu_cases(
        root.path(),
        ".",
        "aarch64",
        "aarch64-unknown-none-softfloat",
        Some("smoke"),
    )
    .unwrap();

    assert_eq!(cases.len(), 1);
    assert_eq!(cases[0].build_group, "qemu");
    assert_eq!(cases[0].case.name, "smoke");
}

#[test]
fn discovers_qemu_cases_from_selected_group() {
    let root = tempdir().unwrap();
    write_qemu_build_config(
        root.path(),
        ".",
        "default",
        "aarch64-unknown-none-softfloat",
    );
    write_qemu_build_config(
        root.path(),
        "stress",
        "stress-default",
        "aarch64-unknown-none-softfloat",
    );
    write_qemu_config(
        root.path(),
        "smoke",
        "aarch64",
        "shell_check_steps = [{ shell_prefix = \">>\", shell_cmd = \"normal\" }]\nsuccess_regex = \
         []\nfail_regex = []\n",
    );
    write_qemu_config_in_group(
        root.path(),
        "stress",
        "stress-default",
        "load",
        "aarch64",
        "shell_check_steps = [{ shell_prefix = \">>\", shell_cmd = \"stress\" }]\nsuccess_regex = \
         []\nfail_regex = []\n",
    );

    let cases = discover_qemu_cases(
        root.path(),
        "stress",
        "aarch64",
        "aarch64-unknown-none-softfloat",
        None,
    )
    .unwrap();

    assert_eq!(
        cases
            .iter()
            .map(|case| case.case.name.as_str())
            .collect::<Vec<_>>(),
        vec!["load"]
    );
}

#[test]
fn external_named_groups_keep_default_and_custom_cases_isolated() {
    let root = tempdir().unwrap();
    let suite = root.path().join("external-configurations");
    for (group, build, case) in [
        ("normal", "default", "baseline"),
        ("custom", "firmware", "smoke"),
    ] {
        write_qemu_build_config_in_suite_root(
            root.path(),
            "external-configurations",
            group,
            build,
            "x86_64-unknown-none",
        );
        write_qemu_config_in_suite_root(
            root.path(),
            "external-configurations",
            group,
            build,
            case,
            "x86_64",
            r#"shell_check_steps = [{ shell_prefix = ">>", shell_cmd = "hello_world" }]
fail_regex = []
"#,
        );
    }
    let source = CaseSource::External(&suite);
    let normal_cases = discovery::discover_qemu_cases(
        source,
        root.path(),
        source.default_group(),
        "x86_64",
        "x86_64-unknown-none",
        None,
    )
    .unwrap();
    assert_eq!(normal_cases.len(), 1);
    assert_eq!(normal_cases[0].case.name, "baseline");
    let custom_cases = discovery::discover_qemu_cases(
        source,
        root.path(),
        "custom",
        "x86_64",
        "x86_64-unknown-none",
        None,
    )
    .unwrap();
    assert_eq!(custom_cases.len(), 1);
    assert_eq!(custom_cases[0].case.name, "smoke");
    assert_eq!(custom_cases[0].build_group, "firmware");
}

#[test]
fn rejects_unknown_qemu_test_group() {
    let root = tempdir().unwrap();
    write_qemu_build_config(
        root.path(),
        ".",
        "default",
        "aarch64-unknown-none-softfloat",
    );
    write_qemu_config(
        root.path(),
        "smoke",
        "aarch64",
        "shell_check_steps = [{ shell_prefix = \">>\", shell_cmd = \"normal\" }]\nsuccess_regex = \
         []\nfail_regex = []\n",
    );

    let err = discover_qemu_cases(
        root.path(),
        "unknown",
        "aarch64",
        "aarch64-unknown-none-softfloat",
        None,
    )
    .unwrap_err();

    assert_eq!(
        err.to_string(),
        format!(
            "unsupported Axvisor test group `unknown` for QEMU under {}",
            root.path().join(TEST_SUIT_ROOT).display()
        )
    );
}

#[test]
fn returns_all_board_test_groups_when_no_filter_is_given() {
    let root = tempdir().unwrap();
    write_board_build_config(root.path(), "default");
    write_board_config(
        root.path(),
        "smoke",
        "phytiumpi",
        "board_type = \"PhytiumPi\"\n",
    );
    write_board_config(
        root.path(),
        "smoke",
        "orangepi-5-plus",
        "board_type = \"OrangePi-5-Plus\"\n",
    );

    let groups = discover_board_test_groups(root.path(), ".", &[], &[]).unwrap();

    assert_eq!(
        groups
            .iter()
            .map(|group| format!("{}/{}", group.name, group.board_name))
            .collect::<Vec<_>>(),
        vec!["smoke/orangepi-5-plus", "smoke/phytiumpi"]
    );
}

#[test]
fn board_case_uses_unique_nearest_build_config_without_target_assumption() {
    let root = tempdir().unwrap();
    let wrapper_dir = root.path().join("tests/system/axvisor/board-custom");
    let case_dir = wrapper_dir.join("smoke");
    fs::create_dir_all(&case_dir).unwrap();
    let build_config = wrapper_dir.join("build-riscv64gc-unknown-none-elf.toml");
    fs::write(&build_config, "target = \"riscv64gc-unknown-none-elf\"\n").unwrap();
    let board_test_config = case_dir.join("board-custom.toml");
    fs::write(&board_test_config, "board_type = \"Custom\"\n").unwrap();

    let groups = discover_board_test_groups(root.path(), ".", &[], &[]).unwrap();

    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].name, "smoke");
    assert_eq!(groups[0].board_name, "custom");
    assert_eq!(groups[0].build_config, build_config);
    assert_eq!(groups[0].board_test_config_path, board_test_config);
}

#[test]
fn merges_benchmark_suite_root_into_board_discovery() {
    let root = tempdir().unwrap();
    let benchmark_wrapper = root
        .path()
        .join("tests/benchmarks/axvisor/board-orangepi-5-plus/vcpu-perf");
    let benchmark_case = benchmark_wrapper.join("performance");
    fs::create_dir_all(&benchmark_case).unwrap();
    let benchmark_build_config =
        benchmark_wrapper.join("build-aarch64-unknown-none-softfloat.toml");
    fs::write(
        &benchmark_build_config,
        "target = \"aarch64-unknown-none-softfloat\"\n",
    )
    .unwrap();
    let benchmark_board_config = benchmark_case.join("board-orangepi-5-plus.toml");
    fs::write(
        &benchmark_board_config,
        "board_type = \"OrangePi-5-Plus\"\n",
    )
    .unwrap();

    let benchmark_only = discover_board_test_groups(root.path(), ".", &[], &[]).unwrap();
    assert_eq!(benchmark_only.len(), 1);
    assert_eq!(
        benchmark_only[0].board_test_config_path,
        benchmark_board_config
    );

    let regular_build_config = write_board_build_config(root.path(), "board-orangepi-5-plus");
    let regular_board_config = write_board_config_in_group(
        root.path(),
        ".",
        "board-orangepi-5-plus",
        "smoke",
        "orangepi-5-plus",
        "board_type = \"OrangePi-5-Plus\"\n",
    );

    let groups = discover_board_test_groups(root.path(), ".", &[], &[]).unwrap();

    assert_eq!(groups.len(), 2);
    let benchmark = groups
        .iter()
        .find(|group| group.name == "performance")
        .expect("benchmark board case must be discovered");
    assert_eq!(benchmark.board_name, "orangepi-5-plus");
    assert_eq!(benchmark.build_config, benchmark_build_config);
    assert_eq!(benchmark.board_test_config_path, benchmark_board_config);
    let regular = groups
        .iter()
        .find(|group| group.name == "smoke")
        .expect("regular board case must stay discoverable");
    assert_eq!(regular.board_name, "orangepi-5-plus");
    assert_eq!(regular.build_config, regular_build_config);
    assert_eq!(regular.board_test_config_path, regular_board_config);

    let selected = discover_board_test_groups(
        root.path(),
        ".",
        &["performance".to_string()],
        &["orangepi-5-plus".to_string()],
    )
    .unwrap();
    assert!(
        discover_board_test_groups(root.path(), ".", &[], &["orangepi-5-plus-vcpu-perf".into()])
            .is_err()
    );
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].name, "performance");

    fs::rename(
        benchmark_board_config,
        benchmark_case.join("board-orangepi-5-plus-vcpu-perf.toml"),
    )
    .unwrap();
    let err = discover_board_test_groups(root.path(), ".", &[], &[]).unwrap_err();
    assert!(err.to_string().contains("use board-orangepi-5-plus.toml"));
}

#[test]
fn legacy_normal_board_group_selects_only_declared_cases() {
    let root = tempdir().unwrap();
    let wrapper = "board/migrated";
    let config = "board_type = \"Fixture\"\n";
    write_board_build_config(root.path(), wrapper);
    let smoke_path = write_board_config_in_group(
        root.path(),
        ".",
        wrapper,
        "smoke",
        "migrated",
        &format!("{config}\n[axbuild]\nlegacy_group = \"normal\"\n"),
    );
    write_board_config_in_group(root.path(), ".", wrapper, "other", "migrated", config);
    let other_root = "board/unrelated";
    write_board_build_config(root.path(), other_root);
    write_board_config_in_group(root.path(), ".", other_root, "smoke", "unrelated", config);

    let normal = discover_board_test_groups(
        root.path(),
        "normal",
        &["smoke".into()],
        &["migrated".into()],
    )
    .unwrap();
    assert_eq!(normal.len(), 1);
    assert_eq!(normal[0].name, "smoke");
    assert_eq!(normal[0].board_test_config_path, smoke_path);
    let normal = discover_board_test_groups(root.path(), "normal", &[], &[]).unwrap();
    assert_eq!(normal.len(), 1);
    assert_eq!(normal[0].board_test_config_path, smoke_path);
    let runtime = super::checks::materialize_runtime_checks(&smoke_path, root.path())
        .unwrap()
        .expect("discovery metadata must be stripped before loading the board run configuration");
    let runtime: toml::Table =
        toml::from_str(&fs::read_to_string(runtime.path()).unwrap()).unwrap();
    assert_eq!(runtime, toml::from_str::<toml::Table>(config).unwrap());

    for group in [".", "board"] {
        let groups = discover_board_test_groups(root.path(), group, &[], &[]).unwrap();
        assert_eq!(
            groups
                .iter()
                .map(|case| (case.name.as_str(), case.board_name.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("other", "migrated"),
                ("smoke", "migrated"),
                ("smoke", "unrelated")
            ]
        );
    }

    for group in ["unrelated", "../board"] {
        assert!(discover_board_test_groups(root.path(), group, &[], &[]).is_err());
    }
    fs::write(&smoke_path, config).unwrap();
    let error = discover_board_test_groups(root.path(), "normal", &[], &[]).unwrap_err();
    assert_eq!(
        error.to_string(),
        format!(
            "unsupported Axvisor test group `normal` for board under {}",
            root.path().join(TEST_SUIT_ROOT).display()
        )
    );

    fs::write(
        &smoke_path,
        format!("{config}\n[axbuild]\nlegacy_group = \"../normal\"\n"),
    )
    .unwrap();
    let error = discover_board_test_groups(root.path(), "normal", &[], &[]).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("invalid legacy group `../normal`")
    );
    fs::write(
        smoke_path,
        format!("{config}\n[axbuild]\nlegacy_group = \"normal\"\n"),
    )
    .unwrap();
    write_qemu_build_config(
        root.path(),
        "normal",
        "physical",
        "aarch64-unknown-none-softfloat",
    );
    let physical = write_board_config_in_group(
        root.path(),
        "normal",
        "physical",
        "original",
        "physical",
        config,
    );
    let normal = discover_board_test_groups(root.path(), "normal", &[], &[]).unwrap();
    assert_eq!(normal.len(), 1);
    assert_eq!(normal[0].board_test_config_path, physical);
}

#[test]
fn filters_board_test_group_by_case() {
    let root = tempdir().unwrap();
    let build_config = write_board_build_config(root.path(), "default");
    let board_test_config = write_board_config(
        root.path(),
        "smoke",
        "phytiumpi",
        "board_type = \"PhytiumPi\"\n",
    );

    let groups = discover_board_test_groups(root.path(), ".", &["smoke".to_string()], &[]).unwrap();

    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].name, "smoke");
    assert_eq!(groups[0].board_name, "phytiumpi");
    assert_eq!(groups[0].build_config, build_config);
    assert_eq!(groups[0].board_test_config_path, board_test_config);
}

#[test]
fn filters_board_test_groups_by_board() {
    let root = tempdir().unwrap();
    write_board_build_config(root.path(), "default");
    write_board_config(
        root.path(),
        "smoke",
        "phytiumpi",
        "board_type = \"PhytiumPi\"\n",
    );
    write_board_config(
        root.path(),
        "syscall",
        "phytiumpi",
        "board_type = \"PhytiumPi\"\n",
    );
    write_board_config(
        root.path(),
        "smoke",
        "orangepi-5-plus",
        "board_type = \"OrangePi-5-Plus\"\n",
    );

    let groups =
        discover_board_test_groups(root.path(), ".", &[], &["phytiumpi".to_string()]).unwrap();

    assert_eq!(
        groups
            .iter()
            .map(|group| format!("{}/{}", group.name, group.board_name))
            .collect::<Vec<_>>(),
        vec!["smoke/phytiumpi", "syscall/phytiumpi"]
    );
}

#[test]
fn discovers_uboot_test_group_from_board_cases() {
    let root = tempdir().unwrap();
    let build_config = write_board_build_config(root.path(), "board-rdk-s100");
    let board_test_config = write_board_config_in_group(
        root.path(),
        ".",
        "board-rdk-s100",
        "linux",
        "rdk-s100",
        "board_type = \"RDK-S100\"\nuboot_cmd = [\"run ab_select_cmd\", \"run \
         avb_boot\"]\nfail_regex = [\"(?i)panic\"]\n\n[[shell_check_steps]]\nsuccess_regex = \
         [\"ubuntu login:\"]\n",
    );

    let group = discovery::discover_uboot_test_group(root.path(), "rdk-s100", "linux").unwrap();

    assert_eq!(group.name, "linux");
    assert_eq!(group.board_name, "rdk-s100");
    assert_eq!(group.build_config, build_config);
    assert_eq!(group.board_test_config_path, board_test_config);

    let target = crate::test::suite::Target {
        os: "axvisor".into(),
        env: "board".into(),
        name: "rdk-s100".into(),
    };
    let entries = super::catalog::discover(root.path(), &target).unwrap();
    let [entry] = entries.as_slice() else {
        panic!("expected exactly one board case");
    };
    assert_eq!(entry.case.id, "board/rdk-s100/linux");
    assert_eq!(entry.case.build, Some(build_config));
    assert_eq!(entry.case.run.as_deref(), Some(board_test_config.as_path()));
    assert_eq!(entry.case.skip, None);

    fs::write(&board_test_config, "board_type = 'RDK-S100'\n").unwrap();
    let entries = super::catalog::discover(root.path(), &target).unwrap();
    assert_eq!(
        entries[0].case.skip.as_deref(),
        Some("runtime has no automated success check")
    );
}

#[test]
fn ignores_qemu_only_build_groups_when_discovering_board_tests() {
    let root = tempdir().unwrap();
    write_qemu_build_config(root.path(), ".", "qemu", "aarch64-unknown-none-softfloat");
    write_qemu_build_config(root.path(), ".", "qemu", "x86_64-unknown-none");
    write_qemu_config(
        root.path(),
        "smoke",
        "aarch64",
        "shell_check_steps = [{ shell_prefix = \"~ #\", shell_cmd = \"pwd\" }]\nsuccess_regex = \
         []\nfail_regex = []\n",
    );

    write_board_build_config(root.path(), "default");
    write_board_config(
        root.path(),
        "smoke",
        "orangepi-5-plus",
        "board_type = \"OrangePi-5-Plus\"\n",
    );

    let groups = discover_board_test_groups(root.path(), ".", &[], &[]).unwrap();

    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].name, "smoke");
    assert_eq!(groups[0].board_name, "orangepi-5-plus");
}

#[test]
fn qemu_cases_activate_their_build_group_artifact_and_conversion_mode() {
    let first = false;
    let second = true;
    let third = false;
    let first_group = [&first, &second];
    let second_group = [&third];
    let groups = [first_group.as_slice(), second_group.as_slice()];
    let artifacts = [
        PathBuf::from("group-0/axvisor"),
        PathBuf::from("group-1/axvisor"),
    ];

    let plan =
        super::qemu::plan_qemu_case_artifacts(&groups, &artifacts, |to_bin| *to_bin).unwrap();

    assert_eq!(plan.len(), 3);
    assert_eq!(plan[0].build_group_index, 0);
    assert_eq!(plan[0].build_artifact, &artifacts[0]);
    assert!(!plan[0].to_bin);
    assert_eq!(plan[1].build_group_index, 0);
    assert_eq!(plan[1].build_artifact, &artifacts[0]);
    assert!(plan[1].to_bin);
    assert_eq!(plan[2].build_group_index, 1);
    assert_eq!(plan[2].build_artifact, &artifacts[1]);
    assert!(!plan[2].to_bin);

    let err = super::qemu::plan_qemu_case_artifacts(&groups, &artifacts[..1], |to_bin| *to_bin)
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("does not match preserved artifact count")
    );
}

#[test]
fn test_qemu_discovery_excludes_apps() {
    let root = tempdir().unwrap();
    let regular_build =
        write_qemu_build_config(root.path(), ".", "qemu", "aarch64-unknown-none-softfloat");
    let regular_config = write_qemu_config_in_group(
        root.path(),
        ".",
        "qemu",
        "smoke",
        "aarch64",
        "shell_check_steps = [{ shell_prefix = \"~ #\", shell_cmd = \"pwd\" }]\nsuccess_regex = \
         []\nfail_regex = []\n",
    );
    let migrated_build = write_qemu_build_config_in_suite_root(
        root.path(),
        MIGRATED_SUITE_ROOT,
        "normal",
        "qemu-timer-stress",
        "aarch64-unknown-none-softfloat",
    );
    let migrated_config = write_qemu_config_in_suite_root(
        root.path(),
        MIGRATED_SUITE_ROOT,
        "normal",
        "qemu-timer-stress",
        "gicv3-timer-stress",
        "aarch64",
        "shell_check_steps = [{ shell_prefix = \"axvisor:/$\", shell_cmd = \"vm console 1\" \
         }]\nsuccess_regex = [\"AXVISOR_GICV3_TIMER_STRESS_PASSED\"]\nfail_regex = []\n",
    );

    let cases = discover_qemu_cases(
        root.path(),
        ".",
        "aarch64",
        "aarch64-unknown-none-softfloat",
        None,
    )
    .unwrap();

    assert_eq!(
        cases
            .iter()
            .map(|case| case.case.name.as_str())
            .collect::<Vec<_>>(),
        vec!["smoke"]
    );
    let regular = cases
        .iter()
        .find(|case| case.case.name == "smoke")
        .expect("functional case under tests/system must stay discoverable");
    assert_eq!(regular.build_config_path, regular_build);
    assert_eq!(regular.case.qemu_config_path, regular_config);
    assert!(
        cases
            .iter()
            .all(|case| case.case.qemu_config_path != migrated_config)
    );
    assert!(
        cases
            .iter()
            .all(|case| case.build_config_path != migrated_build)
    );
    let apps = discovery::discover_qemu_cases(
        CaseSource::Apps,
        root.path(),
        "normal",
        "aarch64",
        "aarch64-unknown-none-softfloat",
        Some("qemu-timer-stress"),
    )
    .unwrap();
    assert_eq!(apps.len(), 1);
    assert_eq!(apps[0].case.name, "qemu-timer-stress/gicv3-timer-stress");
    assert_eq!(apps[0].build_config_path, migrated_build);
    assert_eq!(apps[0].case.qemu_config_path, migrated_config);
}

#[test]
fn selects_app_by_its_full_directory() {
    let root = tempdir().unwrap();
    write_qemu_build_config(root.path(), ".", "qemu", "aarch64-unknown-none-softfloat");
    write_qemu_config_in_group(
        root.path(),
        ".",
        "qemu",
        "smoke",
        "aarch64",
        "shell_check_steps = [{ shell_prefix = \"~ #\", shell_cmd = \"pwd\" }]\nsuccess_regex = \
         []\nfail_regex = []\n",
    );
    write_qemu_build_config_in_suite_root(
        root.path(),
        MIGRATED_SUITE_ROOT,
        "normal",
        "qemu-timer-stress-v2",
        "aarch64-unknown-none-softfloat",
    );
    write_qemu_config_in_suite_root(
        root.path(),
        MIGRATED_SUITE_ROOT,
        "normal",
        "qemu-timer-stress-v2",
        "gicv2-timer-stress",
        "aarch64",
        "shell_check_steps = [{ shell_prefix = \"axvisor:/$\", shell_cmd = \"vm console 1\" \
         }]\nsuccess_regex = [\"AXVISOR_GICV2_TIMER_STRESS_PASSED\"]\nfail_regex = []\n",
    );

    let cases = discovery::discover_qemu_cases(
        CaseSource::Apps,
        root.path(),
        "normal",
        "aarch64",
        "aarch64-unknown-none-softfloat",
        Some("qemu-timer-stress-v2/gicv2-timer-stress"),
    )
    .unwrap();

    assert_eq!(cases.len(), 1);
    assert_eq!(
        cases[0].case.name,
        "qemu-timer-stress-v2/gicv2-timer-stress"
    );
    assert!(
        discovery::discover_qemu_cases(
            CaseSource::Apps,
            root.path(),
            "normal",
            "aarch64",
            "aarch64-unknown-none-softfloat",
            Some("qemu-timer-stress")
        )
        .is_err()
    );
}

#[test]
fn rejects_group_absent_from_every_suite_root() {
    let root = tempdir().unwrap();
    write_qemu_build_config(
        root.path(),
        ".",
        "default",
        "aarch64-unknown-none-softfloat",
    );
    fs::create_dir_all(root.path().join(MIGRATED_SUITE_ROOT).join("nightly")).unwrap();

    let err = discover_qemu_cases(
        root.path(),
        "unknown",
        "aarch64",
        "aarch64-unknown-none-softfloat",
        None,
    )
    .unwrap_err();

    assert!(
        err.to_string()
            .contains("unsupported Axvisor test group `unknown`")
    );
    assert!(!err.to_string().contains("nightly"));
}

#[test]
fn board_discovery_isolates_apps_and_selects_descendants() {
    let root = tempdir().unwrap();
    let regular_build = write_board_build_config(root.path(), "default");
    let regular_board = write_board_config(
        root.path(),
        "smoke",
        "orangepi-5-plus",
        "board_type = \"OrangePi-5-Plus\"\n",
    );

    let migrated_wrapper = root
        .path()
        .join(MIGRATED_SUITE_ROOT)
        .join("normal/board-orangepi-5-plus/robot-real-starry");
    let migrated_case = migrated_wrapper.join("smoke");
    fs::create_dir_all(&migrated_case).unwrap();
    let migrated_build = migrated_wrapper.join("build-aarch64-unknown-none-softfloat.toml");
    fs::write(
        &migrated_build,
        "target = \"aarch64-unknown-none-softfloat\"\n",
    )
    .unwrap();
    let migrated_board = migrated_case.join("board-orangepi-5-plus.toml");
    fs::write(&migrated_board, "board_type = \"OrangePi-5-Plus-robot\"\n").unwrap();

    let second_case = migrated_wrapper.join("ping");
    fs::create_dir_all(&second_case).unwrap();
    fs::write(
        second_case.join("board-orangepi-5-plus.toml"),
        r#"board_type = "OrangePi-5-Plus-robot""#,
    )
    .unwrap();

    let groups = discover_board_test_groups(root.path(), ".", &[], &[]).unwrap();
    assert_eq!(groups.len(), 1);
    let regular = groups
        .iter()
        .find(|group| group.board_name == "orangepi-5-plus")
        .expect("functional board case under tests/system must stay discoverable");
    assert_eq!(regular.name, "smoke");
    assert_eq!(regular.build_config, regular_build);
    assert_eq!(regular.board_test_config_path, regular_board);

    let selected = discovery::discover_board_test_groups(
        CaseSource::Apps,
        root.path(),
        "normal",
        &["board-orangepi-5-plus/robot-real-starry".to_string()],
        &[],
    )
    .unwrap();
    assert_eq!(
        selected
            .iter()
            .map(|case| case.name.as_str())
            .collect::<Vec<_>>(),
        vec![
            "board-orangepi-5-plus/robot-real-starry/ping",
            "board-orangepi-5-plus/robot-real-starry/smoke"
        ]
    );
    let selected = selected
        .iter()
        .find(|case| case.board_test_config_path == migrated_board)
        .unwrap();
    assert_eq!(
        selected.name,
        "board-orangepi-5-plus/robot-real-starry/smoke"
    );
    assert_eq!(selected.build_config, migrated_build);
    assert_eq!(selected.board_test_config_path, migrated_board);
    assert!(
        discovery::discover_board_test_groups(
            CaseSource::Apps,
            root.path(),
            "normal",
            &["board-orangepi-5-plus/robot-real".to_string()],
            &[]
        )
        .is_err()
    );
}

#[test]
fn group_names_are_isolated_by_source() {
    let root = tempdir().unwrap();
    fs::create_dir_all(root.path().join(TEST_SUIT_ROOT)).unwrap();
    fs::create_dir_all(root.path().join(MIGRATED_SUITE_ROOT).join("nightly")).unwrap();

    let groups =
        discovery::discover_test_group_names(CaseSource::Tests, root.path(), RuntimeKind::Board)
            .unwrap();

    assert_eq!(groups, vec![".".to_string()]);
    assert_eq!(
        discovery::discover_test_group_names(CaseSource::Apps, root.path(), RuntimeKind::Board)
            .unwrap(),
        vec!["nightly".to_string()]
    );
    assert!(
        discovery::discover_board_test_groups(
            CaseSource::Apps,
            root.path(),
            "../../tests/system/axvisor",
            &[],
            &[]
        )
        .is_err()
    );
    assert!(
        discover_qemu_cases(
            root.path(),
            "../../apps/axvisor/nightly",
            "aarch64",
            "aarch64-unknown-none-softfloat",
            None,
        )
        .is_err()
    );
}

fn write_healthy_aarch64_qemu_case(root: &Path) {
    write_qemu_build_config(root, ".", "qemu", "aarch64-unknown-none-softfloat");
    write_qemu_config_in_group(
        root,
        ".",
        "qemu",
        "smoke",
        "aarch64",
        "shell_check_steps = [{ shell_prefix = \"~ #\", shell_cmd = \"pwd\" }]\nsuccess_regex = \
         []\nfail_regex = []\n",
    );
}

/// A suite root with an unexpected config error must not be hidden behind a
/// sibling root that already produced cases, which would silently shrink the
/// discovered coverage.
#[test]
fn unexpected_root_error_is_not_swallowed_by_a_healthy_root() {
    let root = tempdir().unwrap();
    write_healthy_aarch64_qemu_case(root.path());

    // The migrated root ships a legacy `build-<arch>.toml` instead of the
    // required `build-<target>.toml`, so scanning it is an unexpected config
    // error rather than an empty selection.
    let faulty_wrapper = root.path().join(TEST_SUIT_ROOT).join("legacy");
    fs::create_dir_all(&faulty_wrapper).unwrap();
    fs::write(
        faulty_wrapper.join("build-aarch64.toml"),
        "target = \"aarch64-unknown-none-softfloat\"\n",
    )
    .unwrap();

    // The error propagates with and without a selection that the healthy root
    // can satisfy.
    for selected_case in [None, Some("smoke")] {
        let err = discover_qemu_cases(
            root.path(),
            ".",
            "aarch64",
            "aarch64-unknown-none-softfloat",
            selected_case,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("unsupported legacy build config"),
            "{err}"
        );
    }

    // Dropping the faulty wrapper proves the error came from it and that the
    // healthy root discovers its case on its own.
    fs::remove_dir_all(&faulty_wrapper).unwrap();
    let cases = discover_qemu_cases(
        root.path(),
        ".",
        "aarch64",
        "aarch64-unknown-none-softfloat",
        None,
    )
    .unwrap();
    assert_eq!(
        cases
            .iter()
            .map(|case| case.case.name.as_str())
            .collect::<Vec<_>>(),
        vec!["smoke"]
    );
}

/// A selected case that no suite root provides still fails instead of quietly
/// returning an empty set.
#[test]
fn selected_case_missing_from_every_suite_root_is_reported() {
    let root = tempdir().unwrap();
    write_healthy_aarch64_qemu_case(root.path());
    write_qemu_build_config_in_suite_root(
        root.path(),
        MIGRATED_SUITE_ROOT,
        "normal",
        "qemu-timer-stress",
        "aarch64-unknown-none-softfloat",
    );
    write_qemu_config_in_suite_root(
        root.path(),
        MIGRATED_SUITE_ROOT,
        "normal",
        "qemu-timer-stress",
        "gicv3-timer-stress",
        "aarch64",
        "shell_check_steps = [{ shell_prefix = \"axvisor:/$\", shell_cmd = \"vm console 1\" \
         }]\nsuccess_regex = [\"AXVISOR_GICV3_TIMER_STRESS_PASSED\"]\nfail_regex = []\n",
    );

    let err = discover_qemu_cases(
        root.path(),
        ".",
        "aarch64",
        "aarch64-unknown-none-softfloat",
        Some("ghost"),
    )
    .unwrap_err();

    assert!(err.to_string().contains("unknown"), "{err}");
    assert!(err.to_string().contains("ghost"), "{err}");
}

/// Application listing uses full directory paths and excludes functional tests.
#[test]
fn lists_qemu_cases_in_the_selected_namespace() {
    let root = tempdir().unwrap();
    write_healthy_aarch64_qemu_case(root.path());
    write_qemu_build_config_in_suite_root(
        root.path(),
        MIGRATED_SUITE_ROOT,
        "normal",
        "qemu-timer-stress",
        "aarch64-unknown-none-softfloat",
    );
    write_qemu_config_in_suite_root(
        root.path(),
        MIGRATED_SUITE_ROOT,
        "normal",
        "qemu-timer-stress",
        "gicv3-timer-stress",
        "aarch64",
        "shell_check_steps = [{ shell_prefix = \"axvisor:/$\", shell_cmd = \"vm console 1\" \
         }]\nsuccess_regex = [\"AXVISOR_GICV3_TIMER_STRESS_PASSED\"]\nfail_regex = []\n",
    );

    let listed = discovery::list_all_qemu_cases(CaseSource::Tests, root.path(), ".", None).unwrap();
    assert_eq!(listed, vec!["smoke".to_string()]);

    // A parent application directory selects its child runtime configuration.
    let selected = discovery::list_all_qemu_cases(
        CaseSource::Apps,
        root.path(),
        "normal",
        Some("qemu-timer-stress"),
    )
    .unwrap();
    assert_eq!(
        selected,
        vec!["qemu-timer-stress/gicv3-timer-stress".to_string()]
    );
    assert!(
        discovery::list_all_qemu_cases(CaseSource::Apps, root.path(), "normal", Some("ghost"))
            .is_err()
    );
}

/// Only a missing group or a missing selected case is ignorable per root; an
/// unexpected error must surface so listing never hides part of the tree.
#[test]
fn list_qemu_case_error_classification_never_ignores_unexpected() {
    let root = tempdir().unwrap();
    write_qemu_build_config(
        root.path(),
        ".",
        "synthetic",
        "aarch64-unknown-none-softfloat",
    );
    let config = write_qemu_config_in_group(
        root.path(),
        ".",
        "synthetic",
        "valid",
        "aarch64",
        "args=[]\nuefi=false\nfail_regex=[]\n",
    );
    let cases =
        discovery::list_all_qemu_cases_with_archs(CaseSource::Tests, root.path(), ".", None)
            .unwrap();
    assert_eq!(cases.len(), 1);
    assert_eq!(cases[0].archs, ["aarch64"]);
    assert!(
        discovery::list_all_qemu_cases_with_archs(
            CaseSource::Tests,
            root.path(),
            ".",
            Some("absent")
        )
        .is_err()
    );
    fs::write(config, "invalid = [").unwrap();
    assert!(
        discovery::list_all_qemu_cases_with_archs(CaseSource::Tests, root.path(), ".", None)
            .is_err()
    );
}

#[test]
fn explicit_suite_root_uses_declared_identity_and_checks_without_repository_layout() {
    let root = tempdir().unwrap();
    let suite = root.path().join("caller-data");
    let group = suite.join("custom").join("physical-environment");
    fs::create_dir_all(group.join("behavior")).unwrap();
    fs::write(
        group.join("build-aarch64-unknown-none-softfloat.toml"),
        "target='aarch64-unknown-none-softfloat'\nfeatures=[]\n",
    )
    .unwrap();
    fs::write(
        group.join("qemu-aarch64.toml"),
        "args=[]\nuefi=false\nfail_regex=[]\n[axbuild]\nid='public-behavior'\nchecks=['behavior/\
         test.toml']\n",
    )
    .unwrap();
    fs::write(
        group.join("behavior/test.toml"),
        "[[shell_check_steps]]\nshell_cmd='echo VERIFIED'\nsuccess_regex=['VERIFIED']\n",
    )
    .unwrap();
    let cases = discovery::discover_qemu_cases(
        CaseSource::External(&suite),
        root.path(),
        "custom",
        "aarch64",
        "aarch64-unknown-none-softfloat",
        Some("public-behavior"),
    )
    .unwrap();
    assert_eq!(cases.len(), 1);
    assert_eq!(cases[0].case.name, "public-behavior");
    assert_eq!(cases[0].case.case_dir, group);
    let directory_checks = "[axbuild]\nchecks=['behavior/test.toml']\n";
    fs::write(
        group.join("qemu-aarch64.toml"),
        format!("args=[]\nuefi=false\nfail_regex=[]\n{directory_checks}"),
    )
    .unwrap();
    fs::write(
        group.join("board-fixture.toml"),
        format!("board_type='Fixture'\n{directory_checks}"),
    )
    .unwrap();
    for (source, selector) in [
        (CaseSource::External(&suite), "physical-environment"),
        (CaseSource::ExternalApps(&suite), "physical-environment"),
    ] {
        let cases = discovery::discover_qemu_cases(
            source,
            root.path(),
            "custom",
            "aarch64",
            "aarch64-unknown-none-softfloat",
            Some(selector),
        )
        .unwrap();
        assert_eq!(cases.len(), 1);
        assert_eq!(cases[0].case.name, "physical-environment");
        let boards = discovery::discover_board_test_groups(
            source,
            root.path(),
            "custom",
            &[selector.to_string()],
            &["fixture".to_string()],
        )
        .unwrap();
        assert_eq!(boards.len(), 1);
        assert_eq!(boards[0].name, "physical-environment");
    }
    for source in [
        CaseSource::External(&suite),
        CaseSource::ExternalApps(&suite),
    ] {
        let cases = discovery::discover_qemu_cases(
            source,
            root.path(),
            "custom",
            "aarch64",
            "aarch64-unknown-none-softfloat",
            Some("test"),
        )
        .unwrap();
        assert_eq!(cases.len(), 1);
        assert_eq!(cases[0].selected_checks, Some(vec!["test".to_string()]));
        let boards = discovery::discover_board_test_groups(
            source,
            root.path(),
            "custom",
            &["test".to_string()],
            &["fixture".to_string()],
        )
        .unwrap();
        assert_eq!(boards.len(), 1);
        assert_eq!(boards[0].selected_checks, Some(vec!["test".to_string()]));
    }
    fs::remove_file(group.join("behavior/test.toml")).unwrap();
    assert!(
        discovery::discover_qemu_cases(
            CaseSource::External(&suite),
            root.path(),
            "custom",
            "aarch64",
            "aarch64-unknown-none-softfloat",
            Some("public-behavior")
        )
        .is_err()
    );
}
