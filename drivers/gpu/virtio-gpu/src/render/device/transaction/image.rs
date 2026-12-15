//! DMA-backed primary image import and upload lifetime.

use alloc::{boxed::Box, collections::BTreeMap};
use core::num::NonZeroUsize;

use dma_api::{
    DmaAccessError, DmaAccessId, DmaAccessPool, DmaDirection, DmaError, DmaMapping,
    DmaSharedMappingBacking,
};
use rdif_display::transaction::{
    Completion, DisplayError, DisplayEvent, DisplayEventSink, DisplayImageId, ImageMapping,
    OperationId, Submission, SubmitError,
};
use rdif_image::{FourCc, ImageFormat, ImageLayout, Modifier, RowPadding, Size};
use virtio_drivers::{Hal, transport::Transport};

use super::{
    DISPLAY_TIMEOUT_NS, Engine, Image, ImageSource, Resource, ResourceKind, VirtIoGpu,
    VirtIoGpuDevice, new_token,
};
use crate::{
    BLOB_MEM_HOST3D, BlobMemory, ControlToken, Error, Resource2dFormat,
    render::{BufferDescriptor, BufferHandle, PixelFormat},
};

// These bounds cover both accepted commands and retained mappings on loss.
pub(super) const IMAGE_JOB_LIMIT: usize = 16;
const IMPORT_LIMIT: usize = 64;

pub(super) struct ImageJob {
    pub(super) deadline: u64,
    operation: OperationId,
    token: ControlToken,
    change: ImageChange,
}

#[derive(Clone, Copy)]
enum ImageChange {
    Import { id: DisplayImageId, image: Image },
    Release { resource: u64 },
}

struct ImportLayout {
    size: Size,
    format: ImageFormat,
    byte_len: usize,
    wire_format: Resource2dFormat,
}

impl ImageJob {
    fn complete(&self, result: Result<(), DisplayError>, sink: &mut dyn DisplayEventSink) {
        sink.publish(match self.change {
            ImageChange::Import { id, .. } => DisplayEvent::ImageImported(Completion {
                operation: self.operation,
                result: result.map(|()| id),
            }),
            ImageChange::Release { .. } => DisplayEvent::ImageReleased(Completion {
                operation: self.operation,
                result,
            }),
        });
    }
}

impl<H: Hal + 'static, T: Transport + Send + 'static> VirtIoGpuDevice<H, T> {
    /// Allocates zeroed CPU-writable storage mapped for primary 2D uploads.
    ///
    /// Use the mapping with this owner's transactional display controller.
    /// Access its CPU bytes only through the mapping, which returns Busy
    /// while an accepted upload can hand the bytes to the device.
    pub fn allocate_display_mapping(
        &self,
        len: NonZeroUsize,
        align: usize,
    ) -> Result<DmaMapping, DisplayError> {
        if self.lost || self.raw.is_reset() {
            return Err(DisplayError::DeviceLost);
        }
        self.display_dma
            .as_ref()
            .ok_or(DisplayError::Unsupported)?
            .allocate_mapping(len, align, DmaDirection::ToDevice)
            .map_err(map_access_error)
    }

    /// Adopts byte storage for the same display generation without making
    /// the guest pages visible to hardware until a leased upload.
    ///
    /// # Safety
    /// The backing must establish device access for this exact owner with
    /// matching attributes for all CPU mappings and no untracked DMA use.
    pub unsafe fn import_shared_display_mapping(
        &self,
        backing: Box<dyn DmaSharedMappingBacking>,
    ) -> Result<DmaMapping, DisplayError> {
        self.display_ready()?;
        let pool = self.display_dma.as_ref().ok_or(DisplayError::Unsupported)?;
        // SAFETY: the caller supplied the device and cache proof, and the
        // pool checks direction, address ranges and its own lifetime.
        unsafe { pool.import_shared_mapping(backing) }.map_err(map_access_error)
    }

    /// Makes an image view of a resource created on this device.
    ///
    /// This validates the view, not whether the host can scan out a particular
    /// texture or export a particular blob. The commit's fenced bind reports
    /// that outcome. Wait for rendering dependencies before submitting a
    /// transaction; the display fence does not order other context rings.
    /// Release the image view before destroying the resource.
    ///
    /// A cursor Set requires a cursor plane and an attached 64×64, packed
    /// linear ARGB8888 2D resource created on the same owner. The layout must
    /// have one plane at offset zero with a 256-byte stride. Imported display
    /// mappings, textures and blobs are not cursor images.
    ///
    /// Retiring the view only stops its primary scanout use. It does not
    /// confirm `RESOURCE_UNMAP_BLOB` or `RESOURCE_UNREF`. Do not wire
    /// BAR-backed blob scanout into a runtime that recycles BAR slots on
    /// legacy cleanup results; that requires confirmed resource teardown
    /// or confirmed device reset (#3170).
    pub fn display_image_from_resource(
        &mut self,
        buffer: BufferHandle,
        layout: &ImageLayout,
    ) -> Result<DisplayImageId, DisplayError> {
        self.display_ready()?;
        let key = buffer.id().get();
        let resource = self.resources.get(&key).ok_or(DisplayError::InvalidImage)?;
        let image = resource_image(key, resource, layout)?;
        let engine = self.transactions.as_mut().expect("validated display face");
        // Framebuffers may present different valid layouts of one backing
        // resource. Each view is checked and tracked independently.
        if engine.images.len() + engine.image_jobs.len() >= IMPORT_LIMIT {
            return Err(DisplayError::Busy);
        }
        let id = DisplayImageId::new(new_token().map_err(|_| DisplayError::OutOfMemory)?.get());
        engine.images.insert(id, image);
        Ok(id)
    }

    pub(super) fn import_display_image(
        &mut self,
        mut request: ImageMapping,
    ) -> Result<Submission<DisplayImageId>, SubmitError<ImageMapping, DisplayError>> {
        let layout = match self.validate_import(&request) {
            Ok(checked) => checked,
            Err(DisplayError::Busy) => return Err(SubmitError::Busy(request)),
            Err(error) => return Err(SubmitError::Rejected { request, error }),
        };
        let engine = self.transactions.as_mut().expect("validated display face");
        let resource_id = self.next_resource;
        let (Some(next_resource), Ok(sequence)) = (resource_id.checked_add(1), new_token()) else {
            return Err(SubmitError::Rejected {
                request,
                error: DisplayError::OutOfMemory,
            });
        };
        let token = match self.raw.enqueue_display_create(
            resource_id,
            layout.size.width,
            layout.size.height,
            layout.wire_format,
        ) {
            Ok(token) => token,
            Err(Error::QueueBusy) => return Err(SubmitError::Busy(request)),
            Err(error) => {
                self.lost = true;
                log::warn!("virtio-gpu: failed to enqueue display image create: {error}");
                return Err(SubmitError::Rejected {
                    request,
                    error: DisplayError::DeviceLost,
                });
            }
        };
        self.next_resource = next_resource;
        let id = DisplayImageId::new(sequence.get());
        let image = Image {
            resource: sequence.get(),
            size: layout.size,
            format: layout.format,
            source: ImageSource::Imported2d {
                byte_len: layout.byte_len,
            },
        };
        let mapping = request.memories.pop().expect("validated single memory");
        self.resources.insert(
            image.resource,
            Resource {
                id: resource_id,
                backing: None,
                kind: ResourceKind::Display2d(mapping),
                attached: false,
            },
        );
        let operation = engine.operation(sequence);
        engine.image_jobs.push(ImageJob {
            operation,
            token,
            deadline: self.raw.ctrl.now_ns().saturating_add(DISPLAY_TIMEOUT_NS),
            change: ImageChange::Import { id, image },
        });
        self.raw.ctrl_notify();
        Ok(Submission::Pending(operation))
    }

    fn validate_import(&self, request: &ImageMapping) -> Result<ImportLayout, DisplayError> {
        self.display_ready()?;
        let pool = self.display_dma.as_ref().ok_or(DisplayError::Unsupported)?;
        let [mapping] = request.memories.as_slice() else {
            return Err(DisplayError::InvalidImage);
        };
        pool.validate_mapping(mapping, DmaDirection::ToDevice)
            .map_err(map_access_error)?;
        let [plane] = request.layout.planes.as_slice() else {
            return Err(DisplayError::InvalidImage);
        };
        let size = request.layout.size;
        let format = request.layout.format;
        let wire_format = match (format.modifier, format.fourcc) {
            (Modifier::LINEAR, FourCc::XRGB8888) => Resource2dFormat::B8G8R8X8Unorm,
            (Modifier::LINEAR, FourCc::ARGB8888) => Resource2dFormat::B8G8R8A8Unorm,
            _ => return Err(DisplayError::Unsupported),
        };
        request
            .validate_linear(RowPadding::FullStride)
            .map_err(|_| DisplayError::InvalidImage)?;
        if plane.memory_index != 0
            || plane.offset != 0
            || size.width > 0xffff
            || size.height > 0xffff
            || size.width.checked_mul(4) != Some(plane.stride)
        {
            return Err(DisplayError::Unsupported);
        }
        let byte_len = plane
            .stride
            .checked_mul(size.height)
            .ok_or(DisplayError::InvalidImage)? as usize;
        let engine = self.transactions.as_ref().expect("validated display face");
        if engine.image_jobs.len() >= IMAGE_JOB_LIMIT
            || engine.images.len() + engine.image_jobs.len() >= IMPORT_LIMIT
        {
            return Err(DisplayError::Busy);
        }
        Ok(ImportLayout {
            size,
            format,
            byte_len,
            wire_format,
        })
    }

    pub(super) fn release_display_image(
        &mut self,
        id: DisplayImageId,
    ) -> Result<Submission<()>, DisplayError> {
        self.display_ready()?;
        let engine = self.transactions.as_mut().expect("validated display face");
        if engine.image_in_use(id) {
            return Err(DisplayError::Busy);
        }
        let image = engine.images.get(&id).ok_or(DisplayError::InvalidImage)?;
        let resource = &self.resources[&image.resource];
        if !matches!(resource.kind, ResourceKind::Display2d(_)) {
            engine.images.remove(&id);
            return Ok(Submission::Complete(()));
        }
        if engine.image_jobs.len() >= IMAGE_JOB_LIMIT {
            return Err(DisplayError::Busy);
        }
        let sequence = new_token().map_err(|_| DisplayError::OutOfMemory)?;
        let token = match self.raw.enqueue_display_unref(resource.id) {
            Ok(token) => token,
            Err(Error::QueueBusy) => return Err(DisplayError::Busy),
            Err(error) => {
                self.lost = true;
                log::warn!("virtio-gpu: failed to enqueue display image unref: {error}");
                return Err(DisplayError::DeviceLost);
            }
        };
        let operation = engine.operation(sequence);
        engine.image_jobs.push(ImageJob {
            operation,
            token,
            deadline: self.raw.ctrl.now_ns().saturating_add(DISPLAY_TIMEOUT_NS),
            change: ImageChange::Release {
                resource: image.resource,
            },
        });
        engine.images.remove(&id);
        self.raw.ctrl_notify();
        Ok(Submission::Pending(operation))
    }
}

pub(super) fn resource_image(
    key: u64,
    resource: &Resource,
    layout: &ImageLayout,
) -> Result<Image, DisplayError> {
    let size = layout.size;
    let format = layout.format;
    let wire_format = match (format.modifier, format.fourcc) {
        (Modifier::LINEAR, FourCc::XRGB8888) => Resource2dFormat::B8G8R8X8Unorm,
        (Modifier::LINEAR, FourCc::ARGB8888) => Resource2dFormat::B8G8R8A8Unorm,
        _ => return Err(DisplayError::Unsupported),
    };
    let [plane] = layout.planes.as_slice() else {
        return Err(DisplayError::InvalidImage);
    };
    if plane.memory_index != 0
        || !(1..=0xffff).contains(&size.width)
        || !(1..=0xffff).contains(&size.height)
    {
        return Err(DisplayError::InvalidImage);
    }

    let packed = || {
        if plane.offset != 0 || size.width.checked_mul(4) != Some(plane.stride) {
            return Err(DisplayError::InvalidImage);
        }
        Ok(())
    };
    let source = match resource.kind {
        ResourceKind::TwoD(BufferDescriptor::Image2d {
            width,
            height,
            stride,
            format,
        }) => {
            packed()?;
            let expected = match wire_format {
                Resource2dFormat::B8G8R8X8Unorm => PixelFormat::Xrgb8888,
                Resource2dFormat::B8G8R8A8Unorm => PixelFormat::Argb8888,
            };
            if !resource.attached
                || width != size.width
                || height != size.height
                || stride != plane.stride
                || format != expected
            {
                return Err(DisplayError::InvalidImage);
            }
            let byte_len = usize::try_from(u64::from(stride) * u64::from(height))
                .map_err(|_| DisplayError::InvalidImage)?;
            ImageSource::Legacy2d { byte_len }
        }
        ResourceKind::ThreeD(desc) => {
            // VirtIO uses Gallium's PIPE_TEXTURE_2D target (2) for a plain texture.
            if desc.target != 2
                || desc.depth > 1
                || desc.array_size > 1
                || desc.last_level != 0
                || desc.samples > 1
            {
                return Err(DisplayError::Unsupported);
            }
            packed()?;
            if desc.width != size.width
                || desc.height != size.height
                || desc.format != wire_format as u32
            {
                return Err(DisplayError::InvalidImage);
            }
            ImageSource::Texture
        }
        ResourceKind::Blob(desc) if desc.memory == BLOB_MEM_HOST3D => {
            // HOST3D has no guest backing that scanout can continue accessing.
            // The BAR alias, when present, is separate from the host image.
            // The bind exposes full rows to the backend, including padding.
            layout
                .validate_linear(&[desc.size], RowPadding::FullStride)
                .map_err(|_| DisplayError::InvalidImage)?;
            let offset = u32::try_from(plane.offset).map_err(|_| DisplayError::InvalidImage)?;
            if !offset.is_multiple_of(4) || !plane.stride.is_multiple_of(4) {
                return Err(DisplayError::InvalidImage);
            }
            ImageSource::Blob {
                format: wire_format as u32,
                stride: plane.stride,
                offset,
            }
        }
        _ => return Err(DisplayError::Unsupported),
    };
    Ok(Image {
        resource: key,
        size,
        format,
        source,
    })
}

impl Engine {
    pub(super) fn service_images<H: Hal, T: Transport>(
        &mut self,
        raw: &mut VirtIoGpu<H, T>,
        resources: &mut BTreeMap<u64, Resource>,
        sink: &mut dyn DisplayEventSink,
    ) -> Result<(), Error> {
        let mut index = 0;
        while let Some(job) = self.image_jobs.get(index) {
            match raw.take_display_result(job.token) {
                Ok(None) if raw.ctrl.now_ns() < job.deadline => index += 1,
                Ok(None) => return Err(Error::TimedOut),
                Ok(Some(())) => {
                    let job = self.image_jobs.swap_remove(index);
                    match job.change {
                        ImageChange::Import { id, image } => {
                            self.images.insert(id, image);
                        }
                        ImageChange::Release { resource } => {
                            resources.remove(&resource);
                        }
                    }
                    job.complete(Ok(()), sink);
                }
                Err(Error::DeviceRejected(_))
                    if let ImageChange::Import { image, .. } = job.change =>
                {
                    // CREATE never hands guest memory to the device.
                    resources.remove(&image.resource);
                    self.image_jobs
                        .swap_remove(index)
                        .complete(Err(DisplayError::Io), sink);
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    pub(super) fn fail_images<H: Hal, T: Transport>(
        &mut self,
        raw: &mut VirtIoGpu<H, T>,
        sink: &mut dyn DisplayEventSink,
    ) {
        for job in self.image_jobs.drain(..) {
            let _ = raw.take_display_result(job.token);
            job.complete(Err(DisplayError::DeviceLost), sink);
        }
    }
}

/// Retains the exact lease for one attached upload, not the host scanout copy.
pub(super) struct UploadLease {
    access: DmaAccessId,
    pub(super) memory: BlobMemory,
}

impl UploadLease {
    pub(super) fn begin(
        pool: &mut DmaAccessPool,
        mapping: &DmaMapping,
        byte_len: usize,
    ) -> Result<Self, DisplayError> {
        let length = u32::try_from(byte_len).map_err(|_| DisplayError::InvalidImage)?;
        let access = pool
            .begin_access(mapping, DmaDirection::ToDevice)
            .map_err(map_access_error)?;
        if let Ok([segment]) = pool.segments(&access)
            && segment.len.get() >= byte_len
            && segment
                .addr
                .as_u64()
                .checked_add(u64::from(length))
                .is_some()
        {
            return Ok(Self {
                access,
                memory: BlobMemory {
                    paddr: segment.addr.as_u64(),
                    length,
                },
            });
        }
        // SAFETY: this new lease has not been published to the device.
        unsafe { pool.retire_after_stop(&access) }.map_err(map_access_error)?;
        Err(DisplayError::InvalidImage)
    }

    pub(super) fn retire_after_detach(self, pool: &mut DmaAccessPool) -> Result<(), Error> {
        // SAFETY: this is called only after the matching fenced DETACH
        // succeeded, following a completed fenced TRANSFER. Neither the host
        // 2D scanout copy nor any subsequent command can access this attachment.
        unsafe { pool.retire_after_stop(&self.access) }.map_err(|_| Error::InvalidResponse)
    }
}

impl<H: Hal, T: Transport> VirtIoGpuDevice<H, T> {
    pub(in crate::render::device) fn retire_display_dma_after_reset(&mut self) {
        if let Some(pool) = self.display_dma.as_mut() {
            pool.close();
            retire_stopped_pool(&self.raw, pool);
        }
    }
}

pub(super) fn retire_stopped_pool<H: Hal, T: Transport>(
    raw: &VirtIoGpu<H, T>,
    pool: &mut DmaAccessPool,
) {
    if !raw.is_reset() {
        return;
    }
    loop {
        let access = pool.records().next().map(|record| record.id().clone());
        let Some(access) = access else { break };
        // SAFETY: the owner only calls this after confirming whole-device
        // reset, which stops all active and quarantined DMA in this pool.
        unsafe { pool.retire_after_stop(&access) }.expect("lease read from this pool");
    }
}

fn map_access_error(error: DmaAccessError) -> DisplayError {
    match error {
        DmaAccessError::Busy | DmaAccessError::Full => DisplayError::Busy,
        DmaAccessError::Dma(DmaError::NoMemory | DmaError::NoIova)
        | DmaAccessError::IdExhausted => DisplayError::OutOfMemory,
        DmaAccessError::Closed | DmaAccessError::Quarantined => DisplayError::DeviceLost,
        _ => DisplayError::InvalidImage,
    }
}
