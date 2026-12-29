use std::{env, fs, path::PathBuf};

fn main() {
    if env::var_os("CARGO_FEATURE_WARM_LOADER").is_none() {
        return;
    }
    println!("cargo:rerun-if-env-changed=WARM_ELF");
    let Some(path) = env::var_os("WARM_ELF") else {
        // Static checks run outside axbuild, without a target image.
        println!("cargo:rerun-if-env-changed=AX_BOOT_PRODUCT");
        assert!(
            env::var_os("AX_BOOT_PRODUCT").is_none(),
            "warm-loader requires WARM_ELF"
        );
        println!("cargo:warning=WARM_ELF is unset; warm-loader is for static checks only");
        let placeholder = PathBuf::from(env::var_os("OUT_DIR").expect("cargo out directory"))
            .join("warm-target-empty.elf");
        fs::write(&placeholder, b"").expect("write empty warm target");
        println!("cargo:rustc-env=WARM_ELF={}", placeholder.display());
        return;
    };
    let path = PathBuf::from(path);
    let path = if path.is_absolute() {
        path
    } else {
        PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("cargo manifest directory"))
            .join("../../..")
            .join(path)
    };
    let metadata = path
        .metadata()
        .unwrap_or_else(|err| panic!("warm target ELF {}: {err}", path.display()));
    assert!(
        metadata.is_file() && metadata.len() > 0,
        "invalid or empty warm target ELF: {}",
        path.display()
    );
    println!("cargo:rerun-if-changed={}", path.display());
    println!("cargo:rustc-env=WARM_ELF={}", path.display());
}
