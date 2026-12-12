#![cfg(all(
    target_os = "linux",
    target_pointer_width = "64",
    target_endian = "little"
))]

use std::{
    collections::{HashMap, HashSet},
    env,
    ffi::OsString,
    path::Path,
    process::Command,
};

#[path = "support/efi_archive.rs"]
mod efi_archive;

use efi_archive::EfiArchive;

const TARGET: &str = "aarch64-unknown-none-softfloat";
const EFI_ENTRY: &str = "<someboot::arch::Arch as someboot::ArchTrait>::efi_enter_kernel";
const EFI_CONTINUATION: &str = "someboot::arch::entry::enter_with_boot_state";
const EFI_ENTRY_MAIN: &str = "someboot::efi_stub::efi_pe_entry_main";
const EFI_PREPARE_PRIMARY: &str = "someboot::efi_stub::prepare_firmware_primary";
const EXIT_BOOT_SERVICES: &str =
    "<someboot::efi_stub::boot_services::FirmwareBootContext>::exit_boot_services";
const FDT_ADDR: &str = "someboot::fdt::FDT_ADDR";
const CAPTURE: &str = "someboot::entropy::capture";

// These state publishers and entry routines execute before the kernel enables
// the MMU. Follow calls into helpers that are also defined in this archive.
const PRE_MMU: &[&str] = &[
    "kernel_entry",
    EFI_CONTINUATION,
    "someboot::arch::elx::switch_to_elx",
    "someboot::arch::entry::el_entry",
    "someboot::arch::relocate::apply",
    "someboot::arch::paging::setup_page_table",
    "someboot::entry::prepare_primary",
    "someboot::entry::finish_primary",
    CAPTURE,
    "someboot::cmdline::set_cmdline",
    "someboot::boot_payload::publish",
    "someboot::mem::mmu::set_boot_table",
    "someboot::console::_print",
    "<someboot::console::BootConsoleSlot>::runtime_print",
    "someboot::console::mask_boot_console_irqs",
    "someboot::entry::select_boot_console",
    "someboot::entry::activate_boot_mmio",
    "someboot::entry::begin_mmu_switch",
    "someboot::console::activate_mmio",
    "<someboot::console::BootConsole>::activate_mmio",
    "someboot::console::begin_relocation",
    "<someboot::console::BootConsoleSlot>::state_is",
    "<someboot::console::BootConsoleSlot>::acquire",
    "<someboot::console::BootConsoleAccess as core::ops::drop::Drop>::drop",
    "<someboot::boot_cell::BootLocalWord>::load",
    "<someboot::boot_cell::BootLocalWord>::store",
];

#[test]
fn aarch64_direct_boot_state_avoids_exclusive_atomics() {
    let archive = EfiArchive::build(TARGET, "");
    let disassembly = disassemble(&archive);
    assert_pre_mmu_publications(&disassembly);
}

#[test]
fn aarch64_efi_handoff_preserves_firmware_state() {
    let archive = EfiArchive::build(TARGET, "efi");
    let disassembly = disassemble(&archive);
    assert_protocol_cannot_outlive_boot_services(&archive);
    assert_pre_mmu_publications(&disassembly);
    assert_no_exclusive_atomics(
        &disassembly,
        &[
            "efi_pe_entry",
            EFI_ENTRY_MAIN,
            EFI_ENTRY,
            EFI_PREPARE_PRIMARY,
            EXIT_BOOT_SERVICES,
            "someboot::efi_stub::boot_entropy",
            "someboot::efi_stub::exit_boot_services_no_alloc",
            "someboot::efi_stub::completed_firmware_el",
            "someboot::efi_stub::finish_firmware_handoff",
            "someboot::efi_stub::publish_runtime_table",
            "someboot::console::set_efi_output",
            "<someboot::efi_stub::UefiPrinter as someboot::console::Con>::write_str",
            "someboot::boot_payload::stage_uefi",
        ],
    );
    for global in [
        "uefi::table::system_table_raw",
        "uefi::table::set_system_table",
        "uefi::table::SYSTEM_TABLE",
        "uefi::boot::image_handle",
        "uefi::boot::set_image_handle",
        "uefi::boot::IMAGE_HANDLE",
    ] {
        assert!(
            !disassembly.contains(global),
            "the EFI boot archive must not access {global}"
        );
    }
    // LLVM may relocate against the containing section instead of the static
    // symbol. Its section name retains the mangled Rust name even with -C.
    // Resolve that alias from this artifact's symbol table before inspecting
    // both entry paths, so neither spelling can hide a firmware-state reset.
    let fdt_section = disassembly
        .lines()
        .filter(|line| line.ends_with(FDT_ADDR))
        .flat_map(str::split_whitespace)
        .find(|field| field.starts_with(".bss."))
        .expect("the FDT static must have its own BSS section");
    let disassembly = disassembly.replace(fdt_section, FDT_ADDR);

    let pe_entry = function_disassembly(&disassembly, "efi_pe_entry");
    assert_symbol_order(pe_entry, "R_AARCH64_CALL26", "R_AARCH64_JUMP26");
    assert!(pe_entry.lines().any(|line| {
        line.contains("R_AARCH64_CALL26") && line.contains("someboot::arch::relocate::apply")
    }));
    // A local branch relocation may name the mangled text section.
    assert!(
        !pe_entry.contains("__stack_chk_guard")
            && pe_entry.lines().any(|line| {
                line.contains("R_AARCH64_JUMP26") && line.contains("efi_pe_entry_main")
            }),
        "the PE entry must relocate before entering stack-protected Rust code:\n{pe_entry}"
    );

    let firmware_entry = function_disassembly(&disassembly, EFI_ENTRY_MAIN);
    assert_symbol_order(
        firmware_entry,
        "prepare_firmware_primary",
        "efi_enter_kernel",
    );

    let firmware_prepare = function_disassembly(&disassembly, EFI_PREPARE_PRIMARY);
    assert_symbol_order(firmware_prepare, "find_fdt", "find_acpi_rsdp");
    assert_symbol_order(firmware_prepare, "prepare_primary", "exit_boot_services");
    let exit = function_disassembly(&disassembly, EXIT_BOOT_SERVICES);
    assert_symbol_order(
        exit,
        "retire_firmware_output",
        "exit_boot_services_no_alloc",
    );
    assert_symbol_order(
        firmware_prepare,
        "exit_boot_services",
        "finish_firmware_handoff",
    );

    let efi_entry = function_disassembly(&disassembly, EFI_ENTRY);
    assert!(
        efi_entry.contains(EFI_CONTINUATION),
        "the EFI entry must enter the kernel with the prepared boot state:\n{efi_entry}"
    );
    assert_no_firmware_state_reset(efi_entry, "the AArch64 EFI entry");
    assert!(
        !efi_entry.contains("kernel_entry"),
        "the EFI handoff must not re-enter the direct-boot entry:\n{efi_entry}"
    );

    let continuation = function_disassembly(&disassembly, EFI_CONTINUATION);
    assert!(
        continuation.contains("someboot::arch::elx::switch_to_elx"),
        "the EFI continuation must proceed to exception-level setup:\n{continuation}"
    );
    assert_no_firmware_state_reset(continuation, "the common EFI continuation");

    let available = function_disassembly(&disassembly, "someboot::efi_stub::is_uefi_available");
    let runtime_table = function_disassembly(&disassembly, "someboot::efi_stub::system_table");
    assert!(
        available.contains("system_table")
            && runtime_table.contains("EFI_RUNTIME_TABLE")
            && !available.contains("EFI_IMAGE_HANDLE")
            && !runtime_table.contains("EFI_IMAGE_HANDLE"),
        "the firmware boot source must survive even when no image handle was \
         captured:\n{available}"
    );

    let direct_entry = function_disassembly(&disassembly, "kernel_entry");
    for required in ["__bss_start", "__bss_stop", FDT_ADDR, EFI_CONTINUATION] {
        assert!(
            direct_entry.contains(required),
            "the direct-boot entry must retain its {required} initialization:\n{direct_entry}"
        );
    }
}

fn disassemble(archive: &EfiArchive) -> String {
    let disassembly = run_output(
        Command::new("rust-objdump")
            .args(["-drt", "-C", "--no-show-raw-insn"])
            .arg(archive.path()),
        "disassemble the AArch64 someboot archive",
    );
    assert!(
        disassembly.contains("file format elf64-littleaarch64"),
        "the contract must inspect an AArch64 target artifact"
    );
    disassembly
}

fn assert_protocol_cannot_outlive_boot_services(archive: &EfiArchive) {
    let directory = archive
        .path()
        .parent()
        .expect("EFI artifact directory")
        .join("borrow-contract");
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    // Build the actual crate and select the positive or negative in-module
    // example without exporting the firmware context to external callers.
    let compile = |case: &str| {
        let cargo = env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
        Command::new(cargo)
            .args([
                "rustc",
                "--offline",
                "--lib",
                "--target",
                TARGET,
                "--no-default-features",
                "--features",
                "efi",
                "--message-format=json",
            ])
            .arg("--manifest-path")
            .arg(&manifest)
            .arg("--target-dir")
            .arg(&directory)
            .arg("--")
            .arg("--cfg")
            .arg(format!("someboot_boot_context_contract=\"{case}\""))
            .output()
            .expect("compile the firmware context lifetime contract")
    };
    let valid = compile("valid");
    assert!(
        valid.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&valid.stdout),
        String::from_utf8_lossy(&valid.stderr)
    );
    let invalid = compile("invalid");
    let diagnostics = String::from_utf8_lossy(&invalid.stdout);
    assert!(
        !invalid.status.success() && diagnostics.contains(r#""code":"E0505""#),
        "{diagnostics}"
    );
}

fn assert_pre_mmu_publications(disassembly: &str) {
    assert_no_exclusive_atomics(disassembly, PRE_MMU);
    let capture = function_disassembly(disassembly, CAPTURE);
    assert!(
        capture.contains("BOOT_ENTROPY"),
        "pre-MMU entropy capture must publish the seed:\n{capture}"
    );
}

fn assert_no_exclusive_atomics(disassembly: &str, roots: &[&str]) {
    let mut sections = HashMap::new();
    let mut functions = HashMap::<_, Vec<_>>::new();
    let mut section = "";
    for block in disassembly.split("\n\n") {
        if let Some(name) = block
            .strip_prefix("Disassembly of section ")
            .and_then(|heading| heading.strip_suffix(':'))
        {
            section = name;
            continue;
        }
        let Some((header, body)) = block.split_once('\n') else {
            continue;
        };
        let Some((offset, name)) = header.split_once(" <") else {
            continue;
        };
        let Some(name) = name.strip_suffix(">:") else {
            continue;
        };
        functions.entry(name).or_default().push(body);
        // LLVM can relocate direct calls against the callee's section.
        if offset == "0000000000000000" && section.starts_with(".text.") {
            sections.insert(section, name);
        }
    }

    let mut pending = roots.to_vec();
    let mut visited = HashSet::new();
    while let Some(name) = pending.pop() {
        if !visited.insert(name) {
            continue;
        }
        for body in &functions[name] {
            check_instructions(name, body);
            for line in body.lines() {
                let Some((_, operation)) = line.split_once(':') else {
                    continue;
                };
                let Some((kind, target)) = operation.trim().split_once(char::is_whitespace) else {
                    continue;
                };
                if matches!(kind, "R_AARCH64_CALL26" | "R_AARCH64_JUMP26") {
                    let target = target.trim();
                    let callee = sections.get(target).copied().unwrap_or(target);
                    if functions.contains_key(callee) {
                        pending.push(callee);
                    }
                }
            }
        }
    }
}

fn check_instructions(symbol: &str, body: &str) {
    const EXCLUSIVE_AND_LSE: &[&str] = &[
        "ldxr", "ldaxr", "ldxp", "ldaxp", "stxr", "stlxr", "stxp", "stlxp", "cas", "swp", "ldadd",
        "ldclr", "ldeor", "ldset", "ldsmax", "ldsmin", "ldumax", "ldumin", "stadd", "stclr",
        "steor", "stset", "stsmax", "stsmin", "stumax", "stumin",
    ];
    const OUTLINED_ATOMICS: &[&str] = &[
        "__aarch64_cas",
        "__aarch64_swp",
        "__aarch64_ld",
        "__atomic_compare_exchange",
        "__atomic_exchange",
        "__atomic_fetch_",
    ];
    const GLOBAL_UEFI_CALLS: &[&str] = &[
        "uefi::boot::allocate_",
        "uefi::boot::free_",
        "uefi::boot::exit_boot_services",
        "uefi::boot::get_handle_for_protocol",
        "uefi::boot::get_image_file_system",
        "uefi::boot::locate_device_path",
        "uefi::boot::open_protocol",
        "uefi::system::with_",
        "uefi::runtime::reset",
        "uefi::runtime::set_virtual_address_map",
    ];
    for line in body.lines() {
        let Some((_, operation)) = line.split_once(':') else {
            continue;
        };
        let operation = operation.trim_start();
        let mnemonic = operation.split_whitespace().next().unwrap_or("");
        let exclusive_opcode = EXCLUSIVE_AND_LSE
            .iter()
            .any(|prefix| mnemonic.starts_with(prefix));
        // A debug build may leave these operations out of line. Match the
        // relocation targets while allowing ordinary atomic loads and stores.
        let relocation = mnemonic.starts_with("R_AARCH64_");
        let atomic_reference = relocation
            && (OUTLINED_ATOMICS.iter().any(|name| operation.contains(name))
                || operation.contains("kernutil::staticcell::StaticCell")
                    && operation.ends_with("::init")
                || operation.contains("core::sync::atomic::")
                    && [
                        "::swap",
                        "::compare_exchange",
                        "::fetch_",
                        "::update",
                        "::try_update",
                    ]
                    .iter()
                    .any(|name| operation.contains(name)));
        assert!(
            !exclusive_opcode && !atomic_reference,
            "{symbol} uses an exclusive atomic operation before the AArch64 MMU is \
             enabled:\n{line}"
        );
        assert!(
            !relocation
                || !GLOBAL_UEFI_CALLS
                    .iter()
                    .any(|name| operation.contains(name)),
            "{symbol} calls a UEFI API that uses global firmware state:\n{line}"
        );
    }
}

fn assert_symbol_order(disassembly: &str, first: &str, second: &str) {
    let first_offset = disassembly
        .find(first)
        .unwrap_or_else(|| panic!("compiled function must reference {first}:\n{disassembly}"));
    let second_offset = disassembly
        .find(second)
        .unwrap_or_else(|| panic!("compiled function must reference {second}:\n{disassembly}"));
    assert!(
        first_offset < second_offset,
        "{first} must execute before {second}:\n{disassembly}"
    );
}

fn assert_no_firmware_state_reset(disassembly: &str, path: &str) {
    for forbidden in ["__bss_start", "__bss_stop", FDT_ADDR] {
        assert!(
            !disassembly.contains(forbidden),
            "{path} must preserve EFI-populated state instead of referencing \
             {forbidden}:\n{disassembly}"
        );
    }
}

fn function_disassembly<'output>(output: &'output str, symbol: &str) -> &'output str {
    let label = format!("<{symbol}>:");
    let start = output
        .find(&label)
        .unwrap_or_else(|| panic!("compiled archive must define {symbol}"));
    let function = &output[start..];
    function
        .split_once("\n\n")
        .map(|(body, _)| body)
        .unwrap_or(function)
}

fn run_output(command: &mut Command, operation: &str) -> String {
    let output = command
        .output()
        .unwrap_or_else(|error| panic!("failed to {operation}: {error}"));
    assert!(
        output.status.success(),
        "failed to {operation}:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("tool output must be UTF-8")
}
