//! The guest owns its test device exclusively and supplies its own wait policy.

use core::{
    num::{NonZeroU64, NonZeroUsize},
    time::Duration,
};
use std::time::Instant;

use ax_std as std;
use ax_virtio_blk::Block;
use ax_virtio_transport::mmio;
use dma_api::{
    CpuDmaBuffer, DeviceDma, DirectWindow, DirectWindows, DmaAddr, DmaCoherency, DmaConstraints,
    DmaDirection, DmaPhysAddr,
};
use rdif_block::{
    BlockController, CompletedRequest, CompletionSink, ControllerEvent, ControllerState,
    HardIrqHandler, HardwareQueue, OwnedRequest, OwnedRequestBatch, RequestFlags, RequestId,
    RequestOp, SubmissionSink,
};

const TEST_SECTOR: u64 = 7;
const SECTOR_SIZE: usize = 512;
const TIMEOUT: Duration = Duration::from_secs(2);

pub fn run() {
    match execute() {
        Ok(()) => println!("ARCEOS_VIRTIO_BLK_PASS"),
        Err(error) => println!("ARCEOS_VIRTIO_BLK_FAIL {error}"),
    }
}

fn execute() -> Result<(), String> {
    let (base, size) = configured_virtio_mmio_region()?;
    let mapping = axklib::mmio::ioremap(base.into(), size)
        .map_err(|error| format!("map virtio-mmio: {error:?}"))?;
    // SAFETY: This fixture's FDT exposes exactly one VirtIO transport. No
    // production driver for it is enabled in the guest and the probe takes the
    // live mapping. The configured AxVisor model uses modern MMIO.
    let device =
        unsafe { mmio::probe(mapping) }.map_err(|error| format!("probe virtio-mmio: {error:?}"))?;
    if device.legacy() {
        return Err("expected the modern AxVisor VirtIO block model".into());
    }
    let dma = guest_dma()?;
    // SAFETY: The guest owns this sole function. The selected capability binds
    // exactly the coherent guest RAM the emulated device can access. Block
    // negotiation refuses ACCESS_PLATFORM before publishing any queue.
    let mut controller = unsafe { Block::new(device, dma) }
        .map_err(|error| format!("initialize block device: {error:?}"))?;
    let mut parts = controller
        .advance(ControllerEvent::Start { target_queues: 1 })
        .map_err(|error| format!("start block queue: {error:?}"))?;
    let mut queues = parts.take_queues();
    let mut endpoints = parts.take_irq_endpoints();
    let mut irq = endpoints.pop().map(|endpoint| endpoint.into_handler());
    let io = match (queues.last_mut(), irq.as_mut()) {
        (None, _) => Err("missing block queue".into()),
        (_, None) => Err("missing block IRQ source".into()),
        (Some(queue), Some(irq)) => exercise_io(&mut **queue, &mut **irq),
    };
    // Keep the handed-off resources alive until the device confirms reset.
    // On a stop failure the queue's drop path quarantines its live DMA.
    let stopped = stop_device(&mut controller).and_then(|()| {
        if let Some(queue) = queues.last_mut() {
            queue
                .shutdown(&mut TransferResult::default())
                .map_err(|error| format!("release test queue: {error:?}"))?;
        }
        Ok(())
    });
    match (io, stopped) {
        (Err(io), Err(stop)) => Err(format!("{io}; cleanup: {stop}")),
        (io, stopped) => io.and(stopped),
    }
}

fn configured_virtio_mmio_region() -> Result<(usize, usize), String> {
    let fdt = ax_plat::boot::get_fdt().ok_or("boot FDT is unavailable")?;
    let mut selected = None;
    for node in fdt.find_compatible(&["virtio,mmio"]) {
        let node = node.map_err(|error| format!("invalid boot FDT node: {error:?}"))?;
        let mut registers = match node.reg() {
            Ok(registers) => registers,
            Err(ax_plat::boot::FdtError::NotFound) => continue,
            Err(error) => return Err(format!("invalid virtio-mmio reg: {error:?}")),
        };
        if let Some(region) = registers.next()
            && selected.replace(region).is_some()
        {
            return Err("boot FDT describes multiple virtio-mmio devices".into());
        }
    }
    let region = selected.ok_or("boot FDT has no virtio-mmio register region")?;
    let base =
        usize::try_from(region.address).map_err(|_| "virtio-mmio address does not fit usize")?;
    let size = region
        .size
        .filter(|size| *size > 0)
        .ok_or("virtio-mmio register region has no size")?;
    Ok((base, size))
}

fn guest_dma() -> Result<DeviceDma, String> {
    let mut windows = Vec::new();
    for (start, size) in ax_plat::mem::phys_ram_ranges() {
        let Some(len) = NonZeroU64::new(size as u64) else {
            continue;
        };
        let start = start as u64;
        windows.push(
            DirectWindow::new(DmaPhysAddr::new(start), DmaAddr::from(start), len)
                .map_err(|error| format!("guest RAM DMA window: {error:?}"))?,
        );
    }
    let windows =
        DirectWindows::new(windows).map_err(|error| format!("guest DMA windows: {error:?}"))?;
    // SAFETY: The AxVisor software model accesses guest physical RAM directly
    // and coherently. The boot memory inventory bounds the allocator ranges;
    // no MMIO, arbitrary address ranges or other requester is bound here.
    unsafe {
        axklib::dma::bind_direct(
            windows,
            DmaCoherency::Coherent,
            DmaConstraints::new(u64::MAX),
        )
    }
    .map_err(|error| format!("bind guest block DMA: {error:?}"))
}

fn exercise_io(queue: &mut dyn HardwareQueue, irq: &mut dyn HardIrqHandler) -> Result<(), String> {
    let expected: [u8; SECTOR_SIZE] =
        core::array::from_fn(|index| (index as u8).wrapping_mul(37).wrapping_add(11));
    for op in [RequestOp::Write, RequestOp::Flush, RequestOp::Read] {
        let request = transfer(queue, op, &expected)?;
        let completed = submit_and_wait(queue, irq, request)?;
        completed
            .result
            .map_err(|error| format!("{op:?} sector: {error:?}"))?;
        if op == RequestOp::Read {
            let actual = completed
                .data
                .ok_or("read did not return its DMA backing")?
                .try_into_cpu_buffer()
                .map_err(|_| "read did not return a single CPU buffer")?;
            if actual.as_slice_cpu() != expected {
                return Err("readback differs from written sector".into());
            }
        }
    }
    Ok(())
}

fn stop_device(controller: &mut Block) -> Result<(), String> {
    let started = Instant::now();
    let mut event = ControllerEvent::Shutdown;
    loop {
        match controller
            .advance(event)
            .map_err(|error| format!("stop test device: {error:?}"))?
            .controller_state()
        {
            ControllerState::Shutdown => return Ok(()),
            ControllerState::RegisterPending { retry_after } if started.elapsed() < TIMEOUT => {
                std::thread::sleep(retry_after);
                event = ControllerEvent::RegisterRetry;
            }
            state => return Err(format!("test device did not stop: {state:?}")),
        }
    }
}

fn transfer(
    queue: &dyn HardwareQueue,
    op: RequestOp,
    expected: &[u8; SECTOR_SIZE],
) -> Result<OwnedRequest, String> {
    let direction = match op {
        RequestOp::Read => Some(DmaDirection::FromDevice),
        RequestOp::Write => Some(DmaDirection::ToDevice),
        RequestOp::Flush => None,
        RequestOp::WriteZeroes => return Err("not a guest test operation".into()),
    };
    let data = if let Some(direction) = direction {
        let mut buffer = CpuDmaBuffer::new_zero(
            queue.dma(),
            NonZeroUsize::new(SECTOR_SIZE).unwrap(),
            SECTOR_SIZE,
            direction,
        )
        .map_err(|error| format!("allocate sector DMA: {error:?}"))?;
        if op == RequestOp::Write {
            buffer.copy_from_slice_cpu(expected);
        }
        Some(buffer.prepare_for_device())
    } else {
        None
    };
    Ok(OwnedRequest {
        op,
        lba: TEST_SECTOR,
        block_count: u32::from(data.is_some()),
        data,
        flags: RequestFlags::NONE,
    })
}

fn submit_and_wait(
    queue: &mut dyn HardwareQueue,
    irq: &mut dyn HardIrqHandler,
    request: OwnedRequest,
) -> Result<CompletedRequest, String> {
    let op = request.op;
    let mut batch = OwnedRequestBatch::with_capacity(1);
    batch.push_back(request);
    let mut result = TransferResult::default();
    let submitted = queue.submit_batch_owned(&mut batch, &mut result);
    if submitted.accepted() != 1 || !batch.is_empty() || result.accepted.is_none() {
        return Err(format!(
            "{op:?} submission refused: {:?}",
            submitted.disposition()
        ));
    }
    queue
        .commit_submissions()
        .map_err(|error| format!("publish {op:?}: {error:?}"))?;
    let started = Instant::now();
    while result.completed.is_none() {
        if started.elapsed() >= TIMEOUT {
            return Err(format!("{op:?} completion timed out"));
        }
        // Only this test caller polls the IRQ endpoint. Production transfers
        // it into a registration callback, and neither path polls the queue.
        let ack = irq.ack();
        if ack.control_event().bits() != 0 {
            return Err("device configuration changed during the guest test".into());
        }
        if ack.queues().contains(0) {
            queue
                .drain_completions(&mut result)
                .map_err(|error| format!("drain {op:?}: {error:?}"))?;
        } else {
            core::hint::spin_loop();
        }
    }
    let completed = result.completed.take().expect("completed transfer");
    if Some(completed.id) != result.accepted {
        return Err(format!("{op:?} completed with the wrong request ID"));
    }
    Ok(completed)
}

#[derive(Default)]
struct TransferResult {
    accepted: Option<RequestId>,
    completed: Option<CompletedRequest>,
}

impl SubmissionSink for TransferResult {
    fn accepted(&mut self, id: RequestId) {
        assert!(self.accepted.replace(id).is_none(), "duplicate acceptance");
    }
}

impl CompletionSink for TransferResult {
    fn complete(&mut self, request: CompletedRequest) {
        assert!(
            self.completed.replace(request).is_none(),
            "duplicate completion"
        );
    }
}
