//! One task owns the control ring. Blocking commands use two persistent
//! DMA pages. Asynchronous commands own disjoint slots until reclaim or
//! confirmed device reset. Boundary notifications deliver a batch.
//!
//! A used entry returns its buffers. A tracked display command also needs
//! a matching fenced response. Rendering can retire out of order, so a
//! later completion never implies that an earlier ticket is ready.

use alloc::{boxed::Box, collections::VecDeque, vec::Vec};
use core::{
    hint::spin_loop,
    mem::size_of,
    sync::atomic::{AtomicU64, Ordering},
};

use ax_virtio_queue::{Buffer, DESCRIPTOR_SIZE, SplitRing};
use dma_api::{ContiguousArray, DeviceDma, DmaDirection};
use virtio_drivers::{PAGE_SIZE, transport::Transport};
use zerocopy::FromBytes;

use super::wire::{Command, CtrlHeader};
use crate::Error;

/// Number of descriptors on the control virtqueue.
///
/// With `RING_INDIRECT_DESC` a whole command collapses into one queue slot, so
/// this is effectively the number of commands that can be in flight at once.
/// 64 matches what QEMU advertises for the control queue (Linux also uses the
/// device-negotiated size).
pub(crate) const CTRL_QUEUE_SIZE: u16 = 64;
/// Cap for the parking FIFO ([`ControlQueue::pending_commands`]). Above this
/// the driver degrades to the bounded wait, so a host that drains far slower
/// than the guest produces cannot grow guest-side buffering without bound.
const PENDING_FIFO_CAP: usize = 128;
/// Maximum inline size of an async control-command buffer, mirroring Linux
/// `MAX_INLINE_CMD_SIZE` (virtgpu_vq.c): the largest control command is
/// `CmdCtxCreate` at 96 bytes, and every command submitted fire-and-forget
/// (create/attach/transfer/flush/scanout/unref/submit_3d) fits well within it.
const INLINE_CMD_SIZE: usize = 96;
/// Size in bytes of the device-writable response buffer of every enqueued
/// fire-and-forget command (the largest response this driver cares about is
/// the plain [`CtrlHeader`]).
const RESP_SIZE: usize = size_of::<CtrlHeader>();
/// Maximum number of live fire-and-forget commands: one per control-queue
/// slot plus the parking-FIFO cap. Bounds the vbuf arenas below.
const MAX_INFLIGHT: usize = CTRL_QUEUE_SIZE as usize + PENDING_FIFO_CAP;

/// Timeout for the bounded blocking waits ([`ControlQueue::wait_fence`] and
/// [`ControlQueue::wait_idle`]), in nanoseconds of the monotonic clock.
///
/// These waits run with IRQs disabled under the consumer's global lock, so an
/// unbounded wait on a stalled or dead host wedges the whole guest (the same
/// hazard `enqueue` avoids with its bounded [`Error::QueueBusy`]). Five
/// seconds is ~15000 frame-times at 3000 fps — far beyond any legitimate
/// completion, including a host paused for migration or snapshot — while
/// still recovering the guest from an unrecoverable host within a bounded
/// time.
const WAIT_TIMEOUT_NS: u64 = 5_000_000_000;

/// Identity for a control command whose result has not yet been consumed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControlToken {
    slot: usize,
    serial: u64,
}

struct ControlRecord {
    serial: u64,
    deadline: u64,
    result: Option<Result<(), Error>>,
}

static NEXT_CONTROL_TOKEN: AtomicU64 = AtomicU64::new(1);

/// A fire-and-forget command in flight on the control queue (or parked while
/// the queue is full): a reference to its vbuf-arena slot plus the metadata
/// that only the driver cares about.
struct PendingSubmit {
    /// Index into the vbuf arenas holding this command's bytes.
    slot: usize,
    /// Number of valid bytes in this command's slot.
    cmd_len: usize,
    /// Optional extra device-readable payload (e.g. the virgl command stream).
    /// Heap-allocated (stable address) — Linux `vmemdup_user`s this too.
    data: Option<ContiguousArray<u8>>,
    /// Monotonic fence id assigned by the upper layer (SUBMIT_3D only).
    fence_id: u64,
    tracked_slot: Option<usize>,
}

/// Each command owns a disjoint slot until the device returns its chain.
/// A slot also holds the indirect descriptor table when negotiated.
const RESPONSE: usize = INLINE_CMD_SIZE;
const INDIRECT: usize = (RESPONSE + RESP_SIZE).next_multiple_of(16);
const SLOT_SIZE: usize = INDIRECT + 3 * DESCRIPTOR_SIZE;

pub(crate) struct ControlQueue {
    queue: SplitRing<{ CTRL_QUEUE_SIZE as usize }>,
    dma: DeviceDma,
    indirect: bool,
    event_idx: bool,
    slots: ContiguousArray<u8>,
    sync_cmd: ContiguousArray<u8>,
    sync_resp: ContiguousArray<u8>,
    /// Virtqueue index of the control queue on this device.
    queue_idx: u16,
    /// Preallocated result slots. A slot stays reserved until its owner
    /// consumes the terminal result, independently of descriptor recycling.
    tracked: Box<[Option<ControlRecord>]>,
    /// Indices of unused vbuf slots (a set, not a queue — any free slot works,
    /// no ordering requirement on buffer storage).
    vbuf_free: Vec<usize>,
    /// In-flight commands, keyed by descriptor token. `add` always returns a
    /// token in `0..CTRL_QUEUE_SIZE` (the free-list head is a descriptor table
    /// index), so the token can index this array directly.
    pending: [Option<PendingSubmit>; CTRL_QUEUE_SIZE as usize],
    /// Fire-and-forget commands parked while the ring is full. Re-added
    /// in-order by [`ControlQueue::flush_pending`], which runs from the next
    /// enqueue, from [`ControlQueue::pump_completions`], and therefore also
    /// from the consumer's IRQ path.
    pending_commands: VecDeque<PendingSubmit>,
    /// Number of fire-and-forget commands enqueued since the last kick
    /// decision (Linux `pending_commands` in `virtgpu_vq.c`). Cleared by
    /// [`ControlQueue::notify`], which is what delivers the batch.
    ctrl_pending: u32,
    /// Sorted, disjoint inclusive runs. Tickets are issued consecutively,
    /// so each gap represents at least one still-live command. A stalled
    /// first command retains one long run instead of a record per later pop.
    completed: Vec<(u64, u64)>,
    /// Monotonic nanosecond clock injected at construction; bounds the
    /// blocking waits. See [`WAIT_TIMEOUT_NS`].
    clock: fn() -> u64,
    /// Only the synchronous waiter may consume this token.
    sync_token: Option<u16>,
    /// Set when the queue was invalidated (device reset, [`ControlQueue::invalidate`])
    /// or the device reported a used entry that belongs to no submission on
    /// this queue (see [`Error::QueueBroken`]). The FIFO used ring can never
    /// make progress past such an entry, and an invalidated queue has no
    /// device behind it, so every further operation fails fast instead of
    /// wedging or silently losing completions.
    broken: bool,
}

impl ControlQueue {
    /// Creates the control queue on the given transport.
    ///
    /// `clock` must return monotonically increasing nanoseconds; it bounds
    /// the blocking waits so a stalled host unwedges the caller (see
    /// [`WAIT_TIMEOUT_NS`]).
    pub(crate) fn new(
        transport: &mut impl Transport,
        queue_idx: u16,
        dma: &DeviceDma,
        indirect: bool,
        event_idx: bool,
        clock: fn() -> u64,
    ) -> Result<Self, Error> {
        let allocate = |size, direction| {
            dma.contiguous_array_zero_with_align::<u8>(size, PAGE_SIZE, direction)
                .map_err(|_| Error::DmaError)
        };
        let slots = allocate(MAX_INFLIGHT * SLOT_SIZE, DmaDirection::Bidirectional)?;
        let sync_cmd = allocate(PAGE_SIZE, DmaDirection::ToDevice)?;
        let sync_resp = allocate(PAGE_SIZE, DmaDirection::FromDevice)?;
        // SAFETY: this is the negotiated GPU transport's own binding. The
        // protocol owner resets it before releasing either queue or its slots.
        let queue = unsafe { SplitRing::new(transport, queue_idx, dma)? };
        Ok(Self {
            queue,
            dma: dma.clone(),
            indirect,
            event_idx,
            slots,
            sync_cmd,
            sync_resp,
            queue_idx,
            tracked: core::iter::repeat_with(|| None)
                .take(MAX_INFLIGHT)
                .collect(),
            vbuf_free: (0..MAX_INFLIGHT).collect(),
            pending: [const { None }; { CTRL_QUEUE_SIZE as usize }],
            pending_commands: VecDeque::new(),
            ctrl_pending: 0,
            completed: Vec::with_capacity(MAX_INFLIGHT + 1),
            clock,
            sync_token: None,
            broken: false,
        })
    }

    #[cfg(feature = "render")]
    pub(crate) fn now_ns(&self) -> u64 {
        (self.clock)()
    }

    /// Enqueues a fire-and-forget control command and returns its queue token
    /// immediately, without waiting for the device.
    ///
    /// The request bytes (`req`) and optional second device-readable payload
    /// (`data`) are copied into a vbuf slot (plus a device allocation for a large
    /// payload), because the device may DMA from them long after this call
    /// returns and no caller stack survives to hold them.
    ///
    /// Enqueued commands are counted (Linux `pending_commands`) but never
    /// kicked here — delivery is the consumer's boundary
    /// [`ControlQueue::notify`], like Linux's DRM ioctl end.
    ///
    /// If the ring is full, finished entries are reclaimed once and the
    /// command is retried; if it still doesn't fit it parks in
    /// `pending_commands` and `Ok(None)` is returned — a submit never blocks
    /// on host drain. Like Linux's queue-full path, the accumulated batch is
    /// notified first so the host starts draining. Parked commands are
    /// re-added in order by [`ControlQueue::flush_pending`].
    ///
    /// # Errors
    ///
    /// Returns [`Error::QueueBusy`] when every vbuf slot is live (ring full
    /// *and* FIFO at cap) and a reclaim pass freed nothing. Linux blocks at
    /// this boundary (`virtio_gpu_queue_ctrl_sgs` sleeps on `ctrlq.ackq`
    /// until vbufs free); this crate cannot sleep and its callers may hold a
    /// global lock, so exhaustion is reported and the consumer retries —
    /// it must not spin, or a stalled host wedges the CPU (observed as a
    /// whole-guest freeze on a single-vCPU build).
    ///
    /// Returns the queue token (`0..CTRL_QUEUE_SIZE`) for an enqueued command,
    /// or `None` if it was parked. Callers must not wait on a parked command.
    pub(crate) fn enqueue<Req: zerocopy::IntoBytes + zerocopy::Immutable>(
        &mut self,
        transport: &mut impl Transport,
        req: &Req,
        data: Option<&[u8]>,
        fence_id: u64,
    ) -> Result<Option<u16>, Error> {
        self.enqueue_inner(transport, req, data, fence_id, None)
    }

    pub(crate) fn enqueue_tracked<Req: zerocopy::IntoBytes + zerocopy::Immutable>(
        &mut self,
        transport: &mut impl Transport,
        req: &Req,
        data: Option<&[u8]>,
    ) -> Result<ControlToken, Error> {
        if self.broken {
            return Err(Error::QueueBroken);
        }
        let slot = self
            .tracked
            .iter()
            .position(Option::is_none)
            .ok_or(Error::QueueBusy)?;
        let serial = NEXT_CONTROL_TOKEN
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |serial| {
                serial.checked_add(1)
            })
            .map_err(|_| Error::Overflow)?;
        let deadline = (self.clock)().saturating_add(WAIT_TIMEOUT_NS);
        self.tracked[slot] = Some(ControlRecord {
            serial,
            deadline,
            result: None,
        });
        if let Err(error) = self.enqueue_inner(transport, req, data, 0, Some(slot)) {
            self.tracked[slot] = None;
            return Err(error);
        }
        Ok(ControlToken { slot, serial })
    }

    pub(crate) fn take_control_result(&mut self, token: ControlToken) -> Result<Option<()>, Error> {
        let record = self.tracked[token.slot]
            .as_ref()
            .filter(|record| record.serial == token.serial)
            .ok_or(Error::InvalidParam)?;
        if record.result.is_none() {
            return Ok(None);
        }
        let result = self.tracked[token.slot]
            .take()
            .and_then(|record| record.result);
        result.expect("checked terminal result").map(Some)
    }

    fn enqueue_inner<Req: zerocopy::IntoBytes + zerocopy::Immutable>(
        &mut self,
        transport: &mut impl Transport,
        req: &Req,
        data: Option<&[u8]>,
        fence_id: u64,
        tracked_slot: Option<usize>,
    ) -> Result<Option<u16>, Error> {
        if self.broken {
            return Err(Error::QueueBroken);
        }
        // Put any parked commands onto the virtqueue first, so strict
        // submission order is preserved relative to this command.
        self.flush_pending(transport)?;

        let cmd_bytes = req.as_bytes();
        if cmd_bytes.len() > INLINE_CMD_SIZE {
            return Err(Error::InvalidParam);
        }
        let data = if let Some(bytes) = data.filter(|bytes| !bytes.is_empty()) {
            let mut payload = self
                .dma
                .contiguous_array_zero::<u8>(bytes.len(), DmaDirection::ToDevice)
                .map_err(|_| Error::DmaError)?;
            payload.copy_from_slice_cpu(bytes);
            Some(payload)
        } else {
            None
        };

        // Acquire a stable-address slot. Every path below that consumes an
        // entry (`pop_used` or this error return) gives its slot back, so
        // slots are only ever live in the ring, the parking FIFO, or `entry`.
        let slot = match self.vbuf_free.pop() {
            Some(slot) => slot,
            None => {
                // Ring and parking FIFO are both full and nothing has
                // completed: reclaim finished entries once and report
                // exhaustion if that frees nothing. Spinning here would hold
                // the consumer's lock (and IRQs) for as long as the host
                // stays stalled — see [`Error::QueueBusy`].
                self.pump_completions(transport)?;
                self.notify(transport);
                let Some(slot) = self.vbuf_free.pop() else {
                    return Err(Error::QueueBusy);
                };
                slot
            }
        };
        // SAFETY: the free list grants this slot exclusively. Never borrow
        // the full allocation, since other slots may still be device-owned.
        let bytes = unsafe { self.slot_mut(slot) };
        bytes[..RESPONSE + RESP_SIZE].fill(0);
        bytes[..cmd_bytes.len()].copy_from_slice(cmd_bytes);
        let entry = PendingSubmit {
            slot,
            cmd_len: cmd_bytes.len(),
            data,
            fence_id,
            tracked_slot,
        };

        match self.add_pending(&entry) {
            Ok(token) => {
                self.ctrl_pending += 1;
                self.pending[token as usize] = Some(entry);
                Ok(Some(token))
            }
            Err(err) if is_queue_full(&err) => {
                // Never busy-spin on host drain: reclaim finished entries and
                // try once more, then either park the owned command in the
                // FIFO or report exhaustion.
                if let Err(error) = self.pump_completions(transport) {
                    self.vbuf_free.push(entry.slot);
                    return Err(error);
                }
                match self.add_pending(&entry) {
                    Ok(token) => {
                        self.ctrl_pending += 1;
                        self.pending[token as usize] = Some(entry);
                        Ok(Some(token))
                    }
                    Err(err)
                        if is_queue_full(&err)
                            && self.pending_commands.len() < PENDING_FIFO_CAP =>
                    {
                        // Park only after delivering everything queued so
                        // far (Linux's queue-full `virtio_gpu_notify`).
                        self.notify(transport);
                        self.pending_commands.push_back(entry);
                        Ok(None)
                    }
                    Err(err) if is_queue_full(&err) => {
                        // FIFO at cap too: the submit cannot be parked and
                        // must not spin — report exhaustion, slot returned.
                        self.vbuf_free.push(entry.slot);
                        Err(Error::QueueBusy)
                    }
                    Err(err) => {
                        self.vbuf_free.push(entry.slot);
                        Err(err)
                    }
                }
            }
            Err(err) => {
                self.vbuf_free.push(entry.slot);
                Err(err)
            }
        }
    }

    /// The caller owns a free or already reclaimed slot.
    unsafe fn slot_mut(&mut self, slot: usize) -> &mut [u8] {
        assert!(slot < MAX_INFLIGHT);
        // SAFETY: this index selects exactly one bounded, exclusive slot.
        unsafe {
            core::slice::from_raw_parts_mut(
                self.slots.as_ptr().as_ptr().add(slot * SLOT_SIZE),
                SLOT_SIZE,
            )
        }
    }

    pub(crate) fn sync_request(&mut self) -> Result<&mut [u8], Error> {
        if self.broken || self.sync_token.is_some() {
            return Err(Error::QueueBroken);
        }
        // SAFETY: a single command owns this page and none is outstanding.
        Ok(unsafe { self.sync_cmd.as_mut_slice_cpu() })
    }

    pub(crate) fn sync_response(&self) -> &[u8] {
        assert!(self.sync_token.is_none());
        self.sync_resp.as_slice_cpu()
    }

    pub(crate) fn request_sync(
        &mut self,
        transport: &mut impl Transport,
        len: usize,
    ) -> Result<u32, Error> {
        let token = self.add_sync(transport, len)?;
        self.wait_sync(token, transport)
    }

    fn add_sync(&mut self, transport: &mut impl Transport, len: usize) -> Result<u16, Error> {
        if self.broken || self.sync_token.is_some() || len > self.sync_cmd.len() {
            return Err(Error::InvalidParam);
        }
        let chain = [
            Buffer::new(self.sync_cmd.dma_addr(), len, false)?,
            Buffer::new(self.sync_resp.dma_addr(), self.sync_resp.len(), true)?,
        ];
        let deadline = (self.clock)().saturating_add(WAIT_TIMEOUT_NS);
        loop {
            self.flush_pending(transport)?;
            if self.pending_commands.is_empty() && self.queue.available_desc() >= chain.len() {
                // SAFETY: the queue owns both pages until this token retires
                // or reset is confirmed, including on timeout.
                let token = unsafe { self.queue.add(&chain)? };
                self.sync_token = Some(token);
                self.queue.order_before_notify();
                transport.notify(self.queue_idx);
                return Ok(token);
            }
            self.queue.order_before_notify();
            transport.notify(self.queue_idx);
            self.pump_completions(transport)?;
            if (self.clock)() >= deadline {
                return Err(self.mark_broken("control queue did not drain"));
            }
            spin_loop();
        }
    }

    fn wait_sync(&mut self, token: u16, transport: &mut impl Transport) -> Result<u32, Error> {
        let deadline = (self.clock)().saturating_add(WAIT_TIMEOUT_NS);
        loop {
            self.pump_completions(transport)?;
            if self.queue.next_used_id() == Some(u32::from(token)) {
                let len = self
                    .queue
                    .reclaim(token, None)
                    .map_err(|err| self.mark_broken(err))?;
                self.sync_token = None;
                if self.event_idx {
                    self.queue.arm_used_event();
                }
                return Ok(len);
            }
            if (self.clock)() >= deadline {
                return Err(self.mark_broken("synchronous request timed out"));
            }
            spin_loop();
        }
    }

    fn add_pending(&mut self, entry: &PendingSubmit) -> Result<u16, Error> {
        let offset = entry.slot * SLOT_SIZE;
        let addr = self
            .slots
            .dma_addr()
            .as_u64()
            .checked_add(offset as u64)
            .ok_or(Error::Overflow)?;
        let cmd = Buffer::new(addr.into(), entry.cmd_len, false)?;
        let resp = Buffer::new((addr + RESPONSE as u64).into(), RESP_SIZE, true)?;
        let chain;
        let buffers = if let Some(data) = &entry.data {
            chain = [cmd, Buffer::new(data.dma_addr(), data.len(), false)?, resp];
            &chain[..]
        } else {
            &[cmd, resp][..]
        };
        // SAFETY: this unpublished slot is exclusive. The pending record
        // retains the payload and the slot until reclaim or confirmed reset.
        unsafe {
            if self.indirect {
                let table = core::slice::from_raw_parts_mut(
                    self.slots.as_ptr().as_ptr().add(offset + INDIRECT),
                    SLOT_SIZE - INDIRECT,
                );
                Ok(self
                    .queue
                    .add_indirect(buffers, (addr + INDIRECT as u64).into(), table)?)
            } else {
                Ok(self.queue.add(buffers)?)
            }
        }
    }

    /// Kick once per nonempty batch. A parked command is counted only
    /// when it actually enters the ring.
    pub(crate) fn notify(&mut self, transport: &mut impl Transport) {
        if self.broken || self.ctrl_pending == 0 {
            return;
        }
        self.ctrl_pending = 0;
        // An extra kick is legal even when the host suppresses notifications.
        self.queue.order_before_notify();
        transport.notify(self.queue_idx);
    }

    /// Pops and reclaims every used control-queue entry currently available.
    ///
    /// Leave a synchronous entry for its waiter. Only the task owner drains
    /// completions, so no other consumer can move the ring in between.
    pub(crate) fn pump_completions(&mut self, transport: &mut impl Transport) -> Result<(), Error> {
        if self.broken {
            return Err(Error::QueueBroken);
        }
        loop {
            if self.event_idx {
                self.queue.arm_used_event();
            }
            let Some(id) = self.queue.next_used_id() else {
                break;
            };
            if self.sync_token.map(u32::from) == Some(id) {
                break;
            }
            let pending = &self.pending;
            let (token, used_len) = self
                .queue
                .reclaim_next(None, |token| {
                    pending.get(usize::from(token)).is_some_and(Option::is_some)
                })
                .map_err(|err| self.mark_broken(err))?;
            let entry = self.pending[usize::from(token)]
                .take()
                .expect("validated pending token");
            // SAFETY: this command's descriptor has just been reclaimed.
            let bytes = unsafe { self.slot_mut(entry.slot) };
            let request = CtrlHeader::read_from_bytes(&bytes[..RESP_SIZE]).expect("command header");
            let response = CtrlHeader::read_from_bytes(&bytes[RESPONSE..RESPONSE + RESP_SIZE])
                .expect("response header");
            if let Some(slot) = entry.tracked_slot {
                let result = if used_len as usize == RESP_SIZE {
                    response.check_nodata_response(&request)
                } else {
                    Err(Error::InvalidResponse)
                };
                let malformed = matches!(result, Err(Error::InvalidResponse));
                self.tracked[slot].as_mut().expect("reserved result").result = Some(result);
                self.vbuf_free.push(entry.slot);
                if malformed {
                    return Err(self.mark_broken(Error::InvalidResponse));
                }
                continue;
            }
            if entry.fence_id != 0 {
                self.record_completion(entry.fence_id);
            }
            // Fire-and-forget: the response is dropped here (no waiter), but
            // surface device-side errors on the log.
            if response.hdr_type.0 >= Command::ERR_UNSPEC.0 {
                log::warn!(
                    "virtio-gpu: control command 0x{:x} (token {}) failed with error response \
                     0x{:x}",
                    request.hdr_type.0,
                    token,
                    response.hdr_type.0
                );
            }
            self.vbuf_free.push(entry.slot);
        }
        let now = (self.clock)();
        if self
            .tracked
            .iter()
            .flatten()
            .any(|record| record.result.is_none() && now >= record.deadline)
        {
            return Err(self.mark_broken(Error::TimedOut));
        }
        // Slots freed by the pops: put any parked commands back on the ring in
        // submission order (this drains the FIFO as the host makes progress,
        // even when the guest is between transactions — e.g. driven by the IRQ
        // path).
        self.flush_pending(transport)
    }

    /// Stops queue progress and publishes terminal errors without touching DMA
    /// buffers. A terminal error is not evidence that the device stopped DMA.
    pub(crate) fn block(&mut self) {
        if self.broken {
            return;
        }
        self.broken = true;
        for record in self.tracked.iter_mut().flatten() {
            if record.result.is_none() {
                record.result = Some(Err(Error::DeviceLost));
            }
        }
    }

    /// Discards all in-flight state only after reset readback proves that
    /// the device can no longer reach any of the pending buffers. Terminal
    /// results remain available until consumed by their owners.
    pub(crate) fn invalidate(&mut self) {
        self.block();
        let in_flight = self.pending_commands.len()
            + self.pending.iter().filter(|entry| entry.is_some()).count()
            + usize::from(self.sync_token.is_some());
        self.pending = [const { None }; { CTRL_QUEUE_SIZE as usize }];
        self.pending_commands.clear();
        self.vbuf_free.clear();
        self.ctrl_pending = 0;
        self.sync_token = None;
        if in_flight != 0 {
            log::warn!(
                "virtio-gpu: control queue invalidated; {in_flight} in-flight command(s) dropped"
            );
        }
    }

    /// Records a queue fault and returns [`Error::QueueBroken`]. The first
    /// fault is logged, and queue progress cannot resume after it.
    fn mark_broken(&mut self, cause: impl core::fmt::Debug) -> Error {
        if !self.broken {
            self.block();
            log::error!(
                "virtio-gpu: control queue broken ({cause:?}); all further operations fail until \
                 the device is reset"
            );
        }
        Error::QueueBroken
    }

    /// Moves parked commands onto the ring in strict FIFO order, as long as
    /// there are free slots.
    ///
    /// Re-added commands count toward the accumulator; if any were re-added,
    /// one notify at the end delivers them (the host may be idle between
    /// transactions and nothing else would kick). No-op when the FIFO is
    /// empty.
    fn flush_pending(&mut self, transport: &mut impl Transport) -> Result<(), Error> {
        let mut re_added = false;
        while let Some(cmd) = self.pending_commands.pop_front() {
            // `cmd` is moved out of the FIFO first, so no borrow of
            // `pending_commands` outlives the `add_pending` call.
            match self.add_pending(&cmd) {
                Ok(token) => {
                    self.pending[token as usize] = Some(cmd);
                    self.ctrl_pending = self.ctrl_pending.saturating_add(1);
                    re_added = true;
                }
                Err(err) if is_queue_full(&err) => {
                    // Ring saturated again: park it back at the front and wait
                    // for another drain trigger (next enqueue / pump / IRQ).
                    self.pending_commands.push_front(cmd);
                    break;
                }
                Err(err) => {
                    self.pending_commands.push_front(cmd);
                    return Err(self.mark_broken(err));
                }
            }
        }
        if re_added {
            self.notify(transport);
        }
        Ok(())
    }

    /// Blocks until the fence identified by `fence_id` (and everything
    /// enqueued before it) has been popped from the ring.
    ///
    /// Delivers the fire-and-forget commands accumulated since the last kick
    /// before waiting: the fenced entry itself may still be sitting in the
    /// kick accumulator, so a wait must force delivery (the same invariant
    /// Linux guarantees with its `virtio_gpu_notify()` before
    /// `virtio_gpu_wait_ioctl`).
    ///
    /// The wait busy-polls with `spin_loop`, like
    /// [`ControlQueue::request_sync`], and is bounded by
    /// [`WAIT_TIMEOUT_NS`]: a stalled host returns [`Error::TimedOut`] with
    /// the queue still usable instead of wedging the caller (which holds its
    /// global lock with IRQs disabled) forever.
    pub(crate) fn wait_fence(
        &mut self,
        transport: &mut impl Transport,
        fence_id: u64,
    ) -> Result<(), Error> {
        let deadline = (self.clock)().saturating_add(WAIT_TIMEOUT_NS);
        while !self.fence_completed(fence_id) {
            // Force a kick decision: the fenced entry may not have been
            // delivered to the host yet (the consumer's boundary notify may
            // from a full ring, `enqueue` performs no kick on its own).
            self.notify(transport);
            self.pump_completions(transport)?;
            if self.fence_completed(fence_id) {
                break;
            }
            if (self.clock)() >= deadline {
                return Err(Error::TimedOut);
            }
            spin_loop();
        }
        Ok(())
    }

    /// Blocks until every enqueued command — fire-and-forget and synchronous
    /// alike — has been popped from the ring. Used by teardown paths that
    /// hand device-accessible memory back to their owner right after issuing
    /// the commands that stop the device from touching it (unref, detach,
    /// scanout-off): the pop is the proof the host is done.
    ///
    /// Delivers the accumulated batch first (a never-notified command would
    /// otherwise spin here forever), then pumps; the busy-wait is bounded by
    /// the host actually draining, which every preceding kick guarantees.
    ///
    /// The wait is additionally bounded by [`WAIT_TIMEOUT_NS`]: a stalled
    /// host returns [`Error::TimedOut`] instead of wedging the caller forever.
    /// A caller that releases device-accessible memory after this error may
    /// race a device that is still (or was never) done — only reachable when
    /// the host is unrecoverably stalled, where guest recovery beats waiting.
    pub(crate) fn wait_idle(&mut self, transport: &mut impl Transport) -> Result<(), Error> {
        let deadline = (self.clock)().saturating_add(WAIT_TIMEOUT_NS);
        loop {
            self.notify(transport);
            self.pump_completions(transport)?;
            let drained = self.pending_commands.is_empty()
                && self.pending.iter().all(|entry| entry.is_none())
                && self.queue.used_count() == 0;
            if drained {
                return Ok(());
            }
            if (self.clock)() >= deadline {
                return Err(Error::TimedOut);
            }
            spin_loop();
        }
    }

    fn record_completion(&mut self, ticket: u64) {
        let next = self.completed.partition_point(|&(first, _)| first < ticket);
        let left = next > 0 && self.completed[next - 1].1 == ticket - 1;
        let right = self
            .completed
            .get(next)
            .is_some_and(|&(first, _)| first - 1 == ticket);
        match (left, right) {
            (true, true) => {
                let (_, end) = self.completed.remove(next);
                self.completed[next - 1].1 = end;
            }
            (true, false) => self.completed[next - 1].1 = ticket,
            (false, true) => self.completed[next].0 = ticket,
            (false, false) => self.completed.insert(next, (ticket, ticket)),
        }
    }

    /// Query only results already reclaimed by the task owner.
    pub(crate) fn fence_completed(&self, fence_id: u64) -> bool {
        let index = self.completed.partition_point(|&(_, end)| end < fence_id);
        self.completed
            .get(index)
            .is_some_and(|&(start, _)| start <= fence_id)
    }
}

/// Whether `err` is the virtqueue's ring-full condition, which the submission
/// paths treat as flow control rather than failure.
fn is_queue_full(err: &Error) -> bool {
    matches!(err, Error::VirtIo(virtio_drivers::Error::QueueFull))
}

#[cfg(test)]
mod tests {
    use alloc::{sync::Arc, vec};
    use core::sync::atomic::{AtomicU16, AtomicU64, Ordering};
    use std::sync::Mutex;

    use virtio_drivers::{
        PhysAddr,
        transport::{DeviceStatus, DeviceType, InterruptStatus},
    };
    use zerocopy::{FromBytes, Immutable, IntoBytes};

    use super::*;

    const Q: u16 = 0;
    const QSIZE: usize = CTRL_QUEUE_SIZE as usize;
    const RSP: u32 = RESP_SIZE as u32;

    #[repr(C)]
    #[derive(Clone, Copy, FromBytes, Immutable, IntoBytes)]
    struct TestCmd {
        kind: u32,
        seq: u32,
    }

    /// A command code the completion pump classifies as an error response.
    const ERR_KIND: u32 = Command::ERR_UNSPEC.0;

    // --- Fake device plumbing (virtio-drivers 0.13.0 keeps its own fakes
    // behind `#[cfg(test)]`, so this crate ships a minimal equivalent). ---

    /// Split-ring layouts the driver writes; replicated here so the fake
    /// device can walk the rings through the addresses `queue_set` reported.
    #[repr(C)]
    struct AvailRing {
        _flags: u16,
        idx: AtomicU16,
        ring: [u16; QSIZE],
        _used_event: u16,
    }

    #[repr(C)]
    struct UsedElem {
        id: u32,
        len: u32,
    }

    #[repr(C)]
    struct UsedRing {
        _flags: u16,
        idx: AtomicU16,
        ring: [UsedElem; QSIZE],
        _avail_event: u16,
    }

    #[repr(C, align(16))]
    #[derive(Clone, Copy)]
    struct Desc {
        addr: u64,
        len: u32,
        flags: u16,
        next: u16,
    }

    const DESC_NEXT: u16 = 1;
    const DESC_WRITE: u16 = 2;
    const DESC_INDIRECT: u16 = 4;

    #[derive(Default)]
    struct QueueStatus {
        descriptors: PhysAddr,
        driver_area: PhysAddr,
        device_area: PhysAddr,
        notified: bool,
    }

    struct State {
        queues: Vec<QueueStatus>,
        /// `seq` values of every command the fake device processed, in order.
        processed: Vec<u32>,
        /// Raw input bytes of the most recently processed command.
        last_input: Vec<u8>,
    }

    struct FakeTransport {
        state: Arc<Mutex<State>>,
    }

    impl virtio_drivers::transport::Transport for FakeTransport {
        fn device_type(&self) -> DeviceType {
            DeviceType::GPU
        }

        fn read_device_features(&mut self) -> u64 {
            0
        }

        fn write_driver_features(&mut self, _driver_features: u64) {}

        fn max_queue_size(&mut self, _queue: u16) -> u32 {
            QSIZE as u32
        }

        fn notify(&mut self, queue: u16) {
            self.state.lock().unwrap().queues[queue as usize].notified = true;
        }

        fn get_status(&self) -> DeviceStatus {
            DeviceStatus::empty()
        }

        fn set_status(&mut self, _status: DeviceStatus) {}

        fn set_guest_page_size(&mut self, _guest_page_size: u32) {}

        fn requires_legacy_layout(&self) -> bool {
            false
        }

        fn queue_set(
            &mut self,
            queue: u16,
            _size: u32,
            descriptors: PhysAddr,
            driver_area: PhysAddr,
            device_area: PhysAddr,
        ) {
            let q = &mut self.state.lock().unwrap().queues[queue as usize];
            q.descriptors = descriptors;
            q.driver_area = driver_area;
            q.device_area = device_area;
        }

        fn queue_unset(&mut self, queue: u16) {
            let q = &mut self.state.lock().unwrap().queues[queue as usize];
            *q = QueueStatus::default();
        }

        fn queue_used(&mut self, queue: u16) -> bool {
            self.state.lock().unwrap().queues[queue as usize].descriptors != 0
        }

        fn ack_interrupt(&mut self) -> InterruptStatus {
            InterruptStatus::empty()
        }

        fn read_config_generation(&self) -> u32 {
            0
        }

        fn read_config_space<T: FromBytes>(
            &self,
            _offset: usize,
        ) -> Result<T, virtio_drivers::Error> {
            Ok(T::new_zeroed())
        }

        fn write_config_space<T: Immutable + IntoBytes>(
            &mut self,
            _offset: usize,
            _value: T,
        ) -> Result<(), virtio_drivers::Error> {
            Ok(())
        }
    }

    fn make_ctrl() -> (ControlQueue, Arc<Mutex<State>>, FakeTransport) {
        // A frozen clock never reaches the wait deadline, so the bounded
        // waits behave exactly like the historical unbounded ones.
        make_ctrl_with(frozen_clock)
    }

    /// Clock that never advances: the wait deadline is never reached.
    fn frozen_clock() -> u64 {
        0
    }

    fn make_ctrl_with(clock: fn() -> u64) -> (ControlQueue, Arc<Mutex<State>>, FakeTransport) {
        let state = Arc::new(Mutex::new(State {
            queues: vec![QueueStatus::default()],
            processed: Vec::new(),
            last_input: Vec::new(),
        }));
        let mut transport = FakeTransport {
            state: state.clone(),
        };
        let ctrl = ControlQueue::new(
            &mut transport,
            Q,
            &crate::test_dma::test_dma().unwrap(),
            true,
            false,
            clock,
        )
        .unwrap();
        (ctrl, state, transport)
    }

    /// Monotonic clock advancing one second per read, for deterministic
    /// timeout tests: `WAIT_TIMEOUT_NS` elapses after six reads.
    fn ticking_clock() -> u64 {
        static NOW: AtomicU64 = AtomicU64::new(0);
        NOW.fetch_add(1_000_000_000, Ordering::Relaxed)
    }

    /// Simulates a broken device: reports a used entry for `id`, a descriptor
    /// chain this driver never submitted, without touching the real rings.
    fn inject_used_entry(state: &Mutex<State>, id: u16) {
        let st = state.lock().unwrap();
        let device_addr = st.queues[Q as usize].device_area;
        // SAFETY: the device area was allocated and zeroed by the test DMA backend and
        // registered via `queue_set`; only this fn (under the lock) and the
        // driver's atomically-ordered ring accesses touch it.
        unsafe {
            let used = device_addr as *mut UsedRing;
            let slot = (*used).idx.load(Ordering::Acquire) & (QSIZE as u16 - 1);
            (*used).ring[slot as usize] = UsedElem {
                id: u32::from(id),
                len: 0,
            };
            (*used).idx.fetch_add(1, Ordering::Release);
        }
    }

    /// Simulates the device processing exactly one descriptor chain (FIFO):
    /// reads the command, records its `seq`, writes the `respond` output into
    /// the device-writable buffers, and marks the entry used. Returns whether
    /// a chain was available.
    fn complete_one(state: &Mutex<State>, respond: impl FnOnce(&[u8]) -> Vec<u8>) -> bool {
        let mut st = state.lock().unwrap();
        let (desc_addr, driver_addr, device_addr) = {
            let q = &st.queues[Q as usize];
            (q.descriptors, q.driver_area, q.device_area)
        };
        // SAFETY: the queue areas were allocated and zeroed by the test DMA backend and
        // registered via `queue_set`; only this fn (under the lock) and the
        // driver's atomically-ordered ring accesses touch them.
        unsafe {
            let avail = driver_addr as *const AvailRing;
            let used = device_addr as *mut UsedRing;
            let descs = desc_addr as *const Desc;
            if (*avail).idx.load(Ordering::Acquire) == (*used).idx.load(Ordering::Acquire) {
                return false;
            }
            let slot = (*used).idx.load(Ordering::Acquire) & (QSIZE as u16 - 1);
            let head = (*avail).ring[slot as usize];

            let mut input: Vec<u8> = Vec::new();
            let mut outputs: Vec<(u64, u32)> = Vec::new();
            let head_desc = *descs.add(head as usize);
            if head_desc.flags & DESC_INDIRECT != 0 {
                let table = core::slice::from_raw_parts(
                    head_desc.addr as *const Desc,
                    (head_desc.len as usize) / size_of::<Desc>(),
                );
                for d in table {
                    if d.flags & DESC_WRITE != 0 {
                        outputs.push((d.addr, d.len));
                    } else {
                        input.extend_from_slice(core::slice::from_raw_parts(
                            d.addr as *const u8,
                            d.len as usize,
                        ));
                    }
                }
            } else {
                let mut d = head_desc;
                loop {
                    if d.flags & DESC_WRITE != 0 {
                        outputs.push((d.addr, d.len));
                    } else {
                        input.extend_from_slice(core::slice::from_raw_parts(
                            d.addr as *const u8,
                            d.len as usize,
                        ));
                    }
                    if d.flags & DESC_NEXT == 0 {
                        break;
                    }
                    d = *descs.add(d.next as usize);
                }
            }

            if input.len() >= size_of::<TestCmd>() {
                let cmd = TestCmd::read_from_bytes(&input[..size_of::<TestCmd>()]).unwrap();
                st.processed.push(cmd.seq);
            }
            st.last_input = input.clone();

            let output = respond(&input);
            let mut remaining = output.as_slice();
            let mut written = 0usize;
            for (addr, len) in outputs {
                let n = remaining.len().min(len as usize);
                core::ptr::copy_nonoverlapping(remaining.as_ptr(), addr as *mut u8, n);
                remaining = &remaining[n..];
                written += n;
            }
            assert!(
                remaining.is_empty(),
                "response did not fit the output buffers"
            );

            (*used).ring[slot as usize] = UsedElem {
                id: u32::from(head),
                len: written as u32,
            };
            (*used).idx.fetch_add(1, Ordering::Release);
            true
        }
    }

    /// Standard OK response echoing the command type.
    fn ok_responder(input: &[u8]) -> Vec<u8> {
        let mut out = vec![0u8; RESP_SIZE];
        out[..4].copy_from_slice(&input[..4]);
        out
    }

    fn poll_queue_notified(state: &Mutex<State>) -> bool {
        let mut st = state.lock().unwrap();
        core::mem::take(&mut st.queues[Q as usize].notified)
    }

    // --- Tests ---

    #[test]
    fn enqueued_commands_stay_undelivered_until_the_boundary_notify() {
        // Linux `virtio_gpu_notify()` semantics: enqueue only bumps the
        // pending counter; the transaction boundary's notify delivers the
        // whole batch with one kick; a second notify with an empty counter
        // must NOT kick.
        let (mut ctrl, state, mut transport) = make_ctrl();

        for i in 0..8 {
            ctrl.enqueue(&mut transport, &TestCmd { kind: 0, seq: i }, None, 0)
                .unwrap();
        }
        assert!(!poll_queue_notified(&state));

        // The boundary notify delivers the whole batch with one kick.
        ctrl.notify(&mut transport);
        assert!(poll_queue_notified(&state));

        // The counter was cleared: a notify with an empty accumulator does
        // not kick.
        ctrl.notify(&mut transport);
        assert!(!poll_queue_notified(&state));

        // The host drains one command; nothing new to notify until the next
        // enqueue.
        assert!(complete_one(&state, ok_responder));
        ctrl.pump_completions(&mut transport).unwrap();
        assert!(!poll_queue_notified(&state));
    }

    #[test]
    fn notify_delivers_accumulated_batch_early() {
        // A transaction-boundary consumer: notify after a small batch delivers
        // it immediately, well before the threshold.
        let (mut ctrl, state, mut transport) = make_ctrl();

        for i in 0..3 {
            ctrl.enqueue(&mut transport, &TestCmd { kind: 0, seq: i }, None, 0)
                .unwrap();
        }
        assert!(!poll_queue_notified(&state));
        ctrl.notify(&mut transport);
        assert!(poll_queue_notified(&state));
    }

    #[test]
    fn empty_payload_enqueues_header_only() {
        // Virtio forbids zero-length buffers: a size-0 SUBMIT_3D (the venus
        // ring kick) must not add a data descriptor, matching Linux
        // `virtio_gpu_queue_fenced_ctrl_buffer` with `data_size == 0`. A real
        // device rejects the whole chain otherwise and the submit is silently
        // lost with its fence never retiring.
        let (mut ctrl, state, mut transport) = make_ctrl();

        ctrl.enqueue(&mut transport, &TestCmd { kind: 0, seq: 0 }, Some(&[]), 1)
            .unwrap();
        ctrl.notify(&mut transport);

        let st = state.lock().unwrap();
        let (desc_addr, driver_addr, device_addr) = {
            let q = &st.queues[Q as usize];
            (q.descriptors, q.driver_area, q.device_area)
        };
        // SAFETY: the queue areas were allocated and zeroed by the test DMA backend and
        // registered via `queue_set`; only this fn (under the lock) and the
        // driver's atomically-ordered ring accesses touch them.
        unsafe {
            let avail = driver_addr as *const AvailRing;
            let used = device_addr as *const UsedRing;
            let descs = desc_addr as *const Desc;
            let slot = (*used).idx.load(Ordering::Acquire) & (QSIZE as u16 - 1);
            let head = *descs.add((*avail).ring[slot as usize] as usize);
            // cmd + resp exceeds one buffer, so the chain rides an indirect
            // table: the walk must inspect the table entries, where a
            // zero-length payload descriptor would have landed.
            assert_eq!(head.flags & DESC_INDIRECT, DESC_INDIRECT);
            let table = core::slice::from_raw_parts(
                head.addr as *const Desc,
                head.len as usize / size_of::<Desc>(),
            );
            for d in table {
                assert_ne!(d.len, 0, "zero-length descriptor in the chain");
            }
            // Exactly the command header and the response buffer — no data
            // descriptor for the empty payload.
            assert_eq!(table.len(), 2);
        }
    }

    #[test]
    fn sync_request_uses_owned_pages_until_completion() {
        let (mut ctrl, state, mut transport) = make_ctrl();

        let req = [7u8; 16];
        ctrl.sync_request().unwrap()[..req.len()].copy_from_slice(&req);
        let token = ctrl.add_sync(&mut transport, req.len()).unwrap();

        // A response is owed, so the add kicks unconditionally.
        assert!(poll_queue_notified(&state));

        // The device reads the command bytes (shared copy) and writes the
        // response into the shared copy of `resp`.
        assert!(complete_one(&state, |input| {
            assert_eq!(&input[..16], &[7u8; 16]);
            let mut out = vec![0u8; RESP_SIZE];
            out[0] = 0xAA;
            out
        }));

        let used_len = ctrl.wait_sync(token, &mut transport).unwrap();
        assert_eq!(used_len, RSP);
        assert_eq!(ctrl.sync_response()[0], 0xAA);
    }

    #[test]
    fn out_of_order_retirement_keeps_gaps_and_coalesces_completed_runs() {
        let (mut ctrl, state, mut transport) = make_ctrl();

        // A missed completion separates two runs until its own used entry.
        for id in [1, 3, 4, 2] {
            ctrl.enqueue(
                &mut transport,
                &TestCmd { kind: 0, seq: id },
                None,
                u64::from(id),
            )
            .unwrap();
            assert!(!ctrl.fence_completed(u64::from(id)));
            assert!(complete_one(&state, ok_responder));
            ctrl.pump_completions(&mut transport).unwrap();
            assert!(ctrl.fence_completed(u64::from(id)));
            assert_eq!(ctrl.fence_completed(2), id == 2);
        }
        assert_eq!(ctrl.completed, [(1, 4)]);
        assert!(!ctrl.fence_completed(5));
    }

    #[test]
    fn wait_fence_returns_once_the_host_completes_the_entry() {
        let (mut ctrl, state, mut transport) = make_ctrl();

        ctrl.enqueue(&mut transport, &TestCmd { kind: 0, seq: 1 }, None, 9)
            .unwrap();
        assert!(complete_one(&state, ok_responder));
        ctrl.wait_fence(&mut transport, 9).unwrap();
        assert!(ctrl.fence_completed(9));
    }

    #[test]
    fn error_response_pop_does_not_wedge_the_queue() {
        // The pump has no caller to return an error response to; it logs one
        // (not observable here) but must pop cleanly and keep the queue
        // usable.
        let (mut ctrl, state, mut transport) = make_ctrl();

        ctrl.enqueue(&mut transport, &TestCmd { kind: 0, seq: 1 }, None, 0)
            .unwrap();
        assert!(complete_one(&state, |_input| {
            let mut out = vec![0u8; RESP_SIZE];
            out[..4].copy_from_slice(&ERR_KIND.to_ne_bytes());
            out
        }));
        ctrl.pump_completions(&mut transport).unwrap();
        assert_eq!(state.lock().unwrap().processed, vec![1]);

        // The queue is reusable afterwards.
        ctrl.enqueue(&mut transport, &TestCmd { kind: 0, seq: 2 }, None, 0)
            .unwrap();
        assert!(complete_one(&state, ok_responder));
        ctrl.pump_completions(&mut transport).unwrap();
        assert_eq!(state.lock().unwrap().processed, vec![1, 2]);
    }

    #[test]
    fn queue_full_parks_commands_in_fifo_order() {
        let (mut ctrl, state, mut transport) = make_ctrl();

        // Fill the whole ring; none delivered yet (below the kick threshold
        // and the host has not drained).
        for i in 0..(CTRL_QUEUE_SIZE as u32) {
            ctrl.enqueue(&mut transport, &TestCmd { kind: 0, seq: i }, None, 0)
                .unwrap();
        }
        // The ring is full: these two park in the FIFO.
        ctrl.enqueue(&mut transport, &TestCmd { kind: 0, seq: 64 }, None, 0)
            .unwrap();
        ctrl.enqueue(&mut transport, &TestCmd { kind: 0, seq: 65 }, None, 0)
            .unwrap();

        // Drain the ring; each pump re-adds parked commands in order.
        for _ in 0..(CTRL_QUEUE_SIZE + 2) {
            assert!(complete_one(&state, ok_responder));
            ctrl.pump_completions(&mut transport).unwrap();
        }
        assert_eq!(
            state.lock().unwrap().processed,
            (0..=65).collect::<Vec<u32>>()
        );
    }

    /// Regression (single-vCPU guest freeze): with the ring and the parking
    /// FIFO both full and the host stalled, `enqueue` must fail in bounded
    /// time instead of spinning forever under the consumer's global lock. The
    /// predecessor of this fix wedged the whole guest here. After the failure
    /// the queue must recover without losing or reordering the parked
    /// commands as soon as the host drains.
    #[test]
    fn enqueue_returns_busy_when_every_slot_is_live_and_host_is_stalled() {
        let (mut ctrl, state, mut transport) = make_ctrl();
        let capacity = CTRL_QUEUE_SIZE as u32 + PENDING_FIFO_CAP as u32;

        // Saturate the ring, then the parking FIFO. The fake device never
        // completes anything, so no slot is reclaimed along the way.
        for seq in 0..capacity {
            ctrl.enqueue(&mut transport, &TestCmd { kind: 0, seq }, None, 0)
                .unwrap();
        }

        // One past total capacity with a stalled host: a bounded, typed
        // failure — never an infinite spin.
        let err = ctrl
            .enqueue(
                &mut transport,
                &TestCmd {
                    kind: 0,
                    seq: capacity,
                },
                None,
                0,
            )
            .unwrap_err();
        assert!(
            matches!(err, Error::QueueBusy),
            "expected QueueBusy, got {err:?}"
        );

        // The queue recovers: drain the host side until everything (including
        // the parked FIFO) has been processed, then submissions work again.
        for _ in 0..capacity {
            if !complete_one(&state, ok_responder) {
                break;
            }
            ctrl.pump_completions(&mut transport).unwrap();
        }
        assert_eq!(
            state.lock().unwrap().processed,
            (0..capacity).collect::<Vec<u32>>()
        );

        ctrl.enqueue(
            &mut transport,
            &TestCmd {
                kind: 0,
                seq: capacity,
            },
            None,
            0,
        )
        .unwrap();
        assert!(complete_one(&state, ok_responder));
        ctrl.pump_completions(&mut transport).unwrap();
        assert_eq!(
            state.lock().unwrap().processed,
            (0..=capacity).collect::<Vec<u32>>()
        );
    }

    /// Regression (stalled-host wedge): a bounded wait must fail in bounded
    /// time when the host never completes the fenced entry, and the queue
    /// must remain usable afterwards — a timeout is not a broken queue.
    #[test]
    fn wait_fence_times_out_when_the_host_never_completes() {
        let (mut ctrl, state, mut transport) = make_ctrl_with(ticking_clock);

        ctrl.enqueue(&mut transport, &TestCmd { kind: 0, seq: 1 }, None, 9)
            .unwrap();

        let err = ctrl.wait_fence(&mut transport, 9).unwrap_err();
        assert!(
            matches!(err, Error::TimedOut),
            "expected TimedOut, got {err:?}"
        );

        // Once the host resumes, the fence completes and the queue keeps
        // working: wait_fence's failure did not poison it.
        assert!(complete_one(&state, ok_responder));
        ctrl.pump_completions(&mut transport).unwrap();
        assert!(ctrl.fence_completed(9));

        ctrl.enqueue(&mut transport, &TestCmd { kind: 0, seq: 2 }, None, 0)
            .unwrap();
        assert!(complete_one(&state, ok_responder));
        ctrl.pump_completions(&mut transport).unwrap();
        assert_eq!(state.lock().unwrap().processed, vec![1, 2]);
    }

    /// A synchronous request whose host never answers must fail in bounded
    /// time and break the queue: the used-ring entry still references the
    /// caller's frame, so no later operation may trust the ring — the
    /// caller's failure path resets the device.
    #[test]
    fn sync_request_timeout_breaks_the_queue() {
        let (mut ctrl, _state, mut transport) = make_ctrl_with(ticking_clock);

        let req = [1u8; 16];
        ctrl.sync_request().unwrap()[..req.len()].copy_from_slice(&req);
        let token = ctrl.add_sync(&mut transport, req.len()).unwrap();

        let err = ctrl.wait_sync(token, &mut transport).unwrap_err();
        assert!(
            matches!(err, Error::QueueBroken),
            "expected QueueBroken, got {err:?}"
        );

        // Every further operation fails fast instead of trusting the ring.
        assert!(matches!(
            ctrl.enqueue(&mut transport, &TestCmd { kind: 0, seq: 1 }, None, 0),
            Err(Error::QueueBroken)
        ));
    }

    /// The queue-full retry of a synchronous add is bounded too: a host that
    /// never drains the ring breaks the queue instead of spinning forever
    /// under the caller's lock.
    #[test]
    fn sync_request_queue_full_timeout_breaks_the_queue() {
        let (mut ctrl, _state, mut transport) = make_ctrl_with(ticking_clock);
        let capacity = CTRL_QUEUE_SIZE as u32 + PENDING_FIFO_CAP as u32;

        // Saturate the ring and the parking FIFO with a stalled host.
        for seq in 0..capacity {
            ctrl.enqueue(&mut transport, &TestCmd { kind: 0, seq }, None, 0)
                .unwrap();
        }

        let req = [1u8; 16];
        ctrl.sync_request().unwrap()[..req.len()].copy_from_slice(&req);
        let err = ctrl.add_sync(&mut transport, req.len()).unwrap_err();
        assert!(
            matches!(err, Error::QueueBroken),
            "expected QueueBroken, got {err:?}"
        );
    }

    /// Regression (silent wedge / index panic): a used entry whose id is
    /// outside the descriptor table can never be consumed, so the queue must
    /// fail fast and loudly instead of wedging every later pump.
    #[test]
    fn foreign_used_entry_outside_the_table_breaks_the_queue() {
        let (mut ctrl, state, mut transport) = make_ctrl();

        // 200 is beyond the 64-entry pending table; the predecessor of this
        // fix indexed `pending` with it (panic) or wedged on it forever.
        inject_used_entry(&state, 200);

        let err = ctrl.pump_completions(&mut transport).unwrap_err();
        assert!(
            matches!(err, Error::QueueBroken),
            "expected QueueBroken, got {err:?}"
        );

        // Every further operation reports the same typed error.
        assert!(matches!(
            ctrl.pump_completions(&mut transport),
            Err(Error::QueueBroken)
        ));
        assert!(matches!(
            ctrl.enqueue(&mut transport, &TestCmd { kind: 0, seq: 1 }, None, 0),
            Err(Error::QueueBroken)
        ));
    }

    /// Same foreign-completion condition with an in-range id that carries no
    /// pending record and no in-flight blocking request.
    #[test]
    fn foreign_used_entry_inside_the_table_breaks_the_queue() {
        let (mut ctrl, state, mut transport) = make_ctrl();

        // Nothing is in flight, so no in-range id can be a legitimate
        // completion (a blocking request would own the token it waits on).
        inject_used_entry(&state, 5);

        let err = ctrl.pump_completions(&mut transport).unwrap_err();
        assert!(
            matches!(err, Error::QueueBroken),
            "expected QueueBroken, got {err:?}"
        );
    }

    /// A blocking request's own used entry must be left for its waiter, not
    /// treated as a foreign completion.
    #[test]
    fn pump_leaves_the_blocking_requests_entry_for_its_waiter() {
        let (mut ctrl, state, mut transport) = make_ctrl();

        let req = [7u8; 16];
        ctrl.sync_request().unwrap()[..req.len()].copy_from_slice(&req);

        // A fire-and-forget command, then a blocking request whose entry sits
        // behind it on the used ring.
        ctrl.enqueue(&mut transport, &TestCmd { kind: 0, seq: 1 }, None, 0)
            .unwrap();
        let token = ctrl.add_sync(&mut transport, req.len()).unwrap();
        // The fake device completes both entries in order.
        assert!(complete_one(&state, ok_responder));
        assert!(complete_one(&state, ok_responder));
        ctrl.pump_completions(&mut transport).unwrap();
        // The pump observed the async completion and stopped at the sync
        // entry without consuming it.
        assert_eq!(ctrl.queue.next_used_id(), Some(u32::from(token)));

        // The waiter still pops its own entry.
        let used_len = ctrl.wait_sync(token, &mut transport).unwrap();
        assert_eq!(used_len, RSP);
    }

    /// D3 reset×async guard: after the device reset invalidates the queue,
    /// every further operation must fail fast (or no-op for `notify`) instead
    /// of programming the unregistered virtqueue. Without the broken gate an
    /// enqueue would reuse freed descriptor bookkeeping or write the notify
    /// register of a device whose queues were already unset.
    #[test]
    fn invalidated_queue_fails_every_operation_fast() {
        let (mut ctrl, state, mut transport) = make_ctrl();
        ctrl.enqueue(&mut transport, &TestCmd { kind: 0, seq: 1 }, None, 3)
            .unwrap();

        ctrl.invalidate();

        assert!(matches!(
            ctrl.enqueue(&mut transport, &TestCmd { kind: 0, seq: 2 }, None, 0),
            Err(Error::QueueBroken)
        ));
        assert!(matches!(
            ctrl.pump_completions(&mut transport),
            Err(Error::QueueBroken)
        ));
        assert!(matches!(
            ctrl.wait_fence(&mut transport, 3),
            Err(Error::QueueBroken)
        ));
        assert!(matches!(
            ctrl.wait_idle(&mut transport),
            Err(Error::QueueBroken)
        ));
        // notify is infallible: it must silently no-op, never kick the reset
        // device (the fake transport would still record the kick).
        ctrl.notify(&mut transport);
        assert!(!poll_queue_notified(&state));
        // The fence of the dropped command never completes: the high-water
        // mark is frozen and a poll reports "not done" rather than pretending.
        assert!(!ctrl.fence_completed(3));

        // Invalidate is idempotent and needs no transport access.
        ctrl.invalidate();
    }
}
