fn main() {
    println!("cargo:rerun-if-changed=linker.ld");
    println!("cargo:rerun-if-env-changed=CARGO_CFG_TARGET_ARCH");
    println!("cargo:rustc-check-cfg=cfg(axtest)");
    println!("cargo:rustc-check-cfg=cfg(sa_restorer)");

    let arch =
        std::env::var("CARGO_CFG_TARGET_ARCH").expect("CARGO_CFG_TARGET_ARCH must be set by Cargo");
    if matches!(
        arch.as_str(),
        "x86_64" | "x86" | "powerpc" | "powerpc64" | "s390x" | "arm" | "aarch64"
    ) {
        println!("cargo:rustc-cfg=sa_restorer");
    }

    if std::env::var_os("CARGO_FEATURE_LINUX").is_none() {
        return;
    }

    if std::env::var_os("CARGO_CFG_TARGET_OS").is_some_and(|target_os| target_os == "linux") {
        // Host tests use the native linker rather than Starry's linker script,
        // which keeps the scope-local registry section for kernel images.
        println!("cargo::rustc-link-arg=-Wl,-z,nostart-stop-gc");
        // Integration tests link the kernel library, including its module
        // allocator. Use the host ELF image boundary in place of the symbol
        // normally supplied by the platform linker script.
        println!("cargo::rustc-link-arg-tests=-Wl,--defsym=_ekernel=_end");
        // The scripts that delimit the recovery tables, and the boot template
        // that publishes the TSS offset, are linker input for a kernel image
        // and are absent here. Name the symbols they would have defined so the
        // code that reads them still links: the host registers no recovery
        // entry, and the trap entry that reads the offset never runs.
        for symbol in [
            "_ex_table_start",
            "_ex_table_end",
            "_nofault_ex_table_start",
            "_nofault_ex_table_end",
            "__CPU_LOCAL_TSS_OFFSET",
        ] {
            println!("cargo::rustc-link-arg=-Wl,--defsym={symbol}=0");
        }
        // Host-test link needs the CPU-area template layout just like
        // ax-irq's own tests: without the script the def_percpu storage
        // sections can precede the template header and every per-CPU
        // symbol offset lookup fails its range check at runtime.
        if let Ok(script) = std::env::var("DEP_AX_PERCPU_HOST_SCRIPT") {
            println!("cargo::rustc-link-arg=-T{script}");
        }
    }

    let out_dir = std::env::var("OUT_DIR").unwrap();
    std::fs::write(
        std::path::Path::new(&out_dir).join("build_info.rs"),
        format!("pub const ARCH: &str = {arch:?};"),
    )
    .unwrap();
    let linker = format!("{out_dir}/linker.x");

    std::fs::write(&linker, include_str!("linker.ld")).unwrap();
    println!("cargo:rustc-link-search={out_dir}");
}
