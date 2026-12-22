use std::{
    collections::BTreeSet,
    fs,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

use anyhow::Context;
use sha2::{Digest, Sha256};
use walkdir::{DirEntry, WalkDir};

use super::types::{
    CaseAssetConfig, CasePipeline, GROUPED_RUNNER_SCRIPT_FORMAT_VERSION, GroupedCaseExecution,
    GroupedCaseRunnerConfig, PYTHON_PIPELINE_CACHE_VERSION, RUST_PIPELINE_CACHE_VERSION,
    TestQemuCase,
};

const CMAKE_TOOLCHAIN_TEMPLATE: &[u8] = include_bytes!("../cmake-toolchain.cmake.in");

pub(super) fn case_asset_cache_key(
    arch: &str,
    target: &str,
    pipeline: CasePipeline,
    case: &TestQemuCase,
    shared_rootfs: &Path,
    config: &CaseAssetConfig,
) -> anyhow::Result<String> {
    case_asset_cache_key_with_lookup(
        arch,
        target,
        pipeline,
        case,
        shared_rootfs,
        config,
        crate::support::process::find_optional_host_binary,
    )
}

fn case_asset_cache_key_with_lookup(
    arch: &str,
    target: &str,
    pipeline: CasePipeline,
    case: &TestQemuCase,
    shared_rootfs: &Path,
    config: &CaseAssetConfig,
    find: impl FnMut(&str) -> Option<PathBuf>,
) -> anyhow::Result<String> {
    let mut hasher = Sha256::new();
    hash_token(&mut hasher, "v3");
    hash_token(&mut hasher, arch);
    hash_token(&mut hasher, target);
    hash_token(&mut hasher, case.display_name.as_str());
    hash_token(&mut hasher, pipeline.as_str());
    if matches!(
        pipeline,
        CasePipeline::C | CasePipeline::Grouped | CasePipeline::Rust
    ) {
        let spec = crate::context::cross_compile_spec_for_arch_checked(arch)?;
        let qemu = crate::execution::build::find_cross_tool_qemu(spec, find);
        // Cached images contain linked binaries. Never reuse them across
        // providers, even when the source tree and shared rootfs are unchanged.
        hash_token(
            &mut hasher,
            if qemu.is_some() {
                "binutils-emulated-v1"
            } else {
                "binutils-native-v1"
            },
        );
        if matches!(pipeline, CasePipeline::C | CasePipeline::Grouped) {
            for flag in spec.clang_target_flags {
                hash_token(&mut hasher, flag);
            }
        }
    }
    for var in &config.cache_env_vars {
        hash_token(&mut hasher, var);
        hash_token(&mut hasher, std::env::var(var).unwrap_or_default().as_str());
    }
    // C and grouped-C pipelines use the CMake toolchain template. Keep it out
    // of unrelated pipeline keys while invalidating every compiled C image.
    if matches!(pipeline, CasePipeline::C | CasePipeline::Grouped) {
        // The xtask binary can be built in one checkout and run from another
        // (the CI artifact workflow does exactly that).  Hash the template
        // embedded at build time instead of reopening the build checkout's
        // absolute path at runtime.
        hash_bytes(&mut hasher, CMAKE_TOOLCHAIN_TEMPLATE);
    }
    if pipeline == CasePipeline::Python {
        hash_token(&mut hasher, PYTHON_PIPELINE_CACHE_VERSION);
    }
    if pipeline == CasePipeline::Rust {
        hash_token(&mut hasher, RUST_PIPELINE_CACHE_VERSION);
    }
    if pipeline == CasePipeline::Grouped {
        hash_grouped_execution(&mut hasher, &config.grouped_execution);
        hash_grouped_subcase_filter(&mut hasher, case.grouped_subcase_filter.as_ref());
        if let Some(ltp_case_id) = case.ltp_case_id.as_deref() {
            hash_token(&mut hasher, "ltp-case-select-v1");
            hash_token(&mut hasher, ltp_case_id);
        }
    }

    hash_rootfs_fingerprint(&mut hasher, shared_rootfs)?;
    hash_tree(&mut hasher, &case.case_dir)?;
    if !case.qemu_config_path.starts_with(&case.case_dir) && case.qemu_config_path.is_file() {
        hash_file(&mut hasher, &case.qemu_config_path)?;
    }

    Ok(format!("{:x}", hasher.finalize()))
}

/// Walks a tree without following nested links and returns entries in a
/// deterministic full-path order. Callers choose whether a symlink root path
/// itself is followed and retain their own file, path and permission policies.
fn sorted_tree_entries(root: &Path, follow_root_links: bool) -> anyhow::Result<Vec<DirEntry>> {
    let mut entries = WalkDir::new(root)
        .follow_links(false)
        .follow_root_links(follow_root_links)
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("failed to walk {}", root.display()))?;
    entries.sort_by_key(|entry| entry.path().to_path_buf());
    Ok(entries)
}

/// Hash exactly the staged inputs, not the unique run path or modification times.
pub(super) fn with_host_assets(base_key: &str, root: &Path) -> anyhow::Result<String> {
    let mut hasher = Sha256::new();
    hash_token(&mut hasher, "host-assets-v1");
    hash_token(&mut hasher, base_key);
    let mut populated = false;
    for entry in sorted_tree_entries(root, false)? {
        let path = entry.path();
        let relative = path.strip_prefix(root)?.as_os_str().as_encoded_bytes();
        hasher.update(relative.len().to_le_bytes());
        hasher.update(relative);
        if entry.file_type().is_dir() {
            hash_token(&mut hasher, "dir");
            continue;
        }
        anyhow::ensure!(
            entry.depth() > 0 && entry.file_type().is_file(),
            "expected a regular host asset inside {}: {}",
            root.display(),
            path.display()
        );
        hash_token(&mut hasher, "file");
        let metadata = entry.metadata()?;
        #[cfg(unix)]
        {
            use walkdir::os::unix::PermissionsExt;
            hasher.update((metadata.permissions().mode() & 0o777).to_le_bytes());
        }
        hasher.update(metadata.len().to_le_bytes());
        hash_file(&mut hasher, path)?;
        populated = true;
    }
    anyhow::ensure!(populated, "no host assets prepared in {}", root.display());
    Ok(format!("{:x}", hasher.finalize()))
}

fn hash_grouped_execution(hasher: &mut Sha256, execution: &GroupedCaseExecution) {
    match execution {
        GroupedCaseExecution::GuestInit(config) => {
            hash_token(hasher, "guest-init");
            hash_grouped_runner_config(hasher, config);
        }
        GroupedCaseExecution::External => hash_token(hasher, "external"),
    }
}

fn hash_grouped_runner_config(hasher: &mut Sha256, config: &GroupedCaseRunnerConfig) {
    hash_token(hasher, GROUPED_RUNNER_SCRIPT_FORMAT_VERSION);
    hash_token(hasher, &config.runner_name);
    hash_token(hasher, &config.runner_path);
    hash_token(hasher, &config.begin_marker);
    hash_token(hasher, &config.passed_marker);
    hash_token(hasher, &config.failed_marker);
    hash_token(hasher, &config.all_passed_marker);
    hash_token(hasher, &config.all_failed_marker);
    hash_token(hasher, &config.success_regex);
    hash_token(hasher, &config.fail_regex);
}

fn hash_grouped_subcase_filter(hasher: &mut Sha256, filter: Option<&BTreeSet<String>>) {
    let Some(filter) = filter.filter(|filter| !filter.is_empty()) else {
        hash_token(hasher, "no_grouped_subcase_filter");
        return;
    };

    hash_token(hasher, "grouped_subcase_filter");
    for name in filter {
        hash_token(hasher, name);
    }
}

fn hash_tree(hasher: &mut Sha256, root: &Path) -> anyhow::Result<()> {
    for entry in sorted_tree_entries(root, true)? {
        let path = entry.path();
        if path == root || !entry.file_type().is_file() {
            continue;
        }
        let rel = path.strip_prefix(root).unwrap_or(path);
        hash_token(hasher, rel.to_string_lossy().as_ref());
        hash_file(hasher, path)?;
    }
    Ok(())
}

fn hash_rootfs_fingerprint(hasher: &mut Sha256, path: &Path) -> anyhow::Result<()> {
    let metadata =
        fs::metadata(path).with_context(|| format!("failed to stat {}", path.display()))?;
    let len = metadata.len();
    hash_token(hasher, &len.to_string());

    let mut file =
        fs::File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    hash_file_window(hasher, &mut file, 0, len)?;
    if len > 0 {
        hash_file_window(hasher, &mut file, len / 2, len)?;
        hash_file_window(hasher, &mut file, len.saturating_sub(1024 * 1024), len)?;
    }
    Ok(())
}

fn hash_file_window(
    hasher: &mut Sha256,
    file: &mut fs::File,
    offset: u64,
    file_len: u64,
) -> anyhow::Result<()> {
    let read_len = (file_len.saturating_sub(offset)).min(1024 * 1024);
    hash_token(hasher, &format!("{offset}:{read_len}"));
    file.seek(SeekFrom::Start(offset))
        .with_context(|| format!("failed to seek rootfs fingerprint window at offset {offset}"))?;

    let mut remaining = read_len;
    let mut buf = [0_u8; 8192];
    while remaining > 0 {
        let limit = remaining.min(buf.len() as u64) as usize;
        let read = file
            .read(&mut buf[..limit])
            .context("failed to read rootfs fingerprint window")?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
        remaining -= read as u64;
    }
    Ok(())
}

fn hash_file(hasher: &mut Sha256, path: &Path) -> anyhow::Result<()> {
    let mut file =
        fs::File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let mut buf = [0_u8; 8192];
    loop {
        let read = file
            .read(&mut buf)
            .with_context(|| format!("failed to read {}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(())
}

fn hash_bytes(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update(bytes);
}

fn hash_token(hasher: &mut Sha256, value: &str) {
    hasher.update(value.len().to_le_bytes());
    hasher.update(value.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::{
        super::{
            cache::is_valid_rootfs_cache_image,
            tests::{fake_case, fake_config},
        },
        *,
    };

    #[test]
    fn asset_cache_isolates_cross_tool_providers() {
        let root = tempfile::tempdir().unwrap();
        let shared = root.path().join("shared.img");
        fs::write(&shared, b"rootfs").unwrap();
        let case = fake_case(root.path(), "compiled");
        let config = fake_config();
        for pipeline in [CasePipeline::C, CasePipeline::Grouped, CasePipeline::Rust] {
            let key = |emulated| {
                case_asset_cache_key_with_lookup(
                    "aarch64",
                    "aarch64-unknown-none-softfloat",
                    pipeline,
                    &case,
                    &shared,
                    &config,
                    |name| {
                        (emulated && name == "qemu-aarch64-static").then(|| root.path().join(name))
                    },
                )
                .unwrap()
            };
            // Switching either way must miss the previous provider's image;
            // an unchanged provider must retain its cache hit.
            for emulated in [false, true] {
                let image = root.path().join(format!("{}.img", key(emulated)));
                fs::File::create(&image)
                    .unwrap()
                    .set_len(1024 * 1024)
                    .unwrap();
                assert!(is_valid_rootfs_cache_image(
                    &root.path().join(format!("{}.img", key(emulated)))
                ));
                assert!(!is_valid_rootfs_cache_image(
                    &root.path().join(format!("{}.img", key(!emulated)))
                ));
                fs::remove_file(image).unwrap();
            }
        }
    }
}
