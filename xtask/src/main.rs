#![cfg_attr(not(any(windows, unix)), no_main)]
#![cfg_attr(not(any(windows, unix)), no_std)]

#[cfg(target_os = "linux")]
mod foreground;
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
        .find(|root| root.join("scripts/axbuild/Cargo.toml").is_file())
}

/// Resolves the Studio web frontend inside the workspace the command runs in.
#[cfg(any(windows, unix))]
fn studio_web_dir(root: &std::path::Path) -> std::path::PathBuf {
    root.join("tools/hardware-kit/web")
}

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
        if record::selected(&argv)
            && let Ok(code) = record::execute(&root, &argv).await
        {
            std::process::exit(code);
        }
    }
    let mut args = std::env::args_os().skip(1);
    let Some(command) = args.next() else {
        return axbuild::run().await;
    };
    if command != "hardware" && command != "studio" && command != "experiment" {
        return axbuild::run().await;
    }

    if command == "studio"
        && matches!(
            std::env::args_os()
                .nth(2)
                .and_then(|s| s.into_string().ok())
                .as_deref(),
            None | Some("start" | "restart")
        )
    {
        let cwd = std::env::current_dir()?;
        let Some(root) = workspace_root_from(&cwd) else {
            anyhow::bail!("请在 TGOSKits 工作区内运行 `xtask studio`");
        };
        let web = studio_web_dir(&root);
        if !web.join("dist/index.html").is_file() {
            for step in [&["ci"][..], &["run", "build"][..]] {
                let output = std::process::Command::new("npm")
                    .args(step)
                    .current_dir(&web)
                    .output()
                    .map_err(|e| anyhow::anyhow!("请安装 Node.js 和 npm: {e}"))?;
                anyhow::ensure!(
                    output.status.success(),
                    "前端构建失败 {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        }
    }
    // Build the host-only tool on demand so other xtask commands stay lightweight.
    let status = std::process::Command::new("cargo")
        .args(["run", "--quiet", "-p", "tg-studio", "--"])
        .arg(command)
        .args(args)
        .env("TG_XTASK", std::env::current_exe()?)
        .status()?;
    std::process::exit(status.code().unwrap_or(1));
}

#[cfg(all(test, any(windows, unix)))]
mod tests {
    use std::path::PathBuf;

    use super::{studio_web_dir, workspace_root_from};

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
        std::fs::create_dir_all(root.join("scripts/axbuild")).unwrap();
        std::fs::create_dir_all(root.join("apps/arceos/helloworld/nested")).unwrap();
        std::fs::write(root.join("scripts/axbuild/Cargo.toml"), "").unwrap();
        std::fs::write(web.join("dist/index.html"), "").unwrap();
        (Scratch(base), root)
    }

    #[test]
    fn studio_web_dir_comes_from_the_invoking_workspace() {
        let (_scratch, root) = scratch_workspace("studio-web");
        let nested = root.join("apps/arceos/helloworld/nested");
        assert_eq!(workspace_root_from(&nested), Some(root.clone()));
        let web = studio_web_dir(&root);
        assert_eq!(web, root.join("tools/hardware-kit/web"));
        assert!(web.join("dist/index.html").is_file());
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
