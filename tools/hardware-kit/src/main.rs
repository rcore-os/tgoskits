#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    tg_studio::run()
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("TGOS Studio 仅支持 Linux");
    std::process::exit(1)
}
