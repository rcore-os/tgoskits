pub(crate) fn parse_test_target(
    _workspace_root: &Path,
    arch: &Option<String>,
    target: &Option<String>,
) -> anyhow::Result<(String, String)> {
    let supported_targets = [
        ax_config::boards::TARGET_AARCH64,
        ax_config::boards::TARGET_RISCV64,
        ax_config::boards::TARGET_LOONGARCH64,
        ax_config::boards::TARGET_X86_64,
    ];
    let supported_arches = supported_targets
        .iter()
        .map(|target| arch_for_target_checked(target))
        .collect::<anyhow::Result<BTreeSet<_>>>()?;

    let (arch, target) = resolve_starry_arch_and_target(arch.clone(), target.clone())?;
    validate_supported_target(
        &arch,
        "starry qemu tests",
        "arch values",
        &supported_arches.iter().copied().collect::<Vec<_>>(),
    )?;
    validate_supported_target(&target, "starry qemu tests", "targets", &supported_targets)?;
    Ok((arch, target))
}

#[derive(Debug, Default, serde::Deserialize)]
struct StarryQemuCaseMetadata {
    #[serde(default)]
    external_kernel: Option<String>,
    #[serde(default)]
    axbuild: StarryQemuAxbuildSection,
}

#[derive(Debug, Default, serde::Deserialize)]
struct StarryQemuAxbuildSection {
    #[serde(default)]
    standalone: bool,
}

pub(crate) fn discover_qemu_cases(
    workspace_root: &Path,
    arch: &str,
    target: &str,
    selected_case: Option<&str>,
) -> anyhow::Result<Vec<StarryQemuCase>> {
    discover_qemu_cases_with_options(workspace_root, arch, target, selected_case, false)
}

struct QemuSelectionOptions<'a> {
    selected_case: Option<&'a str>,
    grouped_subcase_filter: Option<BTreeSet<String>>,
    ltp_case_id: Option<&'a str>,
    include_standalone: bool,
}

pub(super) fn discover_catalog_qemu_cases(
    workspace_root: &Path,
    arch: &str,
    target: &str,
) -> anyhow::Result<Vec<StarryQemuCase>> {
    let test_suite_dir = require_test_suite_dir(workspace_root)?;
    let cases = qemu_test::discover_qemu_cases_allow_empty(
        &test_suite_dir,
        arch,
        target,
        None,
        "Starry",
        "qemu",
    )?
    .into_iter()
    .map(|case| load_qemu_case(workspace_root, case, arch, target, None, None))
    .collect::<anyhow::Result<Vec<_>>>()?;
    expand_qemu_profiles(cases)
}

pub(crate) fn discover_qemu_cases_with_options(
    workspace_root: &Path,
    arch: &str,
    target: &str,
    selected_case: Option<&str>,
    include_standalone: bool,
) -> anyhow::Result<Vec<StarryQemuCase>> {
    let test_suite_dir = require_test_suite_dir(workspace_root)?;
    if let Some(selected) = selected_case {
        qemu_test::validate_selected_case_name(selected, "Starry", "qemu")?;
        if let Some(composite) = super::layout::aarch64_composite(selected) {
            if arch != "aarch64" {
                bail!("Starry test `{selected}` requires aarch64, requested `{arch}`");
            }
            return load_qemu_cases_for_selection(
                workspace_root,
                &test_suite_dir,
                arch,
                target,
                QemuSelectionOptions {
                    selected_case: Some(composite),
                    grouped_subcase_filter: None,
                    ltp_case_id: None,
                    include_standalone: true,
                },
            );
        }
    }
    let selection = parse_starry_qemu_case_selection(selected_case);
    if let Some(direct_case) = selection.prefer_direct_case.as_deref()
        && direct_starry_qemu_case_exists(&test_suite_dir, direct_case)?
    {
        return load_qemu_cases_for_selection(
            workspace_root,
            &test_suite_dir,
            arch,
            target,
            QemuSelectionOptions {
                selected_case: Some(direct_case),
                grouped_subcase_filter: None,
                ltp_case_id: None,
                include_standalone: true,
            },
        );
    }

    load_qemu_cases_for_selection(
        workspace_root,
        &test_suite_dir,
        arch,
        target,
        QemuSelectionOptions {
            selected_case: selection.parent_case.as_deref(),
            grouped_subcase_filter: selection.grouped_subcase_filter,
            ltp_case_id: selection.ltp_case_id.as_deref(),
            include_standalone: include_standalone || selected_case.is_some(),
        },
    )
}

fn load_qemu_cases_for_selection(
    workspace_root: &Path,
    test_suite_dir: &Path,
    arch: &str,
    target: &str,
    options: QemuSelectionOptions<'_>,
) -> anyhow::Result<Vec<StarryQemuCase>> {
    let QemuSelectionOptions {
        selected_case,
        grouped_subcase_filter,
        ltp_case_id,
        include_standalone,
    } = options;
    let cases =
        qemu_test::discover_qemu_cases(test_suite_dir, arch, target, None, "Starry", "qemu")
            .or_else(|error| {
                if selected_case.is_some() {
                    qemu_test::discover_qemu_cases(
                        test_suite_dir,
                        arch,
                        target,
                        selected_case,
                        "Starry",
                        "qemu",
                    )
                } else {
                    Err(error)
                }
            })?
            .into_iter()
            .filter(|case| {
                selected_case.is_none_or(|selected| {
                    super::layout::matches_case(&case.display_name, selected)
                        || super::layout::matches_case(&case.name, selected)
                })
            })
            .map(|case| {
                load_qemu_case(
                    workspace_root,
                    case,
                    arch,
                    target,
                    grouped_subcase_filter.clone(),
                    ltp_case_id,
                )
            })
            .collect::<anyhow::Result<Vec<_>>>()?
            .into_iter()
            .filter(|case| include_standalone || !case.standalone)
            .collect::<Vec<_>>();
    if cases.is_empty() {
        // Preserve the existing missing-architecture diagnostic where possible.
        let _ = qemu_test::discover_qemu_cases(
            test_suite_dir,
            arch,
            target,
            selected_case,
            "Starry",
            "qemu",
        )?;
        bail!(
            "unknown Starry qemu test case `{}` for arch `{arch}`",
            selected_case.unwrap_or("")
        );
    }
    expand_qemu_profiles(cases)
}

fn expand_qemu_profiles(mut cases: Vec<StarryQemuCase>) -> anyhow::Result<Vec<StarryQemuCase>> {
    cases.sort_by(|left, right| left.case.display_name.cmp(&right.case.display_name));
    let mut expanded = Vec::new();
    for case in cases {
        expanded.extend(super::qemu_profiles::expand(case)?);
    }
    Ok(expanded)
}

pub(crate) fn direct_starry_qemu_case_exists(
    test_suite_dir: &Path,
    selected_case: &str,
) -> anyhow::Result<bool> {
    qemu_test::validate_selected_case_name(selected_case, "Starry", "qemu")?;
    match qemu_test::discover_all_qemu_cases_with_archs(test_suite_dir, None, "Starry", "qemu") {
        Ok(cases) => Ok(cases
            .iter()
            .any(|case| super::layout::matches_case(&case.name, selected_case))),
        Err(err) if err.kind() == qemu_test::ListQemuCasesErrorKind::UnknownSelectedCase => {
            Ok(false)
        }
        Err(err) => Err(anyhow::Error::new(err)),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StarryQemuCaseSelection {
    pub(crate) parent_case: Option<String>,
    pub(crate) grouped_subcase_filter: Option<BTreeSet<String>>,
    pub(crate) prefer_direct_case: Option<String>,
    pub(crate) ltp_case_id: Option<String>,
}

pub(crate) fn parse_starry_qemu_case_selection(
    selected_case: Option<&str>,
) -> StarryQemuCaseSelection {
    let canonical = selected_case.map(super::layout::case_id);
    let selected_case = canonical.as_deref();
    let Some(selected_case) = selected_case else {
        return StarryQemuCaseSelection {
            parent_case: None,
            grouped_subcase_filter: None,
            prefer_direct_case: None,
            ltp_case_id: None,
        };
    };

    let parts = selected_case.split('/').collect::<Vec<_>>();
    if parts.starts_with(&["qemu", "system"]) && parts.len() >= 3 {
        let ltp_case_id = (parts.len() >= 4 && parts[parts.len() - 2] == "ltp-syscalls")
            .then(|| parts[parts.len() - 1].to_string());
        let project_end = parts.len() - usize::from(ltp_case_id.is_some());
        return StarryQemuCaseSelection {
            parent_case: Some("qemu/system".to_string()),
            grouped_subcase_filter: Some(BTreeSet::from([parts[2..project_end].join("/")])),
            prefer_direct_case: None,
            ltp_case_id,
        };
    }
    let mapped = match parts.as_slice() {
        [group, subcase]
            if is_starry_qemu_system_group(group)
                && *subcase != "system"
                && !subcase.is_empty() =>
        {
            Some((
                format!("{group}/system"),
                *subcase,
                Some(selected_case.to_string()),
            ))
        }
        [group, "system", subcase] if is_starry_qemu_system_group(group) && !subcase.is_empty() => {
            Some((format!("{group}/system"), *subcase, None))
        }
        _ => None,
    };

    if let Some((parent_case, subcase, prefer_direct_case)) = mapped {
        return StarryQemuCaseSelection {
            parent_case: Some(parent_case),
            grouped_subcase_filter: Some(BTreeSet::from([subcase.to_string()])),
            prefer_direct_case,
            ltp_case_id: None,
        };
    }

    StarryQemuCaseSelection {
        parent_case: Some(selected_case.to_string()),
        grouped_subcase_filter: None,
        prefer_direct_case: None,
        ltp_case_id: None,
    }
}

fn is_starry_qemu_system_group(group: &str) -> bool {
    group == "qemu"
}

fn load_qemu_case(
    workspace_root: &Path,
    case: qemu_test::DiscoveredQemuCase,
    arch: &str,
    target: &str,
    grouped_subcase_filter: Option<BTreeSet<String>>,
    ltp_case_id: Option<&str>,
) -> anyhow::Result<StarryQemuCase> {
    let build_group = super::layout::case_id(&case.build_group);
    let build_config_path = if case.build_config_path.is_absolute() {
        case.build_config_path
    } else {
        workspace_root.join(case.build_config_path)
    };
    let build_input = crate::build::load_config_input::<crate::starry::config::StarryConfig>(
        workspace_root,
        Some(&build_config_path),
        None,
    )?;
    if build_input.config.common.target.as_deref() != Some(target) {
        bail!(
            "Starry build config {} declares target {:?}, expected {target}",
            build_config_path.display(),
            build_input.config.common.target
        );
    }
    let metadata: StarryQemuCaseMetadata = toml::from_str(
        &fs::read_to_string(&case.qemu_config_path)
            .with_context(|| format!("failed to read {}", case.qemu_config_path.display()))?,
    )
    .with_context(|| format!("failed to parse {}", case.qemu_config_path.display()))?;
    let mut test_case = qemu_test::load_test_qemu_case_fields(
        super::layout::case_id(&case.display_name),
        super::layout::case_id(&case.name),
        case.case_dir,
        case.qemu_config_path,
        "Starry",
        true,
    )?;
    if let Some(filter) = grouped_subcase_filter.as_ref() {
        test_case.grouped_subcase_filter =
            Some(resolve_grouped_subcase_filter(&test_case, filter)?);
    }
    if let Some(ltp_case_id) = ltp_case_id {
        validate_ltp_case_id(&test_case, arch, ltp_case_id)?;
        test_case.ltp_case_id = Some(ltp_case_id.to_string());
    }
    Ok(StarryQemuCase {
        public_id: test_case.display_name.clone(),
        base_qemu_config_path: test_case.qemu_config_path.clone(),
        profile: None,
        boot: super::types::QemuBoot::Legacy,
        case: test_case,
        build_group,
        build_config_path,
        build_input,
        standalone: metadata.axbuild.standalone,
        external_kernel: metadata.external_kernel,
    })
}

fn validate_ltp_case_id(case: &TestQemuCase, arch: &str, ltp_case_id: &str) -> anyhow::Result<()> {
    if ltp_case_id.is_empty()
        || !ltp_case_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        bail!("invalid LTP testcase id `{ltp_case_id}`; expected letters, digits or underscores");
    }

    let ltp_dir = &case
        .subcases
        .iter()
        .find(|subcase| subcase.name == "ltp-syscalls")
        .context("grouped suite has no ltp-syscalls project")?
        .case_dir;
    let common = ltp_dir.join("cases.txt");
    let arch_cases = ltp_dir.join(format!("cases-{arch}.txt"));
    for manifest in [&common, &arch_cases] {
        if !manifest.is_file() {
            if manifest == &common {
                bail!("missing LTP testcase manifest {}", manifest.display());
            }
            continue;
        }
        let contents = fs::read_to_string(manifest).with_context(|| {
            format!(
                "failed to read LTP testcase manifest {}",
                manifest.display()
            )
        })?;
        if contents.lines().any(|name| name == ltp_case_id) {
            return Ok(());
        }
    }

    bail!("unknown LTP testcase `{ltp_case_id}` for Starry qemu architecture `{arch}`")
}

fn resolve_grouped_subcase_filter(
    case: &TestQemuCase,
    filter: &BTreeSet<String>,
) -> anyhow::Result<BTreeSet<String>> {
    let canonical_names = case
        .subcases
        .iter()
        .map(|subcase| subcase.name.as_str())
        .collect::<BTreeSet<_>>();
    let aliases = grouped_subcase_selector_aliases(case)?;
    let mut resolved = BTreeSet::new();
    let mut missing = Vec::new();
    for requested in filter {
        if canonical_names.contains(requested.as_str()) {
            resolved.insert(requested.clone());
            continue;
        }

        match aliases.get(requested) {
            Some(matches) if matches.len() == 1 => {
                resolved.extend(matches.iter().cloned());
            }
            Some(matches) => bail!(
                "ambiguous Starry qemu grouped subcase selector `{}` for parent case `{}`; \
                 matches: {}",
                requested,
                case.display_name,
                matches.iter().cloned().collect::<Vec<_>>().join(", ")
            ),
            None => missing.push(requested.as_str()),
        }
    }

    if missing.is_empty() {
        return Ok(resolved);
    }

    bail!(
        "unknown Starry qemu grouped subcase(s) {} for parent case `{}`",
        missing.join(", "),
        case.display_name
    )
}

fn grouped_subcase_selector_aliases(
    case: &TestQemuCase,
) -> anyhow::Result<BTreeMap<String, BTreeSet<String>>> {
    let mut aliases = BTreeMap::new();
    for subcase in &case.subcases {
        add_grouped_subcase_selector_alias(&mut aliases, &subcase.name, &subcase.name);
        if let Ok(relative) = subcase.case_dir.strip_prefix(&case.case_dir) {
            add_grouped_subcase_selector_alias(
                &mut aliases,
                &relative.to_string_lossy().replace('\\', "/"),
                &subcase.name,
            );
        }
        for alias in grouped_subcase_binary_aliases(subcase)? {
            add_grouped_subcase_selector_alias(&mut aliases, &alias, &subcase.name);
        }
    }
    Ok(aliases)
}

fn add_grouped_subcase_selector_alias(
    aliases: &mut BTreeMap<String, BTreeSet<String>>,
    alias: &str,
    subcase_name: &str,
) {
    aliases
        .entry(alias.to_string())
        .or_default()
        .insert(subcase_name.to_string());
}

fn grouped_subcase_binary_aliases(
    subcase: &case::TestQemuSubcase,
) -> anyhow::Result<BTreeSet<String>> {
    let cmake_lists = subcase.case_dir.join("CMakeLists.txt");
    if !cmake_lists.is_file() {
        return Ok(BTreeSet::new());
    }

    let content = fs::read_to_string(&cmake_lists)
        .with_context(|| format!("failed to read {}", cmake_lists.display()))?;
    Ok(cmake_target_aliases(&content))
}

fn cmake_target_aliases(content: &str) -> BTreeSet<String> {
    let mut aliases = cmake_install_target_names(content);
    aliases.extend(cmake_executable_target_names(content));
    aliases
}

fn cmake_install_target_names(content: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for line in content.lines() {
        let tokens = cmake_line_tokens(line);
        if !tokens
            .first()
            .is_some_and(|token| token.eq_ignore_ascii_case("install"))
        {
            continue;
        }

        let mut collect_targets = false;
        for token in tokens.iter().skip(1) {
            let keyword = token.to_ascii_uppercase();
            if collect_targets {
                if cmake_install_target_boundary(&keyword) {
                    break;
                }
                names.insert(token.clone());
            } else if keyword == "TARGETS" {
                collect_targets = true;
            }
        }
    }
    names
}

fn cmake_executable_target_names(content: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for line in content.lines() {
        let tokens = cmake_line_tokens(line);
        if tokens
            .first()
            .is_some_and(|token| token.eq_ignore_ascii_case("add_executable"))
            && let Some(target) = tokens.get(1)
        {
            names.insert(target.clone());
        }
    }
    names
}

fn cmake_line_tokens(line: &str) -> Vec<String> {
    let line = line.split_once('#').map_or(line, |(code, _)| code);
    line.split(|ch: char| ch.is_ascii_whitespace() || matches!(ch, '(' | ')'))
        .map(|token| token.trim_matches(|ch| matches!(ch, '"' | '\'')))
        .filter(|token| !token.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn cmake_install_target_boundary(keyword: &str) -> bool {
    matches!(
        keyword,
        "ARCHIVE"
            | "BUNDLE"
            | "COMPONENT"
            | "CONFIGURATIONS"
            | "DESTINATION"
            | "EXCLUDE_FROM_ALL"
            | "EXPORT"
            | "FRAMEWORK"
            | "INCLUDES"
            | "LIBRARY"
            | "NAMELINK_COMPONENT"
            | "NAMELINK_ONLY"
            | "NAMELINK_SKIP"
            | "OBJECTS"
            | "OPTIONAL"
            | "PERMISSIONS"
            | "PRIVATE_HEADER"
            | "PUBLIC_HEADER"
            | "RENAME"
            | "RESOURCE"
            | "RUNTIME"
    )
}
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

use anyhow::{Context, bail};

use super::{StarryQemuCase, require_test_suite_dir};
use crate::{
    context::{arch_for_target_checked, resolve_starry_arch_and_target, validate_supported_target},
    execution::{case, case::TestQemuCase, qemu as qemu_test},
};
