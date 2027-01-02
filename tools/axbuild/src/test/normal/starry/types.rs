#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StarryQemuCaseOutcome {
    Passed,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StarryQemuCaseReport {
    pub(crate) name: String,
    pub(crate) outcome: StarryQemuCaseOutcome,
    pub(crate) duration: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StarryQemuRunReport {
    pub(crate) cases: Vec<StarryQemuCaseReport>,
    pub(crate) total_duration: Duration,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StarryBoardTestGroup {
    pub(crate) name: String,
    pub(crate) board_name: String,
    pub(crate) arch: String,
    pub(crate) target: String,
    pub(crate) build_config_path: PathBuf,
    pub(crate) build_input: crate::build::ConfigInput<crate::starry::config::StarryConfig>,
    pub(crate) board_test_config_path: PathBuf,
    pub(crate) policy: Option<crate::test::suite::policy::Policy>,
    pub(crate) policy_inputs: Vec<PathBuf>,
    pub(crate) shared_boot: bool,
}

impl board_test::BoardTestGroupInfo for StarryBoardTestGroup {
    fn name(&self) -> &str {
        &self.name
    }

    fn board_name(&self) -> &str {
        &self.board_name
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StarryQemuCaseRequirements {
    pub(crate) smp: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum QemuBoot {
    Legacy,
    Primary,
    FatRoot { physical_readonly: bool },
}

impl QemuBoot {
    pub(super) fn suffix(self) -> Option<&'static str> {
        match self {
            Self::FatRoot {
                physical_readonly: false,
            } => Some("fat-root"),
            Self::FatRoot {
                physical_readonly: true,
            } => Some("fat-root-physical-readonly"),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StarryQemuCase {
    pub(crate) case: TestQemuCase,
    pub(crate) build_group: String,
    pub(crate) build_config_path: PathBuf,
    pub(crate) build_input: crate::build::ConfigInput<crate::starry::config::StarryConfig>,
    pub(crate) standalone: bool,
    pub(super) public_id: String,
    pub(super) profile: Option<String>,
    pub(super) base_qemu_config_path: PathBuf,
    pub(super) boot: QemuBoot,
    pub(crate) external_kernel: Option<String>,
}

impl StarryQemuCase {
    pub(super) fn report_name(&self) -> std::borrow::Cow<'_, str> {
        match self.boot.suffix() {
            Some(suffix) => format!("{}-{suffix}", self.case.name).into(),
            None => self.case.name.as_str().into(),
        }
    }
}

impl qemu_test::BuildConfigRef for StarryQemuCase {
    fn build_group(&self) -> &str {
        &self.build_group
    }

    fn build_config_path(&self) -> &Path {
        &self.build_config_path
    }
}

#[derive(Debug, Clone)]
pub(crate) struct PreparedStarryQemuCase {
    pub(super) boot: QemuBoot,
    pub(crate) case: TestQemuCase,
    pub(crate) qemu: QemuConfig,
    pub(crate) build_group: String,
    pub(crate) build_config_path: PathBuf,
    pub(crate) build_input: crate::build::ConfigInput<crate::starry::config::StarryConfig>,
    pub(crate) rootfs_path: PathBuf,
    pub(crate) requirements: StarryQemuCaseRequirements,
    pub(crate) diskless_host_initramfs: bool,
    pub(crate) external_kernel: Option<String>,
}

impl qemu_test::BuildConfigRef for PreparedStarryQemuCase {
    fn build_group(&self) -> &str {
        &self.build_group
    }

    fn build_config_path(&self) -> &Path {
        &self.build_config_path
    }
}
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use ostool::run::qemu::QemuConfig;

use crate::execution::{board as board_test, case::TestQemuCase, qemu as qemu_test};
