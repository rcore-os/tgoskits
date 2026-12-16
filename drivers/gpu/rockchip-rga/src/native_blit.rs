//! RGA2 direct-DMA submission over the shared image and access contracts.

use alloc::boxed::Box;
use core::{
    num::{NonZeroU64, NonZeroUsize},
    ops::Range,
    sync::atomic::{AtomicU64, Ordering, fence},
};

use dma_api::{
    DeviceDma, DmaAccessError, DmaAccessId, DmaAccessPool, DmaDirection, DmaDomainId, DmaError,
    DmaMapping, DmaMappingBacking, DmaSharedMappingBacking,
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
const LEASE_SLOTS: usize = 5;

// IDs only distinguish independently-owned core lifetimes; no data is published here.
static LAST_DEVICE: AtomicU64 = AtomicU64::new(0);

pub(super) struct NativeBlit {
    device: NonZeroU64,
    serial: u64,
    pool: DmaAccessPool,
    command: Option<DmaMapping>,
    pending: Option<Pending>,
}

struct Pending {
    id: OperationId,
    leases: Leases,
}

struct Leases([Option<DmaAccessId>; LEASE_SLOTS]);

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
            .map_err(|_| BlitError::NoMemory)?;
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

    /// # Safety
    /// Shared byte access must be valid on this exact hardware owner.
    pub(super) unsafe fn import_shared(
        &self,
        backing: Box<dyn DmaSharedMappingBacking>,
    ) -> Result<DmaMapping, DmaAccessError> {
        // SAFETY: the caller supplies the shared mapping contract.
        unsafe { self.pool.import_shared_mapping(backing) }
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
        // Addresses are deliberately unavailable without leases. Use relative
        // byte offsets for the pure hardware layout/geometry check. Admission
        // repeats it with actual addresses, including physical overlap checks.
        self.lower(request, |_, plane, _, _| Ok(plane.start))
            .map(|_| ())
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
        let mut leases = Leases(core::array::from_fn(|_| None));
        let result = self.prepare(request, &mut leases).and_then(|address| {
            // SAFETY: the command and every encoded plane were prepared under
            // leases retained by this pool, with ranges checked before publication.
            unsafe { backend.start_command(address) }.map_err(hw_error)?;
            Ok(())
        });
        if let Err(error) = result {
            // SAFETY: start_command can fail only before the doorbell and the
            // leases have not otherwise been published to hardware.
            unsafe { leases.retire(&mut self.pool) };
            return Err(error);
        }

        self.serial = sequence.get();
        let id = OperationId {
            device: self.device,
            generation: NonZeroU64::MIN,
            sequence,
        };
        self.pending = Some(Pending { id, leases });
        Ok(id)
    }

    fn prepare(&mut self, request: &BlitOperation, leases: &mut Leases) -> Result<u32, AdmitError> {
        // Reuse a lease when the two planes of an image share one memory index.
        let mut resolved: [[Option<(u32, u64)>; 2]; 2] = [[None; 2]; 2];
        let mut ranges: [Option<Range<u64>>; 4] = core::array::from_fn(|_| None);
        let op = lower(request, |image, range, plane_index, direction| {
            let side = usize::from(direction == DmaDirection::FromDevice);
            let memory_index = image.layout.planes[plane_index].memory_index;
            let slot = &mut resolved[side];
            let base = if let Some((_, base)) = slot
                .iter()
                .flatten()
                .find(|(index, _)| *index == memory_index)
            {
                *base
            } else {
                let slot_index = usize::from(slot[0].is_some());
                let memory = &image.memories[memory_index as usize];
                let base =
                    leases.begin(&mut self.pool, memory, direction, side * 2 + slot_index)?;
                slot[slot_index] = Some((memory_index, base));
                base
            };
            let start = base.checked_add(range.start).ok_or(BlitError::Mapping)?;
            let end = base.checked_add(range.end).ok_or(BlitError::Mapping)?;
            if ranges
                .iter()
                .flatten()
                .any(|r| r.start < end && start < r.end)
            {
                return Err(BlitError::Overlap.into());
            }
            ranges[side * 2 + plane_index] = Some(start..end);
            Ok(start)
        })?;
        let words = command::encode(&op).map_err(hw_error)?;
        let cmd = match &self.command {
            Some(cmd) => cmd,
            None => self.command.insert(self.pool.allocate_mapping(
                NonZeroUsize::new(COMMAND_BYTES).unwrap(),
                COMMAND_BYTES,
                DmaDirection::ToDevice,
            )?),
        };
        cmd.with_cpu_bytes(|bytes| {
            for (dst, word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(words.words()) {
                dst.copy_from_slice(&word.to_le_bytes());
            }
        })?;
        let address = leases.begin(&mut self.pool, cmd, DmaDirection::ToDevice, LEASE_SLOTS - 1)?;
        u32::try_from(address).map_err(|_| BlitError::Mapping.into())
    }

    fn lower(
        &self,
        request: &BlitOperation,
        mut address: impl FnMut(
            &ImageMapping,
            Range<u64>,
            usize,
            DmaDirection,
        ) -> Result<u64, BlitError>,
    ) -> Result<RgaOperation, BlitError> {
        match lower(request, |image, range, plane, direction| {
            let memory = &image.memories[image.layout.planes[plane].memory_index as usize];
            self.pool.validate_mapping(memory, direction)?;
            Ok(address(image, range, plane, direction)?)
        }) {
            Ok(op) => Ok(op),
            Err(AdmitError::Reject(error)) => Err(error),
            Err(AdmitError::Busy) => unreachable!("pure layout check never acquires a reservation"),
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
                unsafe { pending.leases.retire(&mut self.pool) };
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

impl Leases {
    fn begin(
        &mut self,
        pool: &mut DmaAccessPool,
        mapping: &DmaMapping,
        direction: DmaDirection,
        slot: usize,
    ) -> Result<u64, AdmitError> {
        // Record the lease immediately so a later validation failure unwinds
        // it, even if segment lookup or the next plane's reservation fails.
        let id = self.0[slot].insert(pool.begin_access(mapping, direction)?);
        let [segment] = pool.segments(id)? else {
            return Err(BlitError::Mapping.into());
        };
        Ok(segment.addr.as_u64())
    }

    /// # Safety
    /// No further hardware access may use any lease in this list.
    unsafe fn retire(self, pool: &mut DmaAccessPool) {
        for id in self.0.into_iter().flatten() {
            // SAFETY: the caller proved non-publication or completion for the list.
            if let Err(error) = unsafe { pool.retire_after_stop(&id) } {
                // The pool still retains any unretired lease.
                log::error!("RGA2 could not retire DMA lease {id:?}: {error}");
                pool.quarantine();
            }
        }
    }
}

fn hw_error(error: RgaError) -> BlitError {
    match error {
        RgaError::Unsupported => BlitError::Unsupported,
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

fn lower(
    request: &BlitOperation,
    mut address: impl FnMut(&ImageMapping, Range<u64>, usize, DmaDirection) -> Result<u64, AdmitError>,
) -> Result<RgaOperation, AdmitError> {
    let mut image = |image: &ImageMapping, direction| {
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
