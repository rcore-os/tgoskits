use alloc::{
    boxed::Box,
    format,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    any::Any,
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
};

use ax_driver::pci::ivshmem::{DOORBELL_SOURCE_BITMAP_WORDS, IvshmemBar2Policy};
use ax_hal::mem::PhysAddr;
use ax_lazyinit::OnceLock;
use ax_memory_addr::PhysAddrRange;
use ax_runtime::hal::irq::{AutoEnable, IrqHandle, IrqRequest, IrqReturn, ShareMode};
use axfs_ng_vfs::{DeviceId, NodeFlags, SpecialNodeKind, VfsError, VfsResult};
use axivshmem::IVSHMEM_LANE_MAX_PEERS;
use axpoll::{IoEvents, Pollable, SharedRegistrationSink};
use axpoll_set::PollSet;
use bytemuck::{AnyBitPattern, NoUninit};

use super::ivshmem_session::{
    APP_PAYLOAD_LIMIT, IvshmemAttachment, IvshmemChannelState, IvshmemEvents,
    PAYLOAD_PEER_MMAP_OFFSET,
};
use crate::{
    device::{DeviceDriver, DeviceNode},
    mm::{SharedMapping, VmMutPtr, VmPtr, vm_write_slice},
    pseudofs::{DirSchema, SimpleFs},
    sync::Mutex,
    task::future::IrqNotify,
};
const IVSHMEM_MANAGER_MINOR: u32 = 240;
const IVSHMEM_PEER_MINOR_BASE: u32 = 273;
const IVSHMEM_PEER_NODE_COUNT: u32 = IVSHMEM_LANE_MAX_PEERS;

// _IOR('I', 6, struct IvshmemPayloadInfo), whose stable payload is five u64 fields.
const IVSHMEM_PAYLOAD_INFO: u32 = 0x8028_4906;
const PAYLOAD_INFO_VERSION: u64 = 1;
const IVSHMEM_LIST_PEERS: u32 = 0xc020_4907;

// _IOWR('I', 8, struct IvshmemSharedArg), whose stable payload is four u32 fields.
const IVSHMEM_SHARED_ARG: u32 = 0xc010_4908;
const IVSHMEM_SHARED_TX_CHECK: u32 = 1;
const IVSHMEM_SHARED_TX_COMMIT: u32 = 2;
const IVSHMEM_SHARED_RX_POLL: u32 = 3;
const IVSHMEM_SHARED_RX_RELEASE: u32 = 4;
const IVSHMEM_AUTO_MINOR: u32 = 239;

#[repr(C)]
#[derive(Clone, Copy, AnyBitPattern, NoUninit)]
struct IvshmemPayloadInfo {
    version: u64,
    generation: u64,
    local_offset: u64,
    peer_offset: u64,
    payload_size: u64,
}

const _: () = assert!(core::mem::size_of::<IvshmemPayloadInfo>() == 0x28);

#[repr(C)]
#[derive(Clone, Copy, AnyBitPattern, NoUninit)]
struct IvshmemPeerListArg {
    peers: u64,
    capacity: u64,
    count: u64,
    local_peer: u32,
    max_peers: u32,
}

const _: () = assert!(core::mem::size_of::<IvshmemPeerListArg>() == 0x20);

#[repr(C)]
#[derive(Clone, Copy, AnyBitPattern, NoUninit)]
struct IvshmemSharedArg {
    operation: u32,
    offset: u32,
    len: u32,
    sequence: u32,
}

const _: () = assert!(core::mem::size_of::<IvshmemSharedArg>() == 0x10);

struct IvshmemRegistry {
    inner: Mutex<Vec<Option<Box<IvshmemChannelState>>>>,
    poll_sets: Vec<Arc<PollSet>>,
    ivshmem_irq_handle: OnceLock<IrqHandle>,
    deferred_notify: Arc<IrqNotify>,
    notify_service_started: AtomicBool,
    ivshmem_event_logged: AtomicBool,
    // Hard-IRQ context cannot take the registry mutex, so the observed BAR0
    // events accumulate in atomics that the deferred service drains.
    ivshmem_event_status: AtomicU32,
    ivshmem_doorbell_sources: [AtomicU32; DOORBELL_SOURCE_BITMAP_WORDS],
    ivshmem_attachment: Mutex<IvshmemAttachmentState>,
}

enum IvshmemAttachmentState {
    Unattempted,
    Ready(Arc<IvshmemAttachment>),
    Failed,
}

struct AutoPayloadLease {
    attachment: Arc<IvshmemAttachment>,
    generation: u64,
    target_peer: u32,
    peer_epoch: Option<u64>,
}

impl AutoPayloadLease {
    fn map(self: &Arc<Self>, peer: bool) -> VfsResult<SharedMapping> {
        let current_epoch = self.attachment.target_epoch(self.target_peer)?;
        if self.peer_epoch.is_some() && current_epoch != self.peer_epoch {
            return Err(VfsError::Io);
        }
        let (owner, target) = if peer {
            (self.target_peer, self.attachment.peer_id())
        } else {
            (self.attachment.peer_id(), self.target_peer)
        };
        let range = self.attachment.payload_range_to(owner, target)?;
        let capacity = self.attachment.payload_capacity();
        let start = PhysAddr::from_usize(range.start);
        let range = PhysAddrRange::from_start_size(start, capacity);
        let retain: Arc<dyn Any + Send + Sync> = self.clone();
        let uncached = matches!(
            self.attachment.bar2_policy(),
            IvshmemBar2Policy::NormalNonCacheable
        );
        Ok(SharedMapping::restricted_device(
            range, retain, !peer, uncached,
        ))
    }
}

#[derive(Clone)]
struct AutoChannel {
    lease: Arc<AutoPayloadLease>,
}

struct AutoEndpointState {
    channel: Option<AutoChannel>,
    retired: Vec<Weak<AutoPayloadLease>>,
    next_generation: u64,
}

struct IvshmemAutoEndpoint {
    registry: Arc<IvshmemRegistry>,
    state: Mutex<AutoEndpointState>,
    peer_id: Option<u32>,
}

impl IvshmemRegistry {
    fn new(peer_count: usize) -> Self {
        Self {
            inner: Mutex::new((0..peer_count).map(|_| None).collect()),
            poll_sets: (0..peer_count).map(|_| Arc::new(PollSet::new())).collect(),
            ivshmem_irq_handle: OnceLock::new(),
            deferred_notify: Arc::new(IrqNotify::new()),
            notify_service_started: AtomicBool::new(false),

            ivshmem_event_logged: AtomicBool::new(false),

            ivshmem_event_status: AtomicU32::new(0),

            ivshmem_doorbell_sources: [const { AtomicU32::new(0) }; DOORBELL_SOURCE_BITMAP_WORDS],

            ivshmem_attachment: Mutex::new(IvshmemAttachmentState::Unattempted),
        }
    }
    fn start_notify_service(self: &Arc<Self>) -> bool {
        if self
            .notify_service_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return true;
        }
        let registry = Arc::downgrade(self);
        let notify = Arc::clone(&self.deferred_notify);
        match crate::task::kernel_thread_builder("ivshmem-notify-service".into()).spawn(move || {
            loop {
                notify.wait();
                let Some(registry) = registry.upgrade() else {
                    break;
                };
                let events = registry.take_ivshmem_events();
                if !events.is_empty() && !registry.ivshmem_event_logged.swap(true, Ordering::AcqRel)
                {
                    info!("ivshmem MSI-X event");
                }
                registry.advance_ivshmem_sessions(events);
                registry.wake_channel_pollers();
            }
        }) {
            Ok(_service) => true,
            Err(error) => {
                self.notify_service_started.store(false, Ordering::Release);
                warn!("ivshmem: failed to start notify service: {error}");
                false
            }
        }
    }

    #[cfg(all(test, not(axtest)))]
    fn handle_notify_irq(&self) -> IrqReturn {
        // The notify IRQ reports peer progress but does not carry a channel id.
        // Hard IRQ only publishes a coalesced event. The fixed service thread
        // performs PollSet fan-out in task context, where wakers may run.
        self.deferred_notify.notify_irq();
        IrqReturn::Wake
    }

    fn ivshmem_attachment(self: &Arc<Self>) -> VfsResult<Arc<IvshmemAttachment>> {
        let mut slot = self.ivshmem_attachment.lock();
        match &*slot {
            IvshmemAttachmentState::Ready(attachment) => return Ok(Arc::clone(attachment)),
            IvshmemAttachmentState::Failed => return Err(VfsError::NoSuchDevice),
            IvshmemAttachmentState::Unattempted => {}
        }

        let attachment = match IvshmemAttachment::probe() {
            Ok(attachment) => Arc::new(attachment),
            Err(error) => {
                *slot = IvshmemAttachmentState::Failed;
                return Err(error);
            }
        };
        if !self.start_notify_service() {
            *slot = IvshmemAttachmentState::Failed;
            return Err(VfsError::NoMemory);
        }
        let irq = match attachment.irq_binding().and_then(|binding| {
            ax_runtime::irq::resolve_binding_irq(binding).map_err(|error| {
                warn!("ivshmem: failed to resolve ivshmem MSI-X IRQ: {error:?}");
                VfsError::NoSuchDevice
            })
        }) {
            Ok(irq) => irq,
            Err(error) => {
                *slot = IvshmemAttachmentState::Failed;
                return Err(error);
            }
        };

        let irq_registers = attachment.irq_registers();
        let notify = Arc::clone(&self.deferred_notify);
        let registry = Arc::downgrade(self);
        let request = IrqRequest::new(move |_| {
            let events = match irq_registers.take_events() {
                Ok(events) if !events.is_empty() => events,
                Ok(_) | Err(_) => return IrqReturn::Unhandled,
            };
            // Record which peers signalled before waking the service, so it can
            // skip lanes that reported no event instead of rescanning them all.
            if let Some(registry) = registry.upgrade() {
                registry.record_ivshmem_events(events);
            }
            notify.notify_irq();
            IrqReturn::Wake
        })
        .share_mode(ShareMode::Shared)
        .auto_enable(AutoEnable::No);
        let handle = match ax_runtime::hal::irq::request_irq(irq, request) {
            Ok(handle) => handle,
            Err(error) => {
                warn!("ivshmem: failed to register ivshmem MSI-X IRQ {irq:?}: {error:?}");
                *slot = IvshmemAttachmentState::Failed;
                return Err(VfsError::NoSuchDevice);
            }
        };
        if let Err(error) = ax_runtime::hal::irq::enable_irq(handle) {
            warn!("ivshmem: failed to enable ivshmem MSI-X IRQ {irq:?}: {error:?}");
            let _ = ax_runtime::hal::irq::free_irq(handle);
            *slot = IvshmemAttachmentState::Failed;
            return Err(VfsError::NoSuchDevice);
        }

        // The lease stays masked until the hard handler and its deferred
        // service are active. Only then may the endpoint inject MSI-X.
        attachment.enable_irq();
        if let Err(error) = attachment.enable_interrupts() {
            attachment.disable_irq();
            let _ = ax_runtime::hal::irq::disable_irq(handle);
            let _ = ax_runtime::hal::irq::free_irq(handle);
            *slot = IvshmemAttachmentState::Failed;
            return Err(error);
        }

        self.ivshmem_irq_handle.call_once(|| handle);
        *slot = IvshmemAttachmentState::Ready(Arc::clone(&attachment));
        Ok(attachment)
    }

    fn peer_list(self: &Arc<Self>) -> VfsResult<(u32, u32)> {
        let attachment = self.ivshmem_attachment().map_err(|error| match error {
            VfsError::NoSuchDevice | VfsError::InvalidInput => VfsError::OperationNotSupported,
            error => error,
        })?;
        Ok((attachment.peer_id(), attachment.max_peers()))
    }

    /// Accumulates BAR0 events observed in hard-IRQ context.
    fn record_ivshmem_events(&self, events: IvshmemEvents) {
        self.ivshmem_event_status
            .fetch_or(events.status_bits(), Ordering::AcqRel);
        for (word, observed) in self
            .ivshmem_doorbell_sources
            .iter()
            .zip(events.source_words())
        {
            if observed != 0 {
                word.fetch_or(observed, Ordering::AcqRel);
            }
        }
    }

    /// Drains the accumulated BAR0 events for the deferred service.
    fn take_ivshmem_events(&self) -> IvshmemEvents {
        let mut sources = [0u32; DOORBELL_SOURCE_BITMAP_WORDS];
        for (word, pending) in self.ivshmem_doorbell_sources.iter().zip(sources.iter_mut()) {
            *pending = word.swap(0, Ordering::AcqRel);
        }
        let status = self.ivshmem_event_status.swap(0, Ordering::AcqRel);
        IvshmemEvents::new(status, sources)
    }

    fn advance_ivshmem_sessions(&self, events: IvshmemEvents) -> bool {
        if events.is_empty() {
            return false;
        }
        // An epoch change can invalidate any lane, and a doorbell without an
        // attributable source cannot narrow the scan; both fall back to every
        // lane. Otherwise only the peers that rang are advanced, which keeps
        // idle lanes out of the interrupt path.
        let advance_all = events.peer_epoch() || !events.has_sources();
        let mut inner = self.inner.lock();
        let mut terminal = false;
        let mut terminal_poll_sets = Vec::new();
        for session in inner.iter_mut().flatten() {
            if !advance_all && !events.names(session.target_peer()) {
                continue;
            }
            let advance = session.advance();
            terminal |= advance.lost;
            if advance.lost {
                terminal_poll_sets.push(self.poll_sets[session.target_peer() as usize].clone());
            }
        }
        drop(inner);
        for poll_set in terminal_poll_sets {
            // SAFETY: the terminal state was published before the registry lock
            // was released, and this runs in the deferred task-context service.
            // `wake_all` is required for unconditional POLLERR/POLLHUP delivery.
            unsafe { poll_set.wake_all(IoEvents::ERR | IoEvents::HUP) };
        }
        terminal
    }

    fn wake_channel_pollers(&self) -> usize {
        self.poll_sets
            .iter()
            .map(|poll_set| wake_pollers(poll_set, IoEvents::IN | IoEvents::OUT))
            .sum()
    }

    fn provision(
        self: &Arc<Self>,
        generation: u64,
        peer_id: Option<u32>,
    ) -> VfsResult<AutoChannel> {
        let attachment = self.ivshmem_attachment()?;
        let target_peer = match (attachment.is_multi_peer(), peer_id) {
            (true, Some(peer)) if peer < attachment.max_peers() && peer != attachment.peer_id() => {
                peer
            }
            (false, None) => attachment.peer_id() ^ 1,
            (false, Some(_)) => return Err(VfsError::OperationNotSupported),
            _ => return Err(VfsError::InvalidInput),
        };
        let mut inner = self.inner.lock();
        let slot = inner
            .get_mut(target_peer as usize)
            .ok_or(VfsError::InvalidInput)?;
        if slot.is_some() {
            return Err(VfsError::ResourceBusy);
        }
        let peer_epoch = attachment.target_epoch(target_peer)?;
        if peer_id.is_none() && peer_epoch.is_none() {
            return Err(VfsError::NoSuchDevice);
        }
        let session = IvshmemChannelState::attach_with_epoch(
            Arc::clone(&attachment),
            target_peer,
            peer_epoch,
        )?;
        let lease = Arc::new(AutoPayloadLease {
            attachment,
            generation,
            target_peer,
            peer_epoch,
        });
        *slot = Some(Box::new(session));
        Ok(AutoChannel { lease })
    }

    fn release_auto(&self, channel: &AutoChannel) -> VfsResult<()> {
        let index = channel.lease.target_peer as usize;
        let mut inner = self.inner.lock();
        let mut session = inner[index].take().ok_or(VfsError::NoSuchDevice)?;
        let result = session.invalidate();
        drop(inner);
        wake_pollers(&self.poll_sets[index], IoEvents::ERR | IoEvents::HUP);
        result
    }

    fn auto_channel_epoch_valid(&self, channel: &AutoChannel) -> bool {
        let index = channel.lease.target_peer as usize;
        let valid = self.inner.lock()[index]
            .as_mut()
            .is_some_and(|session| session.epoch_valid());
        if !valid {
            // SAFETY: the terminal session state is published while the
            // registry lock is held; wake outside the lock.
            unsafe { self.poll_sets[index].wake_all(IoEvents::ERR | IoEvents::HUP) };
        }
        valid
    }
}
impl Drop for IvshmemRegistry {
    fn drop(&mut self) {
        if let IvshmemAttachmentState::Ready(attachment) = &*self.ivshmem_attachment.lock() {
            if let Err(error) = attachment.disable_interrupts() {
                warn!("ivshmem: failed to disable ivshmem interrupts during teardown: {error:?}");
            }
            attachment.disable_irq();
        }
        if let Some(handle) = self.ivshmem_irq_handle.get().copied() {
            let _ = ax_runtime::hal::irq::disable_irq(handle);
            let _ = ax_runtime::hal::irq::free_irq(handle);
        }
        // The service owns only a Weak registry reference. Wake it once so it
        // can observe that the final registry owner is gone and exit.
        self.deferred_notify.notify();
    }
}
pub(super) fn register_devices(root: &mut DirSchema, fs: Arc<SimpleFs>) {
    let registry = Arc::new(IvshmemRegistry::new(IVSHMEM_LANE_MAX_PEERS as usize));
    root.add(
        "ivshmem",
        DeviceNode::new(
            fs.clone(),
            SpecialNodeKind::CharacterDevice,
            DeviceId::new(10, IVSHMEM_MANAGER_MINOR),
            Arc::new(IvshmemManager {
                registry: registry.clone(),
            }),
        )
        .into_ops(),
    );

    root.add(
        "ivshmem0",
        DeviceNode::new(
            fs.clone(),
            SpecialNodeKind::CharacterDevice,
            DeviceId::new(10, IVSHMEM_AUTO_MINOR),
            Arc::new(IvshmemAutoEndpoint {
                registry: registry.clone(),
                state: Mutex::new(AutoEndpointState {
                    channel: None,
                    retired: Vec::new(),
                    next_generation: 0,
                }),
                peer_id: None,
            }),
        )
        .into_ops(),
    );

    for peer_id in ivshmem_peer_nodes(&registry) {
        root.add(
            format!("ivshmem-peer{peer_id}"),
            DeviceNode::new(
                fs.clone(),
                SpecialNodeKind::CharacterDevice,
                DeviceId::new(10, IVSHMEM_PEER_MINOR_BASE + peer_id),
                Arc::new(IvshmemAutoEndpoint {
                    registry: registry.clone(),
                    state: Mutex::new(AutoEndpointState {
                        channel: None,
                        retired: Vec::new(),
                        next_generation: 0,
                    }),
                    peer_id: Some(peer_id),
                }),
            )
            .into_ops(),
        );
    }
}

/// Returns the remote peer IDs this link exposes as `/dev/ivshmem-peer<N>`.
///
/// PCI probing completes before the pseudofs mounts, so the lane profile is
/// already known here and the node set follows the device instead of the
/// protocol limit: a pair profile or an absent device exposes no peer node, and
/// a message-lane profile exposes exactly its own remote peers. The registry
/// still validates every open, so an impossible peer ID is rejected even when a
/// node exists.
fn ivshmem_peer_nodes(registry: &Arc<IvshmemRegistry>) -> Vec<u32> {
    let Ok(attachment) = registry.ivshmem_attachment() else {
        return Vec::new();
    };
    if !attachment.is_multi_peer() {
        return Vec::new();
    }
    let local_peer = attachment.peer_id();
    (0..attachment.max_peers())
        .filter(|peer| *peer != local_peer)
        .collect()
}

struct IvshmemManager {
    registry: Arc<IvshmemRegistry>,
}

impl DeviceDriver for IvshmemManager {
    fn read_at(&self, _buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
        Err(VfsError::InvalidInput)
    }

    fn write_at(&self, _buf: &[u8], _offset: u64) -> VfsResult<usize> {
        Err(VfsError::InvalidInput)
    }

    fn ioctl(&self, current: &crate::task::UserTaskRef, cmd: u32, arg: usize) -> VfsResult<usize> {
        match cmd {
            IVSHMEM_LIST_PEERS => {
                let mut list_arg = (arg as *mut IvshmemPeerListArg)
                    .vm_read(current)
                    .map_err(vm_error)?;
                let (local_peer, max_peers) = self.registry.peer_list()?;
                let count = max_peers.saturating_sub(1);
                let capacity =
                    usize::try_from(list_arg.capacity).map_err(|_| VfsError::InvalidInput)?;
                if list_arg.peers == 0 {
                    if capacity != 0 {
                        return Err(VfsError::InvalidInput);
                    }
                } else {
                    if capacity < usize::try_from(count).map_err(|_| VfsError::InvalidInput)? {
                        return Err(VfsError::StorageFull);
                    }
                    let mut peers = [0u16; IVSHMEM_PEER_NODE_COUNT as usize];
                    let mut index = 0usize;
                    for peer in 0..max_peers {
                        if peer == local_peer {
                            continue;
                        }
                        let peer = u16::try_from(peer).map_err(|_| VfsError::InvalidInput)?;
                        peers[index] = peer;
                        index += 1;
                    }
                    vm_write_slice(
                        current,
                        usize::try_from(list_arg.peers).map_err(|_| VfsError::InvalidInput)?
                            as *mut u16,
                        &peers[..index],
                    )
                    .map_err(vm_error)?;
                }
                list_arg.count = u64::from(count);
                list_arg.local_peer = local_peer;
                list_arg.max_peers = max_peers;
                (arg as *mut IvshmemPeerListArg)
                    .vm_write(current, list_arg)
                    .map_err(vm_error)?;
                Ok(0)
            }
            _ => Err(VfsError::NotATty),
        }
    }
}

impl IvshmemAutoEndpoint {
    fn current_channel(&self) -> VfsResult<AutoChannel> {
        self.state
            .lock()
            .channel
            .clone()
            .ok_or(VfsError::NoSuchDevice)
    }

    fn channel_ops(&self, channel: &AutoChannel) -> IvshmemChannel {
        IvshmemChannel {
            registry: Arc::clone(&self.registry),
            index: channel.lease.target_peer as usize,
        }
    }

    fn payload_info(&self, channel: &AutoChannel) -> IvshmemPayloadInfo {
        IvshmemPayloadInfo {
            version: PAYLOAD_INFO_VERSION,
            generation: channel.lease.generation,
            local_offset: 0,
            peer_offset: PAYLOAD_PEER_MMAP_OFFSET,
            payload_size: channel.lease.attachment.payload_capacity() as u64,
        }
    }

    fn shared_ioctl(&self, current: &crate::task::UserTaskRef, arg: usize) -> VfsResult<usize> {
        let mut request = (arg as *mut IvshmemSharedArg)
            .vm_read(current)
            .map_err(vm_error)?;
        if !matches!(
            request.operation,
            IVSHMEM_SHARED_TX_CHECK
                | IVSHMEM_SHARED_TX_COMMIT
                | IVSHMEM_SHARED_RX_POLL
                | IVSHMEM_SHARED_RX_RELEASE
        ) {
            return Err(VfsError::InvalidInput);
        }
        (arg as *mut IvshmemSharedArg)
            .vm_write(current, request)
            .map_err(vm_error)?;
        let channel = self.current_channel()?;
        if !self.registry.auto_channel_epoch_valid(&channel) {
            return Err(VfsError::Io);
        }
        let channel_ops = self.channel_ops(&channel);
        match request.operation {
            IVSHMEM_SHARED_TX_CHECK => {
                channel_ops.payload_tx_check(request.offset, request.len)?;
            }
            IVSHMEM_SHARED_TX_COMMIT => {
                channel_ops.payload_tx_commit(request.offset, request.len)?;
            }
            IVSHMEM_SHARED_RX_POLL => {
                let Some((offset, len, sequence)) = channel_ops.payload_rx_poll()? else {
                    return Err(VfsError::WouldBlock);
                };
                request.offset = offset;
                request.len = len;
                request.sequence = sequence;
                (arg as *mut IvshmemSharedArg)
                    .vm_write(current, request)
                    .map_err(vm_error)?;
            }
            IVSHMEM_SHARED_RX_RELEASE => {
                channel_ops.payload_rx_release(request.offset, request.len, request.sequence)?;
            }
            _ => return Err(VfsError::InvalidInput),
        }
        Ok(0)
    }
}

impl DeviceDriver for IvshmemAutoEndpoint {
    fn len(&self) -> VfsResult<u64> {
        let channel = self.current_channel()?;
        if !self.registry.auto_channel_epoch_valid(&channel) {
            return Err(VfsError::Io);
        }
        Ok(channel.lease.attachment.payload_capacity() as u64)
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        let channel = self.current_channel()?;
        if !self.registry.auto_channel_epoch_valid(&channel) {
            return Err(VfsError::Io);
        }
        let result = self.channel_ops(&channel).read_at(buf, offset);
        if matches!(result, Err(VfsError::Io)) {
            self.registry.auto_channel_epoch_valid(&channel);
        }
        result
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
        let channel = self.current_channel()?;
        if !self.registry.auto_channel_epoch_valid(&channel) {
            return Err(VfsError::Io);
        }
        let result = self.channel_ops(&channel).write_at(buf, offset);
        if matches!(result, Err(VfsError::Io)) {
            self.registry.auto_channel_epoch_valid(&channel);
        }
        result
    }

    fn ioctl(&self, current: &crate::task::UserTaskRef, cmd: u32, arg: usize) -> VfsResult<usize> {
        if cmd == IVSHMEM_PAYLOAD_INFO {
            let channel = self.current_channel()?;
            if !self.registry.auto_channel_epoch_valid(&channel) {
                return Err(VfsError::Io);
            }
            let info = self.payload_info(&channel);
            (arg as *mut IvshmemPayloadInfo)
                .vm_write(current, info)
                .map_err(vm_error)?;
            return Ok(0);
        }
        if cmd == IVSHMEM_SHARED_ARG {
            return self.shared_ioctl(current, arg);
        }
        Err(VfsError::NotATty)
    }

    fn flags(&self) -> NodeFlags {
        NodeFlags::NON_CACHEABLE | NodeFlags::STREAM | NodeFlags::PACKET
    }

    fn as_pollable(&self) -> Option<&dyn Pollable> {
        Some(self)
    }

    fn shared_mapping(&self, offset: u64, length: u64) -> Option<SharedMapping> {
        let Ok(channel) = self.current_channel() else {
            return None;
        };
        if !self.registry.auto_channel_epoch_valid(&channel) {
            return None;
        }
        let Ok(length) = usize::try_from(length) else {
            return None;
        };
        if length == 0 || length > channel.lease.attachment.payload_capacity() {
            return None;
        }
        let peer = match offset {
            0 => false,
            PAYLOAD_PEER_MMAP_OFFSET => true,
            _ => return None,
        };
        match channel.lease.map(peer) {
            Ok(mapping) => Some(mapping),
            Err(_) => {
                self.registry.auto_channel_epoch_valid(&channel);
                None
            }
        }
    }

    fn open(&self, _exclusive: bool) -> VfsResult<()> {
        let mut state = self.state.lock();
        state.retired.retain(|lease| lease.strong_count() != 0);
        if state.channel.is_some() || !state.retired.is_empty() {
            return Err(VfsError::ResourceBusy);
        }
        let generation = state
            .next_generation
            .checked_add(1)
            .ok_or(VfsError::NoMemory)?;
        let channel = self.registry.provision(generation, self.peer_id)?;
        state.next_generation = generation;
        state.channel = Some(channel);
        Ok(())
    }

    fn close(&self, _exclusive: bool) {
        let mut state = self.state.lock();
        let Some(channel) = state.channel.take() else {
            return;
        };
        state.retired.retain(|lease| lease.strong_count() != 0);
        state.retired.push(Arc::downgrade(&channel.lease));
        drop(state);
        if let Err(error) = self.registry.release_auto(&channel) {
            warn!("ivshmem0: failed to release automatic ivshmem channel: {error:?}");
        }
    }
}

impl IvshmemAutoEndpoint {
    fn ready_events(&self) -> IoEvents {
        let Ok(channel) = self.current_channel() else {
            return IoEvents::ERR | IoEvents::HUP;
        };
        let events = self.channel_ops(&channel).ready_events();
        if events.intersects(IoEvents::ERR | IoEvents::HUP) {
            self.registry.auto_channel_epoch_valid(&channel);
        }
        events
    }

    fn channel_poll_set(&self) -> Option<Arc<PollSet>> {
        let channel = self.current_channel().ok()?;
        Some(self.registry.poll_sets[channel.lease.target_peer as usize].clone())
    }
}

impl Pollable for IvshmemAutoEndpoint {
    fn poll(&self) -> IoEvents {
        self.ready_events()
    }

    unsafe fn register_shared(&self, sink: &mut dyn SharedRegistrationSink, events: IoEvents) {
        // Always arm the registration on the channel's PollSet before waking.
        // The previous short-circuit ("already ready -> wake and return")
        // skipped `sink.register_shared`, so the PollRegistrar had no queued
        // lease, `is_armed()` was false, and the epoll layer re-registered the
        // interest on every `epoll_wait`.  Each re-registration re-woke the
        // interest while `ready_events()` kept matching (the OUT bit is sticky:
        // `available_slots() != 0`), feeding a self-sustaining ready loop that
        // made epoll_wait return immediately forever with zero external events.
        // Waking after registration keeps the one-shot "initial readiness"
        // notification that epoll users expect.
        if let Some(poll_set) = self.channel_poll_set() {
            unsafe { sink.register_shared(poll_set.as_ref(), events) };
        }
        if self.channel_poll_set().is_none()
            || self
                .ready_events()
                .intersects(events | IoEvents::ALWAYS_POLL)
        {
            sink.waker().wake_by_ref();
        }
    }
}

struct IvshmemChannel {
    registry: Arc<IvshmemRegistry>,
    index: usize,
}
impl IvshmemChannel {
    fn read_at(&self, buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut inner = self.registry.inner.lock();
        let session = inner[self.index].as_mut().ok_or(VfsError::NoSuchDevice)?;
        let (len, events) = session.read(buf)?;
        drop(inner);
        if !events.is_empty() {
            wake_pollers(&self.registry.poll_sets[self.index], events);
        }
        Ok(len)
    }

    fn write_at(&self, buf: &[u8], _offset: u64) -> VfsResult<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if buf.len() > APP_PAYLOAD_LIMIT {
            return Err(VfsError::InvalidInput);
        }
        let mut inner = self.registry.inner.lock();
        let session = inner[self.index].as_mut().ok_or(VfsError::NoSuchDevice)?;
        let (len, events) = session.write(buf)?;
        drop(inner);
        if !events.is_empty() {
            wake_pollers(&self.registry.poll_sets[self.index], events);
        }
        Ok(len)
    }
    fn with_ivshmem_session_mut<T>(
        &self,
        action: impl FnOnce(&mut IvshmemChannelState) -> VfsResult<T>,
    ) -> VfsResult<T> {
        let mut inner = self.registry.inner.lock();
        action(inner[self.index].as_mut().ok_or(VfsError::NoSuchDevice)?)
    }

    fn payload_tx_check(&self, offset: u32, len: u32) -> VfsResult<()> {
        self.with_ivshmem_session_mut(|session| session.payload_tx_check(offset, len))
    }

    fn payload_tx_commit(&self, offset: u32, len: u32) -> VfsResult<u32> {
        self.with_ivshmem_session_mut(|session| session.payload_tx_commit(offset, len))
    }

    fn payload_rx_poll(&self) -> VfsResult<Option<(u32, u32, u32)>> {
        self.with_ivshmem_session_mut(IvshmemChannelState::payload_rx_poll)
    }

    fn payload_rx_release(&self, offset: u32, len: u32, sequence: u32) -> VfsResult<()> {
        self.with_ivshmem_session_mut(|session| session.payload_rx_release(offset, len, sequence))
    }

    fn ready_events(&self) -> IoEvents {
        self.registry.inner.lock()[self.index]
            .as_mut()
            .map_or(IoEvents::ERR | IoEvents::HUP, |session| {
                session.ready_events()
            })
    }
}
fn wake_pollers(poll_set: &PollSet, events: IoEvents) -> usize {
    unsafe { poll_set.wake(events) }
}
fn vm_error(_err: starry_vm::VmError) -> VfsError {
    VfsError::BadAddress
}

#[cfg(all(test, not(axtest)))]
mod tests {
    extern crate std;

    use std::{
        sync::{
            Arc as StdArc,
            atomic::{AtomicUsize, Ordering},
        },
        task::{Wake, Waker},
    };

    use axpoll::{PollRegistrar, SharedObserver};

    use super::*;

    struct Counter(AtomicUsize);

    impl Counter {
        fn new() -> StdArc<Self> {
            StdArc::new(Self(AtomicUsize::new(0)))
        }

        fn count(&self) -> usize {
            self.0.load(Ordering::SeqCst)
        }
    }

    impl Wake for Counter {
        fn wake(self: StdArc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }

        fn wake_by_ref(self: &StdArc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn register_waiter(
        poll_set: &PollSet,
        interests: IoEvents,
    ) -> (StdArc<Counter>, PollRegistrar<SharedObserver>) {
        let counter = Counter::new();
        let waker = Waker::from(counter.clone());
        let mut registrar = PollRegistrar::new(&waker);
        unsafe { registrar.register(poll_set, interests) };
        (counter, registrar)
    }

    #[test]
    fn deferred_notify_service_wakes_registered_channel_pollers() {
        let registry = IvshmemRegistry::new(2);
        let publisher_poll_set = registry.poll_sets[0].clone();
        let subscriber_poll_set = registry.poll_sets[1].clone();

        let (writer, _writer_registration) = register_waiter(&publisher_poll_set, IoEvents::OUT);
        let (reader, _reader_registration) = register_waiter(&subscriber_poll_set, IoEvents::IN);

        assert_eq!(registry.handle_notify_irq(), IrqReturn::Wake);
        assert_eq!(registry.wake_channel_pollers(), 2);
        assert_eq!(writer.count(), 1);
        assert_eq!(reader.count(), 1);
    }

    #[test]
    fn notify_irq_bridge_always_requests_deferred_service() {
        let registry = IvshmemRegistry::new(2);

        assert_eq!(registry.handle_notify_irq(), IrqReturn::Wake);
    }
}
