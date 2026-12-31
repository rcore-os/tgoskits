use std::{
    collections::BTreeSet,
    fs,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, bail, ensure};
use ostool::board::config::BoardRunConfig;

use super::StarryAppBoardCase;
use crate::starry::test::{
    BoardSessionAssetRequest, PreparedBoardSessionAssets, prepare_board_session_assets,
};

#[derive(Debug)]
pub(crate) struct AppBoardSessionUploads {
    pub(crate) root: PathBuf,
    pub(crate) relative_paths: Vec<PathBuf>,
}

#[derive(Debug)]
pub(crate) struct GeneratedBoardUpload {
    pub(crate) relative_path: PathBuf,
    pub(crate) contents: Vec<u8>,
}

pub(crate) fn app_board_session_uploads(
    board_config_path: &Path,
    board_config: &BoardRunConfig,
    assets: Option<&PreparedBoardSessionAssets>,
) -> anyhow::Result<AppBoardSessionUploads> {
    match assets {
        Some(assets) => Ok(AppBoardSessionUploads {
            root: assets.root.clone(),
            relative_paths: assets.relative_paths.clone(),
        }),
        None => {
            let root = board_config_path.parent().with_context(|| {
                format!(
                    "board configuration path `{}` has no parent directory",
                    board_config_path.display()
                )
            })?;
            Ok(AppBoardSessionUploads {
                root: root.to_path_buf(),
                relative_paths: board_config.session_files.clone(),
            })
        }
    }
}

pub(crate) fn normalize_session_relative_path(path: &Path) -> anyhow::Result<String> {
    ensure!(
        !path.as_os_str().is_empty() && !path.is_absolute(),
        "session file path `{}` must be a non-empty relative path",
        path.display()
    );
    let mut segments = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(segment) => {
                let segment = segment.to_str().with_context(|| {
                    format!("session file path `{}` is not valid UTF-8", path.display())
                })?;
                ensure!(
                    !segment.trim().is_empty(),
                    "session file path `{}` contains an empty segment",
                    path.display()
                );
                segments.push(segment);
            }
            _ => bail!(
                "session file path `{}` must contain only normal path components",
                path.display()
            ),
        }
    }
    ensure!(
        !segments.is_empty(),
        "session file path `{}` must not be empty",
        path.display()
    );
    Ok(segments.join("/"))
}

pub(crate) fn stage_board_session_uploads(
    uploads: &AppBoardSessionUploads,
    generated: &[GeneratedBoardUpload],
) -> anyhow::Result<(tempfile::TempDir, PreparedBoardSessionAssets)> {
    let directory = tempfile::Builder::new()
        .prefix("tg-bench-upload-")
        .tempdir()
        .context("failed to create a temporary board upload staging directory")?;
    let canonical_root = uploads.root.canonicalize().with_context(|| {
        format!(
            "failed to resolve board session upload root `{}`",
            uploads.root.display()
        )
    })?;
    let mut seen = BTreeSet::new();
    let mut relative_paths = Vec::new();

    for relative_path in &uploads.relative_paths {
        let normalized = normalize_session_relative_path(relative_path)?;
        ensure!(
            seen.insert(normalized.clone()),
            "duplicate board session file path `{normalized}`"
        );
        let source = uploads.root.join(relative_path);
        let canonical_source = source.canonicalize().with_context(|| {
            format!(
                "failed to resolve board session file `{}`",
                source.display()
            )
        })?;
        ensure!(
            canonical_source.starts_with(&canonical_root),
            "board session file `{}` escapes upload root `{}`",
            relative_path.display(),
            uploads.root.display()
        );
        ensure!(
            canonical_source.is_file(),
            "board session file `{}` is not a regular file",
            relative_path.display()
        );

        let destination = directory.path().join(&normalized);
        ensure!(
            !destination.exists(),
            "board session file `{normalized}` conflicts with another staged upload"
        );
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
        if fs::hard_link(&canonical_source, &destination).is_err() {
            fs::copy(&canonical_source, &destination).with_context(|| {
                format!(
                    "failed to stage board session file `{}` at `{}`",
                    canonical_source.display(),
                    destination.display()
                )
            })?;
        }
        relative_paths.push(PathBuf::from(normalized));
    }

    for upload in generated {
        let normalized = normalize_session_relative_path(&upload.relative_path)?;
        ensure!(
            seen.insert(normalized.clone()),
            "generated board session file `{normalized}` collides with an existing upload"
        );
        let destination = directory.path().join(&normalized);
        ensure!(
            !destination.exists(),
            "generated board session file `{normalized}` conflicts with an existing upload"
        );
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
        fs::write(&destination, &upload.contents).with_context(|| {
            format!(
                "failed to write generated board session file `{}`",
                destination.display()
            )
        })?;
        relative_paths.push(PathBuf::from(normalized));
    }

    relative_paths.sort();
    let root = directory.path().to_path_buf();
    Ok((
        directory,
        PreparedBoardSessionAssets {
            root,
            relative_paths,
        },
    ))
}

pub(crate) async fn prepare_app_board_session_assets(
    workspace_root: &Path,
    target_dir: &Path,
    arch: &str,
    target: &str,
    case: &StarryAppBoardCase,
    declared_session_files: &[PathBuf],
) -> anyhow::Result<Option<PreparedBoardSessionAssets>> {
    let case_name = format!("app/{}", case.name);
    prepare_board_session_assets(BoardSessionAssetRequest {
        workspace_root,
        target_dir,
        arch,
        target,
        case_name: &case_name,
        case_dir: &case.case_dir,
        board_config_path: &case.board_config_path,
        declared_session_files,
    })
    .await
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use super::*;

    #[tokio::test]
    async fn board_apps_reject_ambiguous_assets_before_preparing_a_rootfs() {
        let root = tempfile::tempdir().unwrap();
        let case_dir = root.path().join("case");
        fs::create_dir_all(case_dir.join("c")).unwrap();
        fs::create_dir_all(case_dir.join("sh")).unwrap();
        fs::write(case_dir.join("c/CMakeLists.txt"), "project(probe C)").unwrap();
        let case = StarryAppBoardCase {
            name: "probe".into(),
            init_path: case_dir.join("init.sh"),
            init_cmd: "echo probe".into(),
            build_input: crate::build::load_config_input(root.path(), None, None).unwrap(),
            board_config_path: case_dir.join("board.toml"),
            target: "aarch64-unknown-none-softfloat".into(),
            case_dir,
        };
        let result = prepare_app_board_session_assets(
            root.path(),
            &root.path().join("target"),
            "aarch64",
            &case.target,
            &case,
            &[],
        )
        .await;
        let error = result.expect_err("a board app must not silently ignore its C assets");
        assert!(error.to_string().contains("multiple asset pipelines"));
    }

    #[test]
    fn session_uploads_reuse_prepared_assets_and_keep_explicit_files() {
        let root = tempfile::tempdir().unwrap();
        let config_path = root.path().join("board.toml");
        let declared = vec![PathBuf::from("fixtures/input.bin")];
        let config = BoardRunConfig {
            session_files: declared.clone(),
            ..Default::default()
        };

        let explicit = app_board_session_uploads(&config_path, &config, None).unwrap();
        assert_eq!(explicit.root, root.path());
        assert_eq!(explicit.relative_paths, declared);

        let prepared_root = root.path().join("prepared");
        let prepared_paths = vec![PathBuf::from("usr/bin/helper")];
        let assets = PreparedBoardSessionAssets {
            root: prepared_root.clone(),
            relative_paths: prepared_paths.clone(),
        };
        let reused = app_board_session_uploads(&config_path, &config, Some(&assets)).unwrap();
        assert_eq!(reused.root, prepared_root);
        assert_eq!(reused.relative_paths, prepared_paths);
    }

    #[test]
    fn staged_uploads_preserve_assets_and_add_generated_files() {
        let source = tempfile::tempdir().unwrap();
        fs::create_dir_all(source.path().join("usr/bin")).unwrap();
        fs::write(source.path().join("usr/bin/payload"), b"payload").unwrap();
        let uploads = AppBoardSessionUploads {
            root: source.path().to_path_buf(),
            relative_paths: vec![PathBuf::from("usr/bin/payload")],
        };
        let generated = vec![GeneratedBoardUpload {
            relative_path: PathBuf::from("tg-bench/runner.sh"),
            contents: b"#!/bin/sh\n".to_vec(),
        }];

        let (staging, assets) = stage_board_session_uploads(&uploads, &generated).unwrap();

        assert_eq!(assets.root.as_path(), staging.path());
        assert_eq!(
            assets.relative_paths,
            [
                PathBuf::from("tg-bench/runner.sh"),
                PathBuf::from("usr/bin/payload")
            ]
        );
        assert_eq!(
            fs::read(assets.root.join("usr/bin/payload")).unwrap(),
            b"payload"
        );
        assert_eq!(
            fs::read(assets.root.join("tg-bench/runner.sh")).unwrap(),
            b"#!/bin/sh\n"
        );

        let collision = stage_board_session_uploads(
            &uploads,
            &[GeneratedBoardUpload {
                relative_path: PathBuf::from("usr/bin/payload"),
                contents: b"replacement".to_vec(),
            }],
        )
        .unwrap_err();
        assert!(collision.to_string().contains("collides"));
    }
}
