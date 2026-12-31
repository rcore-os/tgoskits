//! Exercise the public transport API against an aligned, device-owned BAR.
use std::{ptr::NonNull, sync::Mutex};

use ax_virtio_pci::{ConfigurationAccess, DeviceFunction, Error, Pci};
use mmio_api::{MapError, MmioAddr, MmioOp, MmioRaw};
use virtio_drivers::transport::{DeviceType, Transport};

#[derive(Clone)]
struct Config([u32; 64]);

impl ConfigurationAccess for Config {
    fn read_word(&self, _: DeviceFunction, offset: u8) -> u32 {
        self.0[usize::from(offset) / 4]
    }

    fn write_word(&mut self, _: DeviceFunction, _: u8, _: u32) {
        panic!("the transport must not re-size assigned BARs");
    }

    unsafe fn unsafe_clone(&self) -> Self {
        self.clone()
    }
}

type Page = [u64; 512];
struct Device(Mutex<Option<MmioRaw>>);
static DEVICE: Device = Device(Mutex::new(None));

impl MmioOp for Device {
    fn ioremap(&self, addr: MmioAddr, size: usize) -> Result<MmioRaw, MapError> {
        if addr.as_usize() != 0x1000 || size != size_of::<Page>() {
            return Err(MapError::Invalid);
        }
        let mut mapped = self.0.lock().unwrap();
        if mapped.is_some() {
            return Err(MapError::Busy);
        }
        let ptr = NonNull::from(Box::leak(Box::new([0u64; 512])));
        // SAFETY: one aligned page, owned until the matching unmap below.
        let bar = unsafe { MmioRaw::new(addr, ptr.cast(), size) };
        *mapped = Some(bar.clone());
        Ok(bar)
    }

    fn iounmap(&self, mapping: &MmioRaw) {
        let bar = self.0.lock().unwrap().take().unwrap();
        assert_eq!(bar.as_ptr(), mapping.as_ptr());
        // SAFETY: the final mapping owner is dropping, the device access
        // slot was cleared, and this is the unique allocation from ioremap.
        unsafe { drop(Box::from_raw(bar.as_ptr().cast::<Page>())) };
    }
}

impl Device {
    fn write(&self, offset: usize, value: u16) {
        self.0
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .write(offset, value.to_le());
    }

    fn read(&self, offset: usize) -> u16 {
        u16::from_le(self.0.lock().unwrap().as_ref().unwrap().read(offset))
    }
}

#[test]
fn independent_doorbells_survive_selector_changes_and_keep_the_bar_mapped() {
    // The MMIO provider is global to this integration test process.
    mmio_api::init(&DEVICE);
    let mut words = [0; 64];
    words[0] = 0x1041_1af4;
    words[1] = 0x0010_0402;
    words[0x34 / 4] = 0x40;
    words[0x40 / 4..0x50 / 4].copy_from_slice(&[0x0110_5009, 0, 0, 56]);
    words[0x50 / 4..0x64 / 4].copy_from_slice(&[0x0214_6409, 0, 0x100, 16, 2]);
    words[0x64 / 4..0x74 / 4].copy_from_slice(&[0x0310_7409, 0, 0x200, 1]);
    words[0x74 / 4..0x84 / 4].copy_from_slice(&[0x0410_0009, 0, 0x300, 12]);
    let bdf = DeviceFunction {
        bus: 0,
        device: 1,
        function: 0,
    };
    let bars = [Some((0x1000, 0x1000)), None, None, None, None, None];
    // SAFETY: this process owns the simulated function. Only the device and
    // the transport access its assigned BAR, synchronously on this thread.
    let mut pci = unsafe {
        Pci::new(
            DeviceType::Network,
            &Config(words),
            bdf,
            bars,
            mmio_api::ioremap,
        )
    }
    .unwrap();
    DEVICE.write(18, 9);
    DEVICE.write(24, 128);
    DEVICE.write(30, 2);
    assert_eq!(pci.max_queue_size(1), 128);
    let tx = pci.doorbell(1).unwrap();
    DEVICE.write(30, 7);
    let rx = pci.doorbell(6).unwrap();
    DEVICE.write(30, 8);
    assert!(pci.doorbell(8).is_none());
    assert!(pci.doorbell(9).is_none());
    pci.set_queue_vector(6, 3).unwrap();
    DEVICE.write(28, 1);
    assert_eq!(pci.set_queue_vector(6, 1), Err(Error::BadState));
    assert_eq!(DEVICE.read(26), 3);
    pci.notify(1);
    assert_eq!(DEVICE.read(22), 6);
    assert_eq!(DEVICE.read(0x104), 1);
    DEVICE.write(0x104, 0);
    drop(pci);
    rx.notify();
    tx.notify();
    assert_eq!((DEVICE.read(0x104), DEVICE.read(0x10e)), (1, 6));
    drop(tx);
    assert!(DEVICE.0.lock().unwrap().is_some());
    drop(rx);
    assert!(DEVICE.0.lock().unwrap().is_none());
}
