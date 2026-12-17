use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, bail};
use ostool::{build::config::Cargo, run::qemu::QemuConfig};
use serde::Deserialize;

use crate::{
    context::validate_supported_target,
    execution::case::{
        GroupedCommandSelection, HostHttpServerConfig, TestQemuCase, TestQemuSubcase,
        TestQemuSubcaseKind,
    },
};

const TIMEOUT_SCALE_ENV: &str = "AXBUILD_TEST_TIMEOUT_SCALE";

mod boot;
pub(crate) mod checks;
mod config;
pub(crate) mod control;
mod discovery;
mod external_kernel;
mod grouping;
mod host_initramfs;
mod summary;
mod target;
mod tree;
mod types;

pub(crate) use boot::{
    HostCpuAffinityGuard, apply_smp_qemu_arg, apply_timeout_scale, qemu_timeout_summary,
    scaled_timeout_secs, smp_from_qemu_arg,
};
pub(crate) use config::{
    load_qemu_case_fields_with_write_policy, load_qemu_case_host_http_server,
    load_test_qemu_case_fields, validate_grouped_qemu_commands,
    validate_test_qemu_rootfs_write_policy,
};
pub(crate) use discovery::{
    case_name_from_wrapper, discover_all_qemu_cases, discover_all_qemu_cases_with_archs,
    discover_qemu_cases, discover_qemu_cases_allow_empty, nearest_build_wrapper, qemu_config_name,
    validate_selected_case_name,
};
pub(crate) use external_kernel::{external_kernel_spec, run_external_kernel_job};
#[cfg(test)]
pub(crate) use grouping::group_cases_by_build_config;
pub(crate) use grouping::{prepare_case_build_groups, preserve_build_artifact};
pub(crate) use host_initramfs::{
    host_initramfs_without_rootfs_drive, prepare_host_initramfs, prepare_host_initramfs_payload,
    prepare_initramfs_with_symbols, prepare_qemu_initramfs_with_symbols,
    prepare_target_initramfs_with_symbols,
};
pub(crate) use summary::QemuTestSummary;
pub(crate) use target::parse_test_target;
pub(crate) use tree::{render_case_tree, render_labeled_case_forest, render_qemu_case_forest};
pub(crate) use types::{
    BuildConfigRef, DiscoveredQemuCase, ListQemuCasesError, ListQemuCasesErrorKind,
    ListQemuCasesResult, ListedQemuCase, QemuCaseBuildGroup, QemuCaseExtraConfig, QemuCaseGroup,
    TestBuildWrapper,
};

#[cfg(test)]
mod tests;
