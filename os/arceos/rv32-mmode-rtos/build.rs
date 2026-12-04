use std::{env, path::PathBuf};

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let script = if env::var_os("CARGO_FEATURE_ESP32P4").is_some() {
        "link-esp32p4.ld"
    } else {
        "link-qemu-virt.ld"
    };
    let script_path = manifest_dir.join(script);
    println!("cargo:rerun-if-changed={}", script_path.display());
    println!("cargo:rustc-link-arg=-T{}", script_path.display());
}
