//! Shared C/Python QEMU test case build orchestration.
//!
//! Main responsibilities:
//! - Prepare guest prebuild and host cross-build environments for C cases
//! - Generate toolchain and wrapper scripts used during case builds
//! - Run prebuild scripts and CMake configure/build/install steps
//! - Populate case overlays that will later be injected into the rootfs image

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use anyhow::{Context, ensure};

use super::{
    case as case_assets,
    case::{
        CaseAssetConfig, GroupedCommandSelection, TestQemuCase, TestQemuSubcase,
        TestQemuSubcaseKind,
    },
    timing,
};
use crate::{
    context::CrossCompileSpec,
    support::process::{ProcessExt, find_host_binary_candidates, find_optional_host_binary},
};

const CASE_C_DIR_NAME: &str = "c";
const CASE_PREBUILD_SCRIPT_NAME: &str = "prebuild.sh";
const CASE_CMAKE_FILE_NAME: &str = "CMakeLists.txt";
const CROSS_BINUTILS: &[&str] = &[
    "ld", "as", "ar", "ranlib", "strip", "nm", "objcopy", "objdump", "readelf",
];

#[derive(Debug, Clone)]
pub(crate) struct HostCrossBuildEnv {
    cmake: PathBuf,
    pkg_config: PathBuf,
    make_program: PathBuf,
    cmake_toolchain_file: PathBuf,
    command_envs: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
pub(crate) struct GuestPrebuildEnv {
    qemu_runner: PathBuf,
    script_envs: Vec<(String, String)>,
}

/// Returns the C source directory for a QEMU test case.
mod c;
mod cmake;
mod env;
mod grouped_c;
mod prebuild;
mod python;
mod rust;
mod system_prebuild;
mod toolchain;
mod wrappers;

pub(crate) use c::{
    case_c_source_dir, grouped_c_subcase_prebuild_script_path, host_asset_hook,
    prepare_c_case_assets_sync, prepare_c_case_overlay_sync, prepare_host_assets,
};
use c::{
    case_rust_prebuild_script_path, grouped_c_root_project_path, grouped_c_subcase_source_dir,
};
use cmake::{
    build_cmake_build_command, build_cmake_configure_command,
    build_cmake_configure_command_with_source_dir, build_cmake_install_command,
    build_grouped_c_root_project_configure_command,
};
use env::{
    prepare_guest_package_env, prepare_guest_prebuild_env_with_runner, prepare_host_cross_build_env,
};
pub(crate) use grouped_c::prepare_grouped_case_assets_sync;
use prebuild::{GuestPrebuildRequest, run_guest_prebuild};
use python::write_musl_loader_search_path;
pub(crate) use python::{case_python_source_dir, prepare_python_case_assets_sync};
pub(crate) use rust::{
    case_rust_source_dir, prepare_rust_case_assets_sync, prepare_rust_case_overlay_sync,
};
pub(crate) use toolchain::find_cross_tool_qemu;
use toolchain::{cross_compile_spec, write_cmake_toolchain_file, write_cross_bin_wrappers};
use wrappers::{
    apply_case_script_envs, case_script_envs, ensure_guest_tool_exists, guest_library_path,
    write_guest_command_wrappers, write_guest_exec_wrapper, write_wrapper_script,
};

#[cfg(test)]
mod tests;

pub(crate) use wrappers::qemu_user_binary_names;

/// A prebuilt toolchain tree contains the headers, libraries and tools from
/// the same Alpine disk. The guest disk itself still receives runtime overlays.
fn prepare_build_root(arch: &str, image: &Path, staging: &Path) -> anyhow::Result<()> {
    let Some(dir) = crate::image::storage::prebuilt_assets()? else {
        return crate::rootfs::inject::extract_rootfs(image, staging);
    };
    let source = dir.join("sysroot");
    let actual =
        fs::read_to_string(source.join("etc/apk/arch")).context("missing prebuilt sysroot")?;
    ensure!(
        actual.trim() == arch,
        "wrong prebuilt sysroot for {arch}: {actual}"
    );
    Command::new("cp")
        .args(["-a", "--reflink=auto"])
        .arg(source.join("."))
        .arg(staging)
        .exec()?;
    crate::rootfs::inject::relativize_absolute_symlinks(staging)?;
    let repository = dir.join("apk");
    ensure!(
        repository.join(arch).join("APKINDEX.tar.gz").is_file(),
        "missing offline APK index for {arch}"
    );
    fs::write(
        staging.join("etc/apk/repositories"),
        format!("{}\n", repository.display()),
    )?;
    Ok(())
}
