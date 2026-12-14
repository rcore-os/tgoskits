//! Read-only block device over the ESP-Hosted flash window.
//!
//! The ESP32-S31 firmware maps the `rootfs` and `data` partitions into the
//! flash cache and publishes the window through the shared block. Reads are
//! plain memory accesses; program and erase need the firmware mailbox, so this
//! device is read-only.

use alloc::{boxed::Box, vec::Vec};

use rdif_block::{
    BatchSubmitDisposition, BatchSubmitResult, BlkError, BlockController, CompletedRequest,
    CompletionSink, ControllerEvent, ControllerState, ControllerUpdate, DeviceInfo, DriverGeneric,
    HardwareQueue, OwnedRequestBatch, QueueInfo, QueueLimits, RequestFlags, RequestId, RequestOp,
    SubmissionSink,
    dma_api::{CompletedDma, DmaCoherency, DmaConstraints, DmaDeviceInfo, DmaDomainId},
    validate_owned_request,
};
use rdrive::{probe::OnProbeError, register::ProbeFdt};

use super::PlatformDeviceBlock;

const SHM_ADDR: usize = 0x2f05_0000;
const SHM_SIZE: usize = 0x1000;
const SHM_MAGIC: u32 = 0x4d48_5345; // "ESHM"
const SHM_FLASH: usize = 0x0300;
const SHM_FLASH_SIZE: usize = SHM_FLASH;
const SHM_FLASH_MAP: usize = SHM_FLASH + 0x14;

const BLOCK_SIZE: usize = 512;
const MAX_BLOCKS_PER_REQUEST: u32 = 128;
const MAX_INFLIGHT: usize = 64;

fn read32(base: usize, offset: usize) -> u32 {
    // SAFETY: the probe mapped the complete shared-memory page.
    unsafe { core::ptr::read_volatile((base + offset) as *const u32) }
}

model_register!(
    name: "ESP32-S31 flash window",
    level: ProbeLevel::PreKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[ProbeKind::Fdt {
        compatibles: &["espressif,esp32s31-flash"],
        on_probe: probe_flash_window
    }],
);

fn probe_flash_window(probe: ProbeFdt<'_>) -> Result<(), OnProbeError> {
    let (_info, plat_dev) = probe.into_parts();
    let shm = crate::mmio::iomap(SHM_ADDR, SHM_SIZE)?;
    let shm = shm.as_ptr() as usize;
    if read32(shm, 0) != SHM_MAGIC {
        log::warn!("ESP32-S31 flash window unavailable: shared block has no ESP-Hosted magic");
        return Err(OnProbeError::NotMatch);
    }
    let size = read32(shm, SHM_FLASH_SIZE) as usize;
    let map = read32(shm, SHM_FLASH_MAP) as usize;
    if size == 0 || map == 0 {
        log::warn!("ESP32-S31 flash window unavailable: size={size:#x} map={map:#x}");
        return Err(OnProbeError::NotMatch);
    }
    let window = crate::mmio::iomap(map, size)?;
    if size < 0x438 {
        log::warn!("ESP32-S31 flash window too small: {size:#x}");
        return Err(OnProbeError::NotMatch);
    }
    // SAFETY: the mapped window is at least one block long.
    let ext2_magic =
        unsafe { core::ptr::read_unaligned((window.as_ptr() as usize + 0x438) as *const u16) };
    if ext2_magic != 0xef53 {
        log::warn!(
            "ESP32-S31 flash window has no ext2 superblock (magic={ext2_magic:#x}); keeping the \
             initramfs root"
        );
        return Err(OnProbeError::NotMatch);
    }
    log::info!("ESP32-S31 flash window: map={map:#x} size={size:#x} (read-only ext2)");
    plat_dev.register_block(FlashWindowController::new(window.as_ptr() as usize, size));
    Ok(())
}

struct FlashWindowController {
    size: usize,
    queue: Option<FlashWindowQueue>,
}

impl FlashWindowController {
    fn new(base: usize, size: usize) -> Self {
        let blocks = (size / BLOCK_SIZE) as u64;
        let info = DeviceInfo {
            read_only: true,
            name: Some("esp32s31-flash"),
            ..DeviceInfo::new(blocks, BLOCK_SIZE)
        };
        let dma = axklib::dma::device(DmaDeviceInfo::new(
            DmaDomainId::Direct,
            DmaCoherency::Coherent,
            DmaConstraints::new(u32::MAX as u64),
        ));
        let limits = QueueLimits {
            dma: dma.info(),
            dma_length_alignment: BLOCK_SIZE,
            max_inflight: MAX_INFLIGHT,
            max_submit_batch: MAX_INFLIGHT,
            max_blocks_per_request: MAX_BLOCKS_PER_REQUEST,
            max_write_zeroes_blocks: 0,
            max_segments: 1,
            supported_flags: RequestFlags::NONE,
            supports_flush: true,
        };
        Self {
            size,
            queue: Some(FlashWindowQueue {
                info: QueueInfo {
                    id: 0,
                    device: info,
                    limits,
                },
                base,
                size,
                pending: Vec::new(),
                next_id: 0,
            }),
        }
    }
}

impl DriverGeneric for FlashWindowController {
    fn name(&self) -> &str {
        "esp32s31-flash"
    }
}

impl BlockController for FlashWindowController {
    fn device_info(&self) -> DeviceInfo {
        self.queue.as_ref().map_or_else(
            || DeviceInfo::new((self.size / BLOCK_SIZE) as u64, BLOCK_SIZE),
            |queue| queue.info.device,
        )
    }

    fn max_io_queues(&self) -> usize {
        1
    }

    fn advance(&mut self, event: ControllerEvent) -> Result<ControllerUpdate, BlkError> {
        match event {
            ControllerEvent::Start { .. } => {
                let queue = self.queue.take().ok_or(BlkError::Io)?;
                Ok(ControllerUpdate::with_resources(
                    ControllerState::Ready,
                    alloc::vec![Box::new(queue) as Box<dyn HardwareQueue>],
                    Vec::new(),
                ))
            }
            ControllerEvent::Shutdown => Ok(ControllerUpdate::state(ControllerState::Shutdown)),
            _ => Ok(ControllerUpdate::state(ControllerState::Ready)),
        }
    }
}

struct FlashWindowQueue {
    info: QueueInfo,
    base: usize,
    size: usize,
    pending: Vec<(RequestId, Result<(), BlkError>, Option<CompletedDma>)>,
    next_id: usize,
}

impl FlashWindowQueue {
    fn complete(
        &mut self,
        id: RequestId,
        result: Result<(), BlkError>,
        data: Option<CompletedDma>,
    ) {
        self.pending.push((id, result, data));
    }
}

impl DriverGeneric for FlashWindowQueue {
    fn name(&self) -> &str {
        "esp32s31-flash"
    }
}

impl HardwareQueue for FlashWindowQueue {
    fn id(&self) -> usize {
        0
    }

    fn info(&self) -> QueueInfo {
        self.info
    }

    fn submit_batch_owned(
        &mut self,
        requests: &mut OwnedRequestBatch,
        sink: &mut dyn SubmissionSink,
    ) -> BatchSubmitResult {
        let mut accepted = 0;
        while let Some(request) = requests.pop_front() {
            self.next_id += 1;
            let id = RequestId::new(self.next_id);
            sink.accepted(id);

            let result = validate_owned_request(self.info, &request);
            if let Err(error) = result {
                let data = request.data.map(|data| data.complete_without_device());
                self.complete(id, Err(error), data);
                accepted += 1;
                continue;
            }

            match request.op {
                RequestOp::Read => {
                    let offset = usize::try_from(request.lba)
                        .ok()
                        .and_then(|lba| lba.checked_mul(BLOCK_SIZE));
                    let len = request.data.as_ref().map_or(0, |data| data.len().get());
                    let data = request.data.expect("validated read carries DMA");
                    let Some(offset) = offset else {
                        let data = data.complete_without_device();
                        self.complete(id, Err(BlkError::InvalidRequest), Some(data));
                        accepted += 1;
                        continue;
                    };
                    if offset.checked_add(len).is_none_or(|end| end > self.size) {
                        let data = data.complete_without_device();
                        self.complete(
                            id,
                            Err(BlkError::InvalidBlockIndex(request.lba)),
                            Some(data),
                        );
                        accepted += 1;
                        continue;
                    }
                    let mut buffer = data.into_cpu_buffer();
                    // SAFETY: the queue owns the prepared buffer and no device
                    // can access it before this synchronous completion.
                    let dst = unsafe { buffer.as_mut_slice_cpu() };
                    // SAFETY: the validated range lies inside the mapped window.
                    unsafe {
                        core::ptr::copy_nonoverlapping(
                            (self.base + offset) as *const u8,
                            dst.as_mut_ptr(),
                            len,
                        )
                    };
                    let data = buffer.prepare_for_device().complete_without_device();
                    self.complete(id, Ok(()), Some(data));
                }
                RequestOp::Flush => self.complete(id, Ok(()), None),
                RequestOp::Write | RequestOp::WriteZeroes => {
                    let data = request.data.map(|data| data.complete_without_device());
                    self.complete(id, Err(BlkError::NotSupported), data);
                }
            }
            accepted += 1;
        }
        BatchSubmitResult::new(
            accepted,
            if requests.is_empty() {
                BatchSubmitDisposition::Continue
            } else {
                BatchSubmitDisposition::QueueFull
            },
        )
    }

    fn commit_submissions(&mut self) -> Result<(), BlkError> {
        Ok(())
    }

    fn drain_completions(&mut self, sink: &mut dyn CompletionSink) -> Result<(), BlkError> {
        for (id, result, data) in self.pending.drain(..) {
            sink.complete(CompletedRequest::new(id, result, data));
        }
        Ok(())
    }

    fn shutdown(&mut self, sink: &mut dyn CompletionSink) -> Result<(), BlkError> {
        for (id, _, data) in self.pending.drain(..) {
            sink.complete(CompletedRequest::new(id, Err(BlkError::Io), data));
        }
        Ok(())
    }
}
