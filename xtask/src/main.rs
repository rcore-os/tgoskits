#![cfg_attr(not(any(windows, unix)), no_main)]
#![cfg_attr(not(any(windows, unix)), no_std)]

#[cfg(any(windows, unix))]
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args_os().skip(1);
    let Some(command) = args.next() else {
        return axbuild::run().await;
    };
    if command != "hardware" && command != "studio" {
        return axbuild::run().await;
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
