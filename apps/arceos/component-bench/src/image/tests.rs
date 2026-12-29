//! Exercise the real cross-built bytes on the host without executing them.

extern crate alloc;

use object::{
    LittleEndian as LE, elf,
    read::elf::{FileHeader, ProgramHeader},
};

use self::alloc::vec;
use crate::{
    benchmark::MODULES,
    image::{Header, Image, PAGE},
};

static ELF: &[u8] = MODULES[0].elf;
const ABI: &[u8; 8] = MODULES[0].abi;

#[test]
fn each_embedded_pie_is_rebased_copied_and_zero_filled_each_time() {
    for module in MODULES {
        let image = Image::parse(module.elf, module.abi).unwrap();
        check_image(&image, module.abi);
    }
}

fn check_image(image: &Image<'_>, abi: &[u8; 8]) {
    let [_, text, relro, bss] = image.pages();
    assert!(text.contains(&image.entry));
    assert_eq!(image.relocations.len(), 2);
    let table = image.relocations[0].r_offset.get(LE) as usize - 8;
    assert!(relro.contains(&table));
    let code = &image.segments[1];
    let mut memory = vec![0; image.size()];
    for base in [0x10000, 0xffff_8000_0000_0000] {
        memory.fill(0xff);
        image.materialize(&mut memory, base).unwrap();
        assert_eq!(
            &memory[code.offset..code.offset + code.data.len()],
            code.data
        );
        assert!(memory[bss.clone()].iter().all(|&byte| byte == 0));
        assert_eq!(&memory[table..table + 8], abi);
        let callbacks = image.interface(&memory, base, base + table).unwrap();
        for (ptr, rela) in callbacks.into_iter().zip(image.relocations) {
            assert_eq!(ptr, base + rela.r_addend.get(LE) as usize);
            assert!(text.contains(&(ptr - base)));
        }
    }
}

#[test]
fn cannot_substitute_another_valid_module_or_relabel_the_interface() {
    for module in MODULES {
        for other in MODULES {
            if module.name == other.name {
                continue;
            }
            assert!(Image::parse(module.elf, other.abi).is_err());
            let image = Image::parse(module.elf, module.abi).unwrap();
            let mut memory = vec![0; image.size()];
            image.materialize(&mut memory, PAGE).unwrap();
            let table = image.segments[2].offset;
            memory[table..table + 8].copy_from_slice(other.abi);
            assert!(image.interface(&memory, PAGE, PAGE + table).is_err());
        }
    }
}

#[test]
fn wrong_elf_identity_and_truncated_data_fail() {
    for offset in [0, 4, 5, 16, 18] {
        let mut bytes = ELF.to_vec();
        bytes[offset] ^= 1;
        assert!(Image::parse(&bytes, ABI).is_err());
    }
    assert!(Image::parse(&ELF[..63], ABI).is_err());
    assert!(Image::parse(&ELF[..ELF.len() / 2], ABI).is_err());
}

#[test]
fn entry_requires_a_complete_aligned_instruction_in_file_backed_text() {
    let image = Image::parse(ELF, ABI).unwrap();
    for offset in [
        0,
        image.entry + 1,
        image.entry + 4,
        image.segments[1].end,
        image.relocations[0].r_addend.get(LE) as usize,
        usize::MAX,
    ] {
        let mut bytes = ELF.to_vec();
        bytes[24..32].copy_from_slice(&offset.to_le_bytes());
        assert!(Image::parse(&bytes, ABI).is_err());
    }
}

#[test]
fn reject_writable_text_overlapping_pages_and_unsupported_dynamic_tags() {
    let headers = Header::parse(ELF)
        .unwrap()
        .program_headers(LE, ELF)
        .unwrap();
    let text = headers
        .iter()
        .find(|p| p.p_type(LE) == elf::PT_LOAD && p.p_flags(LE).contains(elf::PF_X))
        .unwrap();
    let offset = core::ptr::from_ref(text) as usize - ELF.as_ptr() as usize;
    let mut bytes = ELF.to_vec();
    bytes[offset + 4] |= elf::PF_W.0 as u8;
    assert!(Image::parse(&bytes, ABI).is_err());

    let mut bytes = ELF.to_vec();
    let vaddr = text.p_vaddr(LE) % PAGE as u64;
    bytes[offset + 16..offset + 24].copy_from_slice(&vaddr.to_le_bytes());
    assert!(Image::parse(&bytes, ABI).is_err());

    let dynamic = headers
        .iter()
        .find(|p| p.p_type(LE) == elf::PT_DYNAMIC)
        .unwrap();
    let offset = dynamic.p_offset(LE) as usize;
    let mut bytes = ELF.to_vec();
    bytes[offset..offset + 8].copy_from_slice(&elf::DT_NEEDED.0.to_le_bytes());
    assert!(Image::parse(&bytes, ABI).is_err());
}

#[test]
fn malformed_rela_cannot_patch_text_or_resolve_external_symbols() {
    let image = Image::parse(ELF, ABI).unwrap();
    let rela = image.relocations.as_ptr() as usize - ELF.as_ptr() as usize;
    let shutdown = &image.relocations[1];
    for (field, value) in [
        (0, image.entry),                        // target in text
        (0, usize::MAX),                         // offset overflow
        (0, shutdown.r_offset.get(LE) as usize), // duplicate slot
        (8, 0),                                  // wrong relocation type
        (8, 1 << 32 | 1027),                     // non-zero symbol
        (16, 0),                                 // addend outside text
        (16, image.entry),                       // callable, but wrong function
        (16, shutdown.r_addend.get(LE) as usize),
    ] {
        let mut bytes = ELF.to_vec();
        bytes[rela + field..rela + field + 8].copy_from_slice(&value.to_le_bytes());
        assert!(Image::parse(&bytes, ABI).is_err());
    }
}

#[test]
fn bad_mapping_and_forged_interface_fail() {
    let image = Image::parse(ELF, ABI).unwrap();
    let mut memory = vec![0; image.size()];
    for base in [0, 1, usize::MAX - PAGE + 1] {
        assert!(image.materialize(&mut memory, base).is_err());
    }
    assert!(image.materialize(&mut memory[1..], PAGE).is_err());
    image.materialize(&mut memory, PAGE).unwrap();
    let slot = image.relocations[0].r_offset.get(LE) as usize;
    let address = PAGE + slot - 8;
    for invalid in [0, address + 1, PAGE + image.entry, usize::MAX] {
        assert!(image.interface(&memory, PAGE, invalid).is_err());
    }
    memory[slot - 8] ^= 1;
    assert!(image.interface(&memory, PAGE, address).is_err());
    memory[slot - 8] ^= 1;
    memory[slot..slot + 8].copy_from_slice(&(PAGE + image.entry).to_le_bytes());
    assert!(image.interface(&memory, PAGE, address).is_err());
}
