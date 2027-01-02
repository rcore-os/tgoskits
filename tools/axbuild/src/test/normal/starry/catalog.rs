//! Read-only discovery and execution of the selected Starry suite entries.

use std::path::{Path, PathBuf};

use anyhow::{Context, bail, ensure};
use ostool::board::config::BoardRunConfig;

use super::{
    ArgsTestBoard, StarryBoardTestGroup, StarryQemuCase, board::BoardSelection, board_batch,
    board_params, types::QemuBoot,
};
use crate::{
    context::{AppContext, RequestEnvironment},
    starry::Starry,
    test::suite::{Case, Entry, Target},
};

pub(crate) struct Payload {
    environment: RequestEnvironment,
    parsed: Parsed,
}

enum Parsed {
    Qemu(Box<StarryQemuCase>),
    Board(Box<BoardCase>),
}

struct BoardCase {
    group: StarryBoardTestGroup,
    params: board_params::PreparedBoardConfigInput,
}

pub(crate) fn discover(root: &Path, target: &Target) -> anyhow::Result<Vec<Entry<Payload>>> {
    ensure!(target.os == "starry", "expected a Starry suite target");
    let root = root
        .canonicalize()
        .with_context(|| format!("failed to resolve Starry suite root {}", root.display()))?;
    let environment = RequestEnvironment::capture()?;
    match target.env.as_str() {
        "qemu" => discover_qemu(&root, &target.name, &environment),
        "board" => discover_board(&root, &target.name, &environment),
        other => bail!("unsupported Starry suite environment `{other}`"),
    }
}

pub(crate) async fn run(
    root: &Path,
    target: &Target,
    selected: Vec<Entry<Payload>>,
) -> anyhow::Result<()> {
    ensure!(target.os == "starry", "expected a Starry suite target");
    let Some(first) = selected.first() else {
        return Ok(());
    };
    let environment = first.payload.environment.clone();
    let mut starry = Starry {
        app: AppContext::from_workspace_root(root, None)?,
    };
    match target.env.as_str() {
        "qemu" => {
            let (arch, triple) = super::parse_test_target(root, &Some(target.name.clone()), &None)?;
            let cases = selected
                .into_iter()
                .map(|entry| match entry.payload.parsed {
                    Parsed::Qemu(case) => Ok(*case),
                    Parsed::Board(_) => bail!("board payload selected for Starry QEMU"),
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            starry
                .run_qemu_cases(arch, triple, environment, cases, true)
                .await
        }
        "board" => {
            let groups = selected
                .into_iter()
                .map(|entry| match entry.payload.parsed {
                    Parsed::Board(case) if case.group.board_name == target.name => {
                        let BoardCase { group, params } = *case;
                        Ok((
                            group,
                            Some(BoardSelection {
                                batch: entry.case.batch,
                                params,
                            }),
                        ))
                    }
                    _ => bail!(
                        "invalid board payload selected for Starry `{}`",
                        target.name
                    ),
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            starry
                .run_board_groups(ArgsTestBoard::default(), environment, None, groups)
                .await
        }
        other => bail!("unsupported Starry suite environment `{other}`"),
    }
}

fn discover_qemu(
    root: &Path,
    arch: &str,
    environment: &RequestEnvironment,
) -> anyhow::Result<Vec<Entry<Payload>>> {
    let (arch, triple) = super::parse_test_target(root, &Some(arch.to_owned()), &None)?;
    let cases = super::qemu_discovery::discover_catalog_qemu_cases(root, &arch, &triple)?;
    let common = super::require_test_suite_dir(root)?.join("common");
    let mut entries = Vec::new();
    for case in &cases {
        let mut primary = case.clone();
        primary.boot = QemuBoot::Primary;
        entries.push(qemu_entry(primary, &common, environment));
        if super::mount::has_fat_root(&case.case.qemu_config_path)? {
            for physical_readonly in [false, true] {
                let mut variant = case.clone();
                let boot = QemuBoot::FatRoot { physical_readonly };
                variant.profile = boot.suffix().map(|suffix| {
                    format!("{}-{suffix}", case.profile.as_deref().unwrap_or("default"))
                });
                variant.boot = boot;
                entries.push(qemu_entry(variant, &common, environment));
            }
        }
    }
    Ok(entries)
}

fn qemu_entry(
    case: StarryQemuCase,
    common: &Path,
    environment: &RequestEnvironment,
) -> Entry<Payload> {
    let id = case.public_id.clone();
    let variant = case.profile.clone().unwrap_or_else(|| "default".into());
    let members = case
        .case
        .subcases
        .iter()
        .filter(|subcase| {
            case.case
                .grouped_subcase_filter
                .as_ref()
                .is_none_or(|filter| filter.contains(&subcase.name))
        })
        .map(|subcase| subcase.name.clone())
        .collect();
    let mut inputs = vec![case.case.case_dir.clone()];
    if common.is_dir() {
        inputs.push(common.to_path_buf());
    }
    if case.base_qemu_config_path != case.case.qemu_config_path {
        inputs.push(case.base_qemu_config_path.clone());
    }
    // The run path is the source file for policy lookup, not a runtime copy.
    Entry {
        case: Case {
            batch: format!("{id}#{variant}"),
            explicit_only: case.standalone,
            adapter_verdict: case.case.is_grouped(),
            id,
            variant,
            build: Some(case.build_config_path.clone()),
            run: Some(case.case.qemu_config_path.clone()),
            inputs,
            members,
            ..Case::default()
        },
        payload: Payload {
            environment: environment.clone(),
            parsed: Parsed::Qemu(Box::new(case)),
        },
    }
}

fn discover_board(
    root: &Path,
    board: &str,
    environment: &RequestEnvironment,
) -> anyhow::Result<Vec<Entry<Payload>>> {
    let suite_dir = super::require_test_suite_dir(root)?;
    let groups = super::collect_board_test_groups(root, &suite_dir)?;
    let mut groups: Vec<_> = groups
        .into_iter()
        .filter(|group| group.board_name == board)
        .collect();
    groups.sort_by(|left, right| left.name.cmp(&right.name));
    let common = suite_dir.join("common");
    let mut entries = Vec::new();
    let mut leaders = Vec::new();
    for group in groups {
        let path = &group.board_test_config_path;
        let (raw, params) = super::board::read_board_params(path)?;
        let mut config: BoardRunConfig =
            toml::from_str(params.stripped_toml.as_deref().unwrap_or(&raw)).with_context(|| {
                format!("failed to parse Starry board config {}", path.display())
            })?;
        let batch = if group.shared_boot {
            board_params::apply_case_params(&mut config, &params.declared_params)?;
            match leaders.iter().find(|(leader, leader_config)| {
                can_plan_shared_boot(leader, leader_config, &group, &config)
            }) {
                Some((leader, _)) => leader.name.clone(),
                None => {
                    leaders.push((group.clone(), config.clone()));
                    group.name.clone()
                }
            }
        } else {
            group.name.clone()
        };
        let mut inputs = board_inputs(root, &common, &group, &config)?;
        inputs.extend(group.policy_inputs.iter().cloned());
        let host_files = board_required_runtime_files(root, path, &config)?;
        entries.push(Entry {
            case: Case {
                id: group.name.clone(),
                variant: "default".into(),
                batch,
                build: Some(group.build_config_path.clone()),
                run: Some(group.board_test_config_path.clone()),
                inputs,
                resolved_policy: group.policy.clone(),
                host_files,
                ..Case::default()
            },
            payload: Payload {
                environment: environment.clone(),
                parsed: Parsed::Board(Box::new(BoardCase { group, params })),
            },
        });
    }
    Ok(entries)
}

fn can_plan_shared_boot(
    leader: &StarryBoardTestGroup,
    leader_config: &BoardRunConfig,
    member: &StarryBoardTestGroup,
    member_config: &BoardRunConfig,
) -> bool {
    // Planning cannot resolve Cargo variables or case-relative boot artifacts.
    // Reuse the boot contract comparison for configs that can be compared as-is.
    // The runner still verifies actual Cargo identity and resolved boot settings.
    leader.build_input.config == member.build_input.config
        && board_batch::compatible(leader_config, member_config)
        && (leader.board_test_config_path.parent() == member.board_test_config_path.parent()
            || boot_paths(member_config)
                .all(|path| Path::new(path).is_absolute() || path.starts_with("${workspace}/")))
}

fn board_inputs(
    root: &Path,
    common: &Path,
    group: &StarryBoardTestGroup,
    config: &BoardRunConfig,
) -> anyhow::Result<Vec<PathBuf>> {
    let case_dir = group
        .board_test_config_path
        .parent()
        .context("board config has no parent")?;
    let mut inputs = vec![case_dir.to_path_buf()];
    if common.is_dir() {
        inputs.push(common.to_path_buf());
    }
    if let Some(its) = &group.build_input.config.fit_its {
        inputs.push(root.join(its));
    }
    // The initramfs and HTTP boot image are runtime assets (image pull or
    // session upload), not source files required in a clean checkout.
    for raw in config.dtb_file.iter().chain(&config.dtb_overlays) {
        if let Some(relative) = raw.strip_prefix("${workspace}/") {
            inputs.push(root.join(relative));
        } else if !raw.contains("${") {
            inputs.push(case_dir.join(raw));
        }
    }
    Ok(inputs)
}

fn board_required_runtime_files(
    root: &Path,
    path: &Path,
    config: &BoardRunConfig,
) -> anyhow::Result<Vec<PathBuf>> {
    let parent = path.parent().context("board config has no parent")?;
    Ok(config
        .boot
        .initramfs
        .iter()
        .chain(&config.http_boot_image_file)
        .filter_map(|raw| {
            if let Some(relative) = raw.strip_prefix("${workspace}/") {
                Some(root.join(relative))
            } else if !raw.contains("${") {
                Some(parent.join(raw))
            } else {
                // Other substitutions are resolved by ostool at runtime.
                None
            }
        })
        .collect())
}

fn boot_paths(config: &BoardRunConfig) -> impl Iterator<Item = &str> {
    config
        .dtb_file
        .iter()
        .chain(&config.dtb_overlays)
        .chain(&config.boot.initramfs)
        .chain(&config.http_boot_image_file)
        .map(String::as_str)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn discovers_board_members_without_merging_incompatible_boots() {
        let root = tempfile::tempdir().unwrap();
        let board_dir = root.path().join("tests/system/starry/board/test-bed");
        fs::create_dir_all(&board_dir).unwrap();
        fs::write(
            board_dir.join("build-aarch64-unknown-none-softfloat.toml"),
            "target = 'aarch64-unknown-none-softfloat'",
        )
        .unwrap();
        for (id, cmdline, requirements) in [
            ("first", "root=test", "shared_boot = true"),
            ("second", "root=test", "shared_boot = true"),
            (
                "skipped",
                "root=test",
                "shared_boot = true\noptional_env = ['AXBUILD_TEST_UNSET_BOARD_REQUIREMENT_5924']",
            ),
            ("standalone", "root=other", "shared_boot = true"),
        ] {
            let dir = board_dir.join(id);
            fs::create_dir(&dir).unwrap();
            fs::write(
                dir.join("board-test-bed.toml"),
                format!(
                    r#"
board_type = 'test-bed'
cmdline = '{cmdline}'
timeout = 20
[[shell_check_steps]]
shell_cmd = 'check {id} ${{caseParam:option}}'
success_regex = ['CHECK_OK']
[params]
option = 'default'
"#
                ),
            )
            .unwrap();
            fs::write(
                dir.join("suite-policy.toml"),
                format!("[member.{id}]\\n{requirements}"),
            )
            .unwrap();
        }

        let entries = discover(
            root.path(),
            &Target {
                os: "starry".into(),
                env: "board".into(),
                name: "test-bed".into(),
            },
        )
        .unwrap();
        let [first, second, skipped, standalone] = entries.as_slice() else {
            panic!("expected two boot members, a skipped case, and an independent boot");
        };
        assert_eq!(first.case.id, "first");
        assert_eq!(second.case.id, "second");
        assert_eq!(first.case.batch, second.case.batch);
        assert_eq!(first.case.batch, skipped.case.batch);
        assert_ne!(first.case.batch, standalone.case.batch);
        assert!(
            skipped
                .case
                .resolved_policy
                .as_ref()
                .unwrap()
                .optional_env
                .contains("AXBUILD_TEST_UNSET_BOARD_REQUIREMENT_5924")
        );
        assert!(standalone.case.skip.is_none());
        assert_eq!(
            second.case.run.as_deref(),
            Some(board_dir.join("second/board-test-bed.toml").as_path())
        );
        assert!(!root.path().join("target").exists());
    }
}
