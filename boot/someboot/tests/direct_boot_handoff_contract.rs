#![cfg(all(
    target_os = "linux",
    target_pointer_width = "64",
    target_endian = "little"
))]

use std::{path::Path, process::Command};

#[path = "support/efi_archive.rs"]
mod efi_archive;

use efi_archive::EfiArchive;

const AARCH64_TARGET: &str = "aarch64-unknown-none-softfloat";
const RISCV64_TARGET: &str = "riscv64gc-unknown-none-elf";
const RISCV32_TARGET: &str = "riscv32imac-unknown-none-elf";
const AARCH64_IMAGE_MAGIC: &str = "0x644d5241";
const IMAGE_SIZE_OFFSET: &str = "0000000000000010:";
const RISCV64_PRIMARY_ENTRY: &str = "someboot::arch::entry::primary_head_entry";

/// Linux arm64 kexec places the initrd at `kernel + image_size`. `_head` must
/// size the image to `__kernel_code_end - _head` (covering BSS and the CPU0
/// boot stack) rather than stopping at `__kernel_load_end`.
#[test]
fn aarch64_image_header_sizes_bss_and_boot_stack() {
    for features in ["", "efi"] {
        let archive = EfiArchive::build(AARCH64_TARGET, features);
        let head = run_objdump(
            &[
                "-dr",
                "-C",
                "-j",
                ".head.text",
                archive.path("someboot").to_str().unwrap(),
            ],
            "disassemble AArch64 .head.text",
        );

        let head_block = section_symbol_block(&head, "<_head>:");
        assert!(
            head_block.contains(AARCH64_IMAGE_MAGIC),
            "AArch64 _head must carry the ARM\\x64 magic (features={features:?}):\n{head_block}"
        );
        let size_reloc = head_block
            .lines()
            .find(|line| line.trim_start().starts_with(IMAGE_SIZE_OFFSET))
            .unwrap_or_else(|| {
                panic!(
                    "AArch64 _head missing image_size relocation at offset 0x10 \
                     (features={features:?}):\n{head_block}"
                )
            });
        assert!(
            size_reloc.contains("R_AARCH64_PREL64") && size_reloc.contains("__kernel_code_end"),
            "AArch64 _head image_size must reference __kernel_code_end (features={features:?}), \
             got:\n{size_reloc}"
        );
        assert!(
            !size_reloc.contains("__kernel_load_end"),
            "AArch64 _head image_size must not stop at __kernel_load_end \
             (features={features:?}):\n{size_reloc}"
        );
    }
}

/// RISC-V kexec and bootloaders place the initrd and DTB after `kernel + image_size`.
/// `_head` must size the image to `__kernel_code_end - _head` (covering BSS and
/// the CPU0 boot stack) rather than stopping at `__kernel_load_end`.
#[test]
fn riscv64_image_header_sizes_bss_and_boot_stack() {
    let archive = EfiArchive::build(RISCV64_TARGET, "");
    let head = run_objdump(
        &[
            "-dr",
            "-C",
            "-j",
            ".head.text",
            archive.path("someboot").to_str().unwrap(),
        ],
        "disassemble RISC-V64 .head.text",
    );

    let head_block = section_symbol_block(&head, "<_head>:");
    let size_relocs: Vec<&str> = head_block
        .lines()
        .filter(|line| line.trim_start().starts_with(IMAGE_SIZE_OFFSET))
        .collect();
    assert!(
        !size_relocs.is_empty(),
        "RISC-V64 _head missing image_size relocations at offset 0x10:\n{head_block}"
    );
    assert!(
        size_relocs
            .iter()
            .any(|line| line.contains("R_RISCV_ADD64") && line.contains("__kernel_code_end")),
        "RISC-V64 _head image_size must add __kernel_code_end via R_RISCV_ADD64, got:\n{}",
        size_relocs.join("\n")
    );
    assert!(
        size_relocs
            .iter()
            .any(|line| line.contains("R_RISCV_SUB64") && line.contains("_head")),
        "RISC-V64 _head image_size must subtract _head via R_RISCV_SUB64, got:\n{}",
        size_relocs.join("\n")
    );
    assert!(
        size_relocs
            .iter()
            .all(|line| !line.contains("__kernel_load_end")),
        "RISC-V64 _head image_size must not stop at __kernel_load_end, got:\n{}",
        size_relocs.join("\n")
    );
}

/// A previous kernel (such as Linux kexec) may hand off RISC-V with
/// `sstatus.FS = Off`. On hard-float targets, `kernel_entry` must enable
/// `sstatus.FS` and clear `fcsr` in assembly before jumping into Rust.
#[test]
fn riscv_direct_boot_enables_fp_before_entering_rust() {
    let riscv32_spec = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts/targets/bare/riscv32imac-unknown-none-elf.json");
    let archives = [
        (
            "RISC-V64",
            "elf64-littleriscv",
            EfiArchive::build(RISCV64_TARGET, ""),
        ),
        (
            "RISC-V32",
            "elf32-littleriscv",
            EfiArchive::build_with_target_spec(RISCV32_TARGET, &riscv32_spec, ""),
        ),
    ];
    for (architecture, file_format, archive) in archives {
        let disassembly = run_objdump(
            &[
                "-dr",
                "-C",
                "--no-show-raw-insn",
                archive.path("someboot").to_str().unwrap(),
            ],
            &format!("disassemble {architecture} someboot archive"),
        );
        assert!(
            disassembly.contains(file_format),
            "the contract must inspect a {architecture} target artifact"
        );

        let entry = symbol_section_block(&disassembly, "<someboot::arch::entry::kernel_entry>:");
        let rust_handoff_pos = entry.find(RISCV_PRIMARY_ENTRY).unwrap_or_else(|| {
            panic!(
                "{architecture} kernel_entry must transfer control to \
                 {RISCV_PRIMARY_ENTRY}:\n{entry}"
            )
        });
        let prologue = &entry[..rust_handoff_pos];

        let fs_load_pos = prologue.find("lui\tt0, 0x6").unwrap_or_else(|| {
            panic!(
                "{architecture} kernel_entry must load SSTATUS_FS_DIRTY (0x6000) before Rust \
                 entry:\n{prologue}"
            )
        });
        let csrs_pos = prologue.find("csrs\tsstatus, t0").unwrap_or_else(|| {
            panic!(
                "{architecture} kernel_entry must enable sstatus.FS before Rust entry:\n{prologue}"
            )
        });
        let fcsr_pos = prologue.find("csrwi\tfcsr, 0x0").unwrap_or_else(|| {
            panic!("{architecture} kernel_entry must clear fcsr before Rust entry:\n{prologue}")
        });

        assert!(
            fs_load_pos < csrs_pos && csrs_pos < fcsr_pos,
            "{architecture} FP enablement order must be load SSTATUS_FS_DIRTY -> csrs sstatus -> \
             csrwi fcsr:\n{prologue}"
        );
        assert_no_riscv_fp_instructions(&prologue[..csrs_pos]);
    }
}

fn assert_no_riscv_fp_instructions(disassembly: &str) {
    const FP_PREFIXES: &[&str] = &[
        "fl", "fs", "fmv.", "fadd.", "fsub.", "fmul.", "fdiv.", "fsqrt.", "fsgnj", "fmin.",
        "fmax.", "fcvt.", "feq.", "flt.", "fle.", "fclass.", "fmadd.", "fmsub.", "fnmadd.",
        "fnmsub.", "frcsr", "fscsr", "frrm", "fsrm", "frflags", "fsflags", "c.fl", "c.fs",
    ];
    for line in disassembly.lines() {
        let Some((_, operation)) = line.split_once(':') else {
            continue;
        };
        let operation = operation.trim();
        let mnemonic = operation.split_whitespace().next().unwrap_or("");
        let is_fp_insn = FP_PREFIXES
            .iter()
            .any(|prefix| mnemonic.starts_with(prefix));
        let touches_fp_csr = mnemonic.starts_with("csr")
            && (operation.contains("fcsr")
                || operation.contains("fflags")
                || operation.contains("frm"));
        assert!(
            !is_fp_insn && !touches_fp_csr,
            "RISC-V kernel_entry must not execute floating-point instructions before enabling \
             sstatus.FS:\n{line}\nfull prefix:\n{disassembly}"
        );
    }
}

fn run_objdump(args: &[&str], context: &str) -> String {
    let output = Command::new("rust-objdump")
        .args(args)
        .output()
        .unwrap_or_else(|error| panic!("failed to run rust-objdump ({context}): {error}"));
    assert!(
        output.status.success(),
        "rust-objdump ({context}) failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("rust-objdump output must be valid UTF-8")
}

fn section_symbol_block<'a>(output: &'a str, marker: &str) -> &'a str {
    let start = output
        .find(marker)
        .unwrap_or_else(|| panic!("missing symbol block {marker}"));
    let tail = &output[start..];
    match tail.find("\n\n") {
        Some(end) => &tail[..end],
        None => tail,
    }
}

fn symbol_section_block<'a>(output: &'a str, marker: &str) -> &'a str {
    let start = output
        .find(marker)
        .unwrap_or_else(|| panic!("missing symbol block {marker}"));
    let tail = &output[start..];
    match tail.find("\nDisassembly of section ") {
        Some(end) => &tail[..end],
        None => tail,
    }
}
