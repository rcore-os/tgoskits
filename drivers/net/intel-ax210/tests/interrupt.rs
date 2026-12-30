//! Exercise the handoff between a masked queue and the control future.
use std::{ptr::NonNull, sync::Arc};

use intel_ax210::gen3::{BOOT_BYTES, ScanInterrupt};
use mmio_api::{MapError, MmioAddr, MmioOp, MmioRaw};

struct Window;

impl MmioOp for Window {
    fn ioremap(&self, addr: MmioAddr, size: usize) -> Result<MmioRaw, MapError> {
        assert_eq!(size, BOOT_BYTES);
        let registers = Box::leak(Box::new([0u32; BOOT_BYTES / 4]));
        // SAFETY: Each synthetic BAR owns a distinct aligned, initialized
        // allocation with process lifetime, exactly covering the requested size.
        Ok(unsafe { MmioRaw::new(addr, NonNull::from(registers).cast(), size) })
    }

    fn iounmap(&self, _: &MmioRaw) {}
}

#[test]
fn owner_rearm_preserves_one_notice_until_consumed() {
    const RX: u32 = 1 << 31;
    const CAUSE: usize = 8;
    const MASK: usize = 12;
    mmio_api::init(&Window);
    let bar = Arc::new(mmio_api::ioremap(0usize.into(), BOOT_BYTES).unwrap());
    let irq = ScanInterrupt::new(bar.clone()).unwrap();
    assert!(!irq.rearm_control());
    assert!(!irq.handle());
    assert!(!irq.take_notice());
    bar.write(CAUSE, RX.to_le());
    assert!(irq.handle());
    assert!(!irq.handle());
    // The queue may quiesce and rearm before the control step runs.
    irq.disarm();
    assert!(irq.rearm_control());
    assert_eq!(bar.read::<u32>(MASK), 0);
    assert!(irq.take_notice());
    assert!(!irq.take_notice());
    bar.write(CAUSE, 0u32);
    assert!(!irq.rearm_control());
    // A firmware fault may arrive without any new RX descriptors.
    let errors = (1u32 << 25) | (1 << 29);
    assert_eq!(bar.read::<u32>(MASK), (RX | errors).to_le());
    for fault in [1u32 << 25, 1 << 29] {
        bar.write(CAUSE, fault.to_le());
        assert!(irq.handle());
        assert_eq!(bar.read::<u32>(MASK), 0);
        assert_eq!(bar.read::<u32>(CAUSE), fault.to_le());
        assert!(!irq.handle());
        assert!(irq.take_notice());
        assert!(!irq.take_notice());
        bar.write(CAUSE, 0u32);
        assert!(!irq.rearm_control());
    }
    irq.disarm();
    bar.write(CAUSE, RX.to_le());
    assert!(!irq.handle());
    assert!(!irq.take_notice());
}
