#![cfg_attr(not(any(windows, unix)), no_main)]
#![cfg_attr(not(any(windows, unix)), no_std)]

#[cfg(any(windows, unix))]
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args_os().skip(1).peekable();
    let command = args.next();
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap();
    let mut process = match command.as_deref().and_then(|s| s.to_str()) {
        Some("hardware") => {
            let mut cmd = std::process::Command::new("python3");
            cmd.arg("-B")
                .arg(root.join("tools/hardware-kit/hardware.py"))
                .env("TG_XTASK", std::env::current_exe()?);
            cmd
        }
        Some("studio") => {
            let mut cmd = std::process::Command::new("ostool");
            cmd.arg("studio").arg("--workspace").arg(root);
            if args.peek().is_none() {
                cmd.args(["--listen", "127.0.0.1:7840"]);
            }
            cmd
        }
        _ => return axbuild::run().await,
    };
    std::process::exit(process.args(args).status()?.code().unwrap_or(1));
}

#[cfg(not(any(windows, unix)))]
#[unsafe(no_mangle)]
pub extern "C" fn _start() {}

#[cfg(not(any(windows, unix)))]
#[panic_handler]
fn panic(_info: &core::panic::PanicInfo<'_>) -> ! {
    loop {}
}
