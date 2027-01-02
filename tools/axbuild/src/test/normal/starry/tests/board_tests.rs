use super::*;

#[test]
fn discovers_board_test_group_and_build_mapping() {
    let root = tempdir().unwrap();
    let build_config = write_starry_board_build_config(
        root.path(),
        "orangepi-5-plus",
        "aarch64-unknown-none-softfloat",
    );
    let board_test_config =
        write_board_test_config(root.path(), "orangepi-5-plus", "smoke", "orangepi-5-plus");

    let groups = discover_board_test_groups(root.path(), &[], None).unwrap();

    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].name, "smoke");
    assert_eq!(groups[0].board_name, "orangepi-5-plus");
    assert_eq!(groups[0].arch, "aarch64");
    assert_eq!(groups[0].target, "aarch64-unknown-none-softfloat");
    assert_eq!(groups[0].build_config_path, build_config);
    assert_eq!(groups[0].board_test_config_path, board_test_config);

    fs::write(&build_config, "features = []\n").unwrap();
    let error = discover_board_test_groups(root.path(), &[], None).unwrap_err();
    let diagnostic = format!("{error:#}");
    assert!(diagnostic.contains("target"), "{diagnostic}");
    assert!(
        diagnostic.contains(&build_config.display().to_string()),
        "{diagnostic}"
    );
}

#[test]
fn filters_board_test_group_by_case() {
    let root = tempdir().unwrap();
    write_starry_board_build_config(
        root.path(),
        "orangepi-5-plus",
        "aarch64-unknown-none-softfloat",
    );
    write_starry_board_build_config(root.path(), "vision-five2", "riscv64gc-unknown-none-elf");
    write_board_test_config(root.path(), "orangepi-5-plus", "smoke", "orangepi-5-plus");
    write_board_test_config(root.path(), "vision-five2", "smoke", "vision-five2");

    let groups = discover_board_test_groups(root.path(), &["smoke".to_string()], None).unwrap();

    assert_eq!(groups.len(), 2);
    assert_eq!(
        groups
            .iter()
            .map(|group| format!("{}/{}", group.name, group.board_name))
            .collect::<Vec<_>>(),
        vec!["smoke/orangepi-5-plus", "smoke/vision-five2"]
    );
}

#[test]
fn rejects_unknown_board_test_board() {
    let root = tempdir().unwrap();
    write_starry_board_build_config(
        root.path(),
        "orangepi-5-plus",
        "aarch64-unknown-none-softfloat",
    );
    write_board_test_config(root.path(), "orangepi-5-plus", "smoke", "orangepi-5-plus");

    let err = discover_board_test_groups(root.path(), &[], Some("unknown")).unwrap_err();

    assert!(
        err.to_string()
            .contains("unsupported Starry board test board `unknown`")
    );
    assert!(err.to_string().contains("orangepi-5-plus"));
}

#[test]
fn rejects_missing_mapped_board_build_config() {
    let root = tempdir().unwrap();
    write_board_test_config(root.path(), "orangepi-5-plus", "smoke", "orangepi-5-plus");

    let err = discover_board_test_groups(root.path(), &[], None)
        .unwrap_err()
        .to_string();

    assert!(err.contains("not under a build wrapper"));
    assert!(err.contains("smoke"));
}

#[test]
fn board_wrappers_keep_public_ids_after_layout_moves() {
    for directory in ["board-fixture/probe", "board/fixture/probe"] {
        let root = tempdir().unwrap();
        let wrapper = root.path().join("tests/system/starry").join(directory);
        fs::create_dir_all(&wrapper).unwrap();
        write_starry_board_build_config(root.path(), directory, "x86_64-unknown-none");
        fs::write(
            wrapper.join("board-fixture.toml"),
            "board_type = \"Fixture\"\n",
        )
        .unwrap();
        let groups = discover_board_test_groups(
            root.path(),
            &["board-fixture/probe".into()],
            Some("fixture"),
        )
        .unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].name, "board-fixture/probe");
        assert_eq!(
            discover_board_test_groups(root.path(), &[directory.into()], Some("fixture"))
                .unwrap()
                .len(),
            1
        );
    }
}

#[test]
fn board_short_names_must_be_unique_on_the_selected_board() {
    let root = tempdir().unwrap();
    let add_probe = |dir: &str, board: &str| {
        write_starry_board_build_config(root.path(), dir, "x86_64-unknown-none");
        write_board_test_config(root.path(), dir, "", board);
    };
    let select =
        |case: &str| discover_board_test_groups(root.path(), &[case.into()], Some("fixture"));

    add_probe("board/fixture/probe", "fixture");
    add_probe("board/other/probe", "other");
    let groups = select("probe").unwrap();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].name, "board-fixture/probe");

    let missing = select("missing").unwrap_err().to_string();
    assert!(
        missing.contains("unsupported Starry board test case(s) `missing`"),
        "{missing}"
    );

    add_probe("board/fixture/nested/probe", "fixture");
    let ambiguous = select("probe").unwrap_err().to_string();
    assert!(
        ambiguous.contains("ambiguous board case `probe` on `fixture`; use the full case path"),
        "{ambiguous}"
    );
    let groups = select("board-fixture/nested/probe").unwrap();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].name, "board-fixture/nested/probe");
}

#[tokio::test]
async fn board_dtb_anchors_match_config_intent_before_batching() {
    use ostool::{
        board::read_run_config_from_path,
        invocation::{Invocation, InvocationOptions},
    };

    use crate::test::normal::starry::{
        board_batch::compatible,
        board_params::{extract_params_table, resolve_board_test_dtb_path},
    };

    let fixture = tempdir().unwrap();
    let workspace = fixture.path().join("workspace");
    let materialized_config = fixture.path().join("generated.toml");
    let manifest = workspace.join("Cargo.toml");
    fs::create_dir_all(workspace.join("src")).unwrap();
    fs::write(workspace.join("src/lib.rs"), "").unwrap();
    fs::write(
        &manifest,
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let invocation =
        Invocation::new(InvocationOptions::new(Some(manifest), None, None, false)).unwrap();
    let workspace = invocation.manifest_dir();
    let first = workspace.join("cases/one/board-fixture.toml");
    let second = workspace.join("cases/two/board-fixture.toml");
    let shared = workspace.join("platforms/board.dtb");
    let relative = first.parent().unwrap().join("platforms/board.dtb");

    let mut configs = Vec::new();
    for (value, source) in [
        ("${workspace}/platforms/board.dtb", &first),
        ("${workspaceFolder}/platforms/board.dtb", &second),
        ("platforms/board.dtb", &first),
        ("platforms/board.dtb", &second),
    ] {
        let raw = format!(
            r#"
board_type = "fixture"
timeout = 60
dtb_file = "{value}"
session_files = ["helper.sh"]

[[shell_check_steps]]
shell_prefix = "root>"
shell_cmd = "run"
success_regex = ["^OK$"]

[params]
example = "value"
"#
        );
        let stripped = extract_params_table(&raw).unwrap().stripped_toml.unwrap();
        fs::write(&materialized_config, stripped).unwrap();
        let mut config = read_run_config_from_path(&invocation, &materialized_config)
            .await
            .unwrap();
        config.dtb_file = resolve_board_test_dtb_path(config.dtb_file.as_deref(), source)
            .unwrap()
            .map(|path| path.to_string_lossy().into_owned());
        configs.push(config);
    }

    assert_eq!(
        configs[0].dtb_file.as_deref().map(Path::new),
        Some(shared.as_path())
    );
    assert_eq!(
        configs[2].dtb_file.as_deref().map(Path::new),
        Some(relative.as_path())
    );
    assert_eq!(
        resolve_board_test_dtb_path(Some(shared.to_str().unwrap()), &first).unwrap(),
        Some(shared)
    );
    assert_eq!(resolve_board_test_dtb_path(None, &first).unwrap(), None);
    assert!(compatible(&configs[0], &configs[1]));
    assert!(!compatible(&configs[0], &configs[2]));
    assert!(!compatible(&configs[2], &configs[3]));
}
