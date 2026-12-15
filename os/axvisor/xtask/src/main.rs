// Copyright 2025 The Axvisor Team
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Build tool for Axvisor hypervisor.
//!
//! This xtask delegates all logic to the shared [`axbuild`] library, keeping
//! this binary as a thin CLI shim supporting both Axvisor commands and image
//! management commands (with or without an explicit `image` prefix).

#![cfg_attr(not(any(windows, all(unix, not(target_env = "musl")))), no_main)]
#![cfg_attr(not(any(windows, all(unix, not(target_env = "musl")))), no_std)]

#[cfg(not(any(windows, all(unix, not(target_env = "musl")))))]
mod lang;

#[cfg(any(windows, all(unix, not(target_env = "musl"))))]
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

#[cfg(any(windows, all(unix, not(target_env = "musl"))))]
#[derive(clap::Parser)]
struct AxvisorOnlyCli {
    #[command(subcommand)]
    command: axbuild::axvisor::Command,
}

#[cfg(any(windows, all(unix, not(target_env = "musl"))))]
#[derive(clap::Parser)]
struct ImageCli {
    #[command(flatten)]
    args: axbuild::image::ImageArgs,
}

#[cfg(any(windows, all(unix, not(target_env = "musl"))))]
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    use clap::Parser;

    let raw_args = normalize_legacy_args(std::env::args_os());
    let invocation_dir = std::env::current_dir()?;
    let workspace_root = workspace_root();

    if is_image_subcommand(&raw_args) {
        let mut cli = ImageCli::parse_from(strip_optional_image_prefix(raw_args));
        normalize_image_args(&mut cli.args, &invocation_dir);
        std::env::set_current_dir(&workspace_root)?;
        axbuild::image::run(cli.args).await?;
    } else {
        let mut cli = AxvisorOnlyCli::parse_from(raw_args);
        normalize_command_paths(&mut cli.command, &invocation_dir, &workspace_root);
        std::env::set_current_dir(&workspace_root)?;
        axbuild::axvisor::Axvisor::new()?
            .execute(cli.command)
            .await?;
    }

    Ok(())
}

#[cfg(not(any(windows, all(unix, not(target_env = "musl")))))]
#[unsafe(no_mangle)]
fn main() -> ! {
    loop {
        core::hint::spin_loop();
    }
}

#[cfg(not(any(windows, all(unix, not(target_env = "musl")))))]
#[rustfmt::skip]
#[unsafe(no_mangle)]
extern "C" fn _head() -> ! {
    main()
}

#[cfg(not(any(windows, all(unix, not(target_env = "musl")))))]
#[rustfmt::skip]
#[unsafe(no_mangle)]
extern "C" fn kernel_entry() -> ! {
    main()
}

#[cfg(any(windows, all(unix, not(target_env = "musl"))))]
fn is_image_subcommand(args: &[OsString]) -> bool {
    const IMAGE_SUBCOMMANDS: &[&str] = &["ls", "pull", "resize", "check", "pack-initramfs"];
    match args.iter().skip(1).find_map(|a| a.to_str()) {
        Some("image") => true,
        Some(cmd) => IMAGE_SUBCOMMANDS.contains(&cmd),
        None => false,
    }
}

#[cfg(any(windows, all(unix, not(target_env = "musl"))))]
fn strip_optional_image_prefix(mut args: Vec<OsString>) -> Vec<OsString> {
    if args.get(1).and_then(|a| a.to_str()) == Some("image") {
        args.remove(1);
    }
    args
}

#[cfg(any(windows, all(unix, not(target_env = "musl"))))]
fn normalize_image_args(args: &mut axbuild::image::ImageArgs, invocation_dir: &Path) {
    resolve_relative_in_place(&mut args.overrides.download_dir, invocation_dir);
    resolve_relative_in_place(&mut args.overrides.extract_dir, invocation_dir);
    match &mut args.command {
        axbuild::image::Command::Resize(resize) => {
            if resize.image.is_relative() {
                resize.image = invocation_dir.join(&resize.image);
            }
            resolve_relative_in_place(&mut resize.output, invocation_dir);
        }
        axbuild::image::Command::Check(check) => {
            if check.image.is_relative() {
                check.image = invocation_dir.join(&check.image);
            }
        }
        axbuild::image::Command::PackInitramfs(pack) => {
            if pack.source.is_relative() {
                pack.source = invocation_dir.join(&pack.source);
            }
            if pack.output.is_relative() {
                pack.output = invocation_dir.join(&pack.output);
            }
        }
        axbuild::image::Command::Ls(_) | axbuild::image::Command::Pull(_) => {}
    }
}

#[cfg(any(windows, all(unix, not(target_env = "musl"))))]
fn resolve_relative_in_place(path: &mut Option<PathBuf>, base: &Path) {
    if let Some(p) = path
        && p.is_relative()
    {
        *p = base.join(&*p);
    }
}

#[cfg(any(windows, all(unix, not(target_env = "musl"))))]
fn normalize_legacy_args(args: impl IntoIterator<Item = OsString>) -> Vec<OsString> {
    args.into_iter()
        .map(|arg| match arg.to_str() {
            Some("--build-config") => OsString::from("--config"),
            Some(value) if value.starts_with("--build-config=") => {
                OsString::from(value.replacen("--build-config=", "--config=", 1))
            }
            _ => arg,
        })
        .collect()
}

#[cfg(any(windows, all(unix, not(target_env = "musl"))))]
fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .expect("failed to locate workspace root from os/axvisor")
}

#[cfg(any(windows, all(unix, not(target_env = "musl"))))]
fn normalize_command_paths(
    command: &mut axbuild::axvisor::Command,
    invocation_dir: &Path,
    workspace_root: &Path,
) {
    use axbuild::axvisor::{Command, TestCommand};

    match command {
        Command::Build(args) => normalize_build_paths(args, invocation_dir, workspace_root),
        Command::Qemu(args) => {
            normalize_build_paths(&mut args.build, invocation_dir, workspace_root);
            normalize_existing_path(&mut args.qemu_config, invocation_dir, workspace_root);
            normalize_existing_path(&mut args.rootfs, invocation_dir, workspace_root);
        }
        Command::Board(args) => {
            normalize_build_paths(&mut args.build, invocation_dir, workspace_root);
            normalize_existing_path(&mut args.board_config, invocation_dir, workspace_root);
        }
        Command::Uboot(args) => {
            normalize_build_paths(&mut args.build, invocation_dir, workspace_root);
            normalize_existing_path(&mut args.uboot_config, invocation_dir, workspace_root);
        }
        Command::Test(args) => match &mut args.command {
            TestCommand::Uboot(args) => {
                normalize_existing_path(&mut args.uboot_config, invocation_dir, workspace_root);
            }
            TestCommand::Qemu(_) | TestCommand::Board(_) => {}
        },
        // App selectors belong to the application namespace, not host paths.
        Command::App(_) | Command::Defconfig(_) | Command::Config(_) => {}
    }
}

#[cfg(any(windows, all(unix, not(target_env = "musl"))))]
fn normalize_build_paths(
    args: &mut axbuild::axvisor::ArgsBuild,
    invocation_dir: &Path,
    workspace_root: &Path,
) {
    normalize_existing_path(&mut args.common.config, invocation_dir, workspace_root);
    for path in &mut args.vmconfigs {
        *path = resolve_existing_path(path, invocation_dir, workspace_root);
    }
}

#[cfg(any(windows, all(unix, not(target_env = "musl"))))]
fn normalize_existing_path(
    path: &mut Option<PathBuf>,
    invocation_dir: &Path,
    workspace_root: &Path,
) {
    if let Some(path) = path {
        *path = resolve_existing_path(path, invocation_dir, workspace_root);
    }
}

#[cfg(any(windows, all(unix, not(target_env = "musl"))))]
fn resolve_existing_path(path: &Path, invocation_dir: &Path, workspace_root: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }

    let cwd_path = invocation_dir.join(path);
    let workspace_path = workspace_root.join(path);
    if workspace_path.exists() && !cwd_path.exists() {
        workspace_path
    } else {
        cwd_path
    }
}

#[cfg(all(test, any(windows, all(unix, not(target_env = "musl")))))]
mod tests {
    use std::path::Path;

    use clap::Parser;

    use super::{ImageCli, normalize_image_args, strip_optional_image_prefix};

    fn parse_and_normalize(argv: &[&str], invocation_dir: &Path) -> axbuild::image::ImageArgs {
        let raw = argv.iter().map(Into::into).collect();
        let mut cli = ImageCli::parse_from(strip_optional_image_prefix(raw));
        normalize_image_args(&mut cli.args, invocation_dir);
        cli.args
    }

    #[test]
    fn image_paths_resolve_relative_to_invocation_dir_and_preserve_absolute() {
        let inv = Path::new("/home/user/project");
        let pulled = parse_and_normalize(
            &[
                "xtask",
                "image",
                "-Dcache/img",
                "pull",
                "--extract-dir=../staging",
                "qemu-aarch64",
            ],
            inv,
        );
        assert_eq!(
            pulled.overrides.download_dir.as_deref(),
            Some(Path::new("/home/user/project/cache/img"))
        );
        assert_eq!(
            pulled.overrides.extract_dir.as_deref(),
            Some(Path::new("/home/user/project/../staging"))
        );

        let absolute = parse_and_normalize(
            &[
                "xtask",
                "pull",
                "-D/usr/local",
                "-E=/abs/out",
                "qemu-aarch64",
            ],
            inv,
        );
        assert_eq!(
            absolute.overrides.download_dir.as_deref(),
            Some(Path::new("/usr/local"))
        );
        assert_eq!(
            absolute.overrides.extract_dir.as_deref(),
            Some(Path::new("/abs/out"))
        );

        let resized = parse_and_normalize(
            &[
                "xtask",
                "resize",
                "rootfs.img",
                "--output",
                "resized.img",
                "--size-mib",
                "64",
            ],
            inv,
        );
        let axbuild::image::Command::Resize(resize) = resized.command else {
            panic!("expected resize subcommand");
        };
        assert_eq!(resize.image, Path::new("/home/user/project/rootfs.img"));
        assert_eq!(
            resize.output.as_deref(),
            Some(Path::new("/home/user/project/resized.img"))
        );
    }
}
