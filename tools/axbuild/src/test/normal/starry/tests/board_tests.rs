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
