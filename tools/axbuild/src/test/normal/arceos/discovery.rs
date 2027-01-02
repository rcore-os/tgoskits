use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

use anyhow::bail;

use super::{
    ARCEOS_AXTEST_GROUP, ARCEOS_C_TEST_GROUP, ARCEOS_RUST_TEST_BUILD_GROUP, ARCEOS_RUST_TEST_GROUP,
    ARCEOS_RUST_TEST_PACKAGE,
    args::ArgsTestQemu,
    assets::{
        arceos_test_root, build_config_path, legacy_test_group, qemu_config_path,
        qemu_test_group_dir, read_manifest_package_name,
    },
    rust_suite::rust_qemu_features_for_run,
    types::{ArceosQemuCase, QemuTestFlow},
};
use crate::execution::{case::TestQemuCase, qemu as qemu_test, suite as test_suite};

pub(crate) fn discover_rust_qemu_cases(
    root: &Path,
    arch: &str,
    target: &str,
    selected_case: Option<&str>,
    allow_missing_selected_case: bool,
    catalog: &super::rust_suite::SuiteCatalog,
) -> anyhow::Result<Vec<ArceosQemuCase>> {
    let profiles = rust_qemu_features_for_run(catalog, selected_case, allow_missing_selected_case)?;
    if let Some(feature) = selected_case
        && !super::rust_qemu_feature_supports_arch(catalog, feature, arch)
        && !allow_missing_selected_case
    {
        bail!("ArceOS test {feature} does not support {arch}");
    }
    profiles
        .into_iter()
        .filter(|feature| super::rust_qemu_feature_supports_arch(catalog, feature, arch))
        .map(|profile| {
            let mut case = load_arceos_test_suit_qemu_case(
                root,
                arch,
                target,
                if root
                    .join("cases")
                    .join(&profile)
                    .join(qemu_test::qemu_config_name(arch))
                    .is_file()
                {
                    &profile
                } else {
                    catalog.runtime_for(&profile)
                },
            )?;
            case.case.name = profile.clone();
            case.case.display_name = profile.clone();
            case.feature = Some(profile.clone());
            case.features = catalog.features_for(&profile, arch);
            Ok(case)
        })
        .collect()
}

pub(crate) fn discover_qemu_cases_in_dir(
    dir: &Path,
    arch: &str,
    target: &str,
    selected_case: Option<&str>,
    group: &str,
) -> anyhow::Result<Vec<ArceosQemuCase>> {
    qemu_test::discover_qemu_cases(dir, arch, target, selected_case, "ArceOS", group)?
        .into_iter()
        .map(load_rust_qemu_case)
        .collect::<anyhow::Result<Vec<_>>>()
}

pub(crate) fn discover_qemu_cases_in_dir_allow_empty(
    dir: &Path,
    arch: &str,
    target: &str,
    selected_case: Option<&str>,
    group: &str,
) -> anyhow::Result<Vec<ArceosQemuCase>> {
    qemu_test::discover_qemu_cases_allow_empty(dir, arch, target, selected_case, "ArceOS", group)?
        .into_iter()
        .map(load_rust_qemu_case)
        .collect::<anyhow::Result<Vec<_>>>()
}

/// A directory may itself be a wrapper instead of containing wrapper directories.
pub(super) fn discover_catalog_directory(
    dir: &Path,
    arch: &str,
    target: &str,
    group: &str,
) -> anyhow::Result<Vec<ArceosQemuCase>> {
    let mut wrapper = false;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if entry.file_type()?.is_file()
            && name
                .to_str()
                .is_some_and(|name| name.starts_with("build-") && name.ends_with(".toml"))
        {
            wrapper = true;
            break;
        }
    }
    if !wrapper {
        return discover_qemu_cases_in_dir_allow_empty(dir, arch, target, None, group);
    }
    let parent = dir.parent().expect("test group has a parent");
    qemu_test::discover_qemu_cases_allow_empty(parent, arch, target, None, "ArceOS", group)?
        .into_iter()
        .filter(|case| case.build_config_path.parent() == Some(dir))
        .map(load_rust_qemu_case)
        .collect()
}

fn load_rust_qemu_case(case: qemu_test::DiscoveredQemuCase) -> anyhow::Result<ArceosQemuCase> {
    let manifest_path = case.case_dir.join("Cargo.toml");
    let package = if manifest_path.is_file() {
        read_manifest_package_name(&manifest_path)?
    } else {
        read_build_config_package_name(&case.build_config_path)?
    };
    let host_http_server = qemu_test::load_qemu_case_host_http_server(&case.qemu_config_path)?;
    Ok(ArceosQemuCase {
        case: TestQemuCase {
            name: case.name,
            display_name: case.display_name,
            case_dir: case.case_dir,
            qemu_config_path: case.qemu_config_path,
            test_commands: Vec::new(),
            grouped_command_selection: Default::default(),
            host_http_server,
            subcases: Vec::new(),
            grouped_subcase_filter: None,
            ltp_case_id: None,
        },
        build_group: case.build_group,
        build_config_path: case.build_config_path,
        package,
        feature: None,
        features: Vec::new(),
    })
}

fn read_build_config_package_name(build_config_path: &Path) -> anyhow::Result<String> {
    #[derive(serde::Deserialize)]
    struct BuildPackage {
        package: Option<String>,
    }
    let contents = std::fs::read_to_string(build_config_path).map_err(|error| {
        anyhow::anyhow!(
            "failed to read build config {}: {error}",
            build_config_path.display()
        )
    })?;
    let parsed: BuildPackage = toml::from_str(&contents).map_err(|error| {
        anyhow::anyhow!(
            "failed to parse build config {}: {error}",
            build_config_path.display()
        )
    })?;
    parsed
        .package
        .filter(|name| !name.trim().is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "ArceOS test case without Cargo.toml must declare `package` in {}",
                build_config_path.display()
            )
        })
}

pub(crate) fn load_arceos_test_suit_qemu_case(
    root: &Path,
    arch: &str,
    target: &str,
    feature: &str,
) -> anyhow::Result<ArceosQemuCase> {
    let case_build = root
        .join("cases")
        .join(feature)
        .join(format!("build-{target}.toml"));
    let build_config_path = if case_build.is_file() {
        case_build
    } else {
        arceos_test_suit_build_config_path(root, target)?
    };
    let qemu_config_path = arceos_test_suit_case_qemu_config_path(root, arch, feature)?;
    let host_http_server = qemu_test::load_qemu_case_host_http_server(&qemu_config_path)?;
    Ok(ArceosQemuCase {
        case: TestQemuCase {
            name: feature.to_string(),
            display_name: feature.to_string(),
            case_dir: root.to_path_buf(),
            qemu_config_path,
            test_commands: Vec::new(),
            grouped_command_selection: Default::default(),
            host_http_server,
            subcases: Vec::new(),
            grouped_subcase_filter: None,
            ltp_case_id: None,
        },
        build_group: ARCEOS_RUST_TEST_BUILD_GROUP.to_string(),
        build_config_path,
        package: ARCEOS_RUST_TEST_PACKAGE.to_string(),
        feature: Some(feature.to_string()),
        features: vec![feature.to_string()],
    })
}

pub(crate) fn arceos_test_suit_build_config_path(
    root: &Path,
    target: &str,
) -> anyhow::Result<PathBuf> {
    build_config_path(root, target, "ArceOS rust test suite")
}

pub(crate) fn arceos_test_suit_qemu_config_path(
    root: &Path,
    arch: &str,
) -> anyhow::Result<PathBuf> {
    qemu_config_path(root, arch, "ArceOS rust test suite")
}

pub(crate) fn arceos_test_suit_case_qemu_config_path(
    root: &Path,
    arch: &str,
    case: &str,
) -> anyhow::Result<PathBuf> {
    let case_path = root
        .join("cases")
        .join(case)
        .join(qemu_test::qemu_config_name(arch));
    if case_path.is_file() {
        Ok(case_path)
    } else {
        arceos_test_suit_qemu_config_path(root, arch)
    }
}

pub(crate) fn selected_qemu_test_groups(
    workspace_root: &Path,
    args: &ArgsTestQemu,
) -> anyhow::Result<Vec<QemuTestFlow>> {
    if args.only_c {
        return Ok(vec![QemuTestFlow::C]);
    }
    if args.only_rust {
        return Ok(vec![QemuTestFlow::Rust]);
    }

    if args.test_group.as_deref() == Some(ARCEOS_AXTEST_GROUP) {
        bail!("ArceOS directory-style axtest discovery was removed; use `cargo xtask ktest qemu`");
    }

    qemu_test_groups(workspace_root, args.test_group.as_deref())
}

pub(super) fn qemu_test_groups(
    workspace_root: &Path,
    selected: Option<&str>,
) -> anyhow::Result<Vec<QemuTestFlow>> {
    let mut groups = qemu_group_names(workspace_root, selected)?;
    if let Some(name) = selected {
        if !groups.contains(name) {
            let supported = groups.iter().map(String::as_str).collect::<Vec<_>>();
            let supported = if supported.is_empty() {
                "<none>".to_owned()
            } else {
                supported.join(", ")
            };
            bail!("unsupported ArceOS qemu test group `{name}`; supported groups are: {supported}");
        }
        return Ok(vec![qemu_flow(workspace_root, name.to_owned())]);
    }

    let mut flows = Vec::new();
    for name in [ARCEOS_RUST_TEST_GROUP, ARCEOS_C_TEST_GROUP] {
        if groups.remove(name) {
            flows.push(qemu_flow(workspace_root, name.to_owned()));
        }
    }
    flows.extend(
        groups
            .into_iter()
            .map(|name| qemu_flow(workspace_root, name)),
    );
    Ok(flows)
}

fn qemu_flow(workspace_root: &Path, name: String) -> QemuTestFlow {
    match name.as_str() {
        ARCEOS_RUST_TEST_GROUP => QemuTestFlow::Rust,
        ARCEOS_C_TEST_GROUP => QemuTestFlow::C,
        _ => QemuTestFlow::Generic {
            dir: qemu_test_group_dir(workspace_root, &name),
            name,
        },
    }
}

fn qemu_group_names(
    workspace_root: &Path,
    selected_group: Option<&str>,
) -> anyhow::Result<BTreeSet<String>> {
    let root = arceos_test_root(workspace_root);
    let qemu = root.join("qemu");
    let mut groups = BTreeSet::new();
    // Older consuming workspaces can still have custom suites at the flat root.
    for name in test_suite::discover_group_names_in_root(&root)? {
        if legacy_test_group(&name)
            && (!name.starts_with("board-") || selected_group == Some(name.as_str()))
        {
            groups.insert(name);
        }
    }
    for name in test_suite::discover_group_names_in_root(&qemu)? {
        if name != ARCEOS_AXTEST_GROUP {
            groups.insert(name);
        }
    }
    Ok(groups)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::*;

    fn qemu_args(only_rust: bool, only_c: bool, package: Vec<String>) -> ArgsTestQemu {
        ArgsTestQemu {
            arch: None,
            target: Some("x86_64-unknown-none".to_string()),
            test_group: None,
            test_case: None,
            list: false,
            plan: false,
            host_cpu_affinity: Vec::new(),
            package,
            only_rust,
            only_c,
        }
    }

    #[test]
    fn qemu_selection_prefers_its_namespace_and_preserves_flat_custom_groups() {
        let workspace = tempdir().unwrap();
        let root = arceos_test_root(workspace.path());
        for path in [
            "qemu/rust",
            "qemu/c",
            "qemu/fixture",
            "fixture",
            "external",
            "board/fixture",
            "board-legacy",
            "common/build-support",
        ] {
            fs::create_dir_all(root.join(path)).unwrap();
        }
        let mut args = qemu_args(false, false, Vec::new());
        let flows = selected_qemu_test_groups(workspace.path(), &args).unwrap();
        assert_eq!(
            flows,
            [
                QemuTestFlow::Rust,
                QemuTestFlow::C,
                QemuTestFlow::Generic {
                    name: "external".to_owned(),
                    dir: root.join("external"),
                },
                QemuTestFlow::Generic {
                    name: "fixture".to_owned(),
                    dir: root.join("qemu/fixture"),
                },
            ]
        );
        for (name, expected) in [("external", &flows[2]), ("fixture", &flows[3])] {
            args.test_group = Some(name.to_owned());
            assert_eq!(
                selected_qemu_test_groups(workspace.path(), &args).unwrap(),
                [(*expected).clone()]
            );
        }
        args.test_group = Some("board-legacy".to_owned());
        assert_eq!(
            selected_qemu_test_groups(workspace.path(), &args).unwrap(),
            [QemuTestFlow::Generic {
                name: "board-legacy".to_owned(),
                dir: root.join("board-legacy"),
            }]
        );
        args.test_group = Some("common".to_owned());
        let error = selected_qemu_test_groups(workspace.path(), &args).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("unsupported ArceOS qemu test group")
        );
    }

    #[test]
    fn arceos_rust_case_prefers_its_qemu_config() {
        let root = tempdir().unwrap();
        let suite_config = root.path().join("qemu-riscv64.toml");
        fs::write(&suite_config, "timeout = 120\n").unwrap();
        let case_dir = root.path().join("cases/task-ipi");
        fs::create_dir_all(&case_dir).unwrap();
        let case_config = case_dir.join("qemu-riscv64.toml");
        fs::write(&case_config, "timeout = 5\n").unwrap();

        let selected =
            arceos_test_suit_case_qemu_config_path(root.path(), "riscv64", "task-ipi").unwrap();

        assert_eq!(selected, case_config);
    }

    #[test]
    fn arceos_rust_case_falls_back_to_suite_qemu_config() {
        let root = tempdir().unwrap();
        let suite_config = root.path().join("qemu-riscv64.toml");
        fs::write(&suite_config, "timeout = 120\n").unwrap();

        let selected =
            arceos_test_suit_case_qemu_config_path(root.path(), "riscv64", "task-yield").unwrap();

        assert_eq!(selected, suite_config);
    }
}
