//! One VirtIO owner for rendering and display.

use alloc::{
    collections::{BTreeMap, BTreeSet},
    string::ToString,
    vec::Vec,
};
use core::{
    mem::{ManuallyDrop, forget, take},
    num::NonZeroU64,
    sync::atomic::{AtomicU64, Ordering},
};

use dma_api::{
    DmaAccessError, DmaAccessId, DmaAccessPool, DmaDirection, DmaError, DmaMapping, DmaSegment,
};

use super::{
    BlobDescriptor, BufferDescriptor, BufferHandle, BusIdentity, ContextHandle, DriverVersion,
    GpuError, GpuIdentity, GpuIrqEndpoint, GpuIrqEvent, PixelFormat, Resource3d,
};
use crate::{BlobMemory, Error, GpuInterrupt, Resource2dFormat, VirtIoGpu};

mod commands;
mod render_access;
mod teardown;
mod transaction;

pub(crate) use teardown::TeardownStep;
pub use teardown::{ReclaimedResource, ResourceReclaimProof, ResourceTeardownRequest};

struct Resource {
    id: u32,
    backing: Option<GuestBacking>,
    kind: ResourceKind,
    // A persistent address registration, not permission to access the bytes.
    // Display2d attachments belong exclusively to one upload plan.
    attached: bool,
}

struct GuestBacking {
    mapping: DmaMapping,
    access: GuestAccess,
}

enum GuestAccess {
    /// Ordinary 2D/3D transfers and rendering; idle registrations own only the
    /// mapping. Each epoch spans all pending render tickets using the resource.
    Commands(Option<render_access::RenderEpoch>),
    /// Guest-backed blobs may be accessed independently of render tickets.
    Persistent(DmaAccessId),
}

enum ResourceKind {
    // Legacy uploads (including the cursor) read guest bytes only for the
    // fenced transfer. The scanout/cursor consumes the host resource.
    TwoD(BufferDescriptor),
    // An imported scanout uploads through a temporary display attachment.
    Display2d(DmaMapping),
    ThreeD(Resource3d),
    // Host-only blobs have no guest mapping. Guest blobs keep their lease
    // through UNREF/reset; alternating conflicting uses is not supported.
    Blob(BlobDescriptor),
}

// Normalize to the connection and mode advertised by the device. A
// change to an unused rectangle must not produce a compatibility event.
#[derive(Clone, Copy, PartialEq, Eq)]
struct OutputSnapshot {
    connected: bool,
    size: Option<(u32, u32)>,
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
pub struct VirtIoGpuDevice {
    raw: ManuallyDrop<VirtIoGpu>,
    identity: GpuIdentity,
    next_resource: u32,
    next_context: u32,
    resources: BTreeMap<u64, Resource>,
    contexts: BTreeMap<u64, u32>,
    attachments: BTreeSet<(u64, u64)>,
    outputs: Vec<OutputSnapshot>,
    irq_endpoint: Option<GpuInterrupt>,
    lost: bool,
    transactions: Option<transaction::Engine>,
    display_dma: DmaAccessPool,
    render_dma: DmaAccessPool,
    render_completions_seen: u64,
    // Keys of live resources with Commands(Some(_)); the resources own the epochs.
    live_render_epochs: Vec<u64>,
    // Only this prefix of the bounded teardown queue has an active render epoch.
    teardown_render_epochs: usize,
    teardowns: Vec<teardown::Teardown>,
}

impl GpuIrqEndpoint for GpuInterrupt {
    fn handle_irq(&mut self) -> GpuIrqEvent {
        let pending = !self.ack().is_empty();
        GpuIrqEvent {
            handled: pending,
            work_pending: pending,
        }
    }
}

impl Drop for VirtIoGpuDevice {
    fn drop(&mut self) {
        if let Err(error) = self.raw.try_stop() {
            log::error!("virtio-gpu: {error}; isolating queues, backing and resource owners");
            self.isolate_resources();
            return;
        }
        self.retire_display_dma_after_reset();
        self.retire_render_dma_after_reset();
        // SAFETY: Reset is confirmed; this drops the raw owner exactly once.
        unsafe { ManuallyDrop::drop(&mut self.raw) };
    }
}

impl VirtIoGpuDevice {
    /// Uses the transport's DMA capability for all display imports and uploads.
    pub fn new(mut raw: VirtIoGpu, mut identity: GpuIdentity) -> Result<Self, Error> {
        let display_dma = DmaAccessPool::new(raw.dma().clone(), transaction::DISPLAY_LEASE_LIMIT)
            .map_err(|_| Error::DmaError)?;
        let render_dma = DmaAccessPool::new_growing(raw.dma().clone());
        let outputs = read_outputs(&mut raw)?;
        let irq_endpoint = Some(raw.take_interrupt()?);
        identity.driver_name = "virtio_gpu".to_string();
        if identity.device_name.is_empty() {
            identity.device_name = "virtio-gpu0".to_string();
        }
        if identity.description.is_empty() {
            identity.description = "VirtIO GPU".to_string();
        }
        Ok(Self {
            raw: ManuallyDrop::new(raw),
            identity,
            next_resource: 1,
            next_context: 1,
            resources: BTreeMap::new(),
            contexts: BTreeMap::new(),
            attachments: BTreeSet::new(),
            outputs,
            irq_endpoint,
            lost: false,
            transactions: None,
            display_dma,
            render_dma,
            render_completions_seen: 0,
            live_render_epochs: Vec::new(),
            teardown_render_epochs: 0,
            teardowns: Vec::new(),
        })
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
        if self.lost {
            if !self.raw.is_reset() {
                let _ = self.try_stop_dma();
            }
            return Err(self.stop_error());
        }
        if self.raw.stop_requested() {
            return Err(self.mark_lost());
        }
        Ok(())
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

    fn prepare_registered_backing(
        &self,
        mapping: DmaMapping,
        size: usize,
        direction: DmaDirection,
    ) -> Result<(GuestBacking, Vec<BlobMemory>), GpuError> {
        Self::validate_backing(&mapping, size)?;
        // SAFETY: ATTACH only registers addresses for ordinary 2D/3D
        // resources. The owner survives fenced teardown/reset, and each
        // command that can use the mapping obtains a coordinated lease.
        let segments = unsafe { self.render_dma.registration_segments(&mapping, direction) }
            .map_err(map_render_dma_error)?;
        let entries = backing_entries(segments, size)?;
        let access = GuestAccess::Commands(None);
        Ok((GuestBacking { mapping, access }, entries))
    }

    fn prepare_blob_backing(
        &mut self,
        mapping: DmaMapping,
        size: usize,
    ) -> Result<(GuestBacking, Vec<BlobMemory>), GpuError> {
        Self::validate_backing(&mapping, size)?;
        let access = self
            .render_dma
            .begin_access(&mapping, DmaDirection::Bidirectional)
            .map_err(map_render_dma_error)?;
        let entries = self
            .render_dma
            .segments(&access)
            .map_err(map_render_dma_error)
            .and_then(|segments| backing_entries(segments, size));
        match entries {
            Ok(entries) => Ok((
                GuestBacking {
                    mapping,
                    access: GuestAccess::Persistent(access),
                },
                entries,
            )),
            Err(error) => {
                // SAFETY: preparation hasn't published the addresses.
                unsafe { self.retire_render_access(&access) };
                Err(error)
            }
        }
    }

    fn validate_backing(mapping: &DmaMapping, size: usize) -> Result<(), GpuError> {
        if size == 0 || size > mapping.len().get() {
            return Err(GpuError::InvalidArgument);
        }
        // This driver cannot clean a shared non-coherent CPU alias for each
        // overlapping read in a render epoch. Do not admit that mapping.
        if mapping.shared_read_requires_clean() {
            return Err(GpuError::Unsupported);
        }
        Ok(())
    }

    /// # Safety
    /// The address was never published, or the device can no longer use it.
    unsafe fn retire_render_access(&mut self, access: &DmaAccessId) {
        // A confirmed whole-device stop already retired every record.
        if !self.render_dma.is_closed() {
            // SAFETY: The caller has the access-specific retirement evidence.
            unsafe { self.render_dma.retire_after_stop(access) }.expect("live render DMA lease");
        }
    }

    fn retire_render_dma_after_reset(&mut self) {
        self.render_dma.close();
        retire_stopped_pool(&self.raw, &mut self.render_dma);
        self.live_render_epochs.clear();
        self.teardown_render_epochs = 0;
    }

    #[cfg(test)]
    pub(crate) fn test_dma_scope(&self) -> &dma_api::DeviceDma {
        self.raw.dma()
    }

    fn cleanup_failed_create(&mut self, id: u32) -> bool {
        // Creation may already have attached guest pages. A rejected or
        // ambiguous cleanup cannot authorize dropping them.
        if self.raw.unref_display_resource(id).is_ok() {
            true
        } else {
            self.mark_lost() == GpuError::DeviceLost
        }
    }

    /// Delivers the accumulated fire-and-forget batch and waits until the host
    /// popped every command — the completion proof teardown callers need
    /// before they release backing the device may still DMA.
    ///
    /// If the drain fails, only a confirmed reset can authorize backing
    /// release. An I/O error means the stop request still lacks proof.
    fn confirm_drain(&mut self) -> Result<(), GpuError> {
        self.raw.ctrl_notify();
        if self.raw.wait_idle().is_err() {
            return Err(self.mark_lost());
        }
        self.reap_render_completions();
        Ok(())
    }

    /// Stops admission and checks whole-device reset readback once.
    /// A failed readback leaves backing and queues owned by this device.
    /// The caller must keep the owner and external mappings alive and retry.
    /// Transactional display users must also service their completion sink.
    pub fn try_stop_dma(&mut self) -> Result<(), crate::ResetUnconfirmed> {
        self.lost = true;
        self.raw.poll_stop()?;
        self.finish_render_stop();
        Ok(())
    }

    fn command_error(&mut self, error: Error) -> GpuError {
        if matches!(error, Error::DeviceLost | Error::QueueBroken) {
            if self.lost {
                self.stop_error()
            } else {
                self.mark_lost()
            }
        } else {
            map_error(error)
        }
    }

    fn mark_lost(&mut self) -> GpuError {
        self.lost = true;
        let stop = if self.raw.stop_requested() {
            self.raw.poll_stop()
        } else {
            self.raw.try_stop()
        };
        match stop {
            Ok(()) => self.finish_render_stop(),
            Err(error) => log::error!("virtio-gpu: {error}; retaining backing and resources"),
        }
        self.stop_error()
    }

    fn stop_error(&self) -> GpuError {
        if self.raw.is_reset() {
            GpuError::DeviceLost
        } else {
            GpuError::Io
        }
    }

    fn finish_render_stop(&mut self) {
        self.confirm_resource_teardown_stop();
        if self.transactions.is_none() {
            self.clear_render_resources();
        }
    }

    fn isolate_resources(&mut self) {
        self.display_dma.quarantine_backings();
        self.render_dma.quarantine_backings();
        for resource in self
            .resources
            .values()
            .chain(self.teardowns.iter().map(|job| &job.resource))
        {
            if let Some(backing) = &resource.backing {
                backing.mapping.quarantine_backing();
            }
            if let ResourceKind::Display2d(mapping) = &resource.kind {
                mapping.quarantine_backing();
            }
        }
        // This owner is being dropped with no way to retry. Keep the ordinary
        // mappings, any pending display owners, and the BAR reservations in
        // accepted retirements. Access pools also retain their live leases.
        forget(take(&mut self.resources));
        forget(take(&mut self.transactions));
        forget(take(&mut self.teardowns));
    }

    fn clear_render_resources(&mut self) {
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
    }
}

// GET_DISPLAY_INFO returns every scanout in one response. Do not combine
// snapshots from different host configurations during a resize.
fn read_outputs(raw: &mut VirtIoGpu) -> Result<Vec<OutputSnapshot>, Error> {
    let count = raw.output_count() as usize;
    if count == 0 {
        return Ok(Vec::new());
    }
    let info = raw.display_info()?;
    Ok(info.pmodes[..count]
        .iter()
        .map(|mode| {
            let connected = mode.enabled != 0;
            let (width, height) = (mode.rect.width, mode.rect.height);
            OutputSnapshot {
                connected,
                size: (connected
                    && (1..=0xffff).contains(&width)
                    && (1..=0xffff).contains(&height))
                .then_some((width, height)),
            }
        })
        .collect())
}

pub(super) fn retire_stopped_pool(raw: &VirtIoGpu, pool: &mut DmaAccessPool) {
    if !raw.is_reset() {
        return;
    }
    loop {
        let access = pool.records().next().map(|record| record.id().clone());
        let Some(access) = access else { break };
        // SAFETY: Confirmed reset stops every access tracked by this pool.
        unsafe { pool.retire_after_stop(&access) }.expect("lease read from this pool");
    }
}

fn backing_entries(segments: &[DmaSegment], size: usize) -> Result<Vec<BlobMemory>, GpuError> {
    let mut remaining = size;
    let mut entries = Vec::new();
    for segment in segments {
        if remaining == 0 {
            break;
        }
        let mut address = segment.addr.as_u64();
        let mut length = segment.len.get().min(remaining);
        while length > 0 {
            let part = length.min(u32::MAX as usize);
            let part_u32 = u32::try_from(part).map_err(|_| GpuError::InvalidArgument)?;
            let next_address = address
                .checked_add(u64::from(part_u32))
                .ok_or(GpuError::InvalidArgument)?;
            entries.try_reserve(1).map_err(|_| GpuError::OutOfMemory)?;
            entries.push(BlobMemory {
                paddr: address,
                length: part_u32,
            });
            address = next_address;
            length -= part;
            remaining -= part;
        }
    }
    if remaining != 0 {
        return Err(GpuError::InvalidArgument);
    }
    Ok(entries)
}

fn map_render_dma_error(error: DmaAccessError) -> GpuError {
    match error {
        DmaAccessError::Busy | DmaAccessError::Full => GpuError::Busy,
        DmaAccessError::Closed | DmaAccessError::Quarantined => GpuError::Io,
        DmaAccessError::Dma(DmaError::NoMemory | DmaError::NoIova)
        | DmaAccessError::IdExhausted => GpuError::OutOfMemory,
        DmaAccessError::Dma(DmaError::Unsupported(_)) => GpuError::Unsupported,
        _ => GpuError::InvalidArgument,
    }
}

fn map_error(error: Error) -> GpuError {
    match error {
        Error::Unsupported => GpuError::Unsupported,
        Error::NotReady => GpuError::NotReady,
        // A bounded wait expired on a stalled host; the queue stays usable.
        Error::TimedOut => GpuError::TimedOut,
        Error::InvalidParam | Error::Overflow => GpuError::InvalidArgument,
        Error::DeviceRejected(0x1201) => GpuError::OutOfMemory,
        Error::DeviceRejected(0x1202 | 0x1205) => GpuError::InvalidArgument,
        Error::DeviceRejected(0x1203 | 0x1204) => GpuError::InvalidHandle,
        Error::DmaError => GpuError::OutOfMemory,
        Error::VirtIo(ax_virtio_transport::Error::DmaError) => GpuError::OutOfMemory,
        Error::VirtIo(
            ax_virtio_transport::Error::QueueFull | ax_virtio_transport::Error::AlreadyUsed,
        ) => GpuError::Busy,
        // The async control queue reports its own exhaustion (ring and parking
        // FIFO full, host not draining) instead of blocking.
        Error::QueueBusy => GpuError::Busy,
        _ => GpuError::Io,
    }
}
