//! One VirtIO owner for rendering and display.

use alloc::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet, VecDeque},
    string::ToString,
    sync::Arc,
    vec::Vec,
};
use core::{
    num::NonZeroU64,
    sync::atomic::{AtomicU64, Ordering},
};

use dma_api::{DeviceDma, DmaAccessPool, DmaMapping};
use virtio_drivers::{Hal, transport::Transport};

use super::{
    Backing, BlobDescriptor, BufferDescriptor, BufferHandle, BusIdentity, ContextHandle,
    DmaDomainId, DriverVersion, GpuError, GpuIdentity, GpuIrqEndpoint, PixelFormat, Resource3d,
};
use crate::{
    BlobMemory, Error, Resource2dFormat, VirtIoGpu,
    legacy_display::{DisplayEvent, DisplayState, ScanoutBuffer},
};

mod commands;
mod legacy;
mod teardown;
mod transaction;

pub(crate) use teardown::TeardownStep;
pub use teardown::{
    ReclaimedResource, ResourceReclaimProof, ResourceTeardownCompletion, ResourceTeardownId,
    ResourceTeardownRequest, ResourceTeardownStatus,
};

struct Resource {
    id: u32,
    backing: Option<Arc<dyn Backing>>,
    kind: ResourceKind,
    // Persistent legacy attachment only. Display2d attachments belong
    // exclusively to one upload plan and its DMA access lease.
    attached: bool,
}

enum ResourceKind {
    TwoD(BufferDescriptor),
    Display2d(DmaMapping),
    ThreeD(Resource3d),
    Blob(BlobDescriptor),
}

// Normalize to the connection and mode reported by both display faces. A
// change to an unused rectangle must not produce a compatibility event.
#[derive(Clone, Copy, PartialEq, Eq)]
struct OutputSnapshot {
    connected: bool,
    size: Option<(u32, u32)>,
}

fn read_output<H: Hal, T: Transport>(
    raw: &mut VirtIoGpu<H, T>,
    index: u32,
) -> Result<OutputSnapshot, Error> {
    let current = raw.output_info(index)?;
    let width = current.rect.width;
    let height = current.rect.height;
    Ok(OutputSnapshot {
        connected: current.enabled,
        size: (current.enabled && width > 0 && height > 0).then_some((width, height)),
    })
}

fn scanout_format(format: PixelFormat) -> Option<Resource2dFormat> {
    match format {
        PixelFormat::Xrgb8888 => Some(Resource2dFormat::B8G8R8X8Unorm),
        PixelFormat::Argb8888 => Some(Resource2dFormat::B8G8R8A8Unorm),
        _ => None,
    }
}

// Tokens are never reused, including across device instances. Failed
// creations consume a token so stale handles cannot alias later resources.
static NEXT_HANDLE: AtomicU64 = AtomicU64::new(1);

fn new_token() -> Result<NonZeroU64, GpuError> {
    let id = NEXT_HANDLE
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .map_err(|_| GpuError::OutOfMemory)?;
    NonZeroU64::new(id).ok_or(GpuError::OutOfMemory)
}

/// One VirtIO GPU with a single resource table and display owner.
///
/// The adapter is independent of any OS allocator or lock. The caller supplies
/// device-domain DMA backing and serializes mutable access. The transport and
/// backing remain owned until the device confirms detach/unref or is reset.
pub struct VirtIoGpuDevice<H: Hal, T: Transport> {
    raw: VirtIoGpu<H, T>,
    identity: GpuIdentity,
    dma_domain: DmaDomainId,
    next_resource: u32,
    next_context: u32,
    resources: BTreeMap<u64, Resource>,
    contexts: BTreeMap<u64, u32>,
    attachments: BTreeSet<(u64, u64)>,
    outputs: Vec<OutputSnapshot>,
    states: Vec<Option<DisplayState>>,
    events: VecDeque<DisplayEvent>,
    display_change_pending: bool,
    irq_endpoint: Option<Box<dyn GpuIrqEndpoint>>,
    lost: bool,
    cursor_copy_completion: bool,
    transactions: Option<transaction::Engine>,
    display_dma: Option<DmaAccessPool>,
    teardowns: Vec<teardown::Teardown>,
}

// SAFETY: all protocol and resource operations require &mut self, so moving
// this owner between CPUs cannot introduce concurrent transport or DMA access.
// The independently shared IRQ endpoint never borrows fields of this object;
// its transport bridge must serialize raw transport access separately.
unsafe impl<H: Hal, T: Transport + Send> Send for VirtIoGpuDevice<H, T> {}

impl<H: Hal, T: Transport> Drop for VirtIoGpuDevice<H, T> {
    fn drop(&mut self) {
        if self
            .display_dma
            .as_ref()
            .is_some_and(|pool| pool.records().len() != 0)
        {
            // Preserve the raw owner's blocking-reset contract on drop.
            // The task-context stop path can instead retain and retry.
            self.raw.reset();
            self.retire_display_dma_after_reset();
        }
    }
}

impl<H: Hal, T: Transport> VirtIoGpuDevice<H, T> {
    /// Builds the managed GPU without DMA image import support.
    ///
    /// Use [`Self::new_with_dma`] to enable DMA mapping allocation and import.
    pub fn new(
        mut raw: VirtIoGpu<H, T>,
        dma_domain: DmaDomainId,
        mut identity: GpuIdentity,
        irq_endpoint: Option<Box<dyn GpuIrqEndpoint>>,
    ) -> Result<Self, Error> {
        let mut outputs = Vec::new();
        for index in 0..raw.output_count() {
            outputs.push(read_output(&mut raw, index)?);
        }
        identity.driver_name = "virtio_gpu".to_string();
        if identity.device_name.is_empty() {
            identity.device_name = "virtio-gpu0".to_string();
        }
        if identity.description.is_empty() {
            identity.description = "VirtIO GPU".to_string();
        }
        let states = alloc::vec![None; outputs.len()];
        Ok(Self {
            raw,
            identity,
            dma_domain,
            next_resource: 1,
            next_context: 1,
            resources: BTreeMap::new(),
            contexts: BTreeMap::new(),
            attachments: BTreeSet::new(),
            outputs,
            states,
            events: VecDeque::new(),
            display_change_pending: false,
            irq_endpoint,
            lost: false,
            cursor_copy_completion: false,
            transactions: None,
            display_dma: None,
            teardowns: Vec::new(),
        })
    }

    /// Builds a single owner for the initialized transport and its display DMA.
    ///
    /// Supply the DMA capability for this transport's device, including its
    /// cache policy and constraints. Only direct domains are supported because
    /// this transport does not negotiate `VIRTIO_F_ACCESS_PLATFORM`.
    pub fn new_with_dma(
        raw: VirtIoGpu<H, T>,
        dma: DeviceDma,
        identity: GpuIdentity,
        irq_endpoint: Option<Box<dyn GpuIrqEndpoint>>,
    ) -> Result<Self, Error> {
        let domain = dma.info().domain();
        if domain != DmaDomainId::Direct {
            return Err(Error::Unsupported);
        }
        let pool = DmaAccessPool::new(dma, transaction::DISPLAY_LEASE_LIMIT)
            .map_err(|_| Error::DmaError)?;
        let mut owner = Self::new(raw, domain, identity, irq_endpoint)?;
        owner.display_dma = Some(pool);
        Ok(owner)
    }

    /// Creates an identity for a transport with no discoverable bus metadata.
    pub fn virtual_identity() -> GpuIdentity {
        GpuIdentity {
            driver_name: "virtio_gpu".to_string(),
            device_name: "virtio-gpu0".to_string(),
            driver_version: DriverVersion {
                major: 0,
                minor: 1,
                patch: 0,
            },
            description: "VirtIO GPU".to_string(),
            bus: BusIdentity::Virtual,
            modalias: None,
        }
    }

    fn ensure_ready(&mut self) -> Result<(), GpuError> {
        if self.raw.is_reset() && !self.lost {
            self.mark_lost();
        }
        if self.lost {
            Err(GpuError::DeviceLost)
        } else {
            Ok(())
        }
    }

    fn alloc_resource(&mut self) -> Result<(u32, BufferHandle), GpuError> {
        let id = self.next_resource;
        self.next_resource = id.checked_add(1).ok_or(GpuError::OutOfMemory)?;
        let handle = BufferHandle::new(new_token()?);
        Ok((id, handle))
    }

    fn alloc_context(&mut self) -> Result<(u32, ContextHandle), GpuError> {
        let id = self.next_context;
        self.next_context = id.checked_add(1).ok_or(GpuError::OutOfMemory)?;
        let handle = ContextHandle::new(new_token()?);
        Ok((id, handle))
    }

    fn resource_id(&self, handle: BufferHandle) -> Result<u32, GpuError> {
        self.resources
            .get(&handle.id().get())
            .filter(|resource| !matches!(resource.kind, ResourceKind::Display2d(_)))
            .map(|resource| resource.id)
            .ok_or(GpuError::InvalidHandle)
    }

    fn context_id(&self, handle: ContextHandle) -> Result<u32, GpuError> {
        self.contexts
            .get(&handle.id().get())
            .copied()
            .ok_or(GpuError::InvalidHandle)
    }

    fn validate_backing(
        &self,
        backing: &dyn Backing,
        size: usize,
    ) -> Result<Vec<BlobMemory>, GpuError> {
        if size == 0 || backing.len() < size || backing.domain_id() != self.dma_domain {
            return Err(GpuError::InvalidArgument);
        }
        let mut remaining = size;
        let mut entries = Vec::new();
        for segment in backing.segments() {
            if remaining == 0 {
                break;
            }
            let mut address = segment.addr.as_u64();
            let mut length = segment.len.get().min(remaining);
            while length > 0 {
                let part = length.min(u32::MAX as usize);
                let part_u32 = u32::try_from(part).map_err(|_| GpuError::InvalidArgument)?;
                address
                    .checked_add(u64::from(part_u32))
                    .ok_or(GpuError::InvalidArgument)?;
                entries.push(BlobMemory {
                    paddr: address,
                    length: part_u32,
                });
                address += u64::from(part_u32);
                length -= part;
                remaining -= part;
            }
        }
        if remaining != 0 {
            return Err(GpuError::InvalidArgument);
        }
        Ok(entries)
    }

    fn attach_backing(
        &mut self,
        id: u32,
        backing: &Arc<dyn Backing>,
        size: usize,
    ) -> Result<(), GpuError> {
        let entries = self.validate_backing(backing.as_ref(), size)?;
        backing.sync_for_device(0..size)?;
        // SAFETY: backing is retained in the resource table on success; on
        // failure the caller unreferences or resets the device before release.
        unsafe { self.raw.resource_attach_backing_segments(id, &entries) }.map_err(map_error)
    }

    fn confirm_display_resource(&mut self, result: Result<(), Error>) -> Result<(), GpuError> {
        match result {
            Ok(()) => Ok(()),
            Err(Error::QueueBusy) => Err(GpuError::Busy),
            Err(_) => {
                self.lost = true;
                Err(GpuError::DeviceLost)
            }
        }
    }

    fn cleanup_failed_create(&mut self, id: u32) {
        // A failed create may have enqueued commands whose completion the
        // caller cannot observe, and the UNREF submission no longer drains
        // on its own (the hot-path wait moved to the OS layer). This cold
        // recovery path still needs the completion proof before the caller
        // drops its backing, so drain explicitly; `confirm_drain` marks the
        // device lost — stopping all DMA — exactly when that proof stays
        // unconfirmable.
        if self.raw.resource_unref(id).is_err() {
            self.mark_lost();
            return;
        }
        let _ = self.confirm_drain();
    }

    /// Delivers the accumulated fire-and-forget batch and waits until the host
    /// popped every command — the completion proof teardown callers need
    /// before they release backing the device may still DMA.
    ///
    /// An unconfirmable drain (timeout, broken queue) resets the device via
    /// [`Self::mark_lost`]: the reset stops all device DMA, which is what
    /// makes the caller's imminent backing release safe. The error is
    /// therefore terminal `DeviceLost`, not a retryable `TimedOut`.
    fn confirm_drain(&mut self) -> Result<(), GpuError> {
        self.raw.ctrl_notify();
        if self.raw.wait_idle().is_err() {
            self.mark_lost();
            return Err(GpuError::DeviceLost);
        }
        Ok(())
    }

    /// Stops admission and makes one bounded whole-device reset attempt.
    /// A failed readback leaves backing and queues owned by this device.
    /// The caller must keep the owner and external mappings alive and retry.
    /// Transactional display users must also service their completion sink.
    pub fn try_stop_dma(&mut self) -> Result<(), crate::ResetUnconfirmed> {
        self.lost = true;
        self.raw.poll_stop()?;
        self.confirm_resource_teardown_stop();
        if self.transactions.is_none() {
            self.clear_legacy_resources();
        }
        Ok(())
    }

    fn mark_lost(&mut self) {
        // Reset stops all DMA before any backing or scanout reference drops.
        self.raw.reset();
        self.retire_display_dma_after_reset();
        self.lost = true;
        self.confirm_resource_teardown_stop();
        self.clear_legacy_resources();
    }

    fn clear_legacy_resources(&mut self) {
        self.states.fill(None);
        self.display_change_pending = false;
        self.attachments.clear();
        self.contexts.clear();
        self.resources.clear();
    }

    fn resource_is_held(&self, buffer: BufferHandle) -> bool {
        let key = buffer.id().get();
        self.transactions
            .as_ref()
            .is_some_and(|engine| engine.holds_resource(key))
            || self
                .attachments
                .iter()
                .any(|(_, resource)| *resource == key)
            || self.states.iter().flatten().any(|state| {
                state.framebuffer.as_ref().is_some_and(
                    |fb| matches!(&fb.buffer, ScanoutBuffer::Gpu(current) if *current == buffer),
                )
            })
    }
}

fn map_error(error: Error) -> GpuError {
    match error {
        Error::Unsupported => GpuError::Unsupported,
        Error::NotReady => GpuError::NotReady,
        Error::DeviceLost => GpuError::DeviceLost,
        // The queue was reset or observed a foreign completion: every later
        // completion is unobservable, which is the definition of losing the
        // device.
        Error::QueueBroken => GpuError::DeviceLost,
        // A bounded wait expired on a stalled host; the queue stays usable.
        Error::TimedOut => GpuError::TimedOut,
        Error::InvalidParam | Error::Overflow => GpuError::InvalidArgument,
        Error::DeviceRejected(0x1201) => GpuError::OutOfMemory,
        Error::DeviceRejected(0x1202 | 0x1205) => GpuError::InvalidArgument,
        Error::DeviceRejected(0x1203 | 0x1204) => GpuError::InvalidHandle,
        Error::DmaError => GpuError::OutOfMemory,
        Error::VirtIo(virtio_drivers::Error::DmaError) => GpuError::OutOfMemory,
        Error::VirtIo(virtio_drivers::Error::QueueFull | virtio_drivers::Error::AlreadyUsed) => {
            GpuError::Busy
        }
        // The async control queue reports its own exhaustion (ring and parking
        // FIFO full, host not draining) instead of blocking.
        Error::QueueBusy => GpuError::Busy,
        _ => GpuError::Io,
    }
}
