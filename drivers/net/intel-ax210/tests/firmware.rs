use intel_ax210::firmware::{FirmwareError, calibration, candidates, runtime};

fn record(bytes: &mut Vec<u8>, kind: u32, words: &[u32]) {
    bytes.extend(kind.to_le_bytes());
    bytes.extend((words.len() as u32 * 4).to_le_bytes());
    bytes.extend(words.iter().flat_map(|word| word.to_le_bytes()));
}

#[test]
fn runtime_preserves_loader_and_group_order() {
    let mut image = vec![0; 88];
    image[4..8].copy_from_slice(b"IWL\n");
    image[72] = 72;
    record(&mut image, 58, &[0x010d0042, 0, 0]);
    record(&mut image, 52, &[17]);
    for (addr, value) in [
        (0, 1),
        (4, 2),
        (0xffff_cccc, 0),
        (0, 3),
        (0xaaaa_bbbb, 0),
        (0, 4),
    ] {
        record(&mut image, 19, &[addr, value]);
    }
    let rt = runtime(&image).unwrap();
    assert_eq!(rt.loader, 17u32.to_le_bytes());
    assert_eq!(rt.sections.each_ref().map(|s| s.blocks().len()), [2, 1, 1]);
    assert_eq!(
        rt.sections
            .iter()
            .flat_map(|s| s.blocks())
            .map(|b| b[0])
            .collect::<Vec<_>>(),
        [1, 2, 3, 4]
    );
    assert!(matches!(
        runtime(&image[..image.len() - 1]),
        Err(FirmwareError::Truncated)
    ));
    assert_eq!(rt.tx_response_version, None);
    let mut versioned = image.clone();
    record(&mut versioned, 48, &[0x060a001c, 0x070a011c, 0x0405011d]);
    assert_eq!(runtime(&versioned).unwrap().tx_response_version, Some(7));
    record(&mut versioned, 48, &[0x060a011c]);
    assert!(matches!(runtime(&versioned), Err(FirmwareError::Layout)));
    let mut oversized = image.clone();
    // SEC_RT includes the four-byte destination in addition to its 32 KiB payload.
    record(&mut oversized, 19, &[0; 8194]);
    assert!(matches!(runtime(&oversized), Err(FirmwareError::Layout)));
    record(&mut image, 19, &[0; 8193]);
    assert_eq!(
        runtime(&image).unwrap().sections[2].blocks()[1].len(),
        32768
    );
    record(&mut image, 19, &[0xffff_cccc, 0]);
    assert!(matches!(runtime(&image), Err(FirmwareError::Layout)));
}

#[test]
fn calibration_requires_one_matching_radio_and_full_alive_sku() {
    let mut pnvm = Vec::new();
    let mut alive = [0u8; 128];
    alive[..2].copy_from_slice(&0xcafe_u16.to_le_bytes());
    alive[124] = 7;
    for (radio, sku) in [(0x010d0042, 6), (0x010c0042, 7)] {
        record(&mut pnvm, 64, &[0, 0, sku]);
        record(&mut pnvm, 58, &[radio, 0, 0]);
        record(&mut pnvm, 19, &[0, sku]);
    }
    assert!(matches!(
        calibration(&pnvm, &alive),
        Err(FirmwareError::Calibration)
    ));
    let start = pnvm.len();
    record(&mut pnvm, 64, &[0, 0, 7]);
    record(&mut pnvm, 58, &[0x010d0042, 0, 0]);
    record(&mut pnvm, 19, &[0, 42]);
    record(&mut pnvm, 19, &[0xdddd_eeee]);
    record(&mut pnvm, 19, &[4, 43]);
    assert_eq!(candidates(&pnvm).unwrap(), 2);
    let selected = calibration(&pnvm, &alive).unwrap();
    assert_eq!(
        selected.blocks(),
        &[&42u32.to_le_bytes()[..], &43u32.to_le_bytes()[..]]
    );
    assert!(calibration(&pnvm, &alive[..127]).is_err());
    pnvm.extend_from_within(start..);
    assert!(matches!(
        calibration(&pnvm, &alive),
        Err(FirmwareError::Calibration)
    ));
}
