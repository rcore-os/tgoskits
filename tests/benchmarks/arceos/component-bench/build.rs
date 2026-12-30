//! Compile five freestanding PIEs, never rlibs on the application's link line.
use std::{env, path::PathBuf, process::Command};

const TARGET: &str = "aarch64-unknown-none-softfloat";

fn main() {
    if cfg!(feature = "call-only") {
        println!("cargo:rerun-if-changed=build.rs");
        return;
    }

    for input in [
        "module/src",
        "module/Cargo.toml",
        "module/Cargo.lock",
        "../../../../Cargo.toml",
        "../../../../components/runtime/axsched",
        "../../../../components/base/linked_list_r4l",
        "../../../../components/runtime/timer_list",
        "../../../../components/memory/memory_set",
        "../../../../components/memory/memory_addr",
        "../../../../components/base/axio",
        "../../../../components/arch/cpumask",
    ] {
        println!("cargo:rerun-if-changed={input}");
    }

    // The outer axbuild invocation uses a custom musl target and kernel linker.
    // Use a separate Cargo target directory (also avoids the outer build lock).
    let target_dir = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("modules");
    let status = Command::new(env::var_os("CARGO").unwrap())
        .current_dir("module")
        .args([
            "build",
            "--locked",
            "--release",
            "--bins",
            "--target",
            TARGET,
            "--target-dir",
        ])
        .arg(&target_dir)
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env(
            "RUSTFLAGS",
            "-Crelocation-model=pic -Clink-arg=-pie -Clink-arg=--no-dynamic-linker \
             -Clink-arg=--entry=component_entry -Clink-arg=-zmax-page-size=4096 \
             -Clink-arg=--export-dynamic-symbol=component_*",
        )
        .status()
        .expect("failed to start Cargo for component modules");
    assert!(status.success(), "component build failed: {status}");
    let release = target_dir.join(TARGET).join("release");
    println!("cargo:rustc-env=MODULE_DIR={}", release.display());
}
