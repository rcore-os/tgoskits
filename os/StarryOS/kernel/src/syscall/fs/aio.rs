use alloc::{
    collections::{BTreeMap, VecDeque},
    string::String,
    sync::Arc,
    vec,
    vec::Vec,
};
use core::{
    ffi::c_int,
    mem::{MaybeUninit, offset_of, size_of},
    slice,
    sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    time::Duration,
};

use ax_fs_ng::vfs::FileFlags;
use ax_memory_addr::{MemoryAddr, PAGE_SIZE_4K, VirtAddr, VirtAddrRange, align_up_4k};
use ax_runtime::hal::{paging::MappingFlags, time::monotonic_time};
use ax_std::os::arceos::task::sync::WaitQueue;
use axpoll::{IoEvents, Pollable};
use axpoll_set::PollSet;
use linux_raw_sys::general::timespec;
use starry_signal::SignalSet;

use crate::{
    Errno, StarryError, StarryResult,
    file::{
        Directory, File, FileLike, TtyWait, event::EventFd, get_file_like, memfd::Memfd,
        read_tty_raw_stream, read_tty_with_policy,
    },
    mm::{AddrSpace, IoVec, MappingOperation, MmPin, VmMutPtr, VmPtr},
    sync::{Mutex, RawSpinRwLock},
    syscall::signal::check_sigset_size,
    task::{
        PidIdentityId,
        future::{
            UserWaitOutcome, block_on, block_on_user_until, monotonic_deadline_from_time,
            poll_shared, timeout_at,
        },
        with_blocked_signals,
    },
    time::TimeValueLike,
};

type AioContextId = usize;
type AioRequestId = u64;

// Linux AIO ring structure. Userspace libaio/MySQL reads this mapping directly.
#[repr(C)]
#[derive(Clone, Copy)]
struct AioRing {
    id: u32,
    nr: u32,
    head: u32,
    tail: u32,
    magic: u32,
    compat_features: u32,
    incompat_features: u32,
    header_length: u32,
}

const AIO_RING_MAGIC: u32 = 0xa10a10a1;
const AIO_RING_COMPAT_FEATURES: u32 = 1;
const AIO_RING_INCOMPAT_FEATURES: u32 = 0;

const IOCB_CMD_PREAD: u16 = 0;
const IOCB_CMD_PWRITE: u16 = 1;
const IOCB_CMD_FSYNC: u16 = 2;
const IOCB_CMD_FDSYNC: u16 = 3;
const IOCB_CMD_POLL: u16 = 5;
const IOCB_CMD_NOOP: u16 = 6;
const IOCB_CMD_PREADV: u16 = 7;
const IOCB_CMD_PWRITEV: u16 = 8;

const IOCB_FLAG_RESFD: u32 = 1;
const IOCB_FLAG_IOPRIO: u32 = 1 << 1;
const AIO_MAX_WORKERS: usize = 4;

#[repr(C)]
#[derive(Clone, Copy, Default, bytemuck::AnyBitPattern, bytemuck::NoUninit)]
pub struct IoEvent {
    data: u64,
    obj: u64,
    res: i64,
    res2: i64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Iocb {
    data: u64,
    #[cfg(target_endian = "little")]
    key: u32,
    rw_flags: u32,
    #[cfg(target_endian = "big")]
    key: u32,
    lio_opcode: u16,
    reqprio: i16,
    fildes: u32,
    buf: u64,
    nbytes: u64,
    offset: i64,
    reserved2: u64,
    flags: u32,
    resfd: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AioSigSet {
    sigmask: *const SignalSet,
    sigsetsize: usize,
}

#[derive(Clone)]
struct UserSegment {
    start: VirtAddr,
    len: usize,
}

struct UserBuffer {
    segments: Vec<UserSegment>,
    len: usize,
}

enum AioWriteTarget {
    File(Arc<File>),
    Memfd(Arc<Memfd>),
}

enum AioSyncTarget {
    File(Arc<File>),
    Directory(Arc<Directory>),
    Memfd(Arc<Memfd>),
}

enum AioOperation {
    Read {
        file: Arc<File>,
        offset: u64,
        dst: UserBuffer,
    },
    Write {
        target: AioWriteTarget,
        offset: u64,
        data: Vec<u8>,
    },
    Fsync {
        target: AioSyncTarget,
        data_only: bool,
    },
    Poll {
        file: Arc<dyn FileLike>,
        events: IoEvents,
    },
    Noop,
}

struct AioRequest {
    id: AioRequestId,
    cb_ptr: usize,
    data: u64,
    op: AioOperation,
    resfd: Option<Arc<EventFd>>,
}

struct PendingRequest {
    cb_ptr: usize,
    data: u64,
    running: bool,
}

struct AioContextInner {
    inflight: usize,
    queue: VecDeque<Arc<AioRequest>>,
    pending: BTreeMap<AioRequestId, PendingRequest>,
    worker_count: usize,
}

struct AioContext {
    id: AioContextId,
    owner: PidIdentityId,
    aspace: MmPin,
    ring_vaddr: VirtAddr,
    ring_size: usize,
    ring_events: u32,
    ring_tail: AtomicUsize,
    ring_lock: Mutex<()>,
    ready_count: AtomicUsize,
    queued_count: AtomicUsize,
    destroying: AtomicBool,
    work_wq: WaitQueue,
    inflight_wq: WaitQueue,
    completion_wakers: PollSet,
    inner: Mutex<AioContextInner>,
}

impl AioContext {
    // Build a process-owned AIO context around a mapped user ring.
    fn new(
        id: AioContextId,
        owner: PidIdentityId,
        aspace: MmPin,
        ring_vaddr: VirtAddr,
        ring_size: usize,
        ring_events: u32,
    ) -> Self {
        Self {
            id,
            owner,
            aspace,
            ring_vaddr,
            ring_size,
            ring_events,
            ring_tail: AtomicUsize::new(0),
            ring_lock: Mutex::new(()),
            ready_count: AtomicUsize::new(0),
            queued_count: AtomicUsize::new(0),
            destroying: AtomicBool::new(false),
            work_wq: WaitQueue::new(),
            inflight_wq: WaitQueue::new(),
            completion_wakers: PollSet::new(),
            inner: Mutex::new(AioContextInner {
                inflight: 0,
                queue: VecDeque::new(),
                pending: BTreeMap::new(),
                worker_count: 0,
            }),
        }
    }

    // Return usable completion slots, leaving one slot empty to distinguish full.
    fn capacity(&self) -> usize {
        self.ring_events.saturating_sub(1) as usize
    }
}

static NEXT_AIO_CONTEXT_ID: AtomicUsize = AtomicUsize::new(1);
static NEXT_AIO_REQUEST_ID: AtomicU64 = AtomicU64::new(1);
static AIO_CONTEXTS: RawSpinRwLock<BTreeMap<AioContextId, Arc<AioContext>>> =
    RawSpinRwLock::new(BTreeMap::new());

// Return the process id that owns newly created or looked-up contexts.
fn current_process_identity_id(current: &crate::task::UserTaskRef) -> PidIdentityId {
    current.as_thread().proc_data.identity().id()
}

// Use Linux EINVAL for all invalid AIO context handles.
fn invalid_context() -> StarryError {
    StarryError::from(Errno::EINVAL)
}

// Return the byte size of the userspace AIO ring header.
fn aio_ring_header_size() -> usize {
    size_of::<AioRing>()
}

// Return the byte size of one userspace completion event.
fn aio_event_size() -> usize {
    size_of::<IoEvent>()
}

// Compute a page-aligned ring layout for the requested event count.
fn aio_ring_layout(nr_events: u32) -> StarryResult<(usize, u32)> {
    let requested = usize::try_from(nr_events).map_err(|_| StarryError::InvalidInput)?;
    let wanted_events = requested
        .checked_mul(2)
        .and_then(|events| events.checked_add(2))
        .ok_or(StarryError::InvalidInput)?;
    let min_size = aio_ring_header_size()
        .checked_add(
            wanted_events
                .checked_mul(aio_event_size())
                .ok_or(StarryError::InvalidInput)?,
        )
        .ok_or(StarryError::InvalidInput)?;
    let ring_size = align_up_4k(min_size);
    let ring_events = (ring_size - aio_ring_header_size()) / aio_event_size();
    let ring_events = u32::try_from(ring_events).map_err(|_| StarryError::InvalidInput)?;
    Ok((ring_size, ring_events))
}

// Reserve and map the userspace ring buffer in the process address space.
fn allocate_aio_ring(aspace: &mut AddrSpace, ring_size: usize) -> StarryResult<VirtAddr> {
    let ring_vaddr = aspace
        .find_free_area(
            aspace.base(),
            ring_size,
            VirtAddrRange::new(aspace.base(), aspace.end()),
            PAGE_SIZE_4K,
        )
        .ok_or(StarryError::NoMemory)?;

    let backend = MappingOperation::new_alloc(ring_vaddr, PAGE_SIZE_4K, "aio_ring");
    let flags = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
    aspace.map(ring_vaddr, ring_size, flags, true, backend)?;
    Ok(ring_vaddr)
}

// Create the initial Linux-compatible ring header.
fn initial_ring(ctx_id: AioContextId, ring_events: u32) -> StarryResult<AioRing> {
    Ok(AioRing {
        id: u32::try_from(ctx_id).map_err(|_| StarryError::NoMemory)?,
        nr: ring_events,
        head: 0,
        tail: 0,
        magic: AIO_RING_MAGIC,
        compat_features: AIO_RING_COMPAT_FEATURES,
        incompat_features: AIO_RING_INCOMPAT_FEATURES,
        header_length: u32::try_from(aio_ring_header_size()).map_err(|_| StarryError::NoMemory)?,
    })
}

// Interpret the public context id as the userspace ring address.
fn ring_ptr(ctx: AioContextId) -> *mut AioRing {
    ctx as *mut AioRing
}

// Compute the address of a completion event inside the mapped ring.
fn ring_event_addr(context: &AioContext, index: u32) -> VirtAddr {
    context.ring_vaddr + aio_ring_header_size() + index as usize * aio_event_size()
}

// View a plain value as bytes for address-space writes.
fn typed_as_bytes<T>(value: &T) -> &[u8] {
    unsafe { slice::from_raw_parts((value as *const T).cast::<u8>(), size_of::<T>()) }
}

// View uninitialized storage as bytes for address-space reads.
fn typed_as_bytes_mut<T>(value: &mut MaybeUninit<T>) -> &mut [u8] {
    unsafe { slice::from_raw_parts_mut(value.as_mut_ptr().cast::<u8>(), size_of::<T>()) }
}

// Read the ring header through the caller's user pointer.
fn read_ring_user(
    current: &crate::task::UserTaskRef,
    ctx: AioContextId,
) -> crate::StarryResult<AioRing> {
    let ring = ring_ptr(ctx)
        .cast_const()
        .vm_read_uninit(current)
        .map_err(|_| invalid_context())?;
    Ok(unsafe { ring.assume_init() })
}

// Read the ring header from its owning address space.
fn read_ring_context(context: &AioContext) -> StarryResult<AioRing> {
    let mut ring = MaybeUninit::<AioRing>::uninit();
    context
        .aspace
        .lock()
        .read(context.ring_vaddr, typed_as_bytes_mut(&mut ring))?;
    Ok(unsafe { ring.assume_init() })
}

// Store a new ring head after userspace events are drained.
fn write_ring_head_context(context: &AioContext, head: u32) -> StarryResult<()> {
    context.aspace.lock().write(
        context.ring_vaddr + offset_of!(AioRing, head),
        typed_as_bytes(&head),
    )
}

// Store a new ring tail after the kernel enqueues a completion.
fn write_ring_tail_context(context: &AioContext, tail: u32) -> StarryResult<()> {
    context.aspace.lock().write(
        context.ring_vaddr + offset_of!(AioRing, tail),
        typed_as_bytes(&tail),
    )
}

// Read one completion event from the ring.
fn read_event_context(context: &AioContext, index: u32) -> StarryResult<IoEvent> {
    let mut event = MaybeUninit::<IoEvent>::uninit();
    context.aspace.lock().read(
        ring_event_addr(context, index),
        typed_as_bytes_mut(&mut event),
    )?;
    Ok(unsafe { event.assume_init() })
}

// Write one completion event into the ring.
fn write_event_context(context: &AioContext, index: u32, event: &IoEvent) -> StarryResult<()> {
    context
        .aspace
        .lock()
        .write(ring_event_addr(context, index), typed_as_bytes(event))
}

// Validate a userspace context handle and return its kernel object.
fn lookup_context(
    current: &crate::task::UserTaskRef,
    ctx: AioContextId,
) -> StarryResult<Arc<AioContext>> {
    let owner = current_process_identity_id(current);
    let ring = read_ring_user(current, ctx)?;
    let contexts = AIO_CONTEXTS.read();
    let ctx_id = ring.id as usize;
    match contexts.get(&ctx_id) {
        Some(context)
            if context.owner == owner
                && context.ring_vaddr.as_usize() == ctx
                && ring.magic == AIO_RING_MAGIC =>
        {
            Ok(context.clone())
        }
        _ => Err(invalid_context()),
    }
}

// Convert a syscall-style result into an io_event result field.
fn result_to_event_res(result: StarryResult<isize>) -> i64 {
    match result {
        Ok(n) => n as i64,
        Err(err) => -(err.linux_errno().into_raw() as i64),
    }
}

// Convert a user u64 length to this kernel's pointer-sized length.
fn u64_to_usize(value: u64) -> StarryResult<usize> {
    usize::try_from(value).map_err(|_| StarryError::InvalidInput)
}

// Convert an iocb offset into a non-negative file offset.
fn u64_to_offset(value: i64) -> StarryResult<u64> {
    if value < 0 {
        Err(StarryError::InvalidInput)
    } else {
        Ok(value as u64)
    }
}

// Fault in and validate a user memory range before worker access.
fn prepare_user_region(
    aspace: &MmPin,
    start: VirtAddr,
    len: usize,
    flags: MappingFlags,
) -> StarryResult<()> {
    if len == 0 {
        return Ok(());
    }
    let end = start
        .as_usize()
        .checked_add(len)
        .ok_or(StarryError::BadAddress)?;
    let page_start = start.align_down_4k();
    let page_end = VirtAddr::from(end).align_up_4k();
    let mut guard = aspace.lock();
    if !guard.can_access_range(start, len, flags) {
        return Err(StarryError::BadAddress);
    }
    guard.populate_area(page_start, page_end - page_start, flags)
}

// Copy a linear user buffer into owned kernel memory.
fn read_user_region(aspace: &MmPin, start: VirtAddr, len: usize) -> StarryResult<Vec<u8>> {
    prepare_user_region(aspace, start, len, MappingFlags::READ)?;
    let mut data = vec![0; len];
    if len != 0 {
        let guard = aspace.lock();
        if !guard.can_access_range(start, len, MappingFlags::READ) {
            return Err(StarryError::BadAddress);
        }
        guard.read(start, &mut data)?;
    }
    Ok(data)
}

// Build a one-segment user buffer descriptor.
fn user_buffer_from_linear(
    aspace: &MmPin,
    ptr: u64,
    len: usize,
    flags: MappingFlags,
) -> StarryResult<UserBuffer> {
    let start = VirtAddr::from(usize::try_from(ptr).map_err(|_| StarryError::BadAddress)?);
    prepare_user_region(aspace, start, len, flags)?;
    Ok(UserBuffer {
        segments: if len == 0 {
            Vec::new()
        } else {
            vec![UserSegment { start, len }]
        },
        len,
    })
}

// Read an iovec array and normalize zero-length entries away.
fn read_iov(
    current: &crate::task::UserTaskRef,
    iov: *const IoVec,
    iovcnt: usize,
) -> crate::StarryResult<Vec<UserSegment>> {
    if iovcnt > 1024 {
        return Err(StarryError::InvalidInput);
    }
    let mut segments = Vec::with_capacity(iovcnt);
    for i in 0..iovcnt {
        let iov = iov.wrapping_add(i).vm_read(current)?;
        if iov.iov_len < 0 {
            return Err(StarryError::InvalidInput);
        }
        let len = iov.iov_len as usize;
        if len != 0 {
            segments.push(UserSegment {
                start: VirtAddr::from(iov.iov_base as usize),
                len,
            });
        }
    }
    Ok(segments)
}

// Build a multi-segment user buffer from an iovec array.
fn user_buffer_from_iov(
    current: &crate::task::UserTaskRef,
    aspace: &MmPin,
    iov: *const IoVec,
    iovcnt: usize,
    flags: MappingFlags,
) -> crate::StarryResult<UserBuffer> {
    let segments = read_iov(current, iov, iovcnt)?;
    let mut total = 0usize;
    for segment in &segments {
        prepare_user_region(aspace, segment.start, segment.len, flags)?;
        total = total
            .checked_add(segment.len)
            .filter(|len| *len <= isize::MAX as usize)
            .ok_or(StarryError::InvalidInput)?;
    }
    Ok(UserBuffer {
        segments,
        len: total,
    })
}

// Copy all user segments into a contiguous kernel buffer.
fn read_user_segments(aspace: &MmPin, buf: &UserBuffer) -> StarryResult<Vec<u8>> {
    let mut data = vec![0; buf.len];
    let mut offset = 0usize;
    let guard = aspace.lock();
    for segment in &buf.segments {
        if !guard.can_access_range(segment.start, segment.len, MappingFlags::READ) {
            return Err(StarryError::BadAddress);
        }
        guard.read(segment.start, &mut data[offset..offset + segment.len])?;
        offset += segment.len;
    }
    Ok(data)
}

// Copy a kernel buffer back into user segments.
fn write_user_segments(aspace: &MmPin, buf: &UserBuffer, data: &[u8]) -> StarryResult<()> {
    let mut offset = 0usize;
    let mut guard = aspace.lock();
    for segment in &buf.segments {
        if offset >= data.len() {
            break;
        }
        let len = segment.len.min(data.len() - offset);
        if !guard.can_access_range(segment.start, len, MappingFlags::WRITE) {
            return Err(StarryError::BadAddress);
        }
        guard.write(segment.start, &data[offset..offset + len])?;
        offset += len;
    }
    Ok(())
}

// Resolve an fd that can be used by asynchronous writes.
fn write_target_from_fd(fd: c_int) -> StarryResult<AioWriteTarget> {
    if let Ok(memfd) = Memfd::from_fd(fd) {
        Ok(AioWriteTarget::Memfd(memfd))
    } else {
        let file = File::from_fd(fd).map_err(|e| {
            if matches!(e, StarryError::IsADirectory) {
                StarryError::BadFileDescriptor
            } else if matches!(e, StarryError::BadFileDescriptor) {
                e
            } else {
                StarryError::from(Errno::ESPIPE)
            }
        })?;
        let _ = file.inner().access(FileFlags::WRITE)?;
        Ok(AioWriteTarget::File(file))
    }
}

// Resolve an fd that can be used by asynchronous reads.
fn read_file_from_fd(fd: c_int) -> StarryResult<Arc<File>> {
    File::from_fd(fd).map_err(|e| {
        if matches!(
            e,
            StarryError::BadFileDescriptor | StarryError::IsADirectory
        ) {
            e
        } else {
            StarryError::from(Errno::ESPIPE)
        }
    })
}

// Resolve an fd that can handle fsync or fdatasync.
fn sync_target_from_fd(fd: c_int) -> StarryResult<AioSyncTarget> {
    let file = get_file_like(fd)?;
    if let Ok(memfd) = file.clone().downcast_arc::<Memfd>() {
        Ok(AioSyncTarget::Memfd(memfd))
    } else if let Ok(file) = file.clone().downcast_arc::<File>() {
        Ok(AioSyncTarget::File(file))
    } else if let Ok(dir) = file.downcast_arc::<Directory>() {
        Ok(AioSyncTarget::Directory(dir))
    } else {
        Err(StarryError::from(Errno::EINVAL))
    }
}

// Resolve the optional eventfd notification target from an iocb.
fn resolve_resfd(cb: &Iocb) -> StarryResult<Option<Arc<EventFd>>> {
    if (cb.flags & IOCB_FLAG_RESFD) == 0 {
        Ok(None)
    } else {
        let file = get_file_like(cb.resfd as c_int)?;
        file.downcast_arc::<EventFd>()
            .map(Some)
            .map_err(|_| StarryError::InvalidInput)
    }
}

// Validate iocb fields shared by all supported operations.
fn validate_iocb_common(cb: &Iocb) -> StarryResult<()> {
    if cb.reserved2 != 0 {
        return Err(StarryError::InvalidInput);
    }
    if (cb.flags & !(IOCB_FLAG_RESFD | IOCB_FLAG_IOPRIO)) != 0 {
        return Err(StarryError::InvalidInput);
    }
    Ok(())
}

// Translate a userspace iocb into an owned request for worker execution.
fn prepare_request(
    current: &crate::task::UserTaskRef,
    context: &Arc<AioContext>,
    cb: &Iocb,
    cb_ptr: *const Iocb,
) -> StarryResult<Arc<AioRequest>> {
    validate_iocb_common(cb)?;
    let resfd = resolve_resfd(cb)?;
    let fd = cb.fildes as c_int;
    // Snapshot or pin all user data before handing the request to a worker.
    let op = match cb.lio_opcode {
        IOCB_CMD_PREAD => {
            if cb.rw_flags != 0 {
                return Err(StarryError::OperationNotSupported);
            }
            AioOperation::Read {
                file: read_file_from_fd(fd)?,
                offset: u64_to_offset(cb.offset)?,
                dst: user_buffer_from_linear(
                    &context.aspace,
                    cb.buf,
                    u64_to_usize(cb.nbytes)?,
                    MappingFlags::WRITE,
                )?,
            }
        }
        IOCB_CMD_PWRITE => {
            if cb.rw_flags != 0 {
                return Err(StarryError::OperationNotSupported);
            }
            let start =
                VirtAddr::from(usize::try_from(cb.buf).map_err(|_| StarryError::BadAddress)?);
            let len = u64_to_usize(cb.nbytes)?;
            let data = read_user_region(&context.aspace, start, len)?;
            AioOperation::Write {
                target: write_target_from_fd(fd)?,
                offset: u64_to_offset(cb.offset)?,
                data,
            }
        }
        IOCB_CMD_FSYNC => AioOperation::Fsync {
            target: sync_target_from_fd(fd)?,
            data_only: false,
        },
        IOCB_CMD_FDSYNC => AioOperation::Fsync {
            target: sync_target_from_fd(fd)?,
            data_only: true,
        },
        IOCB_CMD_POLL => {
            if cb.rw_flags != 0 {
                return Err(StarryError::OperationNotSupported);
            }
            let events = IoEvents::from_bits(cb.buf as u32).ok_or(StarryError::InvalidInput)?;
            AioOperation::Poll {
                file: get_file_like(fd)?,
                events: events | IoEvents::ALWAYS_POLL,
            }
        }
        IOCB_CMD_NOOP => AioOperation::Noop,
        IOCB_CMD_PREADV => {
            if cb.rw_flags != 0 {
                return Err(StarryError::OperationNotSupported);
            }
            AioOperation::Read {
                file: read_file_from_fd(fd)?,
                offset: u64_to_offset(cb.offset)?,
                dst: user_buffer_from_iov(
                    current,
                    &context.aspace,
                    cb.buf as *const IoVec,
                    u64_to_usize(cb.nbytes)?,
                    MappingFlags::WRITE,
                )?,
            }
        }
        IOCB_CMD_PWRITEV => {
            if cb.rw_flags != 0 {
                return Err(StarryError::OperationNotSupported);
            }
            let src = user_buffer_from_iov(
                current,
                &context.aspace,
                cb.buf as *const IoVec,
                u64_to_usize(cb.nbytes)?,
                MappingFlags::READ,
            )?;
            let data = read_user_segments(&context.aspace, &src)?;
            AioOperation::Write {
                target: write_target_from_fd(fd)?,
                offset: u64_to_offset(cb.offset)?,
                data,
            }
        }
        _ => return Err(StarryError::InvalidInput),
    };

    let id = NEXT_AIO_REQUEST_ID.fetch_add(1, Ordering::Relaxed);
    if id == 0 {
        return Err(StarryError::NoMemory);
    }
    Ok(Arc::new(AioRequest {
        id,
        cb_ptr: cb_ptr as usize,
        data: cb.data,
        op,
        resfd,
    }))
}

// Signal an eventfd completion counter when IOCB_FLAG_RESFD is set.
fn notify_resfd(resfd: &EventFd) -> crate::StarryResult<()> {
    resfd.signal_kernel(1)
}

/// Waits for tty input on an AIO worker thread.
///
/// `operation` retries the non-blocking read until it makes progress. The wait
/// ends at the optional inter-byte deadline or when the AIO context starts
/// tearing down. Linux runs a tty request through `read_iter` in the submitting
/// context, so `io_destroy` never leaves it blocked behind a dead ring.
fn wait_tty_read<T>(
    context: &AioContext,
    file: &File,
    deadline: Option<Duration>,
    mut operation: impl FnMut() -> StarryResult<T>,
) -> TtyWait<StarryResult<T>> {
    let future = poll_shared(
        || {
            if context.destroying.load(Ordering::Acquire) {
                return core::task::Poll::Ready(Err(StarryError::Interrupted));
            }
            match operation() {
                Ok(value) => core::task::Poll::Ready(Ok(value)),
                Err(error) if error.is_would_block() => core::task::Poll::Pending,
                Err(error) => core::task::Poll::Ready(Err(error)),
            }
        },
        |registrar| unsafe {
            file.register_shared(registrar, IoEvents::IN);
            registrar.register(
                &context.completion_wakers,
                IoEvents::IN | IoEvents::ERR | IoEvents::HUP,
            );
        },
    );
    let deadline = deadline.map(|duration| monotonic_time().saturating_add(duration));
    match block_on(timeout_at(deadline, future)) {
        Ok(result) => TtyWait::Ready(result),
        Err(_) => TtyWait::TimedOut,
    }
}

/// A write sink over the submitting process's captured address space and user
/// segments (the AIO worker runs on a kernel thread without the submitter's
/// `UserTaskRef`).
///
/// Copies are probed one page at a time under one address-space lock.
/// [`ax_io::Write::write`] follows the all-or-error discipline (the
/// accepted range copies in full or fails with `BadAddress`), while
/// [`crate::file::WriteBuf::write_partial`] reports the delivered prefix —
/// the tty read path commits only those bytes, exactly like the
/// synchronous `copy_to_iter` flow.  A fault before the first byte is
/// `BadAddress` either way.
struct AioUserDst<'a> {
    aspace: &'a MmPin,
    segments: &'a [UserSegment],
    /// Bytes already consumed across the segments.
    offset: usize,
}

impl AioUserDst<'_> {
    fn total(&self) -> usize {
        self.segments.iter().map(|segment| segment.len).sum()
    }
}

impl ax_io::Write for AioUserDst<'_> {
    /// Writes bytes into the submitted segments with Linux's all-or-error
    /// copy discipline: the whole `min(remaining_mut(), buf.len())` range
    /// reaches user memory or the call fails with `BadAddress`.  Stream-like
    /// readers that must commit the delivered prefix use
    /// [`crate::file::WriteBuf::write_partial`].
    fn write(&mut self, buf: &[u8]) -> ax_io::Result<usize> {
        self.write_impl(buf, false)
    }

    fn flush(&mut self) -> ax_io::Result {
        Ok(())
    }
}

impl crate::file::WriteBuf for AioUserDst<'_> {
    /// Writes bytes stopping at the first page-granular access fault and
    /// reports the prefix that reached user memory as a short write.  A
    /// fault before the first byte is `BadAddress`.
    fn write_partial(&mut self, buf: &[u8]) -> ax_io::Result<usize> {
        self.write_impl(buf, true)
    }
}

impl AioUserDst<'_> {
    /// Shared copy loop.  `partial` selects the fault policy: `true` returns
    /// the copied prefix as a short write, `false` fails the whole copy with
    /// `BadAddress`.
    fn write_impl(&mut self, buf: &[u8], partial: bool) -> ax_io::Result<usize> {
        let mut guard = self.aspace.lock();
        let mut count = 0usize;
        let mut seg_start = 0usize;
        for segment in self.segments {
            let seg_end = seg_start + segment.len;
            let cursor = self.offset + count;
            if cursor >= seg_end {
                seg_start = seg_end;
                continue;
            }
            let mut pos = cursor.max(seg_start) - seg_start;
            while pos < segment.len && count < buf.len() {
                let addr = VirtAddr::from(segment.start.as_usize() + pos);
                // mprotect-level faults are page-granular; probing per page
                // keeps the partial-write boundary at the faulting page.
                let page_room = PAGE_SIZE_4K - (addr.as_usize() & (PAGE_SIZE_4K - 1));
                let len = page_room.min(segment.len - pos).min(buf.len() - count);
                if !guard.can_access_range(addr, len, MappingFlags::WRITE) {
                    return if partial && count > 0 {
                        Ok(count)
                    } else {
                        Err(ax_io::IoError::BadAddress)
                    };
                }
                guard
                    .write(addr, &buf[count..count + len])
                    .map_err(|_| ax_io::IoError::BadAddress)?;
                pos += len;
                count += len;
            }
            seg_start = seg_end;
            if count == buf.len() {
                break;
            }
        }
        self.offset += count;
        Ok(count)
    }
}

impl ax_io::IoBuf for AioUserDst<'_> {
    fn remaining(&self) -> usize {
        self.total() - self.offset
    }
}

impl ax_io::IoBufMut for AioUserDst<'_> {
    fn remaining_mut(&self) -> usize {
        self.total() - self.offset
    }
}

// Execute a positioned read and copy the bytes into the original user buffer.
fn execute_read(
    context: &AioContext,
    file: &Arc<File>,
    offset: u64,
    dst: &UserBuffer,
) -> StarryResult<isize> {
    if file.tty_read_policy().is_some() {
        // A tty has no file position; Linux AIO reaches the line discipline
        // through `read_iter`, so honor the same blocking and VMIN/VTIME
        // semantics as a synchronous read instead of issuing one non-blocking
        // pop that reports EAGAIN or a premature short read.
        //
        // The copy target is the submitter's captured segments, not a kernel
        // staging Vec: a user-copy fault stops the transfer at the fault point
        // and the tty read path commits only the delivered prefix, leaving
        // the rest of the input readable (Linux's `copy_to_iter` advances only
        // past the copied bytes). The old staging flow consumed the input and
        // dropped it when `write_user_segments` failed.
        let mut user_dst = AioUserDst {
            aspace: &context.aspace,
            segments: &dst.segments,
            offset: 0,
        };
        let read = if file.nonblocking() {
            read_tty_with_policy(file, &mut user_dst, |_, operation| {
                TtyWait::Ready(operation())
            })?
        } else {
            read_tty_with_policy(file, &mut user_dst, |deadline, operation| {
                wait_tty_read(context, file, deadline, operation)
            })?
        };
        return Ok(read as isize);
    }
    if file.is_tty() {
        // The pty master (and any tty without a line-discipline policy) is
        // still a tty read in Linux: `aio_read` runs the same `read_iter` for
        // master and slave (tty_fops are shared), so a blocking request must
        // wait for input or close instead of completing early from one
        // non-blocking attempt that reports EAGAIN.
        return read_raw_tty_aio(context, file, offset, dst);
    }
    let mut data = vec![0; dst.len];
    let read = file.inner().read_at(&mut data[..], offset)?;
    write_user_segments(&context.aspace, dst, &data[..read])?;
    Ok(read as isize)
}

// Execute a blocking read on a raw tty (pty master): sleep on the device's
// input readiness until the passive queue yields bytes or the peer closes.
//
// The destination is the submitter's captured segments (see `execute_read`);
// `read_at` drains whatever is readable into them in one pass and reports
// `WouldBlock` only when the queue is empty, which is the signal to wait
// again. A raw stream has no VTIME, so the request carries no deadline;
// `wait_tty_read` still aborts when the AIO context is destroyed. This is
// the master half of Linux's shared `tty_read` read_iter.
fn read_raw_tty_aio(
    context: &AioContext,
    file: &Arc<File>,
    _offset: u64,
    dst: &UserBuffer,
) -> StarryResult<isize> {
    let mut user_dst = AioUserDst {
        aspace: &context.aspace,
        segments: &dst.segments,
        offset: 0,
    };
    if ax_io::IoBufMut::remaining_mut(&user_dst) == 0 {
        return Ok(0);
    }
    if file.nonblocking() {
        return Ok(read_tty_raw_stream(file, &mut user_dst)? as isize);
    }
    match wait_tty_read(context, file, None, || {
        read_tty_raw_stream(file, &mut user_dst)
    }) {
        TtyWait::Ready(result) => Ok(result? as isize),
        // A request without a deadline cannot time out; never panic if that
        // ever changes.
        TtyWait::TimedOut => Err(StarryError::WouldBlock),
        TtyWait::Interrupted => Err(StarryError::Interrupted),
    }
}

// Execute a positioned write to a regular file or memfd.
fn execute_write(target: &AioWriteTarget, offset: u64, data: &[u8]) -> StarryResult<isize> {
    match target {
        AioWriteTarget::File(file) => {
            let file = file.inner().access(FileFlags::WRITE)?;
            Ok(file.write_at(data, offset).map(|n| n as isize)?)
        }
        AioWriteTarget::Memfd(memfd) => memfd.write_at(data, offset).map(|n| n as isize),
    }
}

// Execute fsync or fdatasync against a supported target.
fn execute_fsync(target: &AioSyncTarget, data_only: bool) -> StarryResult<isize> {
    match target {
        AioSyncTarget::File(file) => file.inner().sync(data_only)?,
        AioSyncTarget::Directory(dir) => dir.inner().sync(data_only)?,
        AioSyncTarget::Memfd(memfd) => memfd.inner().inner().sync(data_only)?,
    }
    Ok(0)
}

// Return ready poll events, including Linux always-reported error bits.
fn ready_poll_events(file: &Arc<dyn FileLike>, interested: IoEvents) -> Option<isize> {
    let mut ready = file.poll();
    if ready.contains(IoEvents::IN) {
        ready |= IoEvents::RDNORM;
    }
    if ready.contains(IoEvents::OUT) {
        ready |= IoEvents::WRNORM;
    }
    let always = ready & (IoEvents::ERR | IoEvents::HUP | IoEvents::RDHUP | IoEvents::NVAL);
    ready &= interested;
    ready |= always;
    (!ready.is_empty()).then_some(ready.bits() as isize)
}

// Wait until a poll request becomes ready or the context is destroyed.
fn poll_result(
    context: &AioContext,
    file: &Arc<dyn FileLike>,
    interested: IoEvents,
) -> crate::StarryResult<isize> {
    block_on(poll_shared(
        || {
            if context.destroying.load(Ordering::Acquire) {
                return core::task::Poll::Ready(Err(StarryError::Interrupted));
            }
            ready_poll_events(file, interested).map_or(core::task::Poll::Pending, |ready| {
                core::task::Poll::Ready(Ok(ready))
            })
        },
        |registrar| unsafe {
            file.register_shared(registrar, interested);
            registrar.register(
                &context.completion_wakers,
                IoEvents::IN | IoEvents::ERR | IoEvents::HUP,
            );
        },
    ))
}

// Dispatch one prepared request to the matching operation implementation.
fn execute_request(context: &AioContext, request: &AioRequest) -> StarryResult<isize> {
    debug!(
        "execute_request: request_id={}, cb_ptr={:#x}",
        request.id, request.cb_ptr
    );
    let result = match &request.op {
        AioOperation::Read { file, offset, dst } => {
            debug!("execute_request: READ offset={}, len={}", offset, dst.len);
            execute_read(context, file, *offset, dst)
        }
        AioOperation::Write {
            target,
            offset,
            data,
        } => {
            debug!(
                "execute_request: WRITE offset={}, len={}",
                offset,
                data.len()
            );
            execute_write(target, *offset, data)
        }
        AioOperation::Fsync { target, data_only } => {
            debug!("execute_request: FSYNC data_only={}", data_only);
            execute_fsync(target, *data_only)
        }
        AioOperation::Poll { file, events } => {
            debug!("execute_request: POLL events={:?}", events);
            poll_result(context, file, *events)
        }
        AioOperation::Noop => {
            debug!("execute_request: NOOP");
            Ok(0)
        }
    };
    debug!(
        "execute_request: request_id={} completed, result={:?}",
        request.id, result
    );
    result
}

// Build the userspace completion event for a finished request.
fn completion_event(request: &AioRequest, result: StarryResult<isize>) -> IoEvent {
    if let Some(resfd) = &request.resfd {
        let _ = notify_resfd(resfd);
    }
    IoEvent {
        data: request.data,
        obj: request.cb_ptr as u64,
        res: result_to_event_res(result),
        res2: 0,
    }
}

// Count events currently visible in the circular ring.
fn ring_ready_count(ring_events: u32, head: u32, tail: u32) -> usize {
    if ring_events == 0 {
        return 0;
    }
    if tail >= head {
        (tail - head) as usize
    } else {
        (ring_events - head + tail) as usize
    }
}

// Read and validate the user-visible ring head.
fn checked_ring_head(context: &AioContext) -> StarryResult<u32> {
    let ring = read_ring_context(context)?;
    if ring.magic != AIO_RING_MAGIC || ring.nr != context.ring_events || ring.nr < 2 {
        return Err(invalid_context());
    }
    Ok(ring.head % context.ring_events)
}

// Recompute the cached ready count from ring head and tail.
fn refresh_ready_count(context: &AioContext) -> StarryResult<usize> {
    let _ring = context.ring_lock.lock();
    let head = checked_ring_head(context)?;
    let tail = context.ring_tail.load(Ordering::Acquire) as u32 % context.ring_events;
    let ready = ring_ready_count(context.ring_events, head, tail);
    context.ready_count.store(ready, Ordering::Release);
    Ok(ready)
}

// Append one completion into the ring and wake waiters.
fn enqueue_completion(context: &AioContext, event: IoEvent) -> StarryResult<()> {
    let _ring = context.ring_lock.lock();
    let head = checked_ring_head(context)?;
    let tail = context.ring_tail.load(Ordering::Acquire) as u32 % context.ring_events;
    let next_tail = if tail + 1 >= context.ring_events {
        0
    } else {
        tail + 1
    };
    if next_tail == head {
        return Err(StarryError::WouldBlock);
    }

    // Event data must be visible before publishing the new tail.
    write_event_context(context, tail, &event)?;
    write_ring_tail_context(context, next_tail)?;
    context
        .ring_tail
        .store(next_tail as usize, Ordering::Release);
    context.ready_count.store(
        ring_ready_count(context.ring_events, head, next_tail),
        Ordering::Release,
    );
    // Completion ring tail is published before waking completion waiters.
    unsafe {
        context
            .completion_wakers
            .wake(IoEvents::IN | IoEvents::ERR | IoEvents::HUP)
    };
    Ok(())
}

// Remove a finished request from accounting and notify blocked paths.
fn finish_request(context: &AioContext, request: &AioRequest, event: IoEvent) {
    debug!(
        "finish_request: request_id={}, res={}",
        request.id, event.res
    );
    match enqueue_completion(context, event) {
        Ok(()) => {
            debug!("finish_request: enqueued completion successfully");
        }
        Err(e) => {
            warn!(
                "finish_request: enqueue_completion failed: {:?}, ring may be full",
                e
            );
        }
    }
    {
        let mut inner = context.inner.lock();
        inner.pending.remove(&request.id);
        inner.inflight = inner.inflight.saturating_sub(1);
        debug!(
            "finish_request: inflight={}, pending={}",
            inner.inflight,
            inner.pending.len()
        );
    }
    context.inflight_wq.notify_all();
    // Request accounting/completion state is published before waking waiters.
    unsafe {
        context
            .completion_wakers
            .wake(IoEvents::IN | IoEvents::ERR | IoEvents::HUP)
    };
}

// Pop the next queued request and mark it as running.
fn next_work(context: &Arc<AioContext>) -> Option<Arc<AioRequest>> {
    let mut inner = context.inner.lock();
    let request = inner.queue.pop_front()?;
    context.queued_count.fetch_sub(1, Ordering::AcqRel);
    if let Some(pending) = inner.pending.get_mut(&request.id) {
        pending.running = true;
        Some(request)
    } else {
        None
    }
}

// Worker loop that executes queued requests for one AIO context.
fn aio_worker(context: Arc<AioContext>) {
    debug!("aio_worker: started");
    loop {
        let request = loop {
            // Prefer existing queued work; otherwise block until work or destroy.
            if let Some(request) = next_work(&context) {
                debug!("aio_worker: got work, request_id={}", request.id);
                break request;
            }
            if context.destroying.load(Ordering::Acquire) {
                debug!("aio_worker: destroying flag set, exiting");
                return;
            }
            debug!("aio_worker: waiting for work");
            context.work_wq.wait_until(|| {
                context.queued_count.load(Ordering::Acquire) != 0
                    || context.destroying.load(Ordering::Acquire)
            });
        };

        // All completions pass through finish_request for accounting and wakeups.
        debug!("aio_worker: executing request_id={}", request.id);
        let result = execute_request(&context, &request);
        let event = completion_event(&request, result);
        finish_request(&context, &request, event);
        debug!("aio_worker: finished request_id={}", request.id);
    }
}

// Bound worker fan-out by both ring capacity and a fixed kernel limit.
fn max_worker_count(context: &AioContext) -> usize {
    context.capacity().clamp(1, AIO_MAX_WORKERS)
}

// Queue a request and start a worker if this context can use another one.
fn enqueue_request(context: &Arc<AioContext>, request: Arc<AioRequest>) -> StarryResult<()> {
    refresh_ready_count(context)?;
    let spawn_worker = {
        let mut inner = context.inner.lock();
        if context.destroying.load(Ordering::Acquire) {
            return Err(invalid_context());
        }
        // Ring capacity covers both ready completions and in-flight work.
        let used = inner
            .inflight
            .checked_add(context.ready_count.load(Ordering::Acquire))
            .ok_or(StarryError::InvalidInput)?;
        if used >= context.capacity() {
            return Err(StarryError::WouldBlock);
        }
        inner.inflight += 1;
        inner.pending.insert(
            request.id,
            PendingRequest {
                cb_ptr: request.cb_ptr,
                data: request.data,
                running: false,
            },
        );
        inner.queue.push_back(request);
        context.queued_count.fetch_add(1, Ordering::AcqRel);
        if inner.worker_count < max_worker_count(context) {
            inner.worker_count += 1;
            true
        } else {
            false
        }
    };

    if spawn_worker {
        let worker_context = context.clone();
        crate::task::kernel_thread_builder(String::from("aio-worker"))
            .spawn(move || aio_worker(worker_context))
            .expect("failed to spawn kernel thread");
    }
    context.work_wq.notify_one();
    Ok(())
}

// Wait for at least one completion or for the optional deadline to expire.
fn wait_for_completion(
    current: &crate::task::UserTaskRef,
    context: &AioContext,
    deadline: Option<core::time::Duration>,
) -> StarryResult<bool> {
    let wait = poll_shared(
        || {
            if context.ready_count.load(Ordering::Acquire) != 0
                || context.destroying.load(Ordering::Acquire)
            {
                core::task::Poll::Ready(())
            } else {
                core::task::Poll::Pending
            }
        },
        |registrar| unsafe {
            registrar.register(
                &context.completion_wakers,
                IoEvents::IN | IoEvents::ERR | IoEvents::HUP,
            )
        },
    );

    let task = current;
    match block_on_user_until(task, deadline.map(monotonic_deadline_from_time), wait) {
        UserWaitOutcome::Ready(()) => Ok(true),
        UserWaitOutcome::TimedOut => Ok(false),
        UserWaitOutcome::Interrupted => Err(crate::StarryError::Interrupted),
    }
}

// Wait until io_destroy sees every running request finish.
fn wait_for_inflight_drain(context: &AioContext) {
    block_on(poll_shared(
        || {
            let inflight = context.inner.lock().inflight;
            if inflight == 0 {
                core::task::Poll::Ready(())
            } else {
                debug!("sys_io_destroy: still waiting, inflight={}", inflight);
                core::task::Poll::Pending
            }
        },
        |registrar| unsafe {
            registrar.register(
                &context.completion_wakers,
                IoEvents::IN | IoEvents::ERR | IoEvents::HUP,
            )
        },
    ))
}

// Read an optional relative timeout from userspace.
fn read_timeout(
    current: &crate::task::UserTaskRef,
    timeout: *const timespec,
) -> crate::StarryResult<Option<core::time::Duration>> {
    if timeout.is_null() {
        return Ok(None);
    }
    let timeout =
        unsafe { timeout.vm_read_uninit(current)?.assume_init() }.try_into_time_value()?;
    Ok(Some(timeout))
}

// Drain completion events from the ring into the userspace output array.
fn copy_completed_events(
    current: &crate::task::UserTaskRef,
    context: &AioContext,
    max: usize,
    events: *mut IoEvent,
    completed_offset: usize,
) -> StarryResult<usize> {
    let mut copied = 0usize;
    let _ring = context.ring_lock.lock();
    let ring_events = context.ring_events;
    let mut head = checked_ring_head(context)?;
    let tail = context.ring_tail.load(Ordering::Acquire) as u32 % ring_events;

    while copied < max && head != tail {
        let event = read_event_context(context, head)?;
        // If a later copy fails, keep the events already delivered visible.
        if let Err(err) = events
            .wrapping_add(completed_offset + copied)
            .vm_write(current, event)
        {
            if copied > 0 {
                write_ring_head_context(context, head)?;
                context
                    .ready_count
                    .store(ring_ready_count(ring_events, head, tail), Ordering::Release);
                return Ok(copied);
            }
            context
                .ready_count
                .store(ring_ready_count(ring_events, head, tail), Ordering::Release);
            return Err(err.into());
        }
        copied += 1;
        head = if head + 1 >= ring_events { 0 } else { head + 1 };
    }

    // Publish the new head only after successful user copies.
    if copied > 0 {
        write_ring_head_context(context, head)?;
    }
    context
        .ready_count
        .store(ring_ready_count(ring_events, head, tail), Ordering::Release);
    Ok(copied)
}

// Shared implementation for io_getevents and io_pgetevents.
fn do_io_getevents(
    current: &crate::task::UserTaskRef,
    context: Arc<AioContext>,
    min_nr: isize,
    nr: isize,
    events: *mut IoEvent,
    timeout: *const timespec,
) -> StarryResult<isize> {
    if min_nr < 0 || nr < 0 || min_nr > nr {
        return Err(StarryError::InvalidInput);
    }
    if nr == 0 {
        return Ok(0);
    }

    let min_nr = min_nr as usize;
    let nr = nr as usize;
    let deadline =
        read_timeout(current, timeout)?.and_then(|duration| monotonic_time().checked_add(duration));
    let mut completed = 0usize;

    loop {
        // First drain everything already ready before sleeping.
        let copied = copy_completed_events(current, &context, nr - completed, events, completed)?;
        completed += copied;
        if completed >= min_nr || completed == nr || min_nr == 0 {
            return Ok(completed as isize);
        }
        if context.destroying.load(Ordering::Acquire) {
            return Ok(completed as isize);
        }

        // Sleep only when min_nr still requires more events.
        match wait_for_completion(current, &context, deadline) {
            Ok(true) => {}
            Ok(false) => return Ok(completed as isize),
            Err(_) if completed > 0 => return Ok(completed as isize),
            Err(err) => return Err(err),
        }
    }
}

// Create an AIO context and expose its ring address to userspace.
pub fn sys_io_setup(
    current: &crate::task::UserTaskRef,
    nr_events: u32,
    ctxp: *mut AioContextId,
) -> crate::StarryResult<isize> {
    debug!(
        "sys_io_setup called: nr_events={}, ctxp={:p}",
        nr_events, ctxp
    );
    if nr_events == 0 {
        return Err(StarryError::InvalidInput);
    }
    if ctxp.cast_const().vm_read(current)? != 0 {
        return Err(crate::StarryError::InvalidInput);
    }

    let ctx_id = NEXT_AIO_CONTEXT_ID.fetch_add(1, Ordering::Relaxed);
    if ctx_id == 0 || u32::try_from(ctx_id).is_err() {
        return Err(StarryError::NoMemory);
    }
    // Allocate the user ring before publishing the context globally.
    let (ring_size, ring_events) = aio_ring_layout(nr_events)?;
    let curr = current;
    let aspace = curr.as_thread().proc_data.pin_aspace()?;
    let ring_vaddr = {
        let mut guard = aspace.lock();
        allocate_aio_ring(&mut guard, ring_size)?
    };
    let ring = initial_ring(ctx_id, ring_events)?;
    aspace.lock().write(ring_vaddr, typed_as_bytes(&ring))?;

    let context = Arc::new(AioContext::new(
        ctx_id,
        current_process_identity_id(current),
        aspace,
        ring_vaddr,
        ring_size,
        ring_events,
    ));
    AIO_CONTEXTS.write().insert(ctx_id, context.clone());

    // If writing ctxp fails, roll back both the global entry and mapping.
    let ctx_value = ring_vaddr.as_usize();
    if let Err(err) = ctxp.vm_write(current, ctx_value) {
        AIO_CONTEXTS.write().remove(&ctx_id);
        let _ = context.aspace.lock().unmap(ring_vaddr, ring_size);
        return Err(err.into());
    }
    debug!(
        "sys_io_setup: success, ctx_id={:#x}, ring_vaddr={:#x}",
        ctx_id, ctx_value
    );
    Ok(0)
}

// Destroy an AIO context after cancelling queued work and draining workers.
fn destroy_context(context: Arc<AioContext>) {
    context.destroying.store(true, Ordering::Release);

    {
        // Drop queued requests; running requests are allowed to complete.
        let mut inner = context.inner.lock();
        let queued = inner.queue.len();
        inner.queue.clear();
        inner.pending.retain(|_, pending| pending.running);
        inner.inflight = inner.inflight.saturating_sub(queued);
        context.queued_count.store(0, Ordering::Release);
        warn!(
            "sys_io_destroy: cleared queue, inflight={}, pending={}",
            inner.inflight,
            inner.pending.len()
        );
    }
    context.work_wq.notify_all();
    // Destroying state is published before waking waiters.
    unsafe {
        context
            .completion_wakers
            .wake(IoEvents::IN | IoEvents::ERR | IoEvents::HUP)
    };

    // Wait outside the inner lock so workers can finish_request.
    warn!("sys_io_destroy: waiting for inflight to drain");
    wait_for_inflight_drain(&context);
    warn!("sys_io_destroy: all inflight drained");

    let mut aspace = context.aspace.lock();
    if let Err(err) = aspace.unmap(context.ring_vaddr, context.ring_size) {
        warn!("sys_io_destroy: failed to unmap ring buffer: {:?}", err);
    }
    debug!("sys_io_destroy: success");
}

// Destroy all AIO contexts owned by a process during last-thread exit.
pub fn cleanup_aio_contexts_for_process(owner: PidIdentityId) {
    let contexts = {
        let mut table = AIO_CONTEXTS.write();
        let ids: Vec<_> = table
            .iter()
            .filter_map(|(&id, context)| (context.owner == owner).then_some(id))
            .collect();
        ids.into_iter()
            .filter_map(|id| table.remove(&id))
            .collect::<Vec<_>>()
    };

    for context in contexts {
        destroy_context(context);
    }
}

// Destroy an AIO context after cancelling queued work and draining workers.
pub fn sys_io_destroy(
    current: &crate::task::UserTaskRef,
    ctx: AioContextId,
) -> crate::StarryResult<isize> {
    debug!("sys_io_destroy called: ctx={:#x}", ctx);
    let context = lookup_context(current, ctx)?;
    let context = AIO_CONTEXTS
        .write()
        .remove(&context.id)
        .ok_or_else(invalid_context)?;
    destroy_context(context);
    Ok(0)
}

// Submit a batch of iocbs to the target AIO context.
pub fn sys_io_submit(
    current: &crate::task::UserTaskRef,
    ctx: AioContextId,
    nr: isize,
    iocbpp: *const *const Iocb,
) -> crate::StarryResult<isize> {
    debug!("sys_io_submit <= ctx: {ctx:#x}, nr: {nr}, iocbpp: {iocbpp:p}");
    if nr < 0 {
        return Err(StarryError::InvalidInput);
    }
    if nr == 0 {
        lookup_context(current, ctx)?;
        return Ok(0);
    }
    let context = lookup_context(current, ctx)?;
    if context.destroying.load(Ordering::Acquire) {
        return Err(invalid_context());
    }

    let mut submitted = 0isize;
    for i in 0..nr as usize {
        // Linux returns a partial count once at least one request was queued.
        let cb_ptr = match iocbpp.wrapping_add(i).vm_read(current) {
            Ok(ptr) => ptr,
            Err(_) if submitted > 0 => return Ok(submitted),
            Err(err) => return Err(err.into()),
        };
        let cb = match cb_ptr.vm_read_uninit(current) {
            Ok(cb) => unsafe { cb.assume_init() },
            Err(_) if submitted > 0 => return Ok(submitted),
            Err(err) => return Err(err.into()),
        };
        debug!(
            "sys_io_submit: opcode={}, fd={}, offset={}, nbytes={}",
            cb.lio_opcode, cb.fildes, cb.offset, cb.nbytes
        );
        let request = match prepare_request(current, &context, &cb, cb_ptr) {
            Ok(request) => request,
            Err(_) if submitted > 0 => return Ok(submitted),
            Err(err) => return Err(err),
        };
        match enqueue_request(&context, request) {
            Ok(()) => {
                submitted += 1;
                debug!("sys_io_submit: enqueued, submitted={}", submitted);
            }
            Err(_) if submitted > 0 => return Ok(submitted),
            Err(err) => return Err(err),
        }
    }
    debug!("sys_io_submit => submitted={}", submitted);
    Ok(submitted)
}

// Retrieve completed events from an AIO context.
pub fn sys_io_getevents(
    current: &crate::task::UserTaskRef,
    ctx: AioContextId,
    min_nr: isize,
    nr: isize,
    events: *mut IoEvent,
    timeout: *const timespec,
) -> StarryResult<isize> {
    debug!("sys_io_getevents <= ctx: {ctx:#x}, min_nr: {min_nr}, nr: {nr}, events: {events:p}");
    let context = lookup_context(current, ctx)?;
    let result = do_io_getevents(current, context, min_nr, nr, events, timeout)?;
    debug!("sys_io_getevents => result={}", result);
    Ok(result)
}

// Retrieve events while temporarily applying a signal mask.
pub fn sys_io_pgetevents(
    current: &crate::task::UserTaskRef,
    ctx: AioContextId,
    min_nr: isize,
    nr: isize,
    events: *mut IoEvent,
    timeout: *const timespec,
    sigmask: usize,
) -> crate::StarryResult<isize> {
    let context = lookup_context(current, ctx)?;
    if sigmask == 0 {
        return do_io_getevents(current, context, min_nr, nr, events, timeout);
    }

    let sigset = unsafe {
        (sigmask as *const AioSigSet)
            .vm_read_uninit(current)?
            .assume_init()
    };
    check_sigset_size(sigset.sigsetsize)?;
    // A null sigmask means pgetevents behaves like getevents.
    let blocked = if sigset.sigmask.is_null() {
        None
    } else {
        Some(unsafe { sigset.sigmask.vm_read_uninit(current)?.assume_init() })
    };
    with_blocked_signals(blocked, || {
        do_io_getevents(current, context, min_nr, nr, events, timeout)
    })
}

// Cancel a queued request that has not started running.
pub fn sys_io_cancel(
    current: &crate::task::UserTaskRef,
    ctx: AioContextId,
    iocb: *const Iocb,
    result: *mut IoEvent,
) -> StarryResult<isize> {
    debug!("sys_io_cancel <= ctx: {ctx:#x}, iocb: {iocb:p}, result: {result:p}");
    let context = lookup_context(current, ctx)?;
    let cb_ptr = iocb as usize;

    let event = {
        let mut inner = context.inner.lock();
        // Linux AIO can only cancel requests still waiting in the queue here.
        let Some((&request_id, pending)) = inner
            .pending
            .iter()
            .find(|(_, pending)| pending.cb_ptr == cb_ptr)
        else {
            return Err(StarryError::InvalidInput);
        };
        if pending.running {
            return Err(StarryError::InvalidInput);
        }
        let pending = inner
            .pending
            .remove(&request_id)
            .ok_or(StarryError::InvalidInput)?;
        let before = inner.queue.len();
        inner.queue.retain(|request| request.id != request_id);
        if inner.queue.len() != before {
            context.queued_count.fetch_sub(1, Ordering::AcqRel);
        }
        inner.inflight = inner.inflight.saturating_sub(1);
        IoEvent {
            data: pending.data,
            obj: cb_ptr as u64,
            res: -(Errno::ECANCELED.into_raw() as i64),
            res2: 0,
        }
    };

    result.vm_write(current, event)?;
    context.inflight_wq.notify_all();
    context.work_wq.notify_one();
    // Cancellation/accounting state is published before waking waiters.
    unsafe {
        context
            .completion_wakers
            .wake(IoEvents::IN | IoEvents::ERR | IoEvents::HUP)
    };
    Ok(0)
}

#[cfg(all(test, not(axtest)))]
fn aio_iocb_validation_rules_hold_for_test() -> bool {
    // validate_iocb_common: rejects non-zero reserved2 and invalid flags.
    let valid_iocb = Iocb {
        data: 0,
        key: 0,
        rw_flags: 0,
        lio_opcode: IOCB_CMD_PREAD,
        reqprio: 0,
        fildes: 0,
        buf: 0,
        nbytes: 0,
        offset: 0,
        reserved2: 0,
        flags: 0,
        resfd: 0,
    };

    // Valid iocb passes validation.
    validate_iocb_common(&valid_iocb).is_ok()
        // Non-zero reserved2 is rejected.
        && {
            let mut bad = valid_iocb;
            bad.reserved2 = 1;
            validate_iocb_common(&bad).is_err()
        }
        // Invalid flags (bit outside RESFD|IOPRIO) are rejected.
        && {
            let mut bad = valid_iocb;
            bad.flags = 0xFFFF;
            validate_iocb_common(&bad).is_err()
        }
        // Only IOCB_FLAG_RESFD is accepted.
        && {
            let mut ok = valid_iocb;
            ok.flags = IOCB_FLAG_RESFD;
            validate_iocb_common(&ok).is_ok()
        }
        // Only IOCB_FLAG_IOPRIO is accepted.
        && {
            let mut ok = valid_iocb;
            ok.flags = IOCB_FLAG_IOPRIO;
            validate_iocb_common(&ok).is_ok()
        }
        // Both flags together are accepted.
        && {
            let mut ok = valid_iocb;
            ok.flags = IOCB_FLAG_RESFD | IOCB_FLAG_IOPRIO;
            validate_iocb_common(&ok).is_ok()
        }
}

#[cfg(all(test, not(axtest)))]
mod tests {
    #[test]
    fn aio_iocb_validation_rules_hold() {
        assert!(super::aio_iocb_validation_rules_hold_for_test());
    }
}
