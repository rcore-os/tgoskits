use super::*;
use crate::region::test_mapping::map;

#[test]
fn mmio_probe_rejects_short_and_misaligned_windows() {
    let short = map(0x1000usize.into(), CONFIG_BASE - 1).unwrap();
    let unaligned = map(0x1001usize.into(), CONFIG_BASE).unwrap();
    // SAFETY: These are exclusive fake MMIO windows.
    assert!(matches!(unsafe { probe(short) }, Err(Error::BadMapping)));
    // SAFETY: The same fake mapper supplied this invalid physical address.
    assert!(matches!(
        unsafe { probe(unaligned) },
        Err(Error::BadMapping)
    ));
}

#[test]
fn legacy_setup_publishes_pfn_and_splits_notify_and_irq_from_control() {
    let mapping = fake_registers(1);
    mapping.write(QUEUE_NUM_MAX, 8u32.to_le());
    let ptr = mapping.as_ptr();
    // SAFETY: This mock window has no concurrent owners or DMA.
    let mut device = unsafe { probe(mapping) }.unwrap();
    assert!(device.legacy());
    assert_eq!(device.negotiate(0, 0), Ok(0));
    let bell = device.prepare_queue(3, 8).unwrap();
    let mut irq = device.take_interrupt().unwrap();
    assert!(matches!(device.take_interrupt(), Err(Error::AlreadyUsed)));
    // SAFETY: The mock does not access DMA; these addresses encode a valid
    // aligned legacy layout and the queue was prepared immediately above.
    unsafe {
        device.enable_queue(
            3,
            8,
            QueueAddresses {
                descriptors: 0x2000u64.into(),
                driver: 0x2080u64.into(),
                device: 0x3000u64.into(),
            },
        );
    }
    assert_eq!(read_register(ptr, GUEST_PAGE_SIZE), PAGE_SIZE as u32);
    assert_eq!(read_register(ptr, QUEUE_ALIGN), PAGE_SIZE as u32);
    assert_eq!(read_register(ptr, QUEUE_PFN), 2);
    assert_eq!(read_register(ptr, QUEUE_READY), 0);
    assert!(matches!(
        device.prepare_queue(3, 8),
        Err(Error::AlreadyUsed)
    ));

    drop(device);
    bell.notify();
    assert_eq!(read_register(ptr, QUEUE_NOTIFY), 3);
    // SAFETY: The live IRQ and bell keep the mapping mapped. This sequential
    // volatile write stands in for the device asserting its IRQ status.
    unsafe {
        ptr.add(INTERRUPT_STATUS)
            .cast::<u32>()
            .write_volatile(0x83u32.to_le())
    };
    assert_eq!(irq.ack(), InterruptStatus::all());
    assert_eq!(read_register(ptr, INTERRUPT_ACK), 3);
}

#[test]
fn direct_dma_refuses_platform_access_before_writing_driver_features() {
    use virtio_spec::DeviceStatus;

    let mapping = fake_registers(2);
    // This flat register fixture returns the same word for both banks.
    // The upper bank offers VERSION_1 and ACCESS_PLATFORM.
    mapping.write(DEVICE_FEATURES, 3u32.to_le());
    mapping.write(DRIVER_FEATURES, u32::MAX);
    let ptr = mapping.as_ptr();
    // SAFETY: The fixture has exclusive storage and performs no DMA.
    let mut device = unsafe { probe(mapping) }.unwrap();
    assert_eq!(device.negotiate(0, 0), Err(Error::Unsupported));
    assert_eq!(read_register(ptr, DRIVER_FEATURES), u32::MAX);
    assert_ne!(
        read_register(ptr, STATUS) as u8 & DeviceStatus::FAILED.bits(),
        0
    );
    assert!(matches!(device.prepare_queue(0, 8), Err(Error::NotReady)));
    assert_eq!(device.finish(), Err(Error::NotReady));
    assert_eq!(
        read_register(ptr, STATUS) as u8 & DeviceStatus::DRIVER_OK.bits(),
        0
    );
}

#[test]
fn modern_start_requires_version_one_and_a_confirmed_stop_before_reuse() {
    let mapping = fake_registers(2);
    let ptr = mapping.as_ptr();
    // SAFETY: The fixture has exclusive storage and performs no DMA.
    let mut device = unsafe { probe(mapping) }.unwrap();
    assert_eq!(device.negotiate(0, 0), Err(Error::Unsupported));
    // SAFETY: The mapping is still owned by the device, and no other
    // accesses occur during this sequential change to the feature bank.
    unsafe {
        ptr.add(DEVICE_FEATURES)
            .cast::<u32>()
            .write_volatile(1u32.to_le())
    };
    assert_eq!(device.negotiate(0, 0), Ok(crate::VERSION_1));
    assert_eq!(device.finish(), Ok(()));
    assert_eq!(device.negotiate(0, 0), Err(Error::AlreadyUsed));
    device.request_reset();
    assert_eq!(device.negotiate(0, 0), Err(Error::AlreadyUsed));
    assert!(device.reset_complete());
    assert_eq!(device.negotiate(0, 0), Ok(crate::VERSION_1));
}

#[test]
fn modern_configuration_checks_width_before_access() {
    let mapping = fake_registers(2);
    mapping.write(CONFIG_BASE, 0x7654_3210u32.to_le());
    // SAFETY: This mock window has no concurrent owners or DMA.
    let mut device = unsafe { probe(mapping) }.unwrap();
    assert!(!device.legacy());
    assert_eq!(device.read_u16(2), Ok(0x7654));
    assert_eq!(device.read_u16(3), Err(Error::InvalidParam));
    assert_eq!(device.read_u32(4), Err(Error::ConfigSpaceTooSmall));
    assert_eq!(device.write_u8(1, 0x56), Ok(()));
    assert_eq!(device.read_u32(0), Ok(0x7654_5610));
}

fn fake_registers(version: u32) -> Mmio {
    let mapping = map(0x1000usize.into(), CONFIG_BASE + 4).unwrap();
    mapping.write(MAGIC, 0x7472_6976u32.to_le());
    mapping.write(VERSION, version.to_le());
    mapping.write(DEVICE_ID, 2u32.to_le());
    mapping
}

fn read_register(ptr: *mut u8, offset: usize) -> u32 {
    // SAFETY: The test uses aligned offsets in its still-live fake mapping.
    u32::from_le(unsafe { ptr.add(offset).cast::<u32>().read_volatile() })
}
