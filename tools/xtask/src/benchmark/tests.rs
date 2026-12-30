use std::{
    ffi::{OsStr, OsString},
    path::Path,
};

use super::*;

fn raw(line: &str) -> Vec<String> {
    std::iter::once("benchmark".to_owned())
        .chain(line.split_whitespace().map(str::to_owned))
        .collect()
}

fn command(line: &str) -> Result<BenchCommand, clap::Error> {
    parse(&raw(line))
}

fn execute_plan(line: &str) -> BenchmarkPlan {
    match command(line).expect("arguments should parse") {
        BenchCommand::Execute(plan) => plan,
        _ => panic!("expected an execution plan"),
    }
}

fn qemu_parts(plan: &BenchmarkPlan) -> (&ArgsAppQemu, &QemuBenchmark) {
    let BenchmarkBackend::StarryQemu { args, target } = &plan.backend else {
        panic!("expected a Starry QEMU backend");
    };
    (args, target)
}

fn board_args(plan: &BenchmarkPlan) -> &ArgsAppBoard {
    let BenchmarkBackend::StarryBoard(args) = &plan.backend else {
        panic!("expected a Starry board backend");
    };
    args
}

fn assert_arch_config(args: &ArgsAppQemu, arch: &str, config: Option<&Path>) {
    assert_eq!(
        (args.arch.as_deref(), args.qemu_config.as_deref()),
        (Some(arch), config)
    );
}

fn assert_board(
    args: &ArgsAppBoard,
    case_path: &str,
    config: Option<&Path>,
    board_type: Option<&str>,
) {
    assert_eq!(args.test_case.as_str(), case_path);
    assert_eq!(args.board_config.as_deref(), config);
    assert_eq!(args.board_type.as_deref(), board_type);
}

#[test]
fn qemu_overrides_keep_compatible_configs_and_reject_conflicts() {
    let plan = execute_plan("--os starry --test compile-sim --arch x86_64");
    assert!(render_plan(&plan).contains("case=tests/benchmarks/starry/qemu/compile-sim-bench"));
    let (args, target) = qemu_parts(&plan);
    assert_eq!(
        args.test_case.as_deref(),
        Some("benchmark/qemu/compile-sim-bench")
    );
    assert_arch_config(
        args,
        "x86_64",
        Some(Path::new("qemu-x86_64-benchmark.toml")),
    );
    assert_eq!(target, &QemuBenchmark::Starry);
    assert!(render_plan(&plan).ends_with("runs=starry"));

    let plan = execute_plan("--os starry --test block-io --arch aarch64");
    let (args, target) = qemu_parts(&plan);
    assert_arch_config(args, "aarch64", None);
    assert_eq!(target, &QemuBenchmark::Starry);
    assert!(render_plan(&plan).ends_with("runs=starry"));
    assert!(render_plan(&plan).contains("qemu_config=qemu-aarch64.toml"));

    let plan = execute_plan("--os linux --test sysbench --qemu-config qemu-aarch64-matrix.toml");
    let (args, target) = qemu_parts(&plan);
    assert_arch_config(args, "aarch64", Some(Path::new("qemu-aarch64-matrix.toml")));
    assert_eq!(target, &QemuBenchmark::Linux { kernel: None });
    assert!(render_plan(&plan).ends_with("runs=linux"));

    for line in [
        "--os starry --test block-io --arch aarch64 --qemu-config qemu-x86_64.toml",
        "--os starry --test compile-sim --arch aarch64",
        "--os starry --test compile-sim --qemu-config qemu-x86_64-ltp-hackbench.toml",
    ] {
        assert!(command(line).is_err(), "{line}");
    }
}

#[test]
fn typed_backends_and_side_effect_policy_share_one_catalog() {
    let plan = execute_plan("--os starry --test virtio-net-mq");
    assert!(!plan.entry.spec.uses_private_qemu_service());
    assert!(render_plan(&plan).contains("virtio-net-mq/run.sh"));
    assert!(command("--os linux --test virtio-net-mq").is_err());
    assert!(command("--os starry --test virtio-net-mq --arch aarch64").is_err());

    let plan = execute_plan("--os arceos --test task");
    assert!(plan.entry.spec.uses_private_qemu_service());
    let BenchmarkBackend::Axbuild(args) = &plan.backend else {
        panic!("expected an axbuild backend");
    };
    assert!(
        args.join(" ")
            .starts_with("arceos qemu --package arceos-scheduler-latency-bench")
    );

    let plan = execute_plan("--os arceos --test component-load");
    assert!(!plan.entry.spec.uses_private_qemu_service());
    let BenchmarkBackend::Script { program, args } = &plan.backend else {
        panic!("expected a script backend");
    };
    assert_eq!(*program, "tests/benchmarks/arceos/component-bench/run.sh");
    assert_eq!(render_script_args(args), "board load --raw");

    let plan = execute_plan("--os starry --test block-rw");
    let args = board_args(&plan);
    assert_board(
        args,
        "benchmark/block-rw-bench",
        Some(Path::new("board-orangepi-5-plus.toml")),
        Some("OrangePi-5-Plus"),
    );
    assert!(render_plan(&plan).ends_with("runs=starry"));

    let plan = execute_plan("--os starry --test block-rw --board-type OrangePi-5-Plus");
    let args = board_args(&plan);
    assert_eq!(
        args.board_config.as_deref(),
        Some(Path::new("board-orangepi-5-plus.toml"))
    );

    let plan =
        execute_plan("--os linux --test sysbench-board --board-config board-orangepi-5-plus.toml");
    let args = board_args(&plan);
    assert_board(
        args,
        "benchmark/sysbench",
        Some(Path::new("board-orangepi-5-plus.toml")),
        None,
    );
    assert!(render_plan(&plan).ends_with("runs=linux"));

    let list = command("--list --os linux").expect("list should parse");
    assert!(matches!(
        &list,
        BenchCommand::List {
            os: Some(BenchOs::Linux)
        }
    ));
    assert!(!list.needs_private_qemu_service());
    let plan = command("--os starry --test block-io --plan").expect("plan should parse");
    assert!(matches!(&plan, BenchCommand::Plan(_)));
    assert!(!plan.needs_private_qemu_service());

    let execute = raw("--os starry --test block-io");
    assert!(should_record(&execute));
    assert!(command_requests_private_qemu_service(&execute));
    for line in [
        "--os starry --test block-io --plan",
        "--list",
        "--help",
        "--os arceos --test missing",
    ] {
        let args = raw(line);
        assert!(!should_record(&args), "{line}");
        assert!(!command_requests_private_qemu_service(&args), "{line}");
    }
    assert_eq!(
        command("--help").unwrap_err().kind(),
        clap::error::ErrorKind::DisplayHelp
    );
}

#[test]
fn runtime_memory_passes_linux_kernel_only_as_a_separate_argument() {
    let plan = match command(
        "--os arceos --test runtime-memory --linux-kernel \
         target/axbuild/images/qemu-aarch64/linux/linux-qemu --plan",
    )
    .expect("runtime-memory Linux kernel override should plan")
    {
        BenchCommand::Plan(plan) => plan,
        _ => panic!("expected a plan"),
    };
    let BenchmarkBackend::Script { program, args } = &plan.backend else {
        panic!("expected a script backend");
    };
    assert_eq!(*program, "bash");
    let expected: &[OsString] = &[
        OsString::from("tests/benchmarks/arceos/runtime-memory/benchmark.sh"),
        OsString::from("--linux-kernel"),
        OsString::from("target/axbuild/images/qemu-aarch64/linux/linux-qemu"),
    ];
    assert_eq!(args.as_slice(), expected);
    assert!(
        render_plan(&plan)
            .contains("--linux-kernel target/axbuild/images/qemu-aarch64/linux/linux-qemu")
    );

    let plan = execute_plan("--os arceos --test runtime-memory");
    let BenchmarkBackend::Script { args, .. } = &plan.backend else {
        panic!("expected a script backend");
    };
    let expected: &[OsString] = &[OsString::from(
        "tests/benchmarks/arceos/runtime-memory/benchmark.sh",
    )];
    assert_eq!(args.as_slice(), expected);

    let plan = execute_plan("--os arceos --test runtime-memory --linux-kernel /tmp/linux-kernel");
    let BenchmarkBackend::Script { args, .. } = &plan.backend else {
        panic!("expected a script backend");
    };
    assert_eq!(args.len(), 3);
    assert_eq!(args[1].as_os_str(), OsStr::new("--linux-kernel"));
    assert_eq!(args[2].as_os_str(), OsStr::new("/tmp/linux-kernel"));

    for line in [
        "--os arceos --test runtime-memory --arch x86_64",
        "--os arceos --test runtime-memory --qemu-config qemu.toml",
        "--os arceos --test runtime-memory --board-config board.toml",
        "--os arceos --test runtime-memory --board-type demo",
        "--os arceos --test runtime-memory --linux-kernel ../linux",
        "--os arceos --test task --linux-kernel /tmp/linux",
    ] {
        assert!(command(line).is_err(), "{line}");
    }
}

#[test]
fn config_overrides_require_existing_case_owned_performance_configs() {
    fn assert_rejected(line: &str, expected: &str) {
        for suffix in ["", " --plan"] {
            let line = format!("{line}{suffix}");
            let error = command(&line).expect_err("override should be rejected");
            assert!(error.to_string().contains(expected), "{line}: {error}");
        }
    }

    for line in [
        "--os starry --test block-io --qemu-config qemu-x86_64-smp2.toml",
        "--os linux --test block-io --qemu-config \
         tests/benchmarks/starry/block-io-bench/qemu-aarch64.toml",
        "--os starry --test block-rw --board-config board-aka-00-sg2002.toml",
        "--os linux --test block-rw --board-config \
         tests/benchmarks/starry/block-rw-bench/board-aka-00-sg2002.toml",
        "--os starry --test sysbench --qemu-config qemu-aarch64-matrix.toml",
        "--os linux --test sysbench --qemu-config \
         tests/benchmarks/starry/sysbench/qemu-aarch64-matrix.toml",
        "--os starry --test uvc-rknn --board-config configs/board-orangepi-5-plus-bench.toml",
        "--os linux --test uvc-rknn --board-config \
         tests/benchmarks/starry/orangepi-5-plus-uvc-rknn/configs/board-orangepi-5-plus-bench.toml",
    ] {
        assert!(command(line).is_ok(), "{line}");
    }

    for os in ["starry", "linux"] {
        for (test, flag, config) in [
            ("sysbench", "--qemu-config", "qemu-aarch64.toml"),
            ("uvc-rknn", "--board-config", "board-orangepi-5-plus.toml"),
            (
                "uvc-rknn",
                "--board-config",
                "configs/board-orangepi-5-plus-long-run.toml",
            ),
        ] {
            let line = format!("--os {os} --test {test} {flag} {config}");
            assert_rejected(&line, "not a performance config");
        }
    }

    assert_rejected(
        "--os linux --test sysbench --qemu-config \
         tests/benchmarks/starry/sysbench/qemu-aarch64.toml",
        "not a performance config",
    );
    assert_rejected(
        "--os linux --test uvc-rknn --board-config \
         tests/benchmarks/starry/orangepi-5-plus-uvc-rknn/configs/board-orangepi-5-plus-long-run.\
         toml",
        "not a performance config",
    );
    assert_rejected(
        "--os linux --test sysbench-board --board-config board-aka-00-sg2002.toml",
        "does not exist",
    );
    assert_rejected(
        "--os linux --test sysbench-board --board-config \
         tests/benchmarks/starry/block-rw-bench/board-aka-00-sg2002.toml",
        "does not belong",
    );
    assert_rejected(
        "--os starry --test block-io --qemu-config qemu-missing.toml",
        "does not exist",
    );
    assert_rejected(
        "--os starry --test block-rw --board-config board-missing.toml",
        "does not exist",
    );
    assert_rejected(
        "--os starry --test block-io --qemu-config build-x86_64-unknown-none.toml",
        "must name a",
    );
}

#[test]
fn rejects_unknown_empty_inapplicable_and_escaping_options() {
    for line in [
        "--os starry --test missing",
        "--os unknown --test task",
        "--os arceos --test task --arch x86_64",
        "--os starry --test block-io --board-config board.toml",
        "--os starry --test block-rw --qemu-config qemu.toml",
        "--os starry --test block-rw --linux-kernel /tmp/linux",
        "--os starry --test block-io --qemu-config ../qemu.toml",
        "--os starry --test block-io --qemu-config /etc/qemu.toml",
        "--os linux --test block-io --linux-kernel ../linux",
        "--os starry --test block-io --linux-kernel /tmp/linux",
        "--os starry --test block-io --arch mips",
        "--list --test block-io",
        "--list --arch x86_64",
        "--list --plan",
        "--plan",
    ] {
        assert!(command(line).is_err(), "{line}");
    }
    let mut empty_test = raw("--os arceos --test");
    empty_test.push(String::new());
    assert!(parse(&empty_test).is_err());
    let mut empty_board = raw("--os starry --test block-rw --board-type");
    empty_board.push(" ".to_owned());
    assert!(parse(&empty_board).is_err());
}
