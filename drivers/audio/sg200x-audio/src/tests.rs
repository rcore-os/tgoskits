// SPDX-License-Identifier: GPL-2.0-or-later
extern crate std;

use alloc::boxed::Box;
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
    DeviceDma, DmaAllocHandle, DmaAllocation, DmaBinding, DmaCache, DmaCoherency, DmaConstraints,
    DmaDeviceInfo, DmaDirection, DmaDomainId, DmaError, DmaMapHandle, DmaStreaming,
};
use mmio_api::{MapError, Mmio, MmioAddr, MmioOp, MmioRaw};
use rdif_audio::{
    AudioDevice, ControlStep, Error, Finish, IrqAck, IrqSourceId, Parts, Run,
    locking::HostAudioLocks,
};

use crate::{DmaRoute, Resources, Sg200xAudio};

const CH_DISABLED: u64 = 1 << 30;
const CH_ABORTED: u64 = 1 << 31;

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

    // Stop evidence is latched but does not contribute to a fault interrupt.
    assert_ne!(first.dma.read::<u64>(0x180) & CH_DISABLED, 0);
    assert_eq!(first.dma.read::<u64>(0x190) & CH_DISABLED, 0);
    first.controls.set_dma_status(CH_DISABLED | 1);
    assert_eq!(first.parts.irqs[0].handler.ack(), IrqAck::NONE);
    first.controls.set_dma_status(CH_DISABLED | 0x21);
    first.i2s.write(0x24, 0x3u32);
    let dma_ack = first.parts.irqs[0].handler.ack();
    assert!(dma_ack.handled && dma_ack.groups.contains(first.parts.groups[0].id()));
    assert_eq!(first.controls.state.lock().unwrap().dma_clear, 0x20);
    assert_eq!(first.controls.read_dma_status(), CH_DISABLED | 1);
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
    assert_eq!(first.controls.read_dma_status() & CH_DISABLED, 0);
    assert_eq!(first.parts.groups[0].progress(run), Err(Error::Invalid));
    assert_eq!(first.parts.groups[0].service(), Ok(false));
    assert_eq!(
        first.parts.groups[0].progress(next_run).unwrap().hw_frames,
        0
    );
}

#[test]
fn abort_waits_for_hardware_to_drain_before_releasing_dma() {
    let mut fixture = Fixture::new(3);
    let run = fixture.start();
    fixture.controls.state.lock().unwrap().hold_dma_active = true;
    assert!(matches!(
        fixture.parts.control.finish(run, Finish::Abort),
        Ok(ControlStep::RetryAfter(_))
    ));
    assert_eq!(fixture.controls.state.lock().unwrap().dma_command, 1 << 8);
    assert_eq!(fixture.controls.read_dma_enable(), 1);
    assert_eq!(fixture.allocator.released.load(Ordering::Relaxed), 0);

    // CH_EN can independently read as zero while hardware is still active.
    fixture.controls.state.lock().unwrap().false_zero_dma_enable = true;
    assert_eq!(fixture.controls.read_dma_enable(), 0);
    assert_eq!(fixture.controls.read_dma_status() & CH_DISABLED, 0);
    assert!(matches!(
        fixture.parts.control.finish(run, Finish::Abort),
        Ok(ControlStep::RetryAfter(_))
    ));
    assert!(fixture.controls.state.lock().unwrap().dma_active);
    assert_eq!(fixture.allocator.released.load(Ordering::Relaxed), 0);

    fixture.complete_dma_disable();
    ready(fixture.parts.control.finish(run, Finish::Abort).unwrap());
    assert_eq!(fixture.allocator.released.load(Ordering::Relaxed), 2);
    assert_eq!(fixture.parts.groups[0].progress(run), Err(Error::Invalid));
}

#[test]
fn invalid_stop_readback_keeps_both_dma_allocations_quarantined() {
    for (id, break_readback) in [
        (
            4,
            (|fixture: &Fixture| fixture.dma.write(0x10, 0u64)) as fn(&Fixture),
        ),
        (5, |fixture| {
            fixture.controls.state.lock().unwrap().echo_dma_command = true
        }),
        (6, |fixture| fixture.controls.set_dma_status(CH_ABORTED)),
    ] {
        let mut fixture = Fixture::new(id);
        let run = fixture.start();
        // A zero global CFG, echoed write-enable bit or hardware abort cannot
        // establish that a cleared CH_EN is the result of a graceful disable.
        break_readback(&fixture);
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
}

#[test]
fn failed_i2s_start_can_be_aborted_then_reconfigured() {
    let mut fixture = Fixture::new(7);
    let failed_run = fixture.prepare();
    {
        let mut state = fixture.controls.state.lock().unwrap();
        state.refuse_i2s_start = true;
        state.hold_dma_active = true;
    }
    assert!(matches!(
        fixture.parts.control.start(failed_run),
        Ok(ControlStep::RetryAfter(_))
    ));
    assert_eq!(fixture.controls.state.lock().unwrap().dma_command, 1 << 8);
    assert_eq!(fixture.allocator.released.load(Ordering::Relaxed), 0);
    fixture.complete_dma_disable();
    assert_eq!(fixture.parts.control.start(failed_run), Err(Error::Device));
    ready(
        fixture
            .parts
            .control
            .finish(failed_run, Finish::Abort)
            .unwrap(),
    );
    assert_eq!(fixture.allocator.released.load(Ordering::Relaxed), 2);

    fixture.controls.state.lock().unwrap().refuse_i2s_start = false;
    let new_run = fixture.start();
    assert_eq!(fixture.parts.control.start(failed_run), Err(Error::Invalid));
    assert_eq!(
        fixture.parts.groups[0].progress(failed_run),
        Err(Error::Invalid)
    );
    assert_eq!(
        fixture.parts.groups[0].progress(new_run).unwrap().hw_frames,
        0
    );
}

#[test]
fn prepare_timeout_releases_the_unpublished_run() {
    static NOW: AtomicU64 = AtomicU64::new(0);
    let mut fixture = Fixture::with_clock(11, || NOW.load(Ordering::Relaxed));
    fixture.i2s.write(0x40, 0u32);
    let stream = &fixture.parts.streams[0];
    assert!(matches!(
        fixture
            .parts
            .control
            .configure(stream.id, stream.configs[0]),
        Ok(ControlStep::RetryAfter(_))
    ));
    NOW.store(crate::CONTROL_TIMEOUT_NS, Ordering::Relaxed);
    assert_eq!(
        fixture
            .parts
            .control
            .configure(stream.id, stream.configs[0]),
        Err(Error::TimedOut)
    );
    assert_eq!(fixture.controls.state.lock().unwrap().dma_command, 0);
    assert_eq!(fixture.allocator.released.load(Ordering::Relaxed), 2);

    fixture.i2s.write(0x40, 1u32 << 23);
    let run = fixture.start();
    ready(fixture.parts.control.finish(run, Finish::Abort).unwrap());
    assert_eq!(fixture.allocator.released.load(Ordering::Relaxed), 4);
}

#[test]
fn stale_disabled_evidence_prevents_enabling_the_channel() {
    let mut fixture = Fixture::new(8);
    let run = fixture.prepare();
    fixture.controls.set_dma_status(CH_DISABLED);
    fixture.controls.state.lock().unwrap().refuse_disabled_clear = true;
    assert_eq!(fixture.parts.control.start(run), Err(Error::Device));
    {
        let state = fixture.controls.state.lock().unwrap();
        assert_eq!(state.dma_command, 0);
        assert_eq!(state.dma_clear & (CH_DISABLED | CH_ABORTED), CH_DISABLED);
    }
    // This run never published its DMA ring to the controller.
    ready(fixture.parts.control.finish(run, Finish::Abort).unwrap());
    assert_eq!(fixture.allocator.released.load(Ordering::Relaxed), 2);
}

#[test]
fn dropping_a_busy_data_endpoint_defers_dma_close_until_control_unlocks() {
    // The clock is read with the capture gate held. Interleave one data
    // operation and teardown at precisely this point, without scheduler races.
    std::thread_local! {
        static DURING_START: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const {
            std::cell::Cell::new(None)
        };
    }
    let mut fixture = Fixture::with_clock(12, || {
        if let Some(action) = DURING_START.take() {
            action();
        }
        0
    });
    let run = fixture.prepare();
    let mut groups = fixture.parts.groups;
    DURING_START.set(Some(Box::new(move || {
        assert_eq!(groups[0].progress(run), Err(Error::Again));
        assert_eq!(groups[0].service(), Ok(false));
        drop(groups);
    })));

    ready(fixture.parts.control.start(run).unwrap());
    // The last guard must complete the deferred close before any further
    // control call or the drop of the remaining endpoint.
    assert!(!fixture.controls.state.lock().unwrap().dma_active);
    assert_eq!(fixture.allocator.released.load(Ordering::Relaxed), 2);
    assert_eq!(fixture.parts.control.start(run), Err(Error::Gone));
}

#[test]
fn dropping_either_task_endpoint_quarantines_unconfirmed_dma() {
    for (id, control_first) in [(9, true), (10, false)] {
        let mut fixture = Fixture::new(id);
        let run = fixture.start();
        {
            let mut state = fixture.controls.state.lock().unwrap();
            state.hold_dma_active = true;
            state.false_zero_dma_enable = true;
        }
        let Parts {
            mut control,
            groups,
            ..
        } = fixture.parts;
        if control_first {
            drop(control);
            assert_eq!(groups[0].progress(run), Err(Error::ShutdownUnconfirmed));
            drop(groups);
        } else {
            drop(groups);
            assert_eq!(control.shutdown(), Err(Error::ShutdownUnconfirmed));
            drop(control);
        }
        assert!(fixture.controls.state.lock().unwrap().dma_active);
        assert_eq!(fixture.allocator.released.load(Ordering::Relaxed), 0);
    }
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
    controls: Arc<RegisterModel>,
}

impl Fixture {
    fn new(id: u64) -> Self {
        Self::with_clock(id, || 0)
    }

    fn with_clock(id: u64, now_ns: fn() -> u64) -> Self {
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
        resources.crg.write(0x840, 0x3fu32);
        resources.crg.write(0x854, 614_440_960u32);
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
        let mut device =
            unsafe { Sg200xAudio::<HostAudioLocks>::new(resources, route, capability, now_ns) }
                .unwrap();
        let controls = Arc::new(RegisterModel::default());
        let registers = Arc::get_mut(&mut device.capture.registers).unwrap();
        registers.controls = Some(controls.clone());
        registers.channel.controls = Some(controls.clone());
        let parts = Box::new(device).into_parts().unwrap();
        Self {
            parts,
            dma,
            i2s,
            allocator,
            controls,
        }
    }

    fn prepare(&mut self) -> Run {
        let stream = &self.parts.streams[0];
        ready(
            self.parts
                .control
                .configure(stream.id, stream.configs[0])
                .unwrap(),
        )
    }

    fn start(&mut self) -> Run {
        let run = self.prepare();
        ready(self.parts.control.start(run).unwrap());
        // Emulate the startup W1C on the I2S backing store.
        self.i2s.write(0x24, 0u32);
        run
    }

    fn complete_dma_disable(&self) {
        self.controls.complete_dma_disable(self.dma.read(0x180));
    }
}

// Emulate enable command/status separation and the DMA stop status latch.
// Other registers use the aligned MMIO backing store.
#[derive(Default)]
pub(super) struct RegisterModel {
    state: std::sync::Mutex<EnableRegisters>,
}

#[derive(Default)]
struct EnableRegisters {
    dma_command: u64,
    dma_active: bool,
    hold_dma_active: bool,
    echo_dma_command: bool,
    false_zero_dma_enable: bool,
    dma_status: u64,
    dma_clear: u64,
    refuse_disabled_clear: bool,
    i2s_enabled: bool,
    refuse_i2s_start: bool,
}

impl RegisterModel {
    pub(super) fn read_dma_enable(&self) -> u64 {
        let state = self.state.lock().unwrap();
        if state.echo_dma_command {
            return state.dma_command;
        }
        u64::from(state.dma_active && !state.false_zero_dma_enable)
    }

    pub(super) fn write_dma_enable(&self, command: u64, status_enable: u64) {
        let mut state = self.state.lock().unwrap();
        state.dma_command = command;
        // A forced abort drops CH_EN immediately while graceful disable may
        // leave the hardware status active until the AXI tail has completed.
        if command & ((1 << 32) | (1 << 40)) == (1 << 32) | (1 << 40) {
            state.dma_active = false;
            state.dma_status |= status_enable & CH_ABORTED;
        } else if command & (1 << 8) != 0 {
            if command & 1 != 0 {
                state.dma_active = true;
            } else if state.dma_active && !state.hold_dma_active {
                state.dma_status |= status_enable & CH_DISABLED;
                state.dma_active = false;
            }
        }
    }

    fn complete_dma_disable(&self, status_enable: u64) {
        let mut state = self.state.lock().unwrap();
        state.dma_status |= status_enable & CH_DISABLED;
        state.dma_active = false;
    }

    fn set_dma_status(&self, status: u64) {
        self.state.lock().unwrap().dma_status = status;
    }

    pub(super) fn read_dma_status(&self) -> u64 {
        self.state.lock().unwrap().dma_status
    }

    pub(super) fn clear_dma_status(&self, mask: u64) {
        let mut state = self.state.lock().unwrap();
        state.dma_clear = mask;
        let preserved = CH_ABORTED
            | if state.refuse_disabled_clear {
                CH_DISABLED
            } else {
                0
            };
        state.dma_status &= !(mask & !preserved);
    }

    pub(super) fn write_i2s_enable(&self, enabled: bool) {
        let mut state = self.state.lock().unwrap();
        state.i2s_enabled = enabled && !state.refuse_i2s_start;
    }

    pub(super) fn read_i2s_enable(&self) -> u32 {
        u32::from(self.state.lock().unwrap().i2s_enabled)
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

unsafe impl DmaAllocation for TestDma {
    fn page_size(&self) -> usize {
        4096
    }

    unsafe fn alloc_contiguous(
        &self,
        _: DmaConstraints,
        layout: Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        // SAFETY: The live host allocation is retained by the DMA handle.
        let ptr = NonNull::new(unsafe { alloc_zeroed(layout) }).ok_or(DmaError::NoMemory)?;
        let bus = self
            .next
            .fetch_add(layout.size().next_multiple_of(64) as u64, Ordering::Relaxed);
        // SAFETY: This fixture uses a private, non-overlapping emulated bus
        // address range tied to the live allocation.
        Ok(unsafe { DmaAllocHandle::new(ptr, ptr, bus.into(), layout) })
    }

    unsafe fn dealloc_contiguous(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
        // SAFETY: DMA release uniquely consumes the handle for this allocation.
        unsafe { dealloc(handle.allocation_ptr().as_ptr(), handle.layout()) };
        self.released.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    unsafe fn alloc_coherent(
        &self,
        _: DmaConstraints,
        _: Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        unreachable!("the fixture uses a coherent device")
    }

    unsafe fn dealloc_coherent(&self, _: DmaAllocHandle) -> Result<(), DmaError> {
        unreachable!("the fixture uses a coherent device")
    }
}

unsafe impl DmaStreaming for TestDma {
    unsafe fn map_streaming(
        &self,
        _: DmaConstraints,
        _: NonNull<u8>,
        _: NonZeroUsize,
        _: DmaDirection,
    ) -> Result<DmaMapHandle, DmaError> {
        unreachable!("the capture ring uses coherent allocations")
    }

    unsafe fn unmap_streaming(&self, _: DmaMapHandle) -> Result<(), DmaError> {
        unreachable!("the capture ring uses coherent allocations")
    }
}

impl DmaBinding for TestDma {}

impl DmaCache for TestDma {}
