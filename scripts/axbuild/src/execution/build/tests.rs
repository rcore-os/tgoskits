use std::{collections::BTreeSet, fs, path::Path};

use tempfile::tempdir;

use super::{
    case_assets::{
        CasePipeline,
        tests::{fake_case, fake_config},
    },
    grouped_c::*,
    toolchain::*,
    *,
};

fn fake_c_subcase(
    root: &Path,
    case: &TestQemuCase,
    name: &str,
    install_targets: &[&str],
) -> TestQemuSubcase {
    let case_dir = case.case_dir.join(name);
    let c_dir = case_dir.join("c");
    fs::create_dir_all(&c_dir).unwrap();
    fs::write(
        c_dir.join(CASE_CMAKE_FILE_NAME),
        format!(
            "add_executable({target} src/main.c)\ninstall(TARGETS {} RUNTIME DESTINATION \
             usr/bin)\n",
            install_targets.join(" "),
            target = install_targets.first().unwrap_or(&name)
        ),
    )
    .unwrap();

    assert!(case_dir.starts_with(root));
    TestQemuSubcase {
        name: name.to_string(),
        case_dir,
        kind: TestQemuSubcaseKind::C,
    }
}

#[test]
fn cmake_build_limits_parallel_jobs() {
    use std::{ffi::OsStr, io, num::NonZeroUsize};

    let root = tempdir().unwrap();
    let layout =
        case_assets::case_asset_layout(root.path(), "x86_64-unknown-linux-gnu", "system").unwrap();
    let build_env = HostCrossBuildEnv {
        cmake: "cmake".into(),
        pkg_config: "pkg-config".into(),
        make_program: "make".into(),
        cmake_toolchain_file: layout.cmake_toolchain_file.clone(),
        command_envs: vec![("PKG_CONFIG_LIBDIR".into(), "/sysroot/lib/pkgconfig".into())],
    };

    for (level, detected, expected) in [
        (None, 8, "8"),
        (Some(""), 8, "8"),
        (Some("2"), 8, "2"),
        (Some("64"), 8, "64"),
        (Some("invalid"), 8, "invalid"),
        (None, 0, "1"),
    ] {
        let command = cmake::build_cmake_build_command_with_parallelism(
            &layout,
            &build_env,
            level.map(Into::into),
            || NonZeroUsize::new(detected).ok_or_else(|| io::Error::other("unavailable")),
        );
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            [OsStr::new("--build"), layout.build_dir.as_os_str()]
        );
        let env = command.get_envs().collect::<BTreeMap<_, _>>();
        assert_eq!(
            env[OsStr::new("CMAKE_BUILD_PARALLEL_LEVEL")],
            Some(expected.as_ref())
        );
        assert_eq!(
            env[OsStr::new("PKG_CONFIG_LIBDIR")],
            Some("/sysroot/lib/pkgconfig".as_ref())
        );
    }
}

#[test]
fn cmake_configure_forwards_only_assets_prepared_for_this_run() {
    let root = tempdir().unwrap();
    let target_dir = root.path().join("target with spaces");
    let config = fake_config();
    let target = "aarch64-unknown-none-softfloat";
    for pipeline in [CasePipeline::C, CasePipeline::Grouped] {
        let case = fake_case(root.path(), pipeline.as_str());
        let source = if pipeline == CasePipeline::C {
            case.case_dir.join("c")
        } else {
            case.case_dir.clone()
        };
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("CMakeLists.txt"), "project(example C)\n").unwrap();
        let configure = |has_script: bool| {
            let mut layout =
                case_assets::case_asset_layout(&target_dir, target, &case.display_name).unwrap();
            fs::create_dir_all(&layout.run_dir).unwrap();
            layout.host_assets_dir =
                prepare_host_assets(pipeline, &case, "aarch64", target, &layout.run_dir).unwrap();
            let build_env = HostCrossBuildEnv {
                cmake: "cmake".into(),
                pkg_config: "pkg-config".into(),
                make_program: "make".into(),
                cmake_toolchain_file: layout.cmake_toolchain_file.clone(),
                command_envs: Vec::new(),
            };
            let command = if pipeline == CasePipeline::C {
                build_cmake_configure_command(&case, &layout, &build_env, &config)
            } else {
                build_grouped_c_root_project_configure_command(
                    &case,
                    &[],
                    0,
                    &layout,
                    &build_env,
                    &config,
                )
            };
            let mut definitions = command
                .get_args()
                .filter(|arg| arg.as_encoded_bytes().starts_with(b"-DAXBUILD_HOST_ASSETS"));
            let expected = has_script.then(|| {
                let assets = layout.run_dir.join("host-assets");
                assert!(assets.is_absolute() && assets.join("input").is_file());
                format!("-DAXBUILD_HOST_ASSETS:PATH={}", assets.display())
            });
            assert_eq!(
                definitions.next(),
                expected.as_deref().map(std::ffi::OsStr::new)
            );
            assert_eq!(definitions.next(), None);
            layout.run_dir
        };

        configure(false);
        fs::write(
            source.join("prepare-host.sh"),
            r#"cp CMakeLists.txt "$AXBUILD_HOST_ASSETS/input""#,
        )
        .unwrap();
        let first_run = configure(true);
        assert_ne!(first_run, configure(true));
    }
}

#[test]
fn write_musl_loader_search_path_only_when_guest_loader_exists() {
    let root = tempdir().unwrap();
    let staging_root = root.path().join("staging-root");
    fs::create_dir_all(staging_root.join("lib")).unwrap();
    fs::write(staging_root.join("lib/ld-musl-riscv64.so.1"), b"").unwrap();

    write_musl_loader_search_path("riscv64", &staging_root).unwrap();

    assert_eq!(
        fs::read_to_string(staging_root.join("etc/ld-musl-riscv64.path")).unwrap(),
        "/usr/lib\n/lib\n"
    );
    assert!(!staging_root.join("etc/ld-musl-aarch64.path").exists());

    write_musl_loader_search_path("aarch64", &staging_root).unwrap();

    assert!(!staging_root.join("etc/ld-musl-aarch64.path").exists());
    assert!(staging_root.join("etc/ld-musl-riscv64.path").exists());
}

#[test]
fn grouped_c_subcases_keep_only_direct_usr_bin_commands() {
    let root = tempdir().unwrap();
    let mut case = fake_case(root.path(), "bugfix");
    case.test_commands = vec![
        "/usr/bin/alpha".to_string(),
        "/usr/bin/gamma --stress".to_string(),
    ];

    let alpha = fake_c_subcase(root.path(), &case, "alpha", &["alpha"]);
    let beta = fake_c_subcase(root.path(), &case, "beta", &["beta"]);
    let gamma = fake_c_subcase(root.path(), &case, "gamma-dir", &["gamma"]);
    let subcases = vec![&alpha, &beta, &gamma];

    let selected = selected_grouped_c_subcases(&case, subcases).unwrap();
    assert!(selected.iter().any(|subcase| subcase.name == "alpha"));
    assert!(selected.iter().any(|subcase| subcase.name == "gamma-dir"));
    assert!(selected.iter().all(|subcase| subcase.name != "beta"));
}

#[test]
fn grouped_runner_commands_follow_explicit_subcase_filter_for_direct_commands() {
    let root = tempdir().unwrap();
    let mut case = fake_case(root.path(), "bugfix");
    case.test_commands = vec![
        "/usr/bin/alpha".to_string(),
        "/usr/bin/beta --stress".to_string(),
    ];
    case.grouped_subcase_filter = Some(BTreeSet::from(["beta-dir".to_string()]));

    let alpha = fake_c_subcase(root.path(), &case, "alpha", &["alpha"]);
    let beta = fake_c_subcase(root.path(), &case, "beta-dir", &["beta"]);
    let selected = selected_grouped_c_subcases(&case, vec![&alpha, &beta]).unwrap();
    let runner_commands = selected_grouped_runner_commands(&case, &selected).unwrap();

    assert!(
        runner_commands
            .iter()
            .any(|command| command == "/usr/bin/beta --stress")
    );
    assert!(
        runner_commands
            .iter()
            .all(|command| command != "/usr/bin/alpha")
    );
}

#[test]
fn grouped_c_subcases_reject_missing_direct_usr_bin_commands() {
    let root = tempdir().unwrap();
    let mut case = fake_case(root.path(), "bugfix");
    case.test_commands = vec!["/usr/bin/missing".to_string()];

    let alpha = fake_c_subcase(root.path(), &case, "alpha", &["alpha"]);
    let err = selected_grouped_c_subcases(&case, vec![&alpha]).unwrap_err();

    assert!(
        err.to_string()
            .contains("references test command(s) without C subcases: missing")
    );
}

#[test]
fn detect_gcc_runtime_dir_prefers_highest_version() {
    let root = tempdir().unwrap();
    let sysroot = root.path().join("sysroot");
    let gcc_root = sysroot.join("usr/lib/gcc/aarch64-alpine-linux-musl");
    fs::create_dir_all(gcc_root.join("9.5.0")).unwrap();
    fs::create_dir_all(gcc_root.join("15.2.0")).unwrap();

    let selected = detect_gcc_runtime_dir(&sysroot, "usr/aarch64-alpine-linux-musl/bin").unwrap();
    assert_eq!(selected, gcc_root.join("15.2.0"));
}
