#![cfg_attr(not(any(windows, unix)), no_main)]
#![cfg_attr(not(any(windows, unix)), no_std)]

#[cfg(any(windows, unix))]
mod ci;
#[cfg(target_os = "linux")]
mod foreground;
#[cfg(any(windows, unix))]
mod host_tests;
#[cfg(target_os = "linux")]
mod record;

#[cfg(any(windows, unix))]
mod benchmark;

#[cfg(any(windows, unix))]
mod platform;
#[cfg(any(windows, unix))]
mod studio;
#[cfg(any(windows, unix))]
mod verify;

#[cfg(any(windows, unix))]
const SYSTEMS: &[&str] = &["arceos", "starry", "axvisor"];

#[cfg(any(windows, unix))]
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("config-schema")) {
        println!(
            "{}",
            axbuild::input_schema(&std::env::args().nth(2).unwrap_or_default())?
        );
        return Ok(());
    }
    let raw_args: Vec<_> = std::env::args_os().skip(1).collect();
    let (wants_help, is_benchmark) = match raw_args.first().and_then(|arg| arg.to_str()) {
        Some("--help" | "-h" | "help") => (true, false),
        Some("benchmark") => (false, true),
        _ => (false, false),
    };
    #[cfg(target_os = "linux")]
    {
        let argv: Vec<_> = raw_args
            .iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        if !record::read_only(&argv) {
            let qemu = record::axbuild_uses_qemu(&argv);
            if qemu && foreground::private_service() {
                return foreground::run(axbuild::run_with_systems(SYSTEMS)).await;
            }
            let managed = std::env::var_os("TG_STUDIO_MANAGED").is_some()
                && std::env::var_os("TG_EXECUTION_DIR").is_none();
            if record::selected(&argv) {
                let cwd = std::env::current_dir()?;
                let root = workspace_root_from(&cwd).unwrap_or(cwd);
                match record::execute(&root, &argv, qemu).await {
                    Ok(code) => std::process::exit(code),
                    Err(error) if managed => return Err(error),
                    Err(error) => eprintln!("运行记录不可用: {error}"),
                }
            } else if managed {
                anyhow::bail!("不支持受管执行的命令")
            }
        }
    }
    if wants_help {
        return print_composed_help();
    }
    if is_benchmark {
        let command = match parse_benchmark() {
            Ok(command) => command,
            Err(error) => error.exit(),
        };
        let cwd = std::env::current_dir()?;
        let root = workspace_root_from(&cwd).unwrap_or(cwd);
        #[cfg(target_os = "linux")]
        if command.needs_private_qemu_service() && foreground::private_service() {
            let code = foreground::run(benchmark::run(&root, command)).await?;
            if code != 0 {
                std::process::exit(code);
            }
            return Ok(());
        }
        let code = benchmark::run(&root, command).await?;
        if code != 0 {
            std::process::exit(code);
        }
        return Ok(());
    }
    let mut args = raw_args.into_iter();
    let Some(command) = args.next() else {
        return axbuild::run_with_systems(SYSTEMS).await;
    };
    if command == "ci" {
        let matches = composed_command()
            .try_get_matches_from(std::env::args_os())
            .unwrap_or_else(|error| error.exit());
        let root = workspace_root_from(&std::env::current_dir()?)
            .ok_or_else(|| anyhow::anyhow!("run ci from the TGOSKits workspace"))?;
        return ci::run(&root, &matches);
    }
    if let Some(name @ ("test-fs-images" | "test-boot-artifacts")) = command.to_str() {
        anyhow::ensure!(args.next().is_none(), "usage: cargo xtask {name}");
        let root = workspace_root_from(&std::env::current_dir()?)
            .ok_or_else(|| anyhow::anyhow!("run {name} from the TGOSKits workspace"))?;
        return if name == "test-fs-images" {
            host_tests::filesystem_images(&root)
        } else {
            host_tests::boot_artifacts(&root)
        };
    }
    #[cfg(any(windows, unix))]
    if command == "platform" {
        let cwd = std::env::current_dir()?;
        return platform::run(&workspace_root_from(&cwd).unwrap_or(cwd), args);
    }
    #[cfg(any(windows, unix))]
    if command.to_str() == Some("verify") {
        let cwd = std::env::current_dir()?;
        let root = workspace_root_from(&cwd).unwrap_or(cwd);
        return verify::run(&root, &args.collect::<Vec<_>>());
    }
    if command != "hardware" && command != "studio" && command != "experiment" {
        return axbuild::run_with_systems(SYSTEMS).await;
    }

    let cwd = std::env::current_dir()?;
    let root = workspace_root_from(&cwd).unwrap_or(cwd);
    std::process::exit(studio::dispatch(
        &root,
        &command,
        &args.collect::<Vec<_>>(),
    )?);
}

/// Finds the TGOSKits workspace root by walking up from the invoking directory.
///
/// A `tg-xtask` binary downloaded from CI may have been built in another
/// checkout, so paths must not be resolved from `CARGO_MANIFEST_DIR`.
#[cfg(any(windows, unix))]
fn workspace_root_from(cwd: &std::path::Path) -> Option<std::path::PathBuf> {
    cwd.ancestors()
        .map(std::path::Path::to_path_buf)
        .find(|root| root.join("tools/axbuild/Cargo.toml").is_file())
}

#[cfg(any(windows, unix))]
fn print_composed_help() -> anyhow::Result<()> {
    let mut command = composed_command();
    if let Err(error) = command.try_get_matches_from_mut(std::env::args_os()) {
        error.exit();
    }
    command.print_help()?;
    Ok(())
}

#[cfg(any(windows, unix))]
fn parse_benchmark() -> Result<benchmark::BenchCommand, clap::Error> {
    let matches = composed_command().try_get_matches_from(std::env::args_os())?;
    benchmark::from_root_matches(&matches)
}

/// Build the user-facing CLI from axbuild's real tree plus xtask-only commands.
#[cfg(any(windows, unix))]
fn composed_command() -> clap::Command {
    axbuild::command()
        .subcommand(benchmark::command_tree())
        .subcommand(ci::command_tree())
}

#[cfg(all(test, any(windows, unix)))]
mod tests {
    use std::path::PathBuf;

    use super::workspace_root_from;

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn scratch_workspace(tag: &str) -> (Scratch, PathBuf) {
        let base = std::env::temp_dir().join(format!("tg-xtask-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("checkout");
        let web = root.join("tools/hardware-kit/web");
        std::fs::create_dir_all(web.join("dist")).unwrap();
        std::fs::create_dir_all(root.join("tools/axbuild")).unwrap();
        std::fs::create_dir_all(root.join("apps/arceos/helloworld/nested")).unwrap();
        std::fs::write(root.join("tools/axbuild/Cargo.toml"), "").unwrap();
        std::fs::write(web.join("dist/index.html"), "").unwrap();
        (Scratch(base), root)
    }

    #[test]
    fn resolve_root_from_the_invoking_workspace() {
        let (_scratch, root) = scratch_workspace("studio-web");
        let nested = root.join("apps/arceos/helloworld/nested");
        assert_eq!(workspace_root_from(&nested), Some(root.clone()));
    }
}

#[cfg(not(any(windows, unix)))]
#[unsafe(no_mangle)]
pub extern "C" fn _start() {}

#[cfg(not(any(windows, unix)))]
#[panic_handler]
fn panic(_info: &core::panic::PanicInfo<'_>) -> ! {
    loop {}
}
