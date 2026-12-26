use std::{
    env, fs,
    path::{Path, PathBuf},
};

fn main() {
    println!("cargo:rerun-if-env-changed=WARM_ELF");
    let Some(path) = env::var_os("WARM_ELF") else {
        // `cargo xtask clippy` checks this feature without the test fixture.
        // Keep the compilation unit self-contained; the QEMU case supplies the
        // real target through the build configuration.
        if env::var_os("CARGO_FEATURE_WARM_LOADER").is_some() {
            let placeholder = PathBuf::from(env::var("OUT_DIR").expect("cargo out directory"))
                .join("warm-target-empty.elf");
            fs::write(&placeholder, b"").expect("write empty warm target");
            println!("cargo:rustc-env=WARM_ELF={}", placeholder.display());
        }
        return;
    };
    let path = Path::new(&path);
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("cargo manifest directory"))
            .join("../../..")
            .join(path)
    };
    assert!(
        path.is_file(),
        "missing warm target ELF: {}",
        path.display()
    );
    println!("cargo:rerun-if-changed={}", path.display());
    println!("cargo:rustc-env=WARM_ELF={}", path.display());
}
