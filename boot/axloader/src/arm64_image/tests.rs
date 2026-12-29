use alloc::{vec, vec::Vec};

use super::*;

fn synthetic_image(text_offset: u64, image_size: u64, flags: u64, res5: u32) -> Vec<u8> {
    let mut buf = vec![0u8; 128];
    // NOP + placeholder BL instruction.
    buf[0x00..0x04].copy_from_slice(&0xd503_201fu32.to_le_bytes());
    buf[0x04..0x08].copy_from_slice(&0x9400_0010u32.to_le_bytes());
    buf[0x08..0x10].copy_from_slice(&text_offset.to_le_bytes());
    buf[0x10..0x18].copy_from_slice(&image_size.to_le_bytes());
    buf[0x18..0x20].copy_from_slice(&flags.to_le_bytes());
    buf[0x38..0x3c].copy_from_slice(&IMAGE_MAGIC.to_le_bytes());
    buf[0x3c..0x40].copy_from_slice(&res5.to_le_bytes());
    buf
}

#[test]
fn accepts_someboot_and_linux_relocatable_images() {
    let flags_4k_any = (FLAG_PAGE_SIZE_4K << FLAG_PAGE_SIZE_SHIFT) | FLAG_PHYS_PLACEMENT_ANY;
    let someboot = synthetic_image(0, 0x20_0001, flags_4k_any, 0);
    let parsed = parse_and_validate(&someboot).expect("valid someboot image");
    assert_eq!(parsed.header.text_offset, 0);
    assert_eq!(parsed.header.image_size, 0x20_0001);
    assert_eq!(parsed.allocation_bytes, 0x20_1000);
    assert_eq!(allocation_pages(parsed.allocation_bytes), Ok(0x201));

    let efi_stub = synthetic_image(0x8_0000, 0x10_0000, flags_4k_any, 0x40);
    let parsed = parse_and_validate(&efi_stub).expect("valid EFI-capable image");
    assert_eq!(parsed.header.text_offset, 0x8_0000);
    assert_eq!(parsed.header.res5, 0x40);

    let unspecified_pg = synthetic_image(0, 0x4000, FLAG_PHYS_PLACEMENT_ANY, 0);
    assert!(parse_and_validate(&unspecified_pg).is_ok());
}

#[test]
fn rejects_invalid_and_unsupported_images() {
    let flags_4k_any = (FLAG_PAGE_SIZE_4K << FLAG_PAGE_SIZE_SHIFT) | FLAG_PHYS_PLACEMENT_ANY;
    assert_eq!(
        parse_and_validate(&[0u8; 63]),
        Err(Arm64ImageError::TruncatedHeader)
    );
    assert_eq!(
        parse_and_validate(b"\x7fELF\x02\x01"),
        Err(Arm64ImageError::UnexpectedElf)
    );
    assert_eq!(
        parse_and_validate(&[0x1f, 0x8b, 0x08, 0x00]),
        Err(Arm64ImageError::CompressedImage)
    );

    let mut bad_magic = synthetic_image(0, 0x4000, flags_4k_any, 0);
    bad_magic[0x38] ^= 0xff;
    assert_eq!(
        parse_and_validate(&bad_magic),
        Err(Arm64ImageError::InvalidMagic)
    );

    let mut zero_entry = synthetic_image(0, 0x4000, flags_4k_any, 0);
    zero_entry[0..8].fill(0);
    assert_eq!(
        parse_and_validate(&zero_entry),
        Err(Arm64ImageError::EmptyEntryStub)
    );

    assert_eq!(
        parse_and_validate(&synthetic_image(0, 0x4000, flags_4k_any | FLAG_BE, 0)),
        Err(Arm64ImageError::UnsupportedEndianness)
    );
    assert_eq!(
        parse_and_validate(&synthetic_image(
            0,
            0x4000,
            (2 << FLAG_PAGE_SIZE_SHIFT) | FLAG_PHYS_PLACEMENT_ANY,
            0,
        )),
        Err(Arm64ImageError::UnsupportedPageSize)
    );
    assert_eq!(
        parse_and_validate(&synthetic_image(
            0,
            0x4000,
            FLAG_PAGE_SIZE_4K << FLAG_PAGE_SIZE_SHIFT,
            0,
        )),
        Err(Arm64ImageError::NotRelocatable)
    );
    assert_eq!(
        parse_and_validate(&synthetic_image(0, 0, flags_4k_any, 0)),
        Err(Arm64ImageError::ZeroImageSize)
    );
    assert_eq!(
        parse_and_validate(&synthetic_image(0, 64, flags_4k_any, 0)),
        Err(Arm64ImageError::ImageSizeSmallerThanFile)
    );
    assert_eq!(
        parse_and_validate(&synthetic_image(0x800, 0x4000, flags_4k_any, 0)),
        Err(Arm64ImageError::InvalidTextOffset)
    );
    assert_eq!(
        parse_and_validate(&synthetic_image(IMAGE_ALIGNMENT, 0x4000, flags_4k_any, 0)),
        Err(Arm64ImageError::InvalidTextOffset)
    );
    assert_eq!(
        parse_and_validate(&synthetic_image(0x1000, u64::MAX, flags_4k_any, 0)),
        Err(Arm64ImageError::AddressOverflow)
    );
}

#[test]
fn validates_common_window_and_disjoint_ranges() {
    let win = 1u64 << 40;
    assert_eq!(
        check_common_window(
            0x4020_0000,
            0x10_0000,
            0,
            Some((0x4040_0000, 0x2000)),
            0x4050_0000,
            0x1000,
            win,
        ),
        Ok(())
    );
    assert_eq!(
        check_common_window(
            0x4028_0000,
            0x10_0000,
            0x8_0000,
            Some((0x4038_0000, 0x2000)),
            0x4038_2000,
            0x1000,
            win,
        ),
        Ok(())
    );
    assert_eq!(
        check_common_window(0x4020_1000, 0x10_0000, 0, None, 0x4050_0000, 0x1000, win),
        Err(Arm64ImageError::InvalidKernelPlacement)
    );
    assert_eq!(
        check_common_window(0x4020_0000, 0x10_0000, 0, None, 0x4050_0004, 0x1000, win),
        Err(Arm64ImageError::MisalignedDtb)
    );
    assert_eq!(
        check_common_window(
            0x4020_0000,
            0x10_0000,
            0,
            None,
            0x4050_0000,
            MAX_DTB_SIZE as u64 + 1,
            win,
        ),
        Err(Arm64ImageError::InvalidDtb)
    );
    assert_eq!(
        check_common_window(
            0x4020_0000,
            0x10_0000,
            0,
            Some((0x402f_f000, 0x2000)),
            0x4050_0000,
            0x1000,
            win,
        ),
        Err(Arm64ImageError::OverlappingRanges)
    );
    assert_eq!(
        check_common_window(
            0x4020_0000,
            0x10_0000,
            0,
            Some((win - 0x1000, 0x2000)),
            0x4050_0000,
            0x1000,
            win,
        ),
        Err(Arm64ImageError::OutsideAddressWindow)
    );
    assert_eq!(
        effective_load_end(u64::MAX - 0x1000, 0x2000),
        Err(Arm64ImageError::AddressOverflow)
    );
}

#[test]
fn validates_cmdline_and_chosen_filter() {
    assert_eq!(validate_cmdline(""), Ok(()));
    assert_eq!(validate_cmdline("console=ttyS2,1500000 earlycon"), Ok(()));
    assert_eq!(
        validate_cmdline("a\nb"),
        Err(Arm64ImageError::InvalidCommandLine)
    );
    assert_eq!(
        validate_cmdline("a\0b"),
        Err(Arm64ImageError::InvalidCommandLine)
    );
    assert_eq!(
        validate_cmdline(&"x".repeat(MAX_CMDLINE_BYTES + 1)),
        Err(Arm64ImageError::InvalidCommandLine)
    );

    assert!(is_loader_chosen_property("bootargs"));
    assert!(is_loader_chosen_property("linux,initrd-start"));
    assert!(is_loader_chosen_property("linux,initrd-end"));
    assert!(is_loader_chosen_property("rng-seed"));
    assert!(is_loader_chosen_property("kaslr-seed"));
    assert!(is_loader_chosen_property("linux,uefi-system-table"));
    assert!(is_loader_chosen_property("axloader,token"));
    assert!(!is_loader_chosen_property("stdout-path"));
}

#[test]
fn computes_identity_indices_and_hardware_helpers() {
    assert_eq!(
        identity_pt_indices_for_levels(0x0040_2010_0000, 48, &[9, 9, 9, 9]),
        Ok([0, 256, 256, 256])
    );
    assert_eq!(
        identity_pt_indices_for_levels(0x0000_ffff_ffff_f000, 48, &[9, 9, 9, 9]),
        Ok([511, 511, 511, 511])
    );
    assert_eq!(
        identity_pt_indices_for_levels(0x0000_0080_0000_1000, 40, &[9, 9, 9, 9]),
        Ok([1, 0, 0, 1])
    );
    assert_eq!(
        identity_pt_indices_for_levels(0x1000, 48, &[9, 9, 9]),
        Err(Arm64ImageError::InvalidIdentityTableAddress)
    );
    assert_eq!(
        identity_pt_indices_for_levels(0x1000, 48, &[10, 9, 9, 9]),
        Err(Arm64ImageError::InvalidIdentityTableAddress)
    );
    assert_eq!(
        identity_pt_indices_for_levels(0x0040_2010_1001, 48, &[9, 9, 9, 9]),
        Err(Arm64ImageError::InvalidIdentityTableAddress)
    );
    assert_eq!(
        identity_pt_indices_for_levels(0x0100_0000_0000, 40, &[9, 9, 9, 9]),
        Err(Arm64ImageError::OutsideAddressWindow)
    );
    assert_eq!(
        identity_pt_indices_for_levels(0x1000, 39, &[9, 9, 9, 9]),
        Err(Arm64ImageError::InvalidIdentityTableAddress)
    );

    // Slot 0 = Device-nGnRE (0x04), slot 1 = Normal WB RW-Alloc (0xff).
    assert_eq!(mair_attr_at(0x0000_0000_0000_ff04, 0), Some(0x04));
    assert_eq!(
        mair_attr_at(0x0000_0000_0000_ff04, 1),
        Some(NORMAL_WB_RW_ALLOC_MAIR_ATTR)
    );
    assert_eq!(mair_attr_at(0x0000_0000_0000_ff04, 8), None);
}
