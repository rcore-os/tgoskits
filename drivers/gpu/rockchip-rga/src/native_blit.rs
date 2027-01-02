//! RGA2 direct-DMA submission over the shared image and access contracts.

use alloc::boxed::Box;
use core::{
    num::{NonZeroU64, NonZeroUsize},
    ops::Range,
    sync::atomic::{AtomicU64, Ordering, fence},
};

use dma_api::{
    DeviceDma, DmaAccessError, DmaAccessPool, DmaDirection, DmaDomainId, DmaError, DmaMapping,
    DmaMappingBacking, PreparedBatch, PublishedBatch, RetireBatchError,
};
use rdif_blit::{
    BlitCompletion, BlitError, BlitOperation, BlitSubmission, Completion, OperationId, Submission,
    SubmitError, Surface, Transfer,
};
use rdif_image::{FourCc, ImageMapping, Rect, RowPadding, linear_plane_range};

use crate::{
    backend::{
        RgaBackend, RgaStatus,
        rga2::{command, registers},
    },
    error::RgaError,
    operation::{Blit, DST_MAX_DIMENSION, ImageDesc, PixelFormat, Rect as HwRect, RgaOperation},
};

const COMMAND_BYTES: usize = registers::CMD_BUFFER_WORDS * size_of::<u32>();
// Two images, each with at most two backing mappings, plus the command list.
const MAX_IMAGE_PLANES: usize = 4;
const LEASE_SLOTS: usize = 5;

// IDs only distinguish independently-owned core lifetimes; no data is published here.
static LAST_DEVICE: AtomicU64 = AtomicU64::new(0);

pub(super) struct NativeBlit {
    device: NonZeroU64,
    serial: u64,
    pool: DmaAccessPool,
    command: Option<DmaMapping>,
    pending: Option<Pending>,
    retirement_error: Option<RetireBatchError>,
    retirement_primary_error: Option<BlitError>,
}

struct Pending {
    id: OperationId,
    batch: PublishedBatch,
}

#[derive(Debug)]
enum AdmitError {
    Busy,
    Reject(BlitError),
}

impl From<BlitError> for AdmitError {
    fn from(error: BlitError) -> Self {
        Self::Reject(error)
    }
}

impl From<DmaAccessError> for AdmitError {
    fn from(error: DmaAccessError) -> Self {
        match error {
            DmaAccessError::Busy => Self::Busy,
            error => Self::Reject(mapping_error(error)),
        }
    }
}

pub(super) fn mapping_error(error: DmaAccessError) -> BlitError {
    match error {
        DmaAccessError::Dma(DmaError::NoMemory) => BlitError::NoMemory,
        DmaAccessError::Dma(DmaError::Unsupported(_)) => BlitError::Unsupported,
        DmaAccessError::IdExhausted => BlitError::IdExhausted,
        DmaAccessError::Closed | DmaAccessError::Quarantined => BlitError::Offline,
        _ => BlitError::Mapping,
    }
}

pub(super) fn acknowledge_completion(backend: &mut dyn RgaBackend) {
    backend.ack();
    fence(Ordering::SeqCst);
}

impl NativeBlit {
    pub(super) fn new(dma: DeviceDma) -> Result<Self, BlitError> {
        if dma.info().domain() != DmaDomainId::Direct {
            return Err(BlitError::Mapping);
        }
        let pool = DmaAccessPool::new(dma, NonZeroUsize::new(LEASE_SLOTS).unwrap())
            .map_err(|error| mapping_error(DmaAccessError::Dma(error)))?;
        let device = LAST_DEVICE
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |last| {
                last.checked_add(1)
            })
            .ok()
            .and_then(|last| NonZeroU64::new(last + 1))
            .ok_or(BlitError::IdExhausted)?;
        Ok(Self {
            device,
            serial: 0,
            pool,
            command: None,
            pending: None,
            retirement_error: None,
            retirement_primary_error: None,
        })
    }

    pub(super) fn allocate(
        &self,
        len: NonZeroUsize,
        align: usize,
        direction: DmaDirection,
    ) -> Result<DmaMapping, DmaAccessError> {
        self.pool.allocate_mapping(len, align, direction)
    }

    /// # Safety
    /// The caller has established the real mapping and exclusion contract.
    pub(super) unsafe fn import(
        &self,
        backing: Box<dyn DmaMappingBacking>,
    ) -> Result<DmaMapping, DmaAccessError> {
        // SAFETY: supplied by the caller for this hardware owner.
        unsafe { self.pool.import_mapping(backing) }
    }

    pub(super) fn quarantined_accesses(&self) -> usize {
        if self.pool.is_closed() {
            self.pool.records().len()
        } else {
            0
        }
    }

    /// # Safety
    /// Every DMA access in this closed pool has ended and cannot resume.
    pub(super) unsafe fn retire_quarantine_after_stop(&mut self) -> Result<(), DmaAccessError> {
        if !self.pool.is_closed() {
            return Ok(());
        }
        loop {
            let Some(id) = self.pool.records().next().map(|record| record.id().clone()) else {
                break;
            };
            // SAFETY: the proof covers every quarantined address of this core.
            unsafe { self.pool.retire_after_stop(&id)? };
        }
        self.command = None;
        Ok(())
    }

    pub(super) fn check(&self, request: &BlitOperation) -> Result<(), BlitError> {
        if self.pool.is_closed() {
            return Err(BlitError::Offline);
        }
        // A pure layout check uses offsets. Only admission resolves actual
        // device addresses and rejects overlaps before publishing the batch.
        match lower(request, |image, range, plane, direction| {
            let memory = &image.memories[image.layout.planes[plane].memory_index as usize];
            self.pool.validate_mapping(memory, direction)?;
            Ok(range.start)
        }) {
            Ok(_) => Ok(()),
            Err(AdmitError::Reject(error)) => Err(error),
            Err(AdmitError::Busy) => Err(mapping_error(DmaAccessError::Busy)),
        }
    }

    pub(super) fn submit(
        &mut self,
        backend: &mut dyn RgaBackend,
        request: BlitOperation,
    ) -> BlitSubmission {
        match self.admit(backend, &request) {
            Ok(id) => Ok(Submission::Pending(id)),
            Err(AdmitError::Busy) => Err(SubmitError::Busy(request)),
            Err(AdmitError::Reject(error)) => Err(SubmitError::Rejected { request, error }),
        }
    }

    fn admit(
        &mut self,
        backend: &mut dyn RgaBackend,
        request: &BlitOperation,
    ) -> Result<OperationId, AdmitError> {
        self.check(request)?;
        let sequence = self
            .serial
            .checked_add(1)
            .and_then(NonZeroU64::new)
            .ok_or(BlitError::IdExhausted)?;

        // Resolve and retain each backing while constructing the actual hardware
        // command. Every fallible step is before the command doorbell.
        if self.command.is_none() {
            self.command = Some(self.pool.allocate_mapping(
                NonZeroUsize::new(COMMAND_BYTES).unwrap(),
                COMMAND_BYTES,
                DmaDirection::ToDevice,
            )?);
        }
        let cmd = self.command.as_ref().ok_or(BlitError::Mapping)?;
        let (prepared, address) = prepare_submission(&mut self.pool, cmd, request)?;
        // Re-check cross-pool quarantine across every image plane and the
        // command buffer immediately before launching hardware. Dropping an
        // unpublished `PreparedBatch` cancels its leases without CPU sync.
        let batch = prepared.publish()?;
        // SAFETY: the command and every encoded plane are covered by `batch`,
        // validated and published immediately before the doorbell.
        if let Err(error) = unsafe { backend.start_command(address) } {
            let start_error = start_command_error(error, backend);
            // SAFETY: `RgaBackend::start_command` can fail only before the
            // doorbell, so no hardware access was published for this batch.
            unsafe { self.retire_batch(batch, Some(start_error)) };
            return Err(start_error.into());
        }

        self.serial = sequence.get();
        let id = OperationId {
            device: self.device,
            generation: NonZeroU64::MIN,
            sequence,
        };
        self.pending = Some(Pending { id, batch });
        Ok(id)
    }

    /// # Safety
    /// No further hardware access may use any lease in `batch`.
    unsafe fn retire_batch(&mut self, batch: PublishedBatch, primary_error: Option<BlitError>) {
        // SAFETY: the caller proved non-publication or completion for the whole batch.
        if let Err(error) = unsafe { self.pool.retire_batch_after_stop(batch) } {
            if let Some(primary) = primary_error {
                log::error!(
                    "RGA2 operation failed ({primary}) and could not retire DMA batch ({})",
                    error.error()
                );
            } else {
                log::error!("RGA2 could not retire DMA batch: {}", error.error());
            }
            if self.retirement_error.is_none() {
                self.retirement_error = Some(error);
                self.retirement_primary_error = primary_error;
            } else {
                log::error!(
                    "RGA2 already retained an unretired DMA batch; additional failure: {}",
                    error.error()
                );
            }
            self.pool.quarantine_backings();
        }
    }

    pub(super) fn service(&mut self, backend: &mut dyn RgaBackend) -> Option<BlitCompletion> {
        self.pending.as_ref()?;
        match backend.poll() {
            RgaStatus::Busy => None,
            RgaStatus::Error => self.fail(BlitError::Hardware(backend.diag().int)),
            RgaStatus::Done => {
                let pending = self.pending.take()?;
                acknowledge_completion(backend);
                // SAFETY: RGA2's all-command-finished flag is armed and
                // cleared before each launch. This is the only command in
                // flight and the flag is authoritative for its accesses.
                unsafe { self.retire_batch(pending.batch, None) };
                let result = if self.pool.is_closed() {
                    Err(BlitError::Mapping)
                } else {
                    Ok(())
                };
                Some(Completion {
                    operation: pending.id,
                    result,
                })
            }
        }
    }

    pub(super) fn timeout(
        &mut self,
        backend: &mut dyn RgaBackend,
        id: OperationId,
    ) -> Option<BlitCompletion> {
        if self.pending.as_ref()?.id != id {
            return None;
        }
        self.service(backend)
            .or_else(|| self.fail(BlitError::Timeout))
    }

    fn fail(&mut self, error: BlitError) -> Option<BlitCompletion> {
        let pending = self.pending.take()?;
        // Error and timeout terminate the operation result, not DMA. Keep the
        // command and every image lease until completion or a proven stop.
        self.pool.quarantine();
        Some(Completion {
            operation: pending.id,
            result: Err(error),
        })
    }
}

fn prepare_submission<'a>(
    pool: &'a mut DmaAccessPool,
    cmd: &DmaMapping,
    request: &BlitOperation,
) -> Result<(PreparedBatch<'a>, u32), AdmitError> {
    let mut requests = [(cmd, DmaDirection::ToDevice); LEASE_SLOTS];
    let mut count = 0usize;
    let mut ranges: [Option<Range<u64>>; MAX_IMAGE_PLANES] = core::array::from_fn(|_| None);
    let op = lower(request, |image, range, plane_index, direction| {
        let memory = &image.memories[image.layout.planes[plane_index].memory_index as usize];
        // SAFETY: preview addresses only to encode the private command buffer
        // before the doorbell. Every mapping stays borrowed for this call, and
        // the complete batch covering all images and `cmd` is prepared and
        // published before hardware can read or write any address.
        let [segment] = unsafe { pool.registration_segments(memory, direction) }? else {
            return Err(BlitError::Mapping.into());
        };
        let base = segment.addr.as_u64();
        let start = base.checked_add(range.start).ok_or(BlitError::Mapping)?;
        let end = base.checked_add(range.end).ok_or(BlitError::Mapping)?;
        if ranges
            .iter()
            .flatten()
            .any(|r| r.start < end && start < r.end)
        {
            return Err(BlitError::Overlap.into());
        }
        if count >= MAX_IMAGE_PLANES {
            return Err(BlitError::Geometry.into());
        }
        requests[count] = (memory, direction);
        ranges[count] = Some(start..end);
        count += 1;
        Ok(start)
    })?;
    let words = command::encode(&op).map_err(hw_error)?;
    cmd.with_cpu_bytes(|bytes| {
        for (dst, word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(words.words()) {
            dst.copy_from_slice(&word.to_le_bytes());
        }
    })?;
    // `requests[count]` retains the initial `(cmd, DmaDirection::ToDevice)` entry.
    let prepared = pool.prepare_batch(&requests[..count + 1])?;
    let [cmd_segment] = prepared.segments(count)? else {
        return Err(BlitError::Mapping.into());
    };
    let cmd_addr = u32::try_from(cmd_segment.addr.as_u64()).map_err(|_| BlitError::Mapping)?;
    Ok((prepared, cmd_addr))
}

fn hw_error(error: RgaError) -> BlitError {
    match error {
        RgaError::Unsupported => BlitError::Unsupported,
        _ => BlitError::Geometry,
    }
}

fn start_command_error(error: RgaError, backend: &dyn RgaBackend) -> BlitError {
    match error {
        RgaError::Unsupported => BlitError::Unsupported,
        RgaError::Timeout => BlitError::Timeout,
        RgaError::Hardware => BlitError::Hardware(backend.diag().int),
        RgaError::Dma => BlitError::Mapping,
        _ => BlitError::Geometry,
    }
}

fn storage_format(fourcc: FourCc) -> Result<PixelFormat, BlitError> {
    match fourcc {
        FourCc::ABGR8888 => Ok(PixelFormat::Rgba8888),
        FourCc::XBGR8888 => Ok(PixelFormat::Rgbx8888),
        FourCc::ARGB8888 => Ok(PixelFormat::Bgra8888),
        FourCc::RGBA8888 => Ok(PixelFormat::Abgr8888),
        FourCc::BGR888 => Ok(PixelFormat::Rgb888),
        FourCc::RGB888 => Ok(PixelFormat::Bgr888),
        FourCc::RGB565 => Ok(PixelFormat::Rgb565),
        FourCc::NV12 => Ok(PixelFormat::Nv12),
        FourCc::NV21 => Ok(PixelFormat::Nv21),
        FourCc::NV16 => Ok(PixelFormat::Nv16),
        FourCc::YUYV => Ok(PixelFormat::Yuyv422),
        FourCc::UYVY => Ok(PixelFormat::Uyvy422),
        _ => Err(BlitError::Unsupported),
    }
}

fn rect(rect: Rect) -> Result<HwRect, BlitError> {
    Ok(HwRect {
        x: u32::try_from(rect.origin.x).map_err(|_| BlitError::Geometry)?,
        y: u32::try_from(rect.origin.y).map_err(|_| BlitError::Geometry)?,
        width: rect.size.width,
        height: rect.size.height,
    })
}

fn lower<'a>(
    request: &'a BlitOperation,
    mut address: impl FnMut(
        &'a ImageMapping,
        Range<u64>,
        usize,
        DmaDirection,
    ) -> Result<u64, AdmitError>,
) -> Result<RgaOperation, AdmitError> {
    let mut image = |image: &'a ImageMapping, direction| {
        image
            .validate_linear(RowPadding::FullStride)
            .map_err(BlitError::from)?;
        let layout = &image.layout;
        let format = storage_format(layout.format.fourcc)?;
        let stride = layout.planes[0].stride;
        let mut plane = |index| {
            let plane: rdif_image::PlaneLayout = layout.planes[index];
            if plane.stride != stride || stride / 4 > 0x7fff {
                return Err(BlitError::Geometry.into());
            }
            let range = linear_plane_range(
                layout.size,
                layout.format,
                index,
                plane,
                RowPadding::FullStride,
            )
            .map_err(BlitError::from)?;
            address(image, range, index, direction)
        };
        let desc = ImageDesc {
            width: layout.size.width,
            height: layout.size.height,
            stride_bytes: stride,
            format,
            phys_addr: plane(0)?,
            uv_phys_addr: format.is_semiplanar().then(|| plane(1)).transpose()?,
        };
        desc.validate().map_err(hw_error)?;
        Ok::<_, AdmitError>(desc)
    };
    let (Transfer { src, dst }, csc) = match request {
        BlitOperation::Copy(images)
            if images.src.rect.size == images.dst.rect.size
                && images.src.image.layout.format == images.dst.image.layout.format =>
        {
            (images, None)
        }
        BlitOperation::Copy(_) => return Err(BlitError::Geometry.into()),
        BlitOperation::Transform(images)
            if images.src.image.layout.format == images.dst.image.layout.format =>
        {
            (images, None)
        }
        BlitOperation::Transform(_) => return Err(BlitError::Unsupported.into()),
        BlitOperation::Convert { images, csc } => (images, *csc),
        BlitOperation::Fill {
            dst: Surface {
                image: out,
                rect: window,
            },
            color,
        } => {
            let mut dst = image(out, DmaDirection::FromDevice)?;
            let r = rect(*window)?;
            check_rect(&dst, r)?;
            if dst.format.is_yuv() || r.width > DST_MAX_DIMENSION || r.height > DST_MAX_DIMENSION {
                return Err(BlitError::Unsupported.into());
            }
            // The encoder starts at the supplied base and advances by the
            // original row stride. Limit writes to the validated window.
            let offset = u64::from(r.y) * u64::from(dst.stride_bytes)
                + u64::from(r.x) * u64::from(dst.format.bytes_per_pixel());
            dst.phys_addr = dst
                .phys_addr
                .checked_add(offset)
                .ok_or(BlitError::Mapping)?;
            dst.width = r.width;
            dst.height = r.height;
            return Ok(RgaOperation::Fill { dst, color: *color });
        }
    };
    let src_image = image(&src.image, DmaDirection::ToDevice)?;
    let dst_image = image(&dst.image, DmaDirection::FromDevice)?;
    let src_rect = rect(src.rect)?;
    let dst_rect = rect(dst.rect)?;
    check_rect(&src_image, src_rect)?;
    check_rect(&dst_image, dst_rect)?;
    let op = Blit::new(src_image, dst_image, src_rect, dst_rect, csc);
    op.validate().map_err(hw_error)?;
    Ok(RgaOperation::Blit(op))
}

fn check_rect(image: &ImageDesc, rect: HwRect) -> Result<(), BlitError> {
    if rect.width == 0
        || rect.height == 0
        || rect
            .x
            .checked_add(rect.width)
            .is_none_or(|end| end > image.width)
        || rect
            .y
            .checked_add(rect.height)
            .is_none_or(|end| end > image.height)
        || (image.format.is_yuv() && !(rect.x | rect.width).is_multiple_of(2))
        || !(rect.y | rect.height).is_multiple_of(image.format.chroma_v_subsampling())
    {
        return Err(BlitError::Geometry);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use alloc::{sync::Arc, vec};
    use core::{
        alloc::Layout,
        ptr::NonNull,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use dma_api::{
        CacheOps, CpuAccessModel, CpuMemoryType, DmaAddr, DmaAllocHandle, DmaAllocation,
        DmaBinding, DmaCache, DmaCoherency, DmaConstraints, DmaDeviceInfo, DmaMapHandle,
        DmaMemoryAccess, DmaSegment, DmaStreaming,
    };
    use rdif_image::{ImageFormat, Modifier, PlaneLayout, Point, Size};

    use super::*;
    use crate::{RgaHardwareVersion, RgaVersion, backend::RgaBackend};

    #[test]
    fn overlap_rejects_before_prepare_without_sync_or_start() {
        let dma = new_direct_dma();
        let mut native = NativeBlit::new(dma.clone()).unwrap();
        let storage = TestStorage::new(128, 0x2000_0000);
        let mapping = import_mapping(&native.pool, &dma, &storage, DmaDirection::Bidirectional);
        let request = copy_request(mapping.clone(), 0, mapping, 0);
        let mut backend = MockBackend::default();

        let result = native.submit(&mut backend, request);
        assert!(matches!(
            result,
            Err(SubmitError::Rejected {
                error: BlitError::Overlap,
                ..
            })
        ));
        assert!(!backend.started);
        assert!(native.pending.is_none());
        let stats = native.pool.stats();
        assert_eq!(stats.published_batches, 0);
        assert_eq!(stats.retired_batches, 0);
        assert_eq!(stats.cancelled_batches, 0);
        assert_eq!(stats.cancelled_leases, 0);
        assert_eq!(stats.retired_leases, 0);
        assert_eq!(stats.active_batches, 0);
        assert_eq!(stats.active_leases, 0);
        assert_eq!(storage.to_device_syncs(), 0);
        assert_eq!(storage.to_cpu_syncs(), 0);
    }

    #[test]
    fn cross_pool_quarantine_between_prepare_and_publish_rolls_back() {
        let dma = new_direct_dma();
        let mut native = NativeBlit::new(dma.clone()).unwrap();
        let mut other_pool =
            DmaAccessPool::new(dma.clone(), NonZeroUsize::new(2).unwrap()).unwrap();
        let src_storage = TestStorage::new(128, 0x2000_0000);
        let dst_storage = TestStorage::new(128, 0x2000_1000);
        let src = import_mapping(&native.pool, &dma, &src_storage, DmaDirection::ToDevice);
        let dst = import_mapping(&native.pool, &dma, &dst_storage, DmaDirection::FromDevice);
        let other_src = import_mapping(&other_pool, &dma, &src_storage, DmaDirection::ToDevice);
        let _other_lease = other_pool
            .begin_access(&other_src, DmaDirection::ToDevice)
            .unwrap();

        let request = copy_request(src, 0, dst, 0);
        let cmd: &DmaMapping = &*native.command.insert(
            native
                .pool
                .allocate_mapping(
                    NonZeroUsize::new(COMMAND_BYTES).unwrap(),
                    COMMAND_BYTES,
                    DmaDirection::ToDevice,
                )
                .unwrap(),
        );
        let (prepared, _cmd_addr) = prepare_submission(&mut native.pool, cmd, &request).unwrap();

        other_pool.quarantine_backings();

        assert!(matches!(
            prepared.publish(),
            Err(DmaAccessError::Quarantined)
        ));
        let stats = native.pool.stats();
        assert_eq!(stats.published_batches, 0);
        assert_eq!(stats.retired_batches, 0);
        assert_eq!(stats.cancelled_batches, 1);
        assert_eq!(stats.active_batches, 0);
        assert_eq!(stats.active_leases, 0);
        assert_eq!(src_storage.to_cpu_syncs(), 0);
        assert_eq!(dst_storage.to_cpu_syncs(), 0);
    }

    #[test]
    fn same_backing_disjoint_regions_merges_and_completes() {
        let dma = new_direct_dma();
        let mut native = NativeBlit::new(dma.clone()).unwrap();
        let storage = TestStorage::new(128, 0x2000_0000);
        let mapping = import_mapping(&native.pool, &dma, &storage, DmaDirection::Bidirectional);
        let request = copy_request(mapping.clone(), 0, mapping, 64);
        let mut backend = MockBackend {
            status: RgaStatus::Done,
            ..MockBackend::default()
        };

        let id = match native.submit(&mut backend, request) {
            Ok(Submission::Pending(id)) => id,
            _ => panic!("expected pending submission"),
        };
        assert!(backend.started);
        assert_eq!(native.pool.stats().active_batches, 1);
        assert_eq!(native.pool.stats().active_leases, 2);

        let completion = native.service(&mut backend).unwrap();
        assert_eq!(completion.operation, id);
        assert_eq!(completion.result, Ok(()));
        assert!(backend.acked);
        let stats = native.pool.stats();
        assert_eq!(stats.published_batches, 1);
        assert_eq!(stats.retired_batches, 1);
        assert_eq!(stats.cancelled_batches, 0);
        assert_eq!(stats.active_batches, 0);
        assert_eq!(stats.active_leases, 0);
        assert_eq!(storage.to_device_syncs(), 1);
        assert_eq!(storage.to_cpu_syncs(), 1);
    }

    #[test]
    fn rejected_retirement_retains_cause_and_recoverable_batch() {
        let dma = new_direct_dma();
        let mut native = NativeBlit::new(dma.clone()).unwrap();
        let mut owner = DmaAccessPool::new(dma.clone(), NonZeroUsize::MIN).unwrap();
        let storage = TestStorage::new(128, 0x2000_0000);
        let mapping = import_mapping(&owner, &dma, &storage, DmaDirection::Bidirectional);
        let batch = owner
            .prepare_batch(&[(&mapping, DmaDirection::Bidirectional)])
            .unwrap()
            .publish()
            .unwrap();
        // SAFETY: this model batch was never submitted to hardware.
        unsafe { native.retire_batch(batch, None) };
        assert!(native.pool.is_closed());
        assert_eq!(owner.stats().active_leases, 1);
        assert_eq!(owner.stats().retired_batches, 0);
        assert_eq!(storage.to_cpu_syncs(), 0);
        assert!(matches!(
            storage.gate.try_cpu_access(),
            Err(DmaAccessError::Busy)
        ));
        let error = native.retirement_error.take().unwrap();
        assert!(matches!(error.error(), DmaAccessError::WrongOwner));
        let (reason, batch) = error.into_parts();
        assert!(matches!(reason, DmaAccessError::WrongOwner));
        // SAFETY: this model batch was never submitted to hardware.
        unsafe { owner.retire_batch_after_stop(batch) }.unwrap();
        assert_eq!(owner.stats().active_leases, 0);
        assert_eq!(owner.stats().retired_batches, 1);
        assert_eq!(storage.to_cpu_syncs(), 1);
        assert!(storage.gate.try_cpu_access().is_ok());
    }

    #[test]
    fn dual_start_and_retirement_failure_retains_both_causes_and_quarantines() {
        let dma = new_direct_dma();
        let mut native = NativeBlit::new(dma.clone()).unwrap();
        let mut owner = DmaAccessPool::new(dma.clone(), NonZeroUsize::MIN).unwrap();
        let storage = TestStorage::new(128, 0x2000_0000);
        let mapping = import_mapping(&owner, &dma, &storage, DmaDirection::Bidirectional);
        let batch = owner
            .prepare_batch(&[(&mapping, DmaDirection::Bidirectional)])
            .unwrap()
            .publish()
            .unwrap();
        let mut backend = MockBackend {
            start_error: Some(RgaError::Hardware),
            diag_int: 0x0010,
            ..MockBackend::default()
        };
        // SAFETY: mock backend fails before doorbell without starting hardware.
        let hw_err = unsafe { backend.start_command(0) }.unwrap_err();
        let start_err = start_command_error(hw_err, &backend);
        assert_eq!(start_err, BlitError::Hardware(0x0010));

        // SAFETY: this model batch was never submitted to hardware.
        unsafe { native.retire_batch(batch, Some(start_err)) };
        assert!(native.pool.is_closed());
        assert_eq!(
            native.retirement_primary_error,
            Some(BlitError::Hardware(0x0010))
        );
        assert_eq!(owner.stats().active_leases, 1);
        assert_eq!(owner.stats().retired_batches, 0);
        assert_eq!(storage.to_cpu_syncs(), 0);
        assert!(matches!(
            storage.gate.try_cpu_access(),
            Err(DmaAccessError::Busy)
        ));
        let error = native.retirement_error.take().unwrap();
        assert!(matches!(error.error(), DmaAccessError::WrongOwner));
        let (reason, batch) = error.into_parts();
        assert!(matches!(reason, DmaAccessError::WrongOwner));
        // SAFETY: this model batch was never submitted to hardware.
        unsafe { owner.retire_batch_after_stop(batch) }.unwrap();
        assert_eq!(owner.stats().active_leases, 0);
        assert_eq!(owner.stats().retired_batches, 1);
        assert_eq!(storage.to_cpu_syncs(), 1);
        assert!(storage.gate.try_cpu_access().is_ok());
    }

    fn new_direct_dma() -> DeviceDma {
        let op: &'static TestOp = Box::leak(Box::new(TestOp));
        DeviceDma::new(
            DmaDeviceInfo::new(
                DmaDomainId::Direct,
                DmaCoherency::NonCoherent,
                DmaConstraints::new(u32::MAX as u64),
            ),
            op,
        )
    }

    fn import_mapping(
        pool: &DmaAccessPool,
        dma: &DeviceDma,
        storage: &Arc<TestStorage>,
        direction: DmaDirection,
    ) -> DmaMapping {
        let backing = Box::new(TestBacking {
            device: dma.clone(),
            storage: Arc::clone(storage),
            direction,
        });
        // SAFETY: `TestBacking` retains stable backing storage scoped to `dma`.
        unsafe { pool.import_mapping(backing) }.unwrap()
    }

    fn copy_request(
        src: DmaMapping,
        src_offset: u64,
        dst: DmaMapping,
        dst_offset: u64,
    ) -> BlitOperation {
        let size = Size {
            width: 4,
            height: 4,
        };
        let full = Rect {
            origin: Point { x: 0, y: 0 },
            size,
        };
        let format = ImageFormat {
            fourcc: FourCc::ABGR8888,
            modifier: Modifier::LINEAR,
        };
        let image = |mapping: DmaMapping, offset: u64| {
            Arc::new(ImageMapping {
                layout: rdif_image::ImageLayout {
                    size,
                    format,
                    planes: vec![PlaneLayout {
                        memory_index: 0,
                        offset,
                        stride: 16,
                    }],
                },
                memories: vec![mapping],
            })
        };
        BlitOperation::Copy(Transfer {
            src: Surface {
                image: image(src, src_offset),
                rect: full,
            },
            dst: Surface {
                image: image(dst, dst_offset),
                rect: full,
            },
        })
    }

    struct TestOp;

    unsafe impl DmaAllocation for TestOp {
        fn page_size(&self) -> usize {
            4096
        }

        unsafe fn alloc_contiguous(
            &self,
            _constraints: DmaConstraints,
            layout: Layout,
        ) -> Result<DmaAllocHandle, DmaError> {
            // SAFETY: `layout` is non-zero in tests; freed by `dealloc_contiguous`.
            let ptr = NonNull::new(unsafe { alloc::alloc::alloc_zeroed(layout) })
                .ok_or(DmaError::NoMemory)?;
            // SAFETY: `ptr` owns `layout` for the handle lifetime; mock backend uses
            // synthetic 32-bit direct address `0x1000_0000` without issuing DMA.
            Ok(unsafe { DmaAllocHandle::new(ptr, ptr, DmaAddr::from(0x1000_0000), layout) })
        }

        unsafe fn dealloc_contiguous(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
            // SAFETY: `handle` came from `alloc_contiguous` with matching `layout`.
            unsafe { alloc::alloc::dealloc(handle.allocation_ptr().as_ptr(), handle.layout()) };
            Ok(())
        }

        unsafe fn alloc_coherent(
            &self,
            _constraints: DmaConstraints,
            _layout: Layout,
        ) -> Result<DmaAllocHandle, DmaError> {
            Err(DmaError::NoMemory)
        }

        unsafe fn dealloc_coherent(&self, _handle: DmaAllocHandle) -> Result<(), DmaError> {
            Ok(())
        }
    }

    unsafe impl DmaStreaming for TestOp {
        unsafe fn map_streaming(
            &self,
            _constraints: DmaConstraints,
            _addr: NonNull<u8>,
            _size: NonZeroUsize,
            _direction: DmaDirection,
        ) -> Result<DmaMapHandle, DmaError> {
            Err(DmaError::MappingFailed)
        }

        unsafe fn unmap_streaming(&self, _handle: DmaMapHandle) -> Result<(), DmaError> {
            Ok(())
        }
    }

    impl DmaBinding for TestOp {}

    impl DmaCache for TestOp {
        fn cache_ops(&self) -> Option<&dyn CacheOps> {
            Some(self)
        }
    }

    // Synthetic command buffers never reach hardware. TestBacking separately
    // counts the ownership transfers of the imported image planes.
    impl CacheOps for TestOp {
        unsafe fn flush(&self, _addr: NonNull<u8>, _size: usize) {}

        unsafe fn invalidate(&self, _addr: NonNull<u8>, _size: usize) {}
    }

    struct TestStorage {
        _bytes: alloc::vec::Vec<u8>,
        segment: DmaSegment,
        gate: Arc<DmaMemoryAccess>,
        to_device: AtomicUsize,
        to_cpu: AtomicUsize,
    }

    impl TestStorage {
        fn new(len: usize, addr: u64) -> Arc<Self> {
            Arc::new(Self {
                _bytes: vec![0u8; len],
                segment: DmaSegment::new(DmaAddr::from(addr), NonZeroUsize::new(len).unwrap()),
                gate: Arc::new(DmaMemoryAccess::default()),
                to_device: AtomicUsize::new(0),
                to_cpu: AtomicUsize::new(0),
            })
        }

        fn to_device_syncs(&self) -> usize {
            self.to_device.load(Ordering::Relaxed)
        }

        fn to_cpu_syncs(&self) -> usize {
            self.to_cpu.load(Ordering::Relaxed)
        }
    }

    struct TestBacking {
        device: DeviceDma,
        storage: Arc<TestStorage>,
        direction: DmaDirection,
    }

    // SAFETY: Retains backing bytes and shared gate for the mapping's lifetime
    // without handing out mutable references to its bytes.
    unsafe impl DmaMappingBacking for TestBacking {
        fn device(&self) -> &DeviceDma {
            &self.device
        }
        fn cpu_memory_type(&self) -> CpuMemoryType {
            CpuMemoryType::WriteBack
        }
        fn access_model(&self) -> CpuAccessModel {
            CpuAccessModel::SharedBytes
        }
        fn direction(&self) -> DmaDirection {
            self.direction
        }
        fn segments(&self) -> &[DmaSegment] {
            core::slice::from_ref(&self.storage.segment)
        }
        fn access_gate(&self) -> &Arc<DmaMemoryAccess> {
            &self.storage.gate
        }
        unsafe fn sync_for_device(&self, _: DmaDirection) {
            self.storage.to_device.fetch_add(1, Ordering::Relaxed);
        }
        unsafe fn sync_for_cpu(&self, _: DmaDirection) {
            self.storage.to_cpu.fetch_add(1, Ordering::Relaxed);
        }
    }

    struct MockBackend {
        started: bool,
        acked: bool,
        status: RgaStatus,
        start_error: Option<RgaError>,
        diag_int: u32,
    }

    impl Default for MockBackend {
        fn default() -> Self {
            Self {
                started: false,
                acked: false,
                status: RgaStatus::Busy,
                start_error: None,
                diag_int: 0,
            }
        }
    }

    impl RgaBackend for MockBackend {
        fn generation(&self) -> RgaVersion {
            RgaVersion::Rga2
        }
        fn read_version(&self) -> RgaHardwareVersion {
            RgaHardwareVersion {
                raw: 0,
                major: 3,
                minor: 2,
            }
        }
        unsafe fn start_command(&mut self, _cmd_addr: u32) -> crate::error::Result<()> {
            if let Some(error) = self.start_error {
                return Err(error);
            }
            self.started = true;
            Ok(())
        }
        fn poll(&self) -> RgaStatus {
            self.status
        }
        fn ack(&mut self) {
            self.acked = true;
        }
        fn reset(&mut self) -> crate::error::Result<()> {
            Ok(())
        }
        fn diag(&self) -> crate::backend::RgaDiag {
            crate::backend::RgaDiag {
                int: self.diag_int,
                ..Default::default()
            }
        }
    }
}
