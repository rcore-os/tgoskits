//! Negotiation and reset fault injection around a real QEMU MMIO transport.

use core::{
    ptr,
    sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
};
use std::{boxed::Box, sync::Arc};

use ax_virtio_transport::{
    Config, DeviceType, Doorbell, Notify, QueueAddresses, Registers, Result,
};
use rdrive::{probe::OnProbeError, register::ProbeFdt};

const REJECTED_BLOCKS: u64 = 32768;
const DRIVER_OK: u8 = 4;
const FEATURES_OK: u8 = 8;

/// Layout value before any fixture device reported one.
const LAYOUT_UNOBSERVED: u8 = 0;
const LAYOUT_MODERN: u8 = 1;
const LAYOUT_LEGACY: u8 = 2;

static REJECTION_CHECKED: AtomicBool = AtomicBool::new(false);
static OBSERVED_LAYOUT: AtomicU8 = AtomicU8::new(LAYOUT_UNOBSERVED);
static REJECTION_FIXTURE_PRESENT: AtomicBool = AtomicBool::new(false);

/// Transport generation one launch expects every fixture device to report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    Modern,
    Legacy,
}

impl Layout {
    const fn observed(self) -> u8 {
        match self {
            Self::Modern => LAYOUT_MODERN,
            Self::Legacy => LAYOUT_LEGACY,
        }
    }
}

/// Records the generation the device itself reports during probing.
///
/// Fixtures of one launch must agree, so a configuration that mixes generations
/// fails here instead of silently exercising an unexpected transport.
fn record_layout(legacy: bool) {
    let observed = if legacy { LAYOUT_LEGACY } else { LAYOUT_MODERN };
    match OBSERVED_LAYOUT.compare_exchange(
        LAYOUT_UNOBSERVED,
        observed,
        Ordering::AcqRel,
        Ordering::Acquire,
    ) {
        Ok(_) => {}
        Err(previous) => assert_eq!(
            previous, observed,
            "block fixtures disagree on the virtio-mmio layout"
        ),
    }
}

/// Asserts the fixture devices really reported `expected`.
///
/// A launch that assumed its transport generation would pass here only by
/// accident; the value comes from the devices through the same transport the
/// driver programs.
pub fn assert_layout(expected: Layout) {
    assert_eq!(
        OBSERVED_LAYOUT.load(Ordering::Acquire),
        expected.observed(),
        "device-reported virtio-mmio layout differs from the launch expectation"
    );
}

/// Whether this launch included the device that hides `FEATURES_OK`.
pub fn rejection_fixture_present() -> bool {
    REJECTION_FIXTURE_PRESENT.load(Ordering::Acquire)
}

pub fn assert_rejection_checked() {
    assert!(
        REJECTION_CHECKED.load(Ordering::Acquire),
        "feature rejection must be exercised"
    );
}

pub const DELAYED_BLOCKS: u64 = 8192;
pub const STALLED_BLOCKS: u64 = 16384;

ax_driver::model_register!(
    name: "VirtIO block reset fault injection",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::EARLY_DEVICE,
    probe_kinds: &[ProbeKind::Fdt {
        compatibles: &["virtio,mmio"],
        on_probe: probe,
    }],
);

fn probe(probe: ProbeFdt<'_>) -> core::result::Result<(), OnProbeError> {
    let (info, platform) = probe.into_parts();
    // SAFETY: This is the current FDT probe and no other frontend owns the
    // fixture. Unmatched devices fall through without configuring queues.
    let (kind, transport) = unsafe { ax_driver::virtio::probe_fdt_mmio_device(&info)? };
    if kind != DeviceType::Block {
        return Err(OnProbeError::NotMatch);
    }
    record_layout(transport.legacy());
    let capacity = transport
        .read_u32(0)
        .map_err(|_| OnProbeError::other("read test device capacity"))?;
    if !matches!(
        u64::from(capacity),
        2048 | DELAYED_BLOCKS | STALLED_BLOCKS | REJECTED_BLOCKS
    ) {
        return Err(OnProbeError::NotMatch);
    }
    let fault = match u64::from(capacity) {
        2048 => Fault::None,
        REJECTED_BLOCKS => Fault::RejectFeatures,
        STALLED_BLOCKS => Fault::StallReset,
        _ => Fault::DelayReset(AtomicU8::new(3)),
    };
    let reject_features = matches!(fault, Fault::RejectFeatures);
    if reject_features {
        REJECTION_FIXTURE_PRESENT.store(true, Ordering::Release);
    }
    let observation = Arc::new(Observation::default());
    // SAFETY: This probe owns the unused transport and only wraps the existing
    // control registers. The wrapper does not redirect DMA or take the IRQ
    // endpoint. It never reports reset before the real device stopped.
    let result = unsafe {
        let registers = transport.map_registers(|inner| {
            Box::new(ResetFaultRegisters {
                inner,
                fault,
                initialized: false,
                observation: Arc::clone(&observation),
            })
        });
        ax_driver::virtio::block::register_fdt_transport(&info, platform, registers)
    };
    if reject_features {
        assert!(
            result.is_err(),
            "device rejecting FEATURES_OK must not be registered"
        );
        assert!(
            observation.features_hidden.load(Ordering::Acquire),
            "registration failed before the fault hid FEATURES_OK"
        );
        assert_eq!(
            observation.descriptors.load(Ordering::Acquire),
            0,
            "a device refusing FEATURES_OK must not receive ring DMA"
        );
        REJECTION_CHECKED.store(true, Ordering::Release);
        Ok(())
    } else {
        result
    }
}

enum Fault {
    None,
    RejectFeatures,
    StallReset,
    DelayReset(AtomicU8),
}

#[derive(Default)]
struct Observation {
    reset_requested: AtomicBool,
    features_hidden: AtomicBool,
    descriptors: AtomicU64,
    driver: AtomicU64,
}

struct ResetFaultRegisters {
    inner: Box<dyn Registers>,
    fault: Fault,
    initialized: bool,
    observation: Arc<Observation>,
}

impl Registers for ResetFaultRegisters {
    fn status(&self) -> u8 {
        let reset_requested = self.observation.reset_requested.load(Ordering::Acquire);
        match &self.fault {
            Fault::RejectFeatures => {
                let status = self.inner.status();
                if status & FEATURES_OK != 0 {
                    self.observation
                        .features_hidden
                        .store(true, Ordering::Release);
                }
                status & !FEATURES_OK
            }
            Fault::StallReset if reset_requested => DRIVER_OK,
            Fault::DelayReset(reads)
                if reset_requested
                    && reads
                        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                            left.checked_sub(1)
                        })
                        .is_ok() =>
            {
                DRIVER_OK
            }
            _ => self.inner.status(),
        }
    }
    fn set_status(&mut self, status: u8) {
        if status == 0 && self.initialized {
            assert!(
                !self
                    .observation
                    .reset_requested
                    .swap(true, Ordering::AcqRel),
                "reset retry must observe status without writing it again"
            );
            if matches!(self.fault, Fault::StallReset) {
                return;
            }
        }
        self.initialized |= status & DRIVER_OK != 0;
        self.inner.set_status(status);
    }
    fn features(&mut self) -> u64 {
        self.inner.features()
    }
    fn set_features(&mut self, features: u64) {
        self.inner.set_features(features);
    }
    fn generation(&self) -> u32 {
        self.inner.generation()
    }
    fn read(&self, offset: usize, width: Config) -> Result<u32> {
        self.inner.read(offset, width)
    }
    fn write(&mut self, offset: usize, width: Config, value: u32) -> Result<()> {
        self.inner.write(offset, width, value)
    }
    fn prepare_queue(&mut self, index: u16, size: u16) -> Result<Doorbell> {
        let inner = self.inner.prepare_queue(index, size)?;
        Ok(Box::new(FaultDoorbell {
            inner,
            observation: Arc::clone(&self.observation),
            size,
            inspect_header: matches!(self.fault, Fault::None),
        }))
    }
    unsafe fn enable_queue(&mut self, index: u16, size: u16, addresses: QueueAddresses) {
        self.observation
            .descriptors
            .store(addresses.descriptors.as_u64(), Ordering::Release);
        self.observation
            .driver
            .store(addresses.driver.as_u64(), Ordering::Release);
        // SAFETY: This forwards exactly the queue and retained DMA ranges
        // authorized by the caller, without changing the configured device.
        unsafe { self.inner.enable_queue(index, size, addresses) };
    }
}

struct FaultDoorbell {
    inner: Doorbell,
    observation: Arc<Observation>,
    size: u16,
    inspect_header: bool,
}

impl Notify for FaultDoorbell {
    fn notify(&self) {
        assert!(
            !self.observation.reset_requested.load(Ordering::Acquire),
            "doorbell after reset started"
        );
        if self.inspect_header {
            self.check_flush_header();
        }
        self.inner.notify();
    }
}

impl FaultDoorbell {
    fn check_flush_header(&self) {
        let descriptors = self.observation.descriptors.load(Ordering::Acquire);
        let driver = self.observation.driver.load(Ordering::Acquire);
        let ram = |address: u64| ax_plat::mem::phys_to_virt((address as usize).into()).as_ptr();
        // SAFETY: The identity-DMA fixture supplied aligned, live split-ring
        // RAM. The notification follows publication and the queue retains the
        // published descriptors and header until completion.
        unsafe {
            let index = u16::from_le(ptr::read_volatile(ram(driver).add(2).cast::<u16>()));
            let slot = usize::from(index.wrapping_sub(1)) % usize::from(self.size);
            let head = u16::from_le(ptr::read_volatile(
                ram(driver).add(4 + slot * 2).cast::<u16>(),
            ));
            assert!(head < self.size);
            let header = u64::from_le(ptr::read_volatile(
                ram(descriptors).add(usize::from(head) * 16).cast::<u64>(),
            ));
            let header = ram(header);
            if u32::from_le(ptr::read_unaligned(header.cast::<u32>())) == 4 {
                assert_eq!(
                    u64::from_le(ptr::read_unaligned(header.add(8).cast::<u64>())),
                    0,
                    "VirtIO flush sector must be zero"
                );
            }
        }
    }
}
