#![cfg(target_arch = "x86_64")]

use std::{fs, path::Path, process::Command};

#[path = "support/efi_archive.rs"]
mod efi_archive;
#[path = "support/elf_image.rs"]
pub mod elf_image;

use efi_archive::EfiArchive;
use elf_image::{ElfImage, MappingPermissions};

const FIXTURE_LINK_BASE: u64 = 0xffff_ffff_8000_0000;

#[test]
fn x86_boot_entries_preserve_relocation_and_stack_alignment() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let head = fs::read_to_string(manifest_dir.join("src/arch/x86_64/head.rs"))
        .expect("x86 head source must be readable");
    let entry = fs::read_to_string(manifest_dir.join("src/arch/x86_64/entry.rs"))
        .expect("x86 entry source must be readable");
    let linker = fs::read_to_string(manifest_dir.join("src/arch/x86_64/link.ld"))
        .expect("x86 linker template must be readable");

    let raw_entry = function_body(&head, "pub unsafe extern \"C\" fn x86_64_raw_entry(");
    assert!(
        head.contains(
            "#[unsafe(naked)]\n#[unsafe(no_mangle)]\n#[unsafe(link_section = \
             \".head.text.100.raw_entry\")]\npub unsafe extern \"C\" fn x86_64_raw_entry("
        ),
        "the raw image must enter a naked function before any Rust prologue"
    );
    for required in [
        "lea r8, [rip + {head}]",
        "__rela_dyn_begin",
        "__rela_dyn_end",
        "relative_relocation = const 8_u32",
        "jmp {rust_entry}",
    ] {
        assert!(
            raw_entry.contains(required),
            "raw x86 relocation entry is missing {required:?}"
        );
    }
    assert!(
        !raw_entry.contains("call "),
        "raw relocation must not call Rust or use a return stack"
    );
    assert!(
        !function_body(&entry, "pub extern \"C\" fn kernel_entry(").contains("relocate::relocate"),
        "ordinary Rust entry is already too late to apply its own relocations"
    );
    assert!(
        linker.contains("ENTRY(x86_64_raw_entry)"),
        "ELF loaders must enter the relocation trampoline rather than the image header"
    );
    assert!(
        linker.contains(
            "_kernel_entry = ABSOLUTE(KERNEL_LOAD_ADDRESS + (x86_64_raw_entry - _head));"
        ),
        "the raw loader entry must be a physical load-base-relative trampoline"
    );

    let archive = EfiArchive::build("x86_64-unknown-none", "boot-resources");
    let path = archive.path("someboot");
    let output = Command::new("objdump")
        .args(["-dr", "--disassemble=x86_64_raw_entry"])
        .arg(&path)
        .output()
        .unwrap_or_else(|error| panic!("failed to disassemble {}: {error}", path.display()));
    assert!(
        output.status.success(),
        "objdump failed for {}: {}",
        path.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    let disassembly = String::from_utf8(output.stdout).expect("objdump output must be UTF-8");
    assert!(
        disassembly.contains("<x86_64_raw_entry>:")
            && disassembly.contains("R_X86_64_PC32")
            && disassembly.contains("__rela_dyn_begin")
            && disassembly.contains("__rela_dyn_end")
            && disassembly.contains("kernel_entry"),
        "compiled trampoline must retain only PC-relative symbol transfers:\n{disassembly}"
    );
    assert!(
        !disassembly.lines().any(|line| line.contains("\tcall")),
        "compiled raw trampoline must not contain a call instruction:\n{disassembly}"
    );

    verify_secondary_entry_stack(&path);
    verify_three_runtime_load_biases(&path);
}

fn verify_secondary_entry_stack(archive: &Path) {
    let disassembly = run_output(
        Command::new("objdump")
            .args([
                "-d",
                "--no-show-raw-insn",
                "--disassemble=__x86_ap_long_mode",
            ])
            .arg(archive),
        "disassemble the x86 secondary trampoline",
    );
    let (_, body) = disassembly
        .split_once("<__x86_ap_long_mode>:\n")
        .expect("the compiled archive must contain the secondary trampoline");
    let body = body.split_once("\n\n").map_or(body, |(body, _)| body);
    let mut instructions = body.lines().map_while(|line| {
        let (_, instruction) = line.split_once(':')?;
        Some(instruction.split_whitespace().collect::<Vec<_>>())
    });
    assert!(
        instructions.any(|instruction| {
            matches!(instruction.as_slice(), ["mov", operands, ..] if operands.ends_with(",%rsp"))
        }),
        "the secondary trampoline must install its boot stack:\n{body}"
    );
    // A tail jump does not push the return slot that a SysV C entry expects.
    let mut previous = Vec::new();
    for instruction in instructions {
        if instruction == ["jmp", "*%rax"] {
            assert_eq!(
                previous,
                ["push", "$0x0"],
                "the C entry must receive an 8-byte return slot below the aligned stack \
                 top:\n{body}"
            );
            return;
        }
        previous = instruction;
    }
    panic!("the secondary trampoline must jump to the C entry:\n{body}");
}

fn verify_three_runtime_load_biases(archive: &Path) {
    let temp = std::env::temp_dir().join(format!(
        "someboot-x86-relocation-{}-{}",
        std::process::id(),
        std::thread::current().name().unwrap_or("test")
    ));
    let _ = fs::remove_dir_all(&temp);
    fs::create_dir_all(&temp).expect("temporary relocation fixture directory must be created");

    let full_object = temp.join("someboot-head.o");
    extract_archive_member_with_symbol(archive, "x86_64_raw_entry", &full_object);
    let fixture_object = temp.join("someboot-head-fixture.o");
    run_checked(
        Command::new("objcopy")
            .arg("--remove-relocations=.head.text.000.header")
            // The raw entry and Rust entry may share a codegen unit. Keep
            // the trampoline's relocation but let it resolve to the test stub.
            .arg("--weaken-symbol=kernel_entry")
            .arg("--weaken-symbol=x86_64_warm_entry_rust")
            .arg(&full_object)
            .arg(&fixture_object),
        "prepare the loader fixture object for the test entry stub",
    );

    let stub_source = temp.join("fixture.S");
    fs::write(
        &stub_source,
        r#"
        .section .text.fixture,"ax",@progbits
        .globl kernel_entry
        .type kernel_entry,@function
kernel_entry:
        test %rdi, %rdi
        jnz fixture_bad
        test %rsi, %rsi
        jnz fixture_bad
        jmp fixture_relocated

        .globl x86_64_warm_entry_rust
        .type x86_64_warm_entry_rust,@function
x86_64_warm_entry_rust:
        mov $0x11223344, %rax
        cmp %rax, %rdi
        jne fixture_bad
        mov $0x55667788, %rax
        cmp %rax, %rsi
        jne fixture_bad
fixture_relocated:
        lea marker(%rip), %rax
        mov target_ptr(%rip), %rcx
        cmp %rcx, %rax
        sete %al
        movzbq %al, %rax
        ret
fixture_bad:
        xor %eax, %eax
        ret

        .section .data.fixture,"aw",@progbits
        .p2align 3
target_ptr:
        .quad marker
        .hidden marker
marker:
        .quad 0x5a5aa5a5
"#,
    )
    .expect("fixture assembly must be written");
    let stub_object = temp.join("fixture.o");
    run_checked(
        Command::new("cc")
            .args(["-c", "-fPIC"])
            .arg(&stub_source)
            .arg("-o")
            .arg(&stub_object),
        "assemble relocation fixture",
    );

    let linker_script = temp.join("fixture.ld");
    fs::write(
        &linker_script,
        format!(
            r#"
OUTPUT_FORMAT(elf64-x86-64)
ENTRY(x86_64_raw_entry)
PHDRS {{
    image PT_LOAD FLAGS(7);
    dynamic PT_DYNAMIC FLAGS(6);
}}
SECTIONS {{
    . = {FIXTURE_LINK_BASE:#x};
    .head.text : {{
        *(.head.text.000.header)
        *(.head.text.100.raw_entry)
    }} :image
    .text : {{ *(.text.fixture) }} :image
    .rodata : {{ *(.rodata*) }} :image
    .data : {{ *(.data.fixture) *(.got .got.*) }} :image
    .dynamic : {{ *(.dynamic) }} :image :dynamic
    .rela.dyn : {{
        __rela_dyn_begin = .;
        *(.rela.dyn)
    }} :image
    __rela_dyn_end = ADDR(.rela.dyn) + SIZEOF(.rela.dyn);
    _end = .;

    PAGE_SIZE = 0x1000;
    PECOFF_FILE_ALIGN = 0x200;
    _kernel_entry = x86_64_raw_entry;
    _kernel_asize = _end - _head;
    _kernel_code_size = SIZEOF(.text);
    _kernel_rsize = SIZEOF(.data);
    _kernel_bss_size = 0;
    _kernel_text_offset = ADDR(.text) - _head;
    _kernel_image_size = _end - _head;
    _etext = ADDR(.data);
}}
"#
        ),
    )
    .expect("fixture linker script must be written");
    let fixture = temp.join("raw-entry-fixture.elf");
    run_checked(
        Command::new("ld")
            .args([
                "-pie",
                "--no-dynamic-linker",
                "--gc-sections",
                "-z",
                "norelro",
            ])
            .arg("-T")
            .arg(&linker_script)
            .arg(&fixture_object)
            .arg(&stub_object)
            .arg("-o")
            .arg(&fixture),
        "link the executable relocation fixture",
    );

    let relocations = run_output(
        Command::new("readelf").args(["-rW"]).arg(&fixture),
        "read fixture relocations",
    );
    assert!(
        relocations.contains("R_X86_64_RELATIVE"),
        "fixture must exercise a real ELF relative relocation:\n{relocations}"
    );

    let image = fs::read(&fixture).expect("linked relocation fixture must be readable");
    let elf = ElfImage::parse(&image);
    let warm_vaddr = symbol_address(&fixture, "x86_64_warm_entry");
    let mut mappings = Vec::new();
    for _ in 0..6 {
        mappings.push(elf.load(&image, MappingPermissions::ReadWriteExecute));
    }
    for group in [&mappings[..3], &mappings[3..]] {
        let biases = group
            .iter()
            .map(|mapping| mapping.base_address().wrapping_sub(elf.link_base()))
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            biases.len(),
            3,
            "the loader fixture must exercise three distinct runtime slides"
        );
    }
    for mapping in &mappings[..3] {
        // SAFETY: ElfImage::load copied executable PT_LOAD bytes into this
        // private RWX mapping and the entry offsets were bounds-checked.
        let entry: unsafe extern "C" fn() -> usize =
            unsafe { core::mem::transmute(elf.entry_address(mapping)) };
        // SAFETY: the fixture entry has the declared no-argument ABI and its
        // terminal stub returns normally after checking the relocated pointer.
        assert_eq!(
            unsafe { entry() },
            1,
            "cold relocation failed at a runtime slide"
        );
    }
    for mapping in &mappings[3..] {
        // Warm runs in fresh mappings so cold relocation cannot mask a missing
        // warm relocation loop.
        let warm_pointer = elf.runtime_address(mapping, warm_vaddr);
        // SAFETY: the warm fixture entry has the declared two-argument System V
        // ABI and its stub checks both registers and the relocated pointer.
        let warm: unsafe extern "C" fn(usize, usize) -> usize =
            unsafe { core::mem::transmute(warm_pointer) };
        assert_eq!(
            unsafe { warm(0x1122_3344, 0x5566_7788) },
            1,
            "warm relocation failed at a runtime slide"
        );
    }

    drop(mappings);
    fs::remove_dir_all(&temp).expect("temporary relocation fixture must be removable");
}

fn symbol_address(elf: &Path, symbol: &str) -> usize {
    let symbols = run_output(
        Command::new("nm").arg("--defined-only").arg(elf),
        "inspect linked fixture symbol",
    );
    symbols
        .lines()
        .find_map(|line| {
            let mut fields = line.split_whitespace();
            let address = fields.next()?;
            fields.next()?;
            (fields.next()? == symbol).then(|| usize::from_str_radix(address, 16).ok())?
        })
        .unwrap_or_else(|| panic!("linked fixture must define {symbol}:\n{symbols}"))
}

fn extract_archive_member_with_symbol(archive: &Path, symbol: &str, output: &Path) {
    let members = run_output(
        Command::new("ar").arg("t").arg(archive),
        "list someboot archive members",
    );
    for member in members.lines().filter(|member| !member.is_empty()) {
        let extracted = Command::new("ar")
            .arg("p")
            .arg(archive)
            .arg(member)
            .output()
            .expect("archive member extraction must start");
        assert!(extracted.status.success(), "failed to extract {member}");
        fs::write(output, extracted.stdout).expect("archive member must be written");
        let symbols = run_output(
            Command::new("nm").arg("--defined-only").arg(output),
            "inspect someboot archive member",
        );
        if symbols
            .lines()
            .any(|line| line.split_whitespace().last() == Some(symbol))
        {
            return;
        }
    }
    panic!(
        "no archive member in {} defines {symbol}",
        archive.display()
    );
}

fn run_checked(command: &mut Command, operation: &str) {
    let output = command
        .output()
        .unwrap_or_else(|error| panic!("failed to {operation}: {error}"));
    assert!(
        output.status.success(),
        "failed to {operation}:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn run_output(command: &mut Command, operation: &str) -> String {
    let output = command
        .output()
        .unwrap_or_else(|error| panic!("failed to {operation}: {error}"));
    assert!(
        output.status.success(),
        "failed to {operation}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("tool output must be UTF-8")
}

fn function_body<'source>(source: &'source str, signature: &str) -> &'source str {
    let function_start = source
        .find(signature)
        .unwrap_or_else(|| panic!("missing function signature {signature:?}"));
    let body_start = source[function_start..]
        .find('{')
        .map(|offset| function_start + offset)
        .expect("function must have a body");
    let mut depth = 0usize;
    for (offset, byte) in source[body_start..].bytes().enumerate() {
        match byte {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return &source[body_start..=body_start + offset];
                }
            }
            _ => {}
        }
    }
    panic!("unterminated function body for {signature:?}")
}
