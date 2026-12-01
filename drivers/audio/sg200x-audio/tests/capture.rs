// SPDX-License-Identifier: GPL-2.0-or-later
use std::{
    alloc::{Layout, alloc_zeroed, dealloc},
    num::NonZeroUsize,
    ptr::NonNull,
    sync::{
        Arc, Once,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};

use dma_api::{
    DeviceDma, DmaAllocHandle, DmaCoherency, DmaConstraints, DmaDeviceInfo, DmaDirection,
    DmaDomainId, DmaError, DmaMapHandle, DmaOp,
};
use mmio_api::{MapError, Mmio, MmioAddr, MmioOp, MmioRaw};
use rdif_audio::{AudioDevice, ControlStep, Error, Finish, IrqAck, IrqSourceId, Parts, Run};
use sg200x_audio::{DmaRoute, Resources, Sg200xAudio};

#[test]
fn fault_sources_ack_only_owned_status_and_runs_are_device_local() {
    let mut first = Fixture::new(1);
    let mut second = Fixture::new(2);
    let run = first.start();
    let other_run = second.start();
    assert_eq!(second.parts.groups[0].progress(run), Err(Error::Invalid));
    assert_eq!(first.parts.irqs[0].source_id, IrqSourceId(0));
    assert_eq!(first.parts.irqs[1].source_id, IrqSourceId(1));

    // A periodic task observes a completed DMA block without any IRQ.
    let position = first.dma.read::<u64>(0x108);
    first.dma.write(0x108, position + 128);
    assert_eq!(first.parts.groups[0].service(), Ok(true));
    let mut pcm = [0xff; 2];
    assert_eq!(first.parts.groups[0].read(run, &mut pcm), Ok(1));
    assert_eq!(pcm, [0; 2]);
    assert_eq!(
        first.parts.groups[0]
            .progress(run)
            .unwrap()
            .available_frames,
        63
    );

    // The register model stores the written W1C value. Bits outside the
    // reserved source's mask must never be included in that value.
    first.dma.write(0x188, 1u64);
    assert_eq!(first.parts.irqs[0].handler.ack(), IrqAck::NONE);
    first.dma.write(0x188, 0x21u64);
    first.i2s.write(0x24, 0x3u32);
    let dma_ack = first.parts.irqs[0].handler.ack();
    assert!(dma_ack.handled && dma_ack.groups.contains(first.parts.groups[0].id()));
    assert_eq!(first.dma.read::<u64>(0x198), 0x20);
    assert_eq!(first.i2s.read::<u32>(0x24), 3);
    let i2s_ack = first.parts.irqs[1].handler.ack();
    assert!(i2s_ack.handled && i2s_ack.groups.contains(first.parts.groups[0].id()));
    assert_eq!(first.i2s.read::<u32>(0x24), 2);
    assert_eq!(first.parts.groups[0].service(), Err(Error::Xrun));
    assert_eq!(second.parts.groups[0].service(), Ok(false));
    assert_eq!(
        second.parts.groups[0]
            .progress(other_run)
            .unwrap()
            .hw_frames,
        0
    );

    ready(first.parts.control.finish(run, Finish::Abort).unwrap());
    assert_eq!(first.allocator.released.load(Ordering::Relaxed), 2);
    let next_run = first.start();
    assert_eq!(first.parts.groups[0].progress(run), Err(Error::Invalid));
    assert_eq!(first.parts.groups[0].service(), Ok(false));
    assert_eq!(
        first.parts.groups[0].progress(next_run).unwrap().hw_frames,
        0
    );
}

#[test]
fn invalid_stop_readback_keeps_both_dma_allocations_quarantined() {
    let mut fixture = Fixture::new(3);
    let run = fixture.start();
    // An unreadable register bank returning zero must not make a zero CH_EN
    // sufficient to confirm stop. The DMAC's enable bit must still read back.
    fixture.dma.write(0x10, 0u64);
    assert_eq!(
        fixture.parts.control.finish(run, Finish::Abort),
        Err(Error::ShutdownUnconfirmed),
    );
    assert_eq!(
        fixture.parts.control.shutdown(),
        Err(Error::ShutdownUnconfirmed)
    );
    assert_eq!(
        fixture.parts.groups[0].progress(run),
        Err(Error::ShutdownUnconfirmed)
    );
    drop(fixture.parts);
    assert_eq!(fixture.allocator.released.load(Ordering::Relaxed), 0);
}

fn ready<T>(step: ControlStep<T>) -> T {
    let ControlStep::Ready(value) = step else {
        panic!("register fixture is ready immediately");
    };
    value
}

struct Fixture {
    parts: Parts,
    dma: MmioRaw,
    i2s: MmioRaw,
    allocator: Arc<TestDma>,
}

impl Fixture {
    fn new(id: u64) -> Self {
        static INIT: Once = Once::new();
        INIT.call_once(|| mmio_api::init(&MemoryMmio));
        let mut phys = id << 20;
        let mut map = |size| -> Mmio {
            phys += 0x1000;
            mmio_api::ioremap(phys.into(), size).unwrap()
        };
        let resources = Resources {
            adc: map(0x20),
            dac: map(0x24),
            i2s: map(0x84),
            mclk: map(0x68),
            aiao: map(0x64),
            crg: map(0x858),
            reset: map(0xc),
            dma: map(0x900),
            oscillator_hz: 25_000_000,
        };
        resources.crg.write(0x808, 0x0548_8101u32);
        resources.crg.write(0x80c, 0x0012_8201u32);
        resources.crg.write(0x840, 1u32);
        resources.crg.write(0x854, 614_400_000u32);
        resources.i2s.write(0x40, 1u32 << 23);
        let dma = (*resources.dma).clone();
        let i2s = (*resources.i2s).clone();
        let allocator = Arc::new(TestDma {
            next: AtomicU64::new(0x0100_0000 + (id << 20)),
            released: AtomicUsize::new(0),
        });
        let capability = DeviceDma::new_shared(
            DmaDeviceInfo::new(
                DmaDomainId::Direct,
                DmaCoherency::Coherent,
                DmaConstraints::new(u64::MAX),
            ),
            allocator.clone(),
        )
        .unwrap();
        let route = DmaRoute {
            channel: 0,
            request: 0,
            memory_master: 0,
            peripheral_master: 0,
        };
        // SAFETY: The fixture exclusively owns the emulated I2S and DMA regions
        // and keeps both address spaces and the clock stable for its lifetime.
        let device = unsafe { Sg200xAudio::new(resources, route, capability, || 0) }.unwrap();
        let parts = Box::new(device).into_parts().unwrap();
        Self {
            parts,
            dma,
            i2s,
            allocator,
        }
    }

    fn start(&mut self) -> Run {
        let stream = &self.parts.streams[0];
        let run = ready(
            self.parts
                .control
                .configure(stream.id, stream.configs[0])
                .unwrap(),
        );
        ready(self.parts.control.start(run).unwrap());
        // Emulate the effect of the startup W1C writes on latched status.
        self.dma.write(0x188, 0u64);
        self.i2s.write(0x24, 0u32);
        run
    }
}

struct MemoryMmio;

impl MmioOp for MemoryMmio {
    fn ioremap(&self, addr: MmioAddr, size: usize) -> Result<MmioRaw, MapError> {
        let layout = Layout::from_size_align(size, 8).unwrap();
        // SAFETY: Each allocation supplies one independent register region.
        let ptr = NonNull::new(unsafe { alloc_zeroed(layout) }).ok_or(MapError::NoMemory)?;
        // SAFETY: This region is live and its owner releases it through iounmap.
        Ok(unsafe { MmioRaw::new(addr, ptr, size) })
    }

    fn iounmap(&self, mmio: &MmioRaw) {
        let layout = Layout::from_size_align(mmio.size(), 8).unwrap();
        // SAFETY: The owned mapping is released once with the allocation layout.
        unsafe { dealloc(mmio.as_ptr(), layout) };
    }
}

struct TestDma {
    next: AtomicU64,
    released: AtomicUsize,
}

impl DmaOp for TestDma {
    fn page_size(&self) -> usize {
        4096
    }

    unsafe fn alloc_contiguous(&self, _: DmaConstraints, layout: Layout) -> Option<DmaAllocHandle> {
        // SAFETY: The live host allocation is retained by the DMA handle.
        let ptr = NonNull::new(unsafe { alloc_zeroed(layout) })?;
        let bus = self
            .next
            .fetch_add(layout.size().next_multiple_of(64) as u64, Ordering::Relaxed);
        // SAFETY: This fixture uses a private, non-overlapping emulated bus
        // address range tied to the live allocation.
        Some(unsafe { DmaAllocHandle::new(ptr, ptr, bus.into(), layout) })
    }

    unsafe fn dealloc_contiguous(&self, handle: DmaAllocHandle) {
        // SAFETY: DMA release uniquely consumes the handle for this allocation.
        unsafe { dealloc(handle.allocation_ptr().as_ptr(), handle.layout()) };
        self.released.fetch_add(1, Ordering::Relaxed);
    }

    unsafe fn alloc_coherent(&self, _: DmaConstraints, _: Layout) -> Option<DmaAllocHandle> {
        unreachable!("the fixture uses a coherent device")
    }

    unsafe fn dealloc_coherent(&self, _: DmaAllocHandle) -> Result<(), DmaError> {
        unreachable!("the fixture uses a coherent device")
    }

    unsafe fn map_streaming(
        &self,
        _: DmaConstraints,
        _: NonNull<u8>,
        _: NonZeroUsize,
        _: DmaDirection,
    ) -> Result<DmaMapHandle, DmaError> {
        unreachable!("the capture ring uses coherent allocations")
    }

    unsafe fn unmap_streaming(&self, _: DmaMapHandle) {
        unreachable!("the capture ring uses coherent allocations")
    }
}
