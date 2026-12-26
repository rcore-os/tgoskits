//! Single-hart AIA backend. The only producers are trapped guest writes and
//! the controller owner. No physical MSI address is ever given to a device.
use riscv_vaplic::{AplicDevice, Msi};

use super::*;

type Sink = Box<dyn Fn(Msi) + Send + Sync>;

pub(super) struct Aia {
    base: usize,
    max_id: u32,
    pub resources: [Resource; 1],
    aplic: AplicDevice<Sink>,
    pending: Arc<RawSpinLock<[usize; 4]>>,
}

impl Aia {
    pub fn new(base: usize, max_id: u32) -> DeviceManagerResult<Self> {
        let pending = Arc::new(RawSpinLock::new([0; 4]));
        let queue = pending.clone();
        let send: Sink = Box::new(move |msi| {
            let id = msi.identity.get() as usize;
            queue.lock_irqsave()[id / 64] |= 1usize << (id % 64);
        });
        let aplic = AplicDevice::new(base as u64, 1023, 1, max_id, send).ok_or_else(|| {
            DeviceManagerError::InvalidConfig {
                operation: "build virtual APLIC",
                detail: "invalid register window".into(),
            }
        })?;
        Ok(Self {
            base,
            max_id,
            resources: [Resource::MmioRange {
                base: base as u64,
                size: 0x5000,
            }],
            aplic,
            pending,
        })
    }

    pub fn take(&self) -> [usize; 4] {
        core::mem::take(&mut *self.pending.lock_irqsave())
    }

    pub fn pending(&self) -> bool {
        self.pending.lock_irqsave().iter().any(|word| *word != 0)
    }

    pub fn line(&self, source: usize, level: Option<bool>) {
        if let Some(high) = level {
            self.aplic.set_input(source, high);
        } else {
            self.aplic.set_input(source, true);
            self.aplic.set_input(source, false);
        }
    }

    fn imsic_offset(&self, access: &DeviceAccess) -> DeviceResult<Option<u64>> {
        let Some(offset) = access.address().checked_sub(self.base as u64 + 0x4000) else {
            return Ok(None);
        };
        if access.bus() != BusKind::Mmio || offset >= 4096 || offset & 3 != 0 {
            return Err(DeviceError::OutOfRange {
                addr: access.address(),
            });
        }
        if access.width() != AccessWidth::Dword {
            return Err(DeviceError::InvalidWidth {
                expected: AccessWidth::Dword,
                actual: access.width(),
            });
        }
        Ok(Some(offset))
    }

    pub fn read(
        &self,
        access: &DeviceAccess,
        context: &mut dyn DeviceContext,
    ) -> DeviceResult<u64> {
        if self.imsic_offset(access)?.is_some() {
            return Ok(0);
        }
        self.aplic.read(access, context)
    }

    pub fn write(
        &self,
        access: &DeviceAccess,
        value: u64,
        context: &mut dyn DeviceContext,
    ) -> DeviceResult {
        if let Some(offset) = self.imsic_offset(access)? {
            let id = match offset {
                0 => value as u32,
                4 => (value as u32).swap_bytes(),
                // AIA 3.5: the rest of the file page is read-only zero.
                _ => return Ok(()),
            } as usize;
            if (1..=self.max_id as usize).contains(&id) {
                self.pending.lock_irqsave()[id / 64] |= 1usize << (id % 64);
            }
            return Ok(());
        }
        self.aplic.write(access, value, context)
    }
}

#[cfg(all(feature = "aia-runtime-test", not(feature = "host-test")))]
#[axtest::axtest]
fn imsic_page_accepts_only_aligned_words_and_ignores_reserved_writes() {
    use axdevice_base::{DeviceId, DeviceVcpuId, NoopDeviceContext};
    let aia = Aia::new(0xc000000, 255).unwrap();
    let mut context = NoopDeviceContext::new(DeviceId::new(1));
    let access = |offset: u64, width| {
        DeviceAccess::new(
            DeviceVcpuId::new(0),
            BusKind::Mmio,
            0xc004000 + offset,
            width,
        )
    };
    for (offset, word) in [(0, 12), (4, 65u32.swap_bytes()), (8, 7), (0xffc, 9)] {
        let request = access(offset, AccessWidth::Dword);
        aia.write(&request, u64::from(word), &mut context).unwrap();
        assert_eq!(aia.read(&request, &mut context).unwrap(), 0);
    }
    for request in [
        access(2, AccessWidth::Dword),
        access(8, AccessWidth::Byte),
        access(0x1000, AccessWidth::Dword),
    ] {
        assert!(aia.read(&request, &mut context).is_err());
        assert!(aia.write(&request, 1, &mut context).is_err());
    }
    assert_eq!(aia.take(), [1 << 12, 2, 0, 0]);
    let small = Aia::new(0xc000000, 63).unwrap();
    for id in [63, 64] {
        small
            .write(&access(0, AccessWidth::Dword), id, &mut context)
            .unwrap();
    }
    assert_eq!(small.take(), [1 << 63, 0, 0, 0]);
}

#[cfg(all(feature = "aia-runtime-test", not(feature = "host-test")))]
#[axtest::axtest]
fn reasserted_level_posts_again_before_worker_drain() {
    use axdevice_base::{DeviceId, DeviceVcpuId, NoopDeviceContext};
    let aia = Arc::new(Aia::new(0xc000000, 63).unwrap());
    let runtime = RiscvIrqRuntime::new(
        7,
        1,
        Controller::Aia(aia.clone()),
        physical::resolve_mappings(&[], GuestIrqUse::InterruptOnly).unwrap(),
        0,
    )
    .unwrap();
    let port = runtime.delivery_port();
    for addr in [0xc000000, 0xc004000] {
        assert!(!port.needs_mmio_wake(GuestPhysAddr::from(addr)));
    }
    let signals = RunSignals::new(crate::RunId::new(crate::VmKey::new(7, 1), 1), 1).unwrap();

    let mut context = NoopDeviceContext::new(DeviceId::new(1));
    for (offset, value) in [(4, 6), (0x3004, 12), (0x1edc, 1), (0, 0x104)] {
        let access = DeviceAccess::new(
            DeviceVcpuId::new(0),
            BusKind::Mmio,
            0xc000000 + offset,
            AccessWidth::Dword,
        );
        aia.write(&access, value, &mut context).unwrap();
    }
    let drive = |high| {
        runtime
            .sink
            .set_level(ControllerInputId::new(1), high)
            .unwrap()
    };
    let drain = || {
        for event in signals.drain_controller_events() {
            runtime.apply_source(event).unwrap();
        }
        aia.take()
    };
    // Split activation exactly at publication of the run binding. A
    // deferred high must never overwrite a newer low during the drain.
    drive(true);
    assert_eq!(drain()[0], 1 << 12);
    runtime.kick.bind(signals.clone());
    drive(false);
    runtime.drain_deferred_ingress().unwrap();
    let rectified = DeviceAccess::new(
        DeviceVcpuId::new(0),
        BusKind::Mmio,
        0xc001d00,
        AccessWidth::Dword,
    );
    assert_eq!(aia.read(&rectified, &mut context).unwrap() & 2, 0);
    assert_eq!(drain()[0], 0);
    runtime.activate(signals.clone()).unwrap();
    drive(true);
    assert_eq!(drain()[0], 1 << 12);
    drive(false);
    drive(true);
    assert_eq!(drain()[0], 1 << 12);
    drive(true);
    assert_eq!(drain()[0], 0);
    runtime.deactivate().unwrap();
    drive(false);
    assert_eq!(aia.read(&rectified, &mut context).unwrap() & 2, 2);
}
