use super::*;
use crate::region::test_mapping::map;

#[test]
fn pci_capabilities_reject_bad_links_and_non_intx_delivery() {
    let mut config = fake_config();
    config[usize::from(COMMAND_STATUS / 4)] = 1 << 4; // Command bit, not the status bit.
    assert!(matches!(read_caps(&config), Err(Error::Unsupported)));

    config = fake_config();
    for bad_next in [0x3c, 0x41, 0x40] {
        config[0x40 / 4] = capability_header(COMMON_CFG, 16, bad_next);
        assert!(matches!(read_caps(&config), Err(Error::InvalidDevice)));
    }
    config = fake_config();
    config[0x64 / 4] = capability_header(ISR_CFG, 16, 0x74);
    config[0x74 / 4] = 0x05 | (1 << 16);
    assert!(matches!(read_caps(&config), Err(Error::Unsupported)));
    config[0x74 / 4] = 0x11 | (1 << 31);
    assert!(matches!(read_caps(&config), Err(Error::Unsupported)));
    // Masking every MSI-X vector does not disable MSI-X delivery mode.
    config[0x74 / 4] = 0x11 | (1 << 30) | (1 << 31);
    assert!(matches!(read_caps(&config), Err(Error::Unsupported)));
    config[0x74 / 4] = 0x11 | (1 << 30);
    assert!(
        read_caps(&config).is_ok(),
        "function mask is not MSI-X enable"
    );
}

#[test]
fn pci_regions_reject_invalid_bar_windows_before_mapping() {
    let mut cfg = fake_config();
    let bars = fake_bars();
    for bad_offset in [2, 0xf0, u32::MAX] {
        cfg[(0x40 + 8) / 4] = bad_offset;
        let cap = read_caps(&cfg).unwrap();
        assert!(matches!(cap.resolve(&bars), Err(Error::BadMapping)));
    }
    cfg = fake_config();
    cfg[(0x64 + 8) / 4] = 0x34; // ISR aliases common registers.
    assert!(matches!(
        read_caps(&cfg).unwrap().resolve(&bars),
        Err(Error::BadMapping)
    ));
    cfg = fake_config();
    cfg[(0x50 + 4) / 4] = 6;
    assert!(matches!(read_caps(&cfg), Err(Error::InvalidDevice)));
    cfg = fake_config();
    cfg[(0x50 + 16) / 4] = 3;
    assert!(matches!(read_caps(&cfg), Err(Error::InvalidDevice)));
}

#[test]
fn pci_shared_memory_checks_the_complete_64_bit_window() {
    let mut cfg = fake_config();
    cfg[0x64 / 4] = capability_header(ISR_CFG, 16, 0x74);
    cfg[0x74 / 4] = capability_header(SHARED_MEMORY_CFG, 24, 0);
    cfg[(0x74 + 4) / 4] = 0x0701; // BAR 1, shared-memory ID 7.
    cfg[(0x74 + 16) / 4] = 1;
    cfg[(0x74 + 20) / 4] = 1;
    let mut bars = fake_bars();
    bars[1] = Some((0x8_0000_0000, 0x2_0000_0000));
    let mut bar_id_reads = 0;
    let caps = Capabilities::read(|off| {
        if off == 0x78 {
            bar_id_reads += 1;
        }
        cfg[usize::from(off / 4)]
    })
    .unwrap();
    assert_eq!(bar_id_reads, 1, "BAR and ID share one config dword");
    assert_eq!(
        caps.shared_memory(&bars, 7),
        Some((0x9_0000_0000, 0x1_0000_0000)),
    );
    cfg[(0x74 + 12) / 4] = 1;
    assert_eq!(read_caps(&cfg).unwrap().shared_memory(&bars, 7), None);
}

#[test]
fn pci_doorbell_validates_final_offset_and_keeps_bar_alive() {
    let caps = read_caps(&fake_config()).unwrap();
    let mut backing = None;
    // SAFETY: The only device in this mock uses the exclusive BAR supplied
    // by the local mapper. It has no real interrupt or DMA activity.
    let mut device = unsafe {
        probe(DeviceType::Block, &caps, &fake_bars(), |addr, len| {
            assert!(backing.is_none(), "one shared BAR must be mapped only once");
            let mapping = map(addr, len)?;
            mapping.write(NUM_QUEUES, 4u16.to_le());
            mapping.write(QUEUE_SIZE, 8u16.to_le());
            mapping.write(QUEUE_NOTIFY_OFF, 4u16.to_le());
            mapping.write(DEVICE_FEATURE, 1u32.to_le()); // Also provides VERSION_1 on page 1.
            backing = Some(mapping.as_ptr());
            Ok(mapping)
        })
    }
    .unwrap();
    let ptr = backing.unwrap();
    device.negotiate(0, 0).unwrap();
    assert!(matches!(device.prepare_queue(3, 8), Err(Error::BadQueue)));
    // SAFETY: The mock presents the last fitting notification offset.
    unsafe {
        ptr.add(QUEUE_NOTIFY_OFF)
            .cast::<u16>()
            .write_volatile(3u16.to_le())
    };
    let bell = device.prepare_queue(3, 8).unwrap();
    let mut irq = device.take_interrupt().unwrap();
    assert_eq!(device.read_u8(0), Err(Error::ConfigSpaceMissing));

    drop(device);
    // SAFETY: The IRQ owns a live view of the BAR. The test injects the ISR
    // value; the fake MMIO does not emulate hardware's read-to-clear behavior.
    unsafe { ptr.add(0x80).write_volatile(2) };
    assert_eq!(irq.ack(), InterruptStatus::DEVICE_CONFIGURATION_INTERRUPT);
    drop(irq);
    bell.notify();
    // SAFETY: The doorbell is now the sole owner retaining the mapping.
    let notified = unsafe { ptr.add(0x46).cast::<u16>().read_volatile() };
    assert_eq!(u16::from_le(notified), 3);
}

fn read_caps(config: &[u32; 64]) -> Result<Capabilities> {
    Capabilities::read(|off| config[usize::from(off / 4)])
}

fn fake_config() -> [u32; 64] {
    let mut config = [0; 64];
    config[usize::from(COMMAND_STATUS / 4)] = 1 << 20;
    config[usize::from(CAP_PTR / 4)] = 0x40;
    config[0x40 / 4] = capability_header(COMMON_CFG, 16, 0x50);
    config[(0x40 + 12) / 4] = COMMON_LEN as u32;
    config[0x50 / 4] = capability_header(NOTIFY_CFG, 20, 0x64);
    config[(0x50 + 8) / 4] = 0x40;
    config[(0x50 + 12) / 4] = 8;
    config[(0x50 + 16) / 4] = 2;
    config[0x64 / 4] = capability_header(ISR_CFG, 16, 0);
    config[(0x64 + 8) / 4] = 0x80;
    config[(0x64 + 12) / 4] = 1;
    config
}

fn capability_header(kind: u8, len: u8, next: u8) -> u32 {
    u32::from_le_bytes([VENDOR_CAP, next, len, kind])
}

fn fake_bars() -> MemoryBars {
    [Some((0x1000, 0x100)), None, None, None, None, None]
}
