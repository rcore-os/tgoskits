use std::{fs, io::Result, path::PathBuf};

const LINKER_SCRIPT_NAME: &str = "axplat.x";

fn main() -> Result<()> {
    if std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("riscv32")
        && std::env::var_os("CARGO_FEATURE_ESP_IDF").is_some()
        && std::env::var_os("CARGO_FEATURE_SMP").is_some()
    {
        return Err(std::io::Error::other(
            "RV32 ESP-IDF boot does not implement secondary hart startup or IPIs",
        ));
    }
    println!("cargo:rerun-if-changed=link.ld");

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    println!("cargo:rustc-link-search={}", out_dir.display());
    fs::copy("link.ld", out_dir.join(LINKER_SCRIPT_NAME))?;
    Ok(())
}
