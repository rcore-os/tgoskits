use std::path::PathBuf;

use clap::ValueEnum;
use serde::Deserialize;

use crate::execution::case::{GroupedCommandSelection, HostHttpServerConfig, TestQemuSubcase};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum StarryAppKind {
    Qemu,
    Board,
    Both,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StarryAppCase {
    pub(crate) name: String,
    pub(crate) kind: StarryAppKind,
    pub(crate) case_dir: PathBuf,
    pub(crate) prebuild_path: Option<PathBuf>,
    pub(crate) requires: Vec<String>,
    /// Whether the case lives under `tests/benchmarks/starry`. Benchmark cases
    /// are nightly-only measurements: they never join `app qemu --all` and run
    /// only when selected explicitly as `benchmark/<case>`.
    pub(crate) benchmark: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StarryAppBoardCase {
    pub(crate) name: String,
    pub(crate) case_dir: PathBuf,
    pub(crate) init_path: PathBuf,
    pub(crate) init_cmd: String,
    pub(crate) build_input: crate::build::ConfigInput<crate::starry::config::StarryConfig>,
    pub(crate) board_config_path: PathBuf,
    pub(crate) target: String,
}

#[derive(Debug, PartialEq)]
pub(crate) struct StarryAppQemuCase {
    pub(crate) name: String,
    pub(crate) arch: String,
    pub(crate) target: String,
    pub(crate) build_input: Option<crate::build::ConfigInput<crate::starry::config::StarryConfig>>,
    pub(crate) qemu_config_path: Option<PathBuf>,
    pub(crate) rootfs_path: PathBuf,
    pub(crate) rootfs_cleanup_dir: Option<PathBuf>,
    pub(crate) rootfs_write_policy: crate::rootfs::qemu::RootfsWritePolicy,
    pub(crate) test_commands: Vec<String>,
    pub(crate) grouped_command_selection: GroupedCommandSelection,
    pub(crate) host_http_server: Option<HostHttpServerConfig>,
    pub(crate) subcases: Vec<TestQemuSubcase>,
}

impl Drop for StarryAppQemuCase {
    fn drop(&mut self) {
        let Some(path) = self.rootfs_cleanup_dir.take() else {
            return;
        };
        if let Err(error) = std::fs::remove_dir_all(&path)
            && path.exists()
        {
            eprintln!(
                "warning: failed to remove Starry app rootfs run directory {}: {error}",
                path.display()
            );
        }
    }
}

pub(crate) const DEFAULT_ROOTFS_MIN_FREE_MIB: u64 = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RootfsPreparation {
    Default(DefaultRootfsPreparation),
    AppOwned(AppOwnedRootfsPreparation),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DefaultRootfsPreparation {
    pub(crate) min_free_mib: u64,
}

impl Default for RootfsPreparation {
    fn default() -> Self {
        Self::Default(DefaultRootfsPreparation::default())
    }
}

impl Default for DefaultRootfsPreparation {
    fn default() -> Self {
        Self {
            min_free_mib: DEFAULT_ROOTFS_MIN_FREE_MIB,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AppOwnedRootfsPreparation {
    pub(crate) builder_path: PathBuf,
    pub(crate) target_arch: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
pub(crate) struct RootfsPreparationConfig {
    #[serde(default)]
    pub(crate) mode: RootfsPreparationMode,
    pub(crate) builder: Option<PathBuf>,
    pub(crate) target_arch: Option<String>,
    /// Free space to leave after overlay injection for guest-side runtime
    /// writes (package installs, logs, temporary files).
    #[serde(default)]
    pub(crate) min_free_mib: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum RootfsPreparationMode {
    #[default]
    Default,
    AppOwned,
}
