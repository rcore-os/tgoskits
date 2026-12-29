use std::path::Path;

use anyhow::bail;

use super::{
    ARCEOS_C_TEST_GROUP, ARCEOS_RUST_TEST_GROUP,
    assets::{arceos_c_test_dir, arceos_rust_test_dir, arceos_test_suit_qemu_archs},
    c_suite::{arceos_c_test_suit_build_config_path, arceos_c_test_suit_qemu_config_path},
    discovery::{
        arceos_test_suit_build_config_path, arceos_test_suit_qemu_config_path,
        discover_qemu_cases_in_dir,
    },
    rust_suite::{load_catalog, rust_qemu_features_for_list},
    types::QemuTestFlow,
};
use crate::{arceos::ArceOS, execution::qemu as qemu_test};

pub(super) fn list_qemu_groups(
    arceos: &ArceOS,
    flows: Vec<QemuTestFlow>,
    target: Option<(&str, &str)>,
    selected_case: Option<&str>,
    allow_rust_case_miss: bool,
) -> anyhow::Result<()> {
    let mut trees = Vec::new();
    for flow in flows {
        let tree = match flow {
            QemuTestFlow::Rust => {
                list_rust_qemu_cases(arceos, target, selected_case, allow_rust_case_miss)?
            }
            QemuTestFlow::C => list_c_qemu_cases(arceos, target, selected_case)?,
            QemuTestFlow::Generic { name, dir } => {
                list_generic_qemu_cases(target, &name, &dir, selected_case)?
            }
        };
        trees.extend(tree);
    }
    if trees.is_empty() {
        bail!("no ArceOS qemu test cases found");
    }
    println!("{}", trees.join("\n"));
    Ok(())
}

fn list_rust_qemu_cases(
    arceos: &ArceOS,
    target: Option<(&str, &str)>,
    selected_case: Option<&str>,
    allow_missing_selected_case: bool,
) -> anyhow::Result<Option<String>> {
    let root = arceos_rust_test_dir(arceos);
    let catalog = load_catalog(&root)?;
    if let Some((arch, target)) = target {
        arceos_test_suit_build_config_path(&root, target)?;
        arceos_test_suit_qemu_config_path(&root, arch)?;
    }
    let mut cases =
        rust_qemu_features_for_list(&catalog, selected_case, allow_missing_selected_case)?;
    if let Some((arch, _)) = target {
        cases.retain(|feature| catalog.supports_selection(feature, arch));
    }
    if cases.is_empty() {
        return Ok(None);
    }
    Ok(Some(super::rust_suite::render_listing(
        &catalog,
        target.map(|(arch, _)| arch),
        &cases,
    )))
}

fn list_c_qemu_cases(
    arceos: &ArceOS,
    target: Option<(&str, &str)>,
    selected_case: Option<&str>,
) -> anyhow::Result<Option<String>> {
    if let Some((arch, target)) = target {
        let root = arceos_c_test_dir(arceos);
        arceos_c_test_suit_build_config_path(&root, target)?;
        arceos_c_test_suit_qemu_config_path(&root, arch)?;
    }
    Ok(Some(super::c_suite::render_listing(
        &arceos_c_test_dir(arceos),
        target.map(|(arch, _)| arch),
        selected_case,
    )?))
}

fn list_generic_qemu_cases(
    target: Option<(&str, &str)>,
    group: &str,
    dir: &Path,
    selected_case: Option<&str>,
) -> anyhow::Result<Option<String>> {
    if let Some(manifest) = super::declared::manifest_path(dir)? {
        return Ok(Some(super::declared::render_listing(
            &manifest,
            group,
            target.map(|(arch, _)| arch),
            selected_case,
        )?));
    }
    let cases: Vec<String> = match target {
        Some((arch, target)) => {
            discover_qemu_cases_in_dir(dir, arch, target, selected_case, group)?
                .into_iter()
                .map(|case| case.case.name)
                .collect()
        }
        None => qemu_test::discover_all_qemu_cases(dir, selected_case, "ArceOS", group)
            .map_err(anyhow::Error::new)?,
    };
    if cases.is_empty() {
        return Ok(None);
    }
    Ok(Some(qemu_test::render_case_tree(group, cases)))
}

pub(crate) fn all_qemu_case_groups(
    arceos: &ArceOS,
    flows: Vec<QemuTestFlow>,
    selected_case: Option<&str>,
) -> anyhow::Result<Vec<(String, Vec<qemu_test::ListedQemuCase>)>> {
    let mut groups = Vec::new();
    for flow in flows {
        let (group, cases) = match flow {
            QemuTestFlow::Rust => (
                ARCEOS_RUST_TEST_GROUP.to_owned(),
                rust_qemu_listed_cases(arceos, selected_case).unwrap_or_default(),
            ),
            QemuTestFlow::C => (
                ARCEOS_C_TEST_GROUP.to_owned(),
                c_qemu_listed_cases(arceos, selected_case).unwrap_or_default(),
            ),
            QemuTestFlow::Generic { name, dir } => {
                let cases = if let Some(manifest) = super::declared::manifest_path(&dir)? {
                    super::declared::listed_cases(&manifest, selected_case)?
                } else {
                    match qemu_test::discover_all_qemu_cases_with_archs(
                        &dir,
                        selected_case,
                        "ArceOS",
                        &name,
                    ) {
                        Ok(cases) => cases,
                        Err(err) if qemu_list_error_is_ignorable(err.kind()) => Vec::new(),
                        Err(err) => return Err(anyhow::Error::new(err)),
                    }
                };
                (name, cases)
            }
        };
        if !cases.is_empty() {
            groups.push((group, cases));
        }
    }
    if groups.is_empty()
        && let Some(case) = selected_case
    {
        bail!("unknown ArceOS qemu test case `{case}`");
    }
    groups.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(groups)
}

fn qemu_list_error_is_ignorable(kind: qemu_test::ListQemuCasesErrorKind) -> bool {
    matches!(
        kind,
        qemu_test::ListQemuCasesErrorKind::EmptyGroup
            | qemu_test::ListQemuCasesErrorKind::UnknownSelectedCase
    )
}

fn rust_qemu_listed_cases(
    arceos: &ArceOS,
    selected_case: Option<&str>,
) -> anyhow::Result<Vec<qemu_test::ListedQemuCase>> {
    let root = arceos_rust_test_dir(arceos);
    let catalog = load_catalog(&root)?;
    let archs = arceos_test_suit_qemu_archs(&root)?;
    if archs.is_empty() {
        bail!("no ArceOS rust qemu configs found under {}", root.display());
    }
    Ok(rust_qemu_features_for_list(&catalog, selected_case, false)?
        .into_iter()
        .map(|feature| qemu_test::ListedQemuCase {
            name: feature.to_string(),
            archs: archs
                .iter()
                .filter(|arch| super::rust_qemu_feature_supports_arch(&catalog, &feature, arch))
                .cloned()
                .collect(),
        })
        .collect())
}

fn c_qemu_listed_cases(
    arceos: &ArceOS,
    selected_case: Option<&str>,
) -> qemu_test::ListQemuCasesResult<Vec<qemu_test::ListedQemuCase>> {
    let root = arceos_c_test_dir(arceos);
    let archs = arceos_test_suit_qemu_archs(&root).map_err(qemu_test::ListQemuCasesError::from)?;
    if archs.is_empty() {
        return Ok(Vec::new());
    }
    let Ok(features) = super::c_suite::c_qemu_batch_listing(&root, selected_case) else {
        return Ok(Vec::new());
    };
    Ok(features
        .into_iter()
        .map(|feature| qemu_test::ListedQemuCase {
            name: feature.to_string(),
            archs: archs.clone(),
        })
        .collect())
}
