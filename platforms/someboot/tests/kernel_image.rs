//! Host-side kernel ELF contract, exercised through someboot's public API.

use byteorder::{ByteOrder, LittleEndian as Le};
use someboot::kernel_image::{
    Architecture::{self, Aarch64, Riscv64},
    ImageError, ImageReader, InvalidImage, LINK_BASE, Layout, Placement, probe_layout,
};

const TEXT: usize = 0x1000;
const DATA: usize = 0x1200;
const NOTE: usize = 0x1400;
const DESC: usize = NOTE + 24;
const SYMTAB: usize = 0x1800;
const STRTAB: usize = 0x1880;
const SHDRS: usize = 0x1900;
const RELA: usize = 0x300;
const RELA_VADDR: u64 = LINK_BASE + RELA as u64;
const PHYS: u64 = 0x8020_0000;
const TEXT_PH: usize = 64;
const DATA_PH: usize = TEXT_PH + 56;
const NOTE_PH: usize = DATA_PH + 56;
const DYNAMIC_PH: usize = NOTE_PH + 56;

fn phdr(file: &mut [u8], at: usize, kind: u32, flags: u32, fields: [u64; 5]) {
    let [offset, vaddr, filesz, memsz, align] = fields;
    Le::write_u32(&mut file[at..], kind);
    Le::write_u32(&mut file[at + 4..], flags);
    for (i, value) in [offset, vaddr, 0, filesz, memsz, align]
        .into_iter()
        .enumerate()
    {
        Le::write_u64(&mut file[at + 8 + i * 8..], value);
    }
}

/// ELF64 fixture from the hot-entry prototype: RX text, RW data/BSS,
/// PT_NOTE, PT_DYNAMIC, two relocations and the linker's symbol pair.
fn valid_file(arch: Architecture) -> Vec<u8> {
    let (machine, relative, instruction) = match arch {
        Riscv64 => (243, 3, 0x0001),             // c.nop
        Aarch64 => (183, 1027, 0xd503_201f),     // nop
        Architecture::X86_64 => (62, 8, 0x9066), // 2-byte nop
    };
    let mut file = vec![0; 0x2000];
    file[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    Le::write_u16(&mut file[16..], 3);
    Le::write_u16(&mut file[18..], machine);
    Le::write_u32(&mut file[20..], 1);
    Le::write_u64(&mut file[24..], LINK_BASE + 0x80); // Deliberately different cold entry.
    Le::write_u64(&mut file[32..], TEXT_PH as u64);
    Le::write_u64(&mut file[40..], SHDRS as u64);
    Le::write_u16(&mut file[52..], 64);
    Le::write_u16(&mut file[54..], 56);
    Le::write_u16(&mut file[56..], 4);
    Le::write_u16(&mut file[58..], 64);
    Le::write_u16(&mut file[60..], 3);
    phdr(
        &mut file,
        TEXT_PH,
        1,
        5,
        [TEXT as u64, LINK_BASE, 0x200, 0x200, 0x1000],
    );
    phdr(
        &mut file,
        DATA_PH,
        1,
        6,
        [DATA as u64, LINK_BASE + 0x200, 0x200, 0x400, 0x1000],
    );
    phdr(
        &mut file,
        NOTE_PH,
        4,
        0,
        [NOTE as u64, LINK_BASE + 0x400, 64, 64, 4],
    );
    phdr(
        &mut file,
        DYNAMIC_PH,
        2,
        6,
        [DATA as u64, LINK_BASE + 0x200, 64, 64, 8],
    );
    Le::write_u32(&mut file[TEXT + 0x10..], instruction);

    // Encode the v1 wire values independently of the parser's constants.
    Le::write_u32(&mut file[NOTE..], 9);
    Le::write_u32(&mut file[NOTE + 4..], 24);
    Le::write_u32(&mut file[NOTE + 8..], 0x5354_4b58);
    file[NOTE + 12..NOTE + 21].copy_from_slice(b"Someboot\0");
    Le::write_u32(&mut file[DESC..], 0x4b45_5843);
    Le::write_u16(&mut file[DESC + 4..], 1);
    Le::write_u16(&mut file[DESC + 6..], 24);
    Le::write_u16(&mut file[DESC + 8..], machine);
    Le::write_u16(&mut file[DESC + 10..], 1);
    Le::write_u64(&mut file[DESC + 12..], 0x10);
    Le::write_u32(&mut file[DESC + 20..], 1);

    for (i, word) in [7, RELA_VADDR, 8, 48, 9, 24, 0, 0].into_iter().enumerate() {
        Le::write_u64(&mut file[DATA + 8 * i..], word);
    }
    // RELATIVE writes into BSS; NONE has no valid target and must be ignored.
    Le::write_u64(&mut file[DATA + 0x100..], LINK_BASE + 0x500);
    Le::write_u64(&mut file[DATA + 0x108..], relative);
    file[STRTAB..STRTAB + 33].copy_from_slice(b"\0__rela_dyn_begin\0__rela_dyn_end\0");
    Le::write_u32(&mut file[SYMTAB + 24..], 1);
    Le::write_u16(&mut file[SYMTAB + 30..], 0xfff1); // SHN_ABS
    Le::write_u16(&mut file[SYMTAB + 54..], 0xfff1);
    Le::write_u64(&mut file[SYMTAB + 32..], RELA_VADDR);
    Le::write_u32(&mut file[SYMTAB + 48..], 18);
    Le::write_u64(&mut file[SYMTAB + 56..], RELA_VADDR + 48);
    Le::write_u32(&mut file[SHDRS + 64 + 4..], 2);
    Le::write_u64(&mut file[SHDRS + 64 + 24..], SYMTAB as u64);
    Le::write_u64(&mut file[SHDRS + 64 + 32..], 72);
    Le::write_u32(&mut file[SHDRS + 64 + 40..], 2);
    Le::write_u64(&mut file[SHDRS + 64 + 56..], 24);
    Le::write_u32(&mut file[SHDRS + 128 + 4..], 3);
    Le::write_u64(&mut file[SHDRS + 128 + 24..], STRTAB as u64);
    Le::write_u64(&mut file[SHDRS + 128 + 32..], 33);
    file
}

fn parse(file: &[u8], arch: Architecture) -> Result<Layout, ImageError<InvalidImage>> {
    probe_layout(&file, arch)?.finalize()
}

fn copied_image(layout: &Layout, file: &[u8]) -> Vec<u8> {
    let mut image = vec![0; layout.span() as usize];
    for segment in layout.segments() {
        let dst = segment.image_offset as usize;
        let len = segment.filesz as usize;
        file.read_exact_at(segment.file_offset, &mut image[dst..dst + len])
            .unwrap();
    }
    image
}

#[test]
fn accepts_all_architectures_and_uses_the_hot_entry_at_the_actual_base() {
    for arch in [
        Riscv64,
        Aarch64,
        #[cfg(feature = "x86_64-elf")]
        Architecture::X86_64,
    ] {
        let file = valid_file(arch);
        let layout = parse(&file, arch).unwrap();
        assert_eq!(layout.span(), 0x600);
        let (image, placement) = probe_layout(&file.as_slice(), arch)
            .unwrap()
            .prepare(|span, _| Ok((PHYS, vec![0xa5; span as usize + 16])))
            .unwrap();
        assert_eq!(placement.entry, PHYS + 0x10);
        assert_eq!(&image[..0x600], copied_image(&layout, &file));
        assert_eq!(&image[0x600..], &[0; 16]);
        assert_eq!(&image[0x10..0x14], &file[TEXT + 0x10..TEXT + 0x14]);
        assert_eq!(
            layout.validate_image_bytes(&image, PHYS),
            Ok(Placement {
                entry: PHYS + 0x10,
                rela_start: PHYS + 0x300,
                rela_len: 48
            })
        );
    }
}

#[test]
fn failed_copy_releases_only_the_unpublished_candidate() {
    use std::rc::Rc;
    struct Owner(Vec<u8>, Rc<()>);
    impl AsMut<[u8]> for Owner {
        fn as_mut(&mut self) -> &mut [u8] {
            &mut self.0
        }
    }
    let file = valid_file(Riscv64);
    let lease = Rc::new(());
    let prepare = |base| {
        probe_layout(&file.as_slice(), Riscv64)
            .unwrap()
            .prepare(|span, _| Ok((base, Owner(vec![0; span as usize], lease.clone()))))
    };
    let (ready, placement) = prepare(PHYS).unwrap();
    assert!(matches!(
        prepare(PHYS + 0x200008),
        Err(ImageError::Invalid(InvalidImage::Placement))
    ));
    assert_eq!(Rc::strong_count(&ready.1), 2);
    assert_eq!(placement.entry, PHYS + 0x10);
    drop(ready);
    assert_eq!(Rc::strong_count(&lease), 1);
}

#[test]
fn rejects_foreign_or_malformed_elf_before_finalization() {
    let file = valid_file(Riscv64);
    assert!(matches!(
        probe_layout(&file.as_slice(), Aarch64),
        Err(ImageError::Invalid(InvalidImage::Header))
    ));
    for (at, byte) in [(0, 0), (4, 1), (5, 2), (16, 2), (54, 32)] {
        let mut bad = file.clone();
        bad[at] = byte;
        assert!(
            matches!(
                probe_layout(&bad.as_slice(), Riscv64),
                Err(ImageError::Invalid(InvalidImage::Header))
            ),
            "header byte {at}"
        );
    }
    let mut bad = file;
    Le::write_u64(&mut bad[32..], u64::MAX);
    assert!(matches!(
        probe_layout(&bad.as_slice(), Riscv64),
        Err(ImageError::Invalid(InvalidImage::Truncated))
    ));
}

#[test]
fn requires_disjoint_loads_at_the_link_base_without_an_interpreter() {
    let mut shifted = valid_file(Riscv64);
    for at in [
        TEXT_PH + 16,
        DATA_PH + 16,
        NOTE_PH + 16,
        DYNAMIC_PH + 16,
        DATA + 8,
        SYMTAB + 32,
        SYMTAB + 56,
    ] {
        let address = Le::read_u64(&shifted[at..]);
        Le::write_u64(&mut shifted[at..], address + 0x1000);
    }
    assert!(matches!(
        probe_layout(&shifted.as_slice(), Riscv64),
        Err(ImageError::Invalid(InvalidImage::Segment))
    ));
    for (field, value) in [
        (TEXT_PH + 16, 0x8020_0000),
        (TEXT_PH + 40, 0x201),
        (DATA_PH + 40, 0x100),
        (TEXT_PH + 48, 3),
        (DATA_PH + 8, DATA as u64 + 1),
        (DATA_PH + 40, u64::MAX),
        (DYNAMIC_PH, 3),
    ] {
        let mut file = valid_file(Riscv64);
        Le::write_u64(&mut file[field..], value);
        assert!(
            matches!(
                probe_layout(&file.as_slice(), Riscv64),
                Err(ImageError::Invalid(InvalidImage::Segment))
            ),
            "field {field:#x}"
        );
    }
}

#[test]
fn requires_exactly_one_compatible_note_without_cold_entry_fallback() {
    for (at, byte) in [
        (NOTE + 8, 0),
        (DESC, 0),
        (DESC + 4, 2),
        (DESC + 6, 23),
        (DESC + 8, 183),
        (DESC + 10, 0),
        (DESC + 10, 3),
        (DESC + 20, 2),
    ] {
        let mut file = valid_file(Riscv64);
        file[at] = byte;
        assert!(
            matches!(
                probe_layout(&file.as_slice(), Riscv64),
                Err(ImageError::Invalid(InvalidImage::Note))
            ),
            "note byte {at:#x}"
        );
    }
    let mut missing = valid_file(Riscv64);
    Le::write_u32(&mut missing[NOTE_PH..], 0);
    assert!(matches!(
        probe_layout(&missing.as_slice(), Riscv64),
        Err(ImageError::Invalid(InvalidImage::Note))
    ));
    let mut duplicate = valid_file(Riscv64);
    // Keep PT_DYNAMIC intact so a missing dynamic table cannot mask this error.
    duplicate.copy_within(NOTE_PH..NOTE_PH + 56, DYNAMIC_PH + 56);
    Le::write_u16(&mut duplicate[56..], 5);
    assert!(matches!(
        probe_layout(&duplicate.as_slice(), Riscv64),
        Err(ImageError::Invalid(InvalidImage::Note))
    ));
}

#[test]
fn rejects_an_unpadded_tail_even_after_a_valid_note() {
    let mut file = valid_file(Riscv64);
    let tail = NOTE + 48;
    Le::write_u32(&mut file[tail..], 1);
    Le::write_u32(&mut file[tail + 4..], 30);
    Le::write_u32(&mut file[tail + 8..], 1);
    Le::write_u64(&mut file[NOTE_PH + 32..], 48 + 47);
    assert!(matches!(
        probe_layout(&file.as_slice(), Riscv64),
        Err(ImageError::Invalid(InvalidImage::Note))
    ));
}

#[test]
fn first_instruction_must_fit_in_the_same_executable_file_range() {
    let mut file = valid_file(Riscv64);
    Le::write_u64(&mut file[DESC + 12..], 0x1fe);
    Le::write_u16(&mut file[TEXT + 0x1fe..], 1);
    let layout = parse(&file, Riscv64).unwrap();
    let mut image = copied_image(&layout, &file);
    assert_eq!(
        layout.validate_image_bytes(&image, PHYS).unwrap().entry,
        PHYS + 0x1fe
    );
    image[0x1fe] = 3;
    assert_eq!(
        layout.validate_image_bytes(&image, PHYS),
        Err(InvalidImage::Entry)
    );
    file[TEXT + 0x1fe] = 3;
    assert!(matches!(
        probe_layout(&file.as_slice(), Riscv64),
        Err(ImageError::Invalid(InvalidImage::Entry))
    ));
    Le::write_u64(&mut file[DESC + 12..], 0x1fc);
    Le::write_u32(&mut file[TEXT + 0x1fc..], 0x13);
    let layout = parse(&file, Riscv64).unwrap();
    assert_eq!(
        layout
            .validate_image_bytes(&copied_image(&layout, &file), PHYS)
            .unwrap()
            .entry,
        PHYS + 0x1fc
    );
    file[TEXT + 0x1fc] = 0x1f;
    assert!(matches!(
        probe_layout(&file.as_slice(), Riscv64),
        Err(ImageError::Invalid(InvalidImage::Entry))
    ));

    let mut arm = valid_file(Aarch64);
    Le::write_u64(&mut arm[TEXT_PH + 32..], 0x12); // Last two bytes are BSS.
    assert!(matches!(
        probe_layout(&arm.as_slice(), Aarch64),
        Err(ImageError::Invalid(InvalidImage::Entry))
    ));
    for entry in [0x12, 0x200, u64::MAX] {
        let mut arm = valid_file(Aarch64);
        Le::write_u64(&mut arm[DESC + 12..], entry);
        assert!(matches!(
            probe_layout(&arm.as_slice(), Aarch64),
            Err(ImageError::Invalid(InvalidImage::Entry))
        ));
    }
}

#[cfg(feature = "x86_64-elf")]
#[test]
fn x86_64_decodes_the_first_instruction_within_its_executable_file_range() {
    let mut file = valid_file(Architecture::X86_64);
    Le::write_u64(&mut file[DESC + 12..], 0x1ff);
    file[TEXT + 0x1ff] = 0x90;
    let layout = parse(&file, Architecture::X86_64).unwrap();
    let mut image = copied_image(&layout, &file);
    assert_eq!(
        layout.validate_image_bytes(&image, PHYS).unwrap().entry,
        PHYS + 0x1ff
    );
    image[0x1ff] = 0x66;
    assert_eq!(
        layout.validate_image_bytes(&image, PHYS),
        Err(InvalidImage::Entry)
    );
    file[TEXT + 0x1ff] = 0x66;
    file[DATA] = 0x90;
    assert!(matches!(
        probe_layout(&file.as_slice(), Architecture::X86_64),
        Err(ImageError::Invalid(InvalidImage::Entry))
    ));
}

#[cfg(not(feature = "x86_64-elf"))]
#[test]
fn rejects_x86_64_when_decoding_is_disabled() {
    let valid = valid_file(Architecture::X86_64);
    for file in [valid.as_slice(), &[]] {
        assert!(matches!(
            probe_layout(&file, Architecture::X86_64),
            Err(ImageError::Invalid(InvalidImage::UnsupportedArchitecture))
        ));
    }
}

#[test]
fn defers_dynamic_checks_and_accepts_trailing_bytes() {
    let mut file = valid_file(Riscv64);
    Le::write_u64(&mut file[DYNAMIC_PH + 32..], 68);
    Le::write_u64(&mut file[DYNAMIC_PH + 40..], 68);
    file[DATA + 64..DATA + 68].fill(0xaa);
    let layout = parse(&file, Riscv64).unwrap();
    assert_eq!(
        layout
            .validate_image_bytes(&copied_image(&layout, &file), PHYS)
            .unwrap()
            .rela_len,
        48
    );
    for (field, value) in [
        (8, LINK_BASE + 0x5000),
        (8, RELA_VADDR + 1),
        (8, LINK_BASE + 0x3f8),
        (24, 25),
        (40, 16),
        (48, 1), // Missing DT_NULL, despite complete RELA tags.
    ] {
        let mut bad = file.clone();
        Le::write_u64(&mut bad[DATA + field..], value);
        let source = bad.as_slice();
        let probe = probe_layout(&source, Riscv64).unwrap();
        assert!(matches!(
            probe.finalize(),
            Err(ImageError::Invalid(InvalidImage::Dynamic))
        ));
    }
}

#[test]
fn dynamic_tags_must_come_from_the_declared_load_mapping() {
    let mut file = valid_file(Riscv64);
    file.copy_within(DATA..DATA + 64, DATA + 0x80);
    Le::write_u64(&mut file[DYNAMIC_PH + 8..], (DATA + 0x80) as u64);
    let source = file.as_slice();
    let probe = probe_layout(&source, Riscv64).unwrap();
    assert!(matches!(
        probe.finalize(),
        Err(ImageError::Invalid(InvalidImage::Dynamic))
    ));
}

#[test]
fn requires_unique_linker_symbols_agreeing_with_dynamic_range() {
    for (field, value) in [
        (SYMTAB + 24, 1), // Correct name and value, but SHN_UNDEF.
        (SYMTAB + 56, RELA_VADDR + 32),
        (SYMTAB + 32, RELA_VADDR + 8),
        (SYMTAB, 1 | (0xfff1_u64 << 48)), // Duplicate defined begin symbol.
        (SYMTAB + 48, 0),
        (SHDRS + 64 + 40, 3),
    ] {
        let mut file = valid_file(Riscv64);
        Le::write_u64(&mut file[field..], value);
        let source = file.as_slice();
        let probe = probe_layout(&source, Riscv64).unwrap();
        assert!(
            matches!(
                probe.finalize(),
                Err(ImageError::Invalid(InvalidImage::Symbols))
            ),
            "symbol field {field:#x}"
        );
    }
}

#[test]
fn resolves_a_name_spanning_two_string_table_reads() {
    let mut file = valid_file(Riscv64);
    let names = file[STRTAB..STRTAB + 33].to_vec();
    let offset = file.len();
    let padding = 65536 - 8;
    file.resize(offset + padding, 0);
    file.extend_from_slice(&names);
    file[offset + padding] = b'x'; // The begin symbol uses a shared suffix.
    Le::write_u64(&mut file[SHDRS + 128 + 24..], offset as u64);
    Le::write_u64(
        &mut file[SHDRS + 128 + 32..],
        (padding + names.len()) as u64,
    );
    Le::write_u32(&mut file[SYMTAB + 24..], padding as u32 + 1);
    Le::write_u32(&mut file[SYMTAB + 48..], padding as u32 + 18);
    let layout = parse(&file, Riscv64).unwrap();
    assert_eq!(
        layout
            .validate_image_bytes(&copied_image(&layout, &file), PHYS)
            .unwrap()
            .rela_start,
        PHYS + 0x300
    );
}

#[test]
fn rejects_invalid_physical_placement_and_short_copies() {
    let file = valid_file(Riscv64);
    let layout = parse(&file, Riscv64).unwrap();
    let image = copied_image(&layout, &file);
    assert_eq!(
        layout.validate_image_bytes(&image, PHYS + 1),
        Err(InvalidImage::Entry)
    );
    assert_eq!(
        layout.validate_image_bytes(&image, PHYS + 8),
        Err(InvalidImage::Placement)
    );
    assert_eq!(
        layout.validate_image_bytes(&image, PHYS + 2),
        Err(InvalidImage::Placement)
    );
    assert_eq!(
        layout.validate_image_bytes(&image, u64::MAX - 15),
        Err(InvalidImage::Placement)
    );
    assert_eq!(
        layout.validate_image_bytes(&image[..0x5ff], PHYS),
        Err(InvalidImage::Truncated)
    );
}

#[test]
fn only_symbol_free_relative_writes_inside_writable_memory_may_touch_the_copy() {
    let file = valid_file(Riscv64);
    let layout = parse(&file, Riscv64).unwrap();
    let mut image = copied_image(&layout, &file);
    for address in [
        LINK_BASE + 0x10,
        RELA_VADDR,
        RELA_VADDR + 40,
        LINK_BASE + 0x501,
        LINK_BASE + 0x600,
        LINK_BASE - 8,
        u64::MAX,
    ] {
        Le::write_u64(&mut image[RELA..], address);
        assert_eq!(
            layout.validate_image_bytes(&image, PHYS),
            Err(InvalidImage::Relocation),
            "write at {address:#x}"
        );
    }
    Le::write_u64(&mut image[RELA..], LINK_BASE + 0x5f8);
    assert_eq!(
        layout.validate_image_bytes(&image, PHYS).unwrap().rela_len,
        48
    );
    for info in [1027, (1 << 32) | 3] {
        Le::write_u64(&mut image[RELA + 8..], info);
        assert_eq!(
            layout.validate_image_bytes(&image, PHYS),
            Err(InvalidImage::Relocation)
        );
    }
}

#[test]
fn rejects_a_write_straddling_writable_bss_and_a_reserved_gap() {
    let mut file = valid_file(Riscv64);
    Le::write_u64(&mut file[DATA_PH + 40..], 0x304);
    // A later load keeps the complete write inside the image span, but only
    // four bytes of it belong to the writable segment.
    phdr(
        &mut file,
        DYNAMIC_PH + 56,
        1,
        6,
        [0, LINK_BASE + 0x580, 0, 0x80, 8],
    );
    Le::write_u16(&mut file[56..], 5);
    let layout = parse(&file, Riscv64).unwrap();
    let mut image = copied_image(&layout, &file);
    assert_eq!(
        layout.validate_image_bytes(&image, PHYS),
        Err(InvalidImage::Relocation)
    );
    Le::write_u64(&mut image[RELA..], LINK_BASE + 0x4f8);
    assert_eq!(
        layout.validate_image_bytes(&image, PHYS).unwrap().entry,
        PHYS + 0x10
    );
}

#[test]
fn preserves_reader_failures_during_the_deferred_scan() {
    struct Source(Vec<u8>);
    impl ImageReader for Source {
        type Error = u64;

        fn file_size(&self) -> u64 {
            self.0.len() as u64
        }

        fn read_exact_at(&self, offset: u64, dst: &mut [u8]) -> Result<(), Self::Error> {
            if offset == SYMTAB as u64 {
                return Err(offset);
            }
            self.0
                .as_slice()
                .read_exact_at(offset, dst)
                .map_err(|_| offset)
        }
    }
    let reader = Source(valid_file(Riscv64));
    let probe = probe_layout(&reader, Riscv64).unwrap();
    assert!(matches!(probe.finalize(), Err(ImageError::Read(at)) if at == SYMTAB as u64));
}

#[cfg(feature = "x86_64-elf")]
#[test]
fn x86_acpi_requires_an_explicit_matching_receiver() {
    use someboot::kernel_image::probe_x86_acpi;

    let mut file = valid_file(Architecture::X86_64);
    for abi in [1, 4, 0x8000_0005] {
        Le::write_u32(&mut file[DESC + 20..], abi);
        assert!(matches!(
            probe_x86_acpi(&file.as_slice()),
            Err(ImageError::Invalid(InvalidImage::Note))
        ));
    }
    Le::write_u32(&mut file[DESC + 20..], 0x8000_0004);
    assert!(matches!(
        probe_layout(&file.as_slice(), Architecture::X86_64),
        Err(ImageError::Invalid(InvalidImage::Note))
    ));
    let (_, placement) = probe_x86_acpi(&file.as_slice())
        .unwrap()
        .prepare(|span, _| Ok((PHYS, vec![0; span as usize])))
        .unwrap();
    assert_eq!(placement.entry, PHYS + 0x10);

    Le::write_u16(&mut file[DESC + 10..], 3);
    assert!(matches!(
        probe_x86_acpi(&file.as_slice()),
        Err(ImageError::Invalid(InvalidImage::Note))
    ));
}
