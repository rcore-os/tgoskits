#![cfg_attr(not(any(windows, unix)), no_main)]
#![cfg_attr(not(any(windows, unix)), no_std)]

#[cfg(target_os = "linux")]
mod foreground;
#[cfg(target_os = "linux")]
mod record;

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
        if argv.iter().take(3).any(|v| v == "qemu") && foreground::private_service() {
            return foreground::run().await;
        }
        // A downloaded CI binary may have been built in a different checkout.
        let cwd = std::env::current_dir()?;
        let root = cwd
            .ancestors()
            .find(|p| p.join("scripts/axbuild/Cargo.toml").is_file())
            .unwrap_or(&cwd);
        if record::selected(&argv)
            && let Ok(code) = record::execute(root, &argv).await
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
        let web =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../tools/hardware-kit/web");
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

#[cfg(not(any(windows, unix)))]
#[unsafe(no_mangle)]
pub extern "C" fn _start() {}

#[cfg(not(any(windows, unix)))]
#[panic_handler]
fn panic(_info: &core::panic::PanicInfo<'_>) -> ! {
    loop {}
}
