use std::{path::PathBuf, process::Command};

use ostool::{board::config::BoardRunConfig, run::ShellCheckStep};
use tempfile::tempdir;

use super::{
    MAX_STARRY_BENCHMARK_COMMAND_BYTES, STARRY_BENCHMARK_COMPLETION_REGEX,
    STARRY_BENCHMARK_FAILURE_REGEX, STARRY_BENCHMARK_RUNNER_PATH, STARRY_BENCHMARK_TEMPLATE_PATH,
    benchmark_board_script, configure_board_init_step, merge_board_init_command,
    prepare_starry_benchmark_board, resolve_board_entry,
};
use crate::{
    starry::app::test_support::{write_benchmark_case_file, write_minimal_board_case},
    support::fingerprint::sha256_hex,
};

#[test]
fn resolves_board_case_from_apps_dir() {
    let root = tempdir().unwrap();
    write_minimal_board_case(root.path(), "demo");

    let case = resolve_board_case(root.path(), "demo").unwrap();

    assert_eq!(case.name, "demo");
    assert_eq!(case.target, "aarch64-unknown-none-softfloat");
    assert_eq!(case.init_cmd, "echo hello");
    assert!(
        case.board_config_path
            .ends_with("board-orangepi-5-plus.toml")
    );
    assert!(
        case.build_input
            .source
            .path()
            .unwrap()
            .ends_with("build-aarch64-unknown-none-softfloat.toml")
    );
}

#[test]
fn resolves_benchmark_board_case_from_benchmark_dir() {
    let root = tempdir().unwrap();
    write_benchmark_case_file(root.path(), "block-rw-bench", "init.sh", "echo bench\n");
    write_benchmark_case_file(
        root.path(),
        "block-rw-bench",
        "board-orangepi-5-plus.toml",
        "board_type = \"OrangePi-5-Plus\"\nshell_prefix = \"root@starry:/root #\"\n",
    );
    write_benchmark_case_file(
        root.path(),
        "block-rw-bench",
        "build-aarch64-unknown-none-softfloat.toml",
        "target = \"aarch64-unknown-none-softfloat\"\nenv = {}\nfeatures = []\nlog = \"Info\"\n",
    );

    let case = resolve_board_case(root.path(), "benchmark/block-rw-bench").unwrap();

    assert_eq!(case.name, "benchmark/block-rw-bench");
    assert_eq!(case.target, "aarch64-unknown-none-softfloat");
    assert!(
        case.case_dir
            .ends_with("tests/benchmarks/starry/block-rw-bench")
    );
    assert!(
        case.board_config_path
            .ends_with("board-orangepi-5-plus.toml")
    );
}

#[test]
fn reports_missing_apps_dir() {
    let root = tempdir().unwrap();

    let err = resolve_board_case(root.path(), "demo")
        .unwrap_err()
        .to_string();

    assert!(err.contains("missing Starry apps directory"));
    assert!(err.contains("apps/starry"));
}

#[test]
fn reports_unknown_case_with_available_cases() {
    let root = tempdir().unwrap();
    write_minimal_board_case(root.path(), "demo");

    let err = resolve_board_case(root.path(), "missing")
        .unwrap_err()
        .to_string();

    assert!(err.contains("unknown Starry app case `missing`"));
    assert!(err.contains("demo"));
}

#[test]
fn board_and_app_init_execute_as_one_serial_shell_command() {
    let command = merge_board_init_command(
        "printf \"app:%s\\n\" \"$APP_BOARD_VALUE\"",
        Some("export APP_BOARD_VALUE='board value'\nprintf \"prelude\\n\""),
    );

    assert!(
        !command.contains('\n'),
        "interactive shell command must not expose script line boundaries"
    );
    let output = Command::new("sh").arg("-c").arg(command).output().unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"prelude\napp:board value\n");
}

#[test]
fn board_shell_prelude_is_injected_before_the_shared_init_script() {
    let mut board = BoardRunConfig {
        board_type: "test".to_string(),
        shell_check_steps: vec![ShellCheckStep {
            shell_prefix: Some("root@starry:".to_string()),
            shell_cmd: Some(
                "export BLOCK_RW_BENCH_CONTROLLER='custom-controller'\nexport \
                 BLOCK_RW_BENCH_SUCCESS_MARKER='CUSTOM_BLOCK_RW_BENCH_PASSED'"
                    .to_string(),
            ),
            success_regex: Some(vec!["PASSED".to_string()]),
            ..Default::default()
        }],
        fail_regex: vec!["panic".to_string()],
        timeout: Some(90),
        ..Default::default()
    };

    configure_board_init_step(&mut board, "echo hello").unwrap();

    assert_eq!(
        board.shell_check_steps[0].shell_cmd.as_deref(),
        Some(
            merge_board_init_command(
                "echo hello",
                Some(
                    "export BLOCK_RW_BENCH_CONTROLLER='custom-controller'\nexport \
                     BLOCK_RW_BENCH_SUCCESS_MARKER='CUSTOM_BLOCK_RW_BENCH_PASSED'"
                )
            )
            .as_str()
        )
    );
    assert_eq!(board.fail_regex, vec!["panic"]);
    assert_eq!(board.timeout, Some(90));
}

#[test]
fn passive_board_step_receives_init_command() {
    let mut board = BoardRunConfig {
        board_type: "test".to_string(),
        shell_check_steps: vec![ShellCheckStep {
            shell_prefix: Some("root@starry:#".into()),
            success_regex: Some(vec!["PASSED".to_string()]),
            ..Default::default()
        }],
        ..Default::default()
    };

    configure_board_init_step(&mut board, "echo hello").unwrap();

    assert_eq!(
        board.shell_check_steps[0].shell_prefix.as_deref(),
        Some("root@starry:#")
    );
    assert_eq!(
        board.shell_check_steps[0].shell_cmd.as_deref(),
        Some("printf %b 'echo hello' | sh")
    );
    assert_eq!(
        board.shell_check_steps[0].success_regex.as_deref(),
        Some(&["PASSED".to_string()][..])
    );
}

#[test]
fn board_without_shell_check_step_is_rejected() {
    let mut board = BoardRunConfig {
        board_type: "test".to_string(),
        ..Default::default()
    };
    let error = configure_board_init_step(&mut board, "echo hello").unwrap_err();
    assert!(error.to_string().contains("shell_check_steps"));
}

#[test]
fn board_init_step_rejects_ambiguous_or_unmatchable_config() {
    let step = ShellCheckStep {
        shell_prefix: Some("root#".into()),
        shell_cmd: Some("prelude".into()),
        ..Default::default()
    };
    let mut multiple = BoardRunConfig {
        board_type: "test".into(),
        shell_check_steps: vec![step.clone(), step.clone()],
        ..Default::default()
    };
    assert!(configure_board_init_step(&mut multiple, "app").is_err());

    let mut missing_prefix = BoardRunConfig {
        board_type: "test".into(),
        shell_check_steps: vec![ShellCheckStep {
            shell_prefix: None,
            ..step
        }],
        ..Default::default()
    };
    assert!(configure_board_init_step(&mut missing_prefix, "app").is_err());
}

#[test]
fn benchmark_board_scripts_inject_the_operating_system_before_the_prelude() {
    let board = BoardRunConfig {
        board_type: "fixture".into(),
        shell_check_steps: vec![ShellCheckStep {
            shell_prefix: Some("root@starry:".into()),
            shell_cmd: Some("export FIXTURE=1\necho prelude".into()),
            success_regex: Some(vec!["PASSED".into()]),
            fail_regex: Some(vec!["FAILED".into()]),
            timeout: Some(42),
        }],
        fail_regex: vec!["FAILED".into()],
        timeout: Some(90),
        ..Default::default()
    };

    assert_eq!(
        benchmark_board_script(&board, "echo init", "linux").unwrap(),
        "export TG_BENCH_OS=linux\nexport FIXTURE=1\necho prelude\necho init\n"
    );
    assert_eq!(
        benchmark_board_script(&board, "echo init", "starry").unwrap(),
        "export TG_BENCH_OS=starry\nexport FIXTURE=1\necho prelude\necho init\n"
    );
}

#[test]
fn starry_benchmark_plan_delivers_the_script_through_session_files() {
    let prelude = concat!(
        "export FIXTURE=1\n",
        "export SERVER='${boardServerIp}'\n",
        "export BASE='${boardServerHttpBaseUrl}'\n",
        "printf 'PRELUDE_BODY\\n'",
    );
    let init = concat!(
        "printf 'UNIQUE_INIT_BODY\\n'\n",
        "url='${sessionFile:usr/bin/payload}'\n",
        "printf '%s\\n' \"${HOME}\"",
    );
    let board = BoardRunConfig {
        board_type: "fixture".into(),
        shell_check_steps: vec![ShellCheckStep {
            shell_prefix: Some("root@starry:".into()),
            shell_cmd: Some(prelude.into()),
            success_regex: Some(vec!["PASSED".into()]),
            fail_regex: Some(vec!["FAILED".into()]),
            timeout: Some(42),
        }],
        fail_regex: vec!["FAILED".into()],
        timeout: Some(90),
        ..Default::default()
    };

    let plan =
        prepare_starry_benchmark_board(&board, init, &[PathBuf::from("usr/bin/payload")]).unwrap();

    assert_eq!(board.shell_check_steps.len(), 1);
    assert_eq!(
        board.shell_check_steps[0].shell_cmd.as_deref(),
        Some(prelude)
    );
    assert_eq!(plan.board_config.shell_check_steps.len(), 2);

    let command = plan.board_config.shell_check_steps[0]
        .shell_cmd
        .as_deref()
        .unwrap();
    assert!(!command.contains('\n'));
    assert!(command.len() < MAX_STARRY_BENCHMARK_COMMAND_BYTES);
    assert!(!command.contains("UNIQUE_INIT_BODY"));
    assert!(!command.contains("PRELUDE_BODY"));
    assert!(!command.contains("export FIXTURE"));
    assert!(command.contains("mktemp -d /tmp/tg-bench.XXXXXX"));
    assert!(!command.contains("tg-bench-$$"));
    assert!(command.contains(&format!("${{sessionFile:{STARRY_BENCHMARK_RUNNER_PATH}}}")));
    assert!(command.contains(&format!(
        "${{sessionFile:{STARRY_BENCHMARK_TEMPLATE_PATH}}}"
    )));
    assert!(command.contains("'${boardServerIp}'"));
    assert!(command.contains("'${boardServerHttpBaseUrl}'"));
    assert!(command.contains("'${sessionFile:usr/bin/payload}'"));
    assert!(command.contains("'__TG_BENCH_0__'"));
    assert!(command.contains("'__TG_BENCH_1__'"));
    assert!(command.contains("'__TG_BENCH_2__'"));
    assert!(!command.contains("AXBUILD_BENCH_STARRY_FAILED"));
    assert!(!command.contains("AXBUILD_BENCH_STARRY_DONE"));

    let first = &plan.board_config.shell_check_steps[0];
    assert_eq!(
        first.success_regex,
        board.shell_check_steps[0].success_regex
    );
    assert_eq!(first.fail_regex, board.shell_check_steps[0].fail_regex);
    assert_eq!(first.timeout, Some(42));
    let finish = &plan.board_config.shell_check_steps[1];
    assert_eq!(finish.shell_prefix, None);
    assert_eq!(finish.shell_cmd, None);
    assert_eq!(
        finish.success_regex,
        Some(vec![STARRY_BENCHMARK_COMPLETION_REGEX.to_string()])
    );
    assert_eq!(finish.fail_regex, Some(vec!["FAILED".to_string()]));
    assert_eq!(finish.timeout, None);
    assert!(plan.board_config.fail_regex.contains(&"FAILED".to_string()));
    assert!(
        plan.board_config
            .fail_regex
            .contains(&STARRY_BENCHMARK_FAILURE_REGEX.to_string())
    );
    assert_eq!(plan.board_config.timeout, Some(90));

    let runner = plan
        .generated_uploads
        .iter()
        .find(|upload| upload.relative_path == PathBuf::from(STARRY_BENCHMARK_RUNNER_PATH))
        .unwrap();
    let template = plan
        .generated_uploads
        .iter()
        .find(|upload| upload.relative_path == PathBuf::from(STARRY_BENCHMARK_TEMPLATE_PATH))
        .unwrap();
    assert!(command.contains(&sha256_hex(&runner.contents)));
    assert!(command.contains(&sha256_hex(&template.contents)));

    let runner = std::str::from_utf8(&runner.contents).unwrap();
    let template = std::str::from_utf8(&template.contents).unwrap();
    assert_valid_shell(runner);
    assert_valid_shell(template);
    let expanded_command = command
        .replace(
            &format!("${{sessionFile:{STARRY_BENCHMARK_RUNNER_PATH}}}"),
            "http://192.0.2.1:2999/sessions/s/files/tg-bench/starry-runner.sh",
        )
        .replace(
            &format!("${{sessionFile:{STARRY_BENCHMARK_TEMPLATE_PATH}}}"),
            "http://192.0.2.1:2999/sessions/s/files/tg-bench/starry-template.sh",
        )
        .replace("${boardServerIp}", "192.0.2.1")
        .replace("${boardServerHttpBaseUrl}", "http://192.0.2.1:2999/")
        .replace(
            "${sessionFile:usr/bin/payload}",
            "http://192.0.2.1:2999/sessions/s/files/usr/bin/payload",
        );
    assert_valid_shell(&expanded_command);

    assert!(template.starts_with("export TG_BENCH_OS=starry\n"));
    assert!(template.contains("export FIXTURE=1"));
    assert!(template.contains("PRELUDE_BODY"));
    assert!(template.contains("UNIQUE_INIT_BODY"));
    assert!(template.contains("'__TG_BENCH_0__'"));
    assert!(template.contains("'__TG_BENCH_1__'"));
    assert!(template.contains("'__TG_BENCH_2__'"));
    assert!(template.contains("\"${HOME}\""));
    assert!(!template.contains("${boardServerIp}"));
    assert!(!template.contains("${boardServerHttpBaseUrl}"));
    assert!(!template.contains("${sessionFile:usr/bin/payload}"));
}

#[test]
fn starry_benchmark_plan_rejects_unknown_or_missing_session_placeholders() {
    let board = BoardRunConfig {
        board_type: "fixture".into(),
        shell_check_steps: vec![ShellCheckStep {
            shell_prefix: Some("root@starry:".into()),
            shell_cmd: Some("export FIXTURE=1".into()),
            success_regex: Some(vec!["PASSED".into()]),
            ..Default::default()
        }],
        ..Default::default()
    };

    let missing =
        prepare_starry_benchmark_board(&board, "echo ${sessionFile:missing.bin}", &[]).unwrap_err();
    assert!(missing.to_string().contains("was not uploaded"));

    let unknown =
        prepare_starry_benchmark_board(&board, "echo ${boardServerUnknown}", &[]).unwrap_err();
    assert!(
        unknown
            .to_string()
            .contains("unknown board session placeholder")
    );

    let bare = prepare_starry_benchmark_board(&board, "echo ${sessionFile}", &[]).unwrap_err();
    assert!(bare.to_string().contains("relative path"));

    let collision = prepare_starry_benchmark_board(
        &board,
        "echo ready",
        &[PathBuf::from(STARRY_BENCHMARK_RUNNER_PATH)],
    )
    .unwrap_err();
    assert!(
        collision
            .to_string()
            .contains("reserved Starry benchmark path")
    );
}

fn assert_valid_shell(script: &str) {
    let output = Command::new("sh")
        .args(["-n", "-c", script])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "shell syntax check failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn resolve_board_case(
    root: &std::path::Path,
    id: &str,
) -> anyhow::Result<super::StarryAppBoardCase> {
    use crate::starry::app::{ArgsAppBoard, selection::select_board};
    let args = ArgsAppBoard {
        test_case: id.to_owned(),
        board_config: None,
        board_type: None,
        server: None,
        port: None,
        debug: false,
        linux_stage: false,
    };
    let entry = select_board(root, &args)?;
    resolve_board_entry(root, &entry)
}
