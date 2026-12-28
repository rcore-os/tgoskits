#![cfg_attr(not(any(windows, unix)), no_main)]
#![cfg_attr(not(any(windows, unix)), no_std)]

#[cfg(target_os = "linux")]
mod foreground;
#[cfg(any(windows, unix))]
mod host_tests;
#[cfg(target_os = "linux")]
mod record;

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
mod platform;
#[cfg(any(windows, unix))]
mod studio;
#[cfg(any(windows, unix))]
mod verify;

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
    #[cfg(target_os = "linux")]
    {
        let argv: Vec<_> = std::env::args_os()
            .skip(1)
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        if argv.iter().any(|v| v == "qemu") && foreground::private_service() {
            return foreground::run().await;
        }
        let cwd = std::env::current_dir()?;
        let root = workspace_root_from(&cwd).unwrap_or(cwd);
        let managed = std::env::var_os("TG_STUDIO_MANAGED").is_some()
            && std::env::var_os("TG_EXECUTION_DIR").is_none();
        if record::selected(&argv) {
            match record::execute(&root, &argv).await {
                Ok(code) => std::process::exit(code),
                Err(error) if managed => return Err(error),
                Err(error) => eprintln!("运行记录不可用: {error}"),
            }
        } else if managed {
            anyhow::bail!("不支持受管执行的命令")
        }
    }
    let mut args = std::env::args_os().skip(1);
    let Some(command) = args.next() else {
        return axbuild::run().await;
    };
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
        return axbuild::run().await;
    }

    let cwd = std::env::current_dir()?;
    let root = workspace_root_from(&cwd).unwrap_or(cwd);
    std::process::exit(studio::dispatch(
        &root,
        &command,
        &args.collect::<Vec<_>>(),
    )?);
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
