#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::{
    fs,
    path::PathBuf,
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

#[test]
fn standard_efi_kernel_dependencies_do_not_require_a_handoff_producer() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    for target in [
        "x86_64-unknown-linux-musl",
        "loongarch64-unknown-linux-musl",
    ] {
        let output = Command::new(std::env::var_os("CARGO").unwrap_or("cargo".into()))
            .current_dir(&root)
            .args([
                "tree",
                "--package",
                "arceos-helloworld",
                "--target",
                target,
                "--features",
                "boot-resources-smoke",
                "--prefix",
                "none",
                "--format",
                "{p}|{f}",
            ])
            .output()
            .expect("resolve the EFI resource smoke application's dependency graph");
        assert!(
            output.status.success(),
            "{target}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let dependency_graph = String::from_utf8(output.stdout).unwrap();
        assert!(
            !dependency_graph
                .lines()
                .any(|line| line.starts_with("axloader v")),
            "{target}: firmware-booted kernels must build independently of axloader"
        );
        let efi_boot = dependency_graph
            .lines()
            .find(|line| line.starts_with("efi-boot v"))
            .expect("the EFI kernel must link the receiver library");
        let (_, features) = efi_boot.rsplit_once('|').expect("resolved Cargo features");
        assert!(
            !features.split(',').any(|feature| feature == "alloc"),
            "{target}: EFI receiver must not enable the publication allocator: {efi_boot}"
        );
        let someboot = dependency_graph
            .lines()
            .find(|line| line.starts_with("someboot v"))
            .expect("the application must use the someboot EFI stub");
        let (_, features) = someboot.rsplit_once('|').expect("resolved Cargo features");
        let mut features = features.split(',');
        assert!(
            features.clone().any(|feature| feature == "efi")
                && !features.any(|feature| feature == "efi-handoff"),
            "{target}: expected the receiver-only EFI profile, got {someboot}"
        );
    }
}

/// This is an artifact contract, not a simulated firmware test. xtask's std
/// runner owns this test; no xtask command builds an isolated someboot library.
#[test]
fn native_uefi_capabilities_do_not_compile_kernel_startup() {
    let temporary = TemporaryDirectory(std::env::temp_dir().join(format!(
        "someboot-native-uefi-{}-{}", std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
    )));
    fs::create_dir(&temporary.0).unwrap();
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let output = Command::new(std::env::var_os("CARGO").unwrap_or("cargo".into()))
        .current_dir(&root)
        .args([
            "build",
            "--package",
            "someboot",
            "--lib",
            "--target",
            "x86_64-unknown-uefi",
            "--no-default-features",
            "--features",
            "efi-handoff",
            "--target-dir",
        ])
        .arg(&temporary.0)
        .output()
        .expect("compile isolated native UEFI library");
    assert!(
        output.status.success(),
        "native UEFI compilation failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // Cargo's configured build-dir layout may differ from target-dir/deps.
    let mut directories = vec![temporary.0.clone()];
    let mut files = Vec::new();
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                directories.push(entry.path());
            } else {
                files.push(entry.path());
            }
        }
    }
    for path in &files {
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(
            !name.starts_with("libax_cpu-")
                && !name.starts_with("libpage_table_generic-")
                && !name.starts_with("libsome_serial-"),
            "kernel dependency compiled into native UEFI: {name}"
        );
    }
    let archive_symbols = |prefix: &str| {
        let mut archives = files.iter().filter(|path| {
            let name = path.file_name().unwrap().to_str().unwrap();
            name.starts_with(prefix) && name.ends_with(".rlib")
        });
        let archive = archives.next().expect("native UEFI library archive");
        assert!(
            archives.next().is_none(),
            "ambiguous native UEFI artifact: {prefix}"
        );
        let output = Command::new("rust-nm")
            .args(["--demangle", "--defined-only"])
            .arg(archive)
            .output()
            .expect("inspect native UEFI symbols");
        assert!(
            output.status.success(),
            "native UEFI symbol inspection failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let symbols = archive_symbols("libsomeboot-");
    assert!(
        symbols
            .lines()
            .any(|symbol| symbol.ends_with("someboot::boot_resources::allocation::reserve")),
        "artifact must retain native EFI page reservations"
    );
    assert!(
        symbols.lines().any(|symbol| {
            symbol.contains("someboot::handoff::protocol::HandoffRecord")
                && symbol.ends_with("::for_firmware")
        }),
        "artifact must contain the firmware handoff record encoder"
    );
    let publisher = archive_symbols("libefi_boot-");
    assert!(
        publisher.lines().any(|symbol| {
            symbol.ends_with("<efi_boot::publish::payload::InitrdPublication>::publish")
        }),
        "efi-boot must contain the reusable firmware initramfs publisher"
    );
    for forbidden in [
        "someboot::arch::",
        "someboot::smp::",
        "someboot::prime_entry",
        "someboot::boot_resources::allocation::allocate",
        "someboot::boot_resources::allocation::BOOT_ARENA",
        "efi_pe_entry",
        "kernel_entry",
        "__someboot_main",
    ] {
        assert!(
            !symbols.contains(forbidden) && !publisher.contains(forbidden),
            "kernel startup symbol in native UEFI artifact: {forbidden}"
        );
    }
    for path in &files {
        assert!(
            !matches!(
                path.file_name().and_then(|name| name.to_str()),
                Some("someboot.x" | "defines.rs")
            ),
            "native UEFI must not generate kernel linker configuration: {}",
            path.display()
        );
    }
}
struct TemporaryDirectory(PathBuf);
impl Drop for TemporaryDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
