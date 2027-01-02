//! Read-only inventory and execution bridge for the workspace test suite.
mod qemu;

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::ensure;
use ostool::run::qemu::QemuConfig;

use super::{
    board, c_suite, declared,
    types::{ArceosBoardTestGroup, ArceosQemuCase},
};
use crate::{
    arceos::ArceOS,
    context::{AppContext, RequestEnvironment},
    test::suite::{Case, Entry, Target},
};

pub(crate) struct Payload {
    selection: Selection,
    environment: Arc<RequestEnvironment>,
}

struct Selection {
    launch: Arc<Launch>,
    member: String,
}

enum Launch {
    Qemu {
        group: String,
        case: Box<ArceosQemuCase>,
        profile: Option<fn(&mut QemuConfig, Option<&str>)>,
        affinity: Vec<usize>,
    },
    C {
        root: PathBuf,
        suite: Arc<c_suite::catalog::Catalog>,
    },
    Declared {
        manifest: PathBuf,
        group: String,
        id: String,
        suite: Arc<declared::catalog::Catalog>,
    },
    Board(Box<ArceosBoardTestGroup>),
}

pub(crate) fn discover(root: &Path, target: &Target) -> anyhow::Result<Vec<Entry<Payload>>> {
    validate_target(target)?;
    let environment = Arc::new(RequestEnvironment::capture()?);
    let root = root.canonicalize()?;
    let entries = if target.env == "qemu" {
        qemu::discover(&root, &target.name)?
    } else {
        discover_board(&root, &target.name)?
    };
    let mut identities = BTreeSet::new();
    for entry in &entries {
        ensure!(
            identities.insert((&entry.case.id, &entry.case.variant)),
            "duplicate ArceOS case `{}` variant `{}`",
            entry.case.id,
            entry.case.variant,
        );
    }
    Ok(entries
        .into_iter()
        .map(|entry| Entry {
            case: entry.case,
            payload: Payload {
                selection: entry.payload,
                environment: Arc::clone(&environment),
            },
        })
        .collect())
}

pub(crate) async fn run(
    root: &Path,
    target: &Target,
    selected: Vec<Entry<Payload>>,
) -> anyhow::Result<()> {
    validate_target(target)?;
    let mut batches = selected
        .into_iter()
        .filter(|entry| entry.case.skip.is_none())
        .peekable();
    if batches.peek().is_none() {
        return Ok(());
    }

    let mut arceos = ArceOS {
        app: AppContext::from_workspace_root(root, None)?,
    };
    let mut failures = Vec::new();
    while let Some(first) = batches.next() {
        let batch = first.case.batch;
        let mut members = vec![first.payload.selection.member];
        while batches
            .peek()
            .is_some_and(|entry| entry.case.batch == batch)
        {
            let next = batches.next().expect("peeked entry");
            ensure!(
                Arc::ptr_eq(
                    &first.payload.selection.launch,
                    &next.payload.selection.launch
                ),
                "ambiguous ArceOS boot batch `{batch}`"
            );
            members.push(next.payload.selection.member);
        }
        println!("running ArceOS {} batch {batch}", target.env);
        match run_batch(
            &mut arceos,
            target,
            &first.payload.selection.launch,
            members,
            &first.payload.environment,
        )
        .await
        {
            Ok(()) => println!("ok: {batch}"),
            Err(error) => {
                eprintln!("failed: {batch}: {error:#}");
                failures.push(batch);
            }
        }
    }
    ensure!(
        failures.is_empty(),
        "ArceOS test batches failed: {}",
        failures.join(", ")
    );
    Ok(())
}

async fn run_batch(
    arceos: &mut ArceOS,
    target: &Target,
    launch: &Launch,
    members: Vec<String>,
    environment: &RequestEnvironment,
) -> anyhow::Result<()> {
    if let Launch::Board(group) = launch {
        let mut group = group.as_ref().clone();
        if let Some(declaration) = &mut group.declaration {
            declaration.selected.retain(|id| members.contains(id));
            ensure!(
                !declaration.selected.is_empty(),
                "empty board member selection"
            );
        }
        return arceos
            .run_board_groups(
                vec![group],
                environment,
                ostool::board::RunBoardOptions {
                    board_type: None,
                    server: None,
                    port: None,
                },
            )
            .await;
    }
    qemu::run_batch(arceos, &target.name, launch, members, environment).await
}

fn discover_board(root: &Path, name: &str) -> anyhow::Result<Vec<Entry<Selection>>> {
    let groups = board::discover_board_test_groups(root, &[], Some(name))?;
    let mut entries = Vec::new();
    for group in groups {
        let mut case = Case {
            batch: group.name.clone(),
            build: Some(group.build_config_path.clone()),
            run: Some(group.board_test_config_path.clone()),
            inputs: group
                .board_test_config_path
                .parent()
                .map(Path::to_path_buf)
                .into_iter()
                .collect(),
            ..Case::default()
        };
        if let Some(declaration) = &group.declaration {
            case.inputs.extend([
                declaration.suite.clone(),
                super::assets::arceos_test_root(root).join("common"),
            ]);
            case.members = declaration.members.clone();
        }
        let launch = Arc::new(Launch::Board(Box::new(group)));
        if case.members.is_empty() {
            case.id = case.batch.clone();
            entries.push(entry(case, String::new(), &launch));
        } else {
            let batch = case.batch.clone();
            entries.extend(member_entries(case, &launch, |id| format!("{batch}/{id}")));
        }
    }
    Ok(entries)
}

fn validate_target(target: &Target) -> anyhow::Result<()> {
    ensure!(target.os == "arceos", "expected an ArceOS test target");
    ensure!(
        matches!(target.env.as_str(), "qemu" | "board"),
        "unsupported ArceOS test environment `{}`",
        target.env
    );
    Ok(())
}

/// Each row is independently selectable; adjacent rows share one startup.
fn member_entries(
    case: Case,
    launch: &Arc<Launch>,
    public_id: impl Fn(&str) -> String,
) -> impl Iterator<Item = Entry<Selection>> {
    let members = case.members.clone();
    let launch = Arc::clone(launch);
    members.into_iter().map(move |member| {
        let mut case = case.clone();
        case.id = public_id(&member);
        case.members = vec![member.clone()];
        entry(case, member, &launch)
    })
}

fn entry(mut case: Case, member: String, launch: &Arc<Launch>) -> Entry<Selection> {
    if case.variant.is_empty() {
        case.variant = "default".into();
    }
    case.inputs.retain(|input| input.exists());
    Entry {
        case,
        payload: Selection {
            launch: Arc::clone(launch),
            member,
        },
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use super::*;

    #[test]
    fn independent_qemu_and_board_cases_keep_original_runtime_paths() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let suite = root.join("tests/system/arceos");
        let qemu = suite.join("qemu/probe");
        let board = suite.join("board/example");
        let build = "build-aarch64-unknown-none-softfloat.toml";
        let runtime = qemu.join("qemu-aarch64.toml");
        let board_runtime = board.join("boot/board-example.toml");
        fs::create_dir_all(&qemu).unwrap();
        fs::create_dir_all(board_runtime.parent().unwrap()).unwrap();
        let config = r#"
package = "probe"
target = "aarch64-unknown-none-softfloat"
features = []
log = "Info"
"#;
        fs::write(qemu.join(build), config).unwrap();
        fs::write(board.join(build), config).unwrap();
        fs::write(&runtime, "timeout = 5").unwrap();
        fs::write(&board_runtime, "board_type = \"Example\"").unwrap();

        for (env, target, id, run) in [
            ("qemu", "aarch64", "probe", runtime),
            ("board", "example", "boot", board_runtime),
        ] {
            let entries = discover(&root, &arceos_target(env, target)).unwrap();
            let [entry] = entries.as_slice() else {
                panic!(
                    "expected one independent {env} entry, found {}",
                    entries.len()
                );
            };
            assert_eq!(entry.case.id, id);
            assert_eq!(entry.case.run.as_ref(), Some(&run));
            assert!(entry.case.build.as_ref().unwrap().is_absolute());
        }
        // No workspace Cargo manifest or target directory is required for either listing.
        assert!(!root.join("target").exists());
    }

    #[test]
    fn ipi_rerun_and_normal_batch_keep_distinct_launch_profiles() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let entries = discover(&root, &arceos_target("qemu", "riscv64")).unwrap();
        let ipi: Vec<_> = entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.case.id == "rust/task-ipi")
            .collect();
        let [(base_index, base), (rerun_index, rerun)] = ipi.as_slice() else {
            panic!("expected normal and affinity IPI entries");
        };
        assert_eq!(base.case.batch, "rust/general");
        assert_eq!(base.case.variant, "default");
        assert_ne!(rerun.case.batch, base.case.batch);
        assert_ne!(rerun.case.run, base.case.run);
        assert!(
            entries[..*base_index]
                .iter()
                .any(|entry| entry.case.id.starts_with("boot/"))
        );
        assert!(
            entries[*base_index..*rerun_index]
                .iter()
                .any(|entry| entry.case.id.starts_with("c/"))
        );
        assert!(
            entries[*rerun_index..]
                .iter()
                .any(|entry| entry.case.id.starts_with("cpu/"))
        );
        let Launch::Qemu { affinity, .. } = rerun.payload.selection.launch.as_ref() else {
            panic!("expected QEMU affinity rerun");
        };
        assert_eq!(affinity, &[0]);
        assert!(Arc::ptr_eq(
            &base.payload.environment,
            &rerun.payload.environment
        ));
    }

    fn arceos_target(env: &str, name: &str) -> Target {
        Target {
            os: "arceos".into(),
            env: env.into(),
            name: name.into(),
        }
    }
}
