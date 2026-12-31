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
    assert!(is_phandle_property("phandle"));
    assert!(is_phandle_property("linux,phandle"));
    assert!(!is_phandle_property("compatible"));
}

#[test]
fn enforces_linux_initrd_kernel_32gib_aligned_window() {
    let one_gib = INITRD_WINDOW_ALIGN;
    let thirty_two_gib = INITRD_WINDOW_SIZE;
    let win = 1u64 << 40;

    // Exact 32 GiB span anchored at a 1 GiB boundary passes in both orders.
    assert_eq!(
        check_kernel_initrd_window(
            one_gib,
            0x10_0000,
            one_gib + thirty_two_gib - 0x1000,
            0x1000
        ),
        Ok(())
    );
    assert_eq!(
        check_kernel_initrd_window(
            one_gib + thirty_two_gib - 0x10_0000,
            0x10_0000,
            one_gib,
            0x1000
        ),
        Ok(())
    );

    // Even when total span < 32 GiB, crossing out of the 1 GiB-aligned 32 GiB
    // window must fail closed.
    let k_start = 2 * one_gib - IMAGE_ALIGNMENT;
    let bad_initrd = one_gib + thirty_two_gib;
    assert_eq!(
        check_kernel_initrd_window(k_start, 0x10_0000, bad_initrd, 0x1000),
        Err(Arm64ImageError::OutsideAddressWindow)
    );
    assert_eq!(
        check_common_window(
            k_start,
            0x10_0000,
            0,
            Some((bad_initrd, 0x1000)),
            0x4050_0000,
            0x1000,
            win,
        ),
        Err(Arm64ImageError::OutsideAddressWindow)
    );

    // Allocation windows cover the kernel and honor the 32 GiB aligned rule.
    let (primary, fallback) =
        kernel_initrd_allocation_windows(40 * one_gib, 0x20_0000, 80 * one_gib)
            .expect("valid allocation windows");
    assert_eq!(primary, (40 * one_gib, 72 * one_gib));
    assert_eq!(fallback, Some((9 * one_gib, 41 * one_gib)));
    assert_eq!(
        check_kernel_initrd_window(40 * one_gib, 0x20_0000, 9 * one_gib, 0x1000),
        Ok(())
    );
    assert_eq!(
        check_kernel_initrd_window(40 * one_gib, 0x20_0000, 72 * one_gib - 0x1000, 0x1000),
        Ok(())
    );
}

#[test]
fn validates_dtb_cells_compatibility_and_reservations() {
    assert_eq!(validate_cell_count(1), Ok(1));
    assert_eq!(validate_cell_count(2), Ok(2));
    assert_eq!(validate_cell_count(0), Err(Arm64ImageError::InvalidDtb));
    assert_eq!(validate_cell_count(3), Err(Arm64ImageError::InvalidDtb));

    // Encoding respects cell width and rejects narrowing above 4 GiB.
    assert_eq!(
        encode_cells_be(0x4020_0000, 1),
        Ok(0x4020_0000u32.to_be_bytes().to_vec())
    );
    assert_eq!(
        encode_cells_be(0x1_0000_0000, 1),
        Err(Arm64ImageError::AddressOverflow)
    );
    assert_eq!(
        encode_cells_be(0x1_0000_0000, 2),
        Ok(0x1_0000_0000u64.to_be_bytes().to_vec())
    );

    // Transcode /memory reg tuples from (2, 2) to (1, 1) and reject >4 GiB.
    let reg_2_2 = encode_reg_tuples(&[(0x4000_0000, 0x2000_0000)], 2, 2).expect("2,2 reg");
    let decoded = decode_reg_tuples(&reg_2_2, 2, 2).expect("decode 2,2");
    assert_eq!(decoded, vec![(0x4000_0000, 0x2000_0000)]);
    let reg_1_1 = encode_reg_tuples(&decoded, 1, 1).expect("1,1 reg");
    assert_eq!(reg_1_1.len(), 8);
    assert_eq!(decode_reg_tuples(&reg_1_1, 1, 1), Ok(decoded));
    assert_eq!(
        encode_reg_tuples(&[(0x1_0000_0000, 0x1000)], 1, 1),
        Err(Arm64ImageError::AddressOverflow)
    );
    assert_eq!(
        decode_reg_tuples(&[0u8; 6], 1, 1),
        Err(Arm64ImageError::InvalidDtb)
    );

    // Board compatibility requires the most-specific entry to match, so
    // different boards sharing the same SoC compatible are rejected.
    assert_eq!(
        check_board_compatible(
            &["xunlong,orangepi-5-plus", "rockchip,rk3588"],
            &["xunlong,orangepi-5-plus", "rockchip,rk3588"],
        ),
        Ok(())
    );
    assert_eq!(
        check_board_compatible(
            &["xunlong,orangepi-5-plus", "rockchip,rk3588"],
            &["xunlong,orangepi-5-plus"],
        ),
        Ok(())
    );
    assert_eq!(
        check_board_compatible(
            &["xunlong,orangepi-5-plus", "rockchip,rk3588"],
            &["radxa,rock-5b", "rockchip,rk3588"],
        ),
        Err(Arm64ImageError::InvalidDtb)
    );
    assert_eq!(
        check_board_compatible(&["linux,dummy-virt"], &[]),
        Err(Arm64ImageError::InvalidDtb)
    );

    // Reservations reject no-map mismatches and merge memreserve entries.
    assert_eq!(
        check_reserved_memory_conflict(&[(0x10_0000, 0x2000)], true, &[(0x10_1000, 0x2000)], false),
        Err(Arm64ImageError::OverlappingRanges)
    );
    assert_eq!(
        check_reserved_memory_conflict(&[(0x10_0000, 0x2000)], true, &[(0x10_1000, 0x2000)], true),
        Ok(())
    );
    assert_eq!(
        merge_memreserve_entries(
            &[(0x2000, 0x1000), (0, 0)],
            &[(0x2000, 0x1000), (0x8000, 0x4000)],
        ),
        Ok(vec![(0x2000, 0x1000), (0x8000, 0x4000)])
    );
    assert_eq!(
        check_no_overlap_with_ranges(&[(0x4000, 0x1000)], &[(0x4800, 0x1000)]),
        Err(Arm64ImageError::OverlappingRanges)
    );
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
