// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Linux kernel structure layouts shared by the generic kernel-API shims and by
// the DRM translations that embed them. Each record keeps the C layout of
// the Linux v7.2.3 x86_64 configuration; the layout assertions travel with the
// records. These are pure kernel records with no GPU-driver dependency.

use core::{
    ffi::{c_char, c_uint, c_ulong, c_void},
    mem::ManuallyDrop,
    sync::atomic::{AtomicI32, AtomicI64},
};

// `struct mutex` (include/linux/mutex_types.h): opaque 24-byte x86_64 record.
#[repr(C, align(8))]
#[derive(Clone, Copy)]
/// Opaque 24-byte C-layout storage for a sleepable Linux `struct mutex`.
///
/// The runtime operations in [`crate::mutex`] interpret the owner word and
/// mutex state; Rust code must not treat this record as a plain data value.
pub struct Mutex {
    _opaque: [u8; 24],
}

#[repr(C)]
#[derive(Clone, Copy)]
/// Intrusive Linux circular doubly linked list node or list head.
pub struct ListHead {
    /// Next node in the circular list, or the head itself when empty.
    pub next: *mut ListHead,
    /// Previous node in the circular list, or the head itself when empty.
    pub prev: *mut ListHead,
}

#[repr(C)]
#[derive(Clone, Copy)]
/// Node in a Linux lock-free singly linked `llist`.
pub struct LlistNode {
    /// Next node toward the tail, or null at the end of the list.
    pub next: *mut LlistNode,
}

#[repr(C)]
#[derive(Clone, Copy)]
/// Head of a Linux lock-free `llist`.
pub struct LlistHead {
    /// First node in the list, or null when empty.
    pub first: *mut LlistNode,
}

#[repr(C)]
#[derive(Clone, Copy)]
/// Node in a Linux `hlist` with constant-time deletion.
pub struct HlistNode {
    /// Next node in the bucket chain, or null at the end.
    pub next: *mut HlistNode,
    /// Pointer to the `next` slot that references this node.
    pub pprev: *mut *mut HlistNode,
}

#[repr(C)]
#[derive(Clone, Copy)]
/// Head of a Linux `hlist` bucket.
pub struct HlistHead {
    /// First node in the bucket, or null when empty.
    pub first: *mut HlistNode,
}

#[repr(C)]
#[derive(Clone, Copy)]
/// Intrusive node in a Linux red-black tree.
pub struct RbNode {
    /// Parent pointer with the node color encoded in the low bit.
    pub parent_color: usize,
    /// Right subtree root, or null when absent.
    pub right: *mut RbNode,
    /// Left subtree root, or null when absent.
    pub left: *mut RbNode,
}

#[repr(C)]
#[derive(Clone, Copy)]
/// Root pointer of an intrusive Linux red-black tree.
pub struct RbRoot {
    /// Top node of the tree, or null when the tree is empty.
    pub node: *mut RbNode,
}

#[repr(C)]
#[derive(Clone, Copy)]
/// Red-black root with a cached pointer to its leftmost node.
pub struct RbRootCached {
    /// Underlying red-black tree root.
    pub root: RbRoot,
    /// Smallest-key node in the tree, or null when empty.
    pub leftmost: *mut RbNode,
}

#[repr(C)]
#[derive(Clone, Copy)]
/// C-layout Linux `struct timer_list` record.
pub struct TimerList {
    /// Intrusive timer-wheel linkage.
    pub entry: HlistNode,
    /// Absolute expiration time in jiffies.
    pub expires: c_ulong,
    /// Callback invoked asynchronously when the timer expires.
    pub function: Option<unsafe extern "C" fn(*mut TimerList)>,
    /// Linux timer state and placement flags.
    pub flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
/// C-layout Linux `struct work_struct` deferred-work record.
pub struct WorkStruct {
    /// Work state bits containing the pending flag and target queue pointer.
    pub data: c_ulong,
    /// Intrusive linkage into a workqueue pending list.
    pub entry: ListHead,
    /// Callback invoked by a worker with this work item.
    pub function: Option<unsafe extern "C" fn(*mut WorkStruct)>,
}

#[repr(C)]
#[derive(Clone, Copy)]
/// Linux `struct delayed_work`: a work item paired with a delay timer.
pub struct DelayedWork {
    /// Work item queued after the embedded timer fires.
    pub work: WorkStruct,
    /// Timer controlling when [`work`](Self::work) becomes runnable.
    pub timer: TimerList,
    /// Target workqueue pointer, stored atomically and null until scheduled.
    pub workqueue: *mut c_void,
    /// Target CPU index for the delay timer, or `-1` for unbound placement.
    pub cpu: i32,
}

#[repr(C)]
/// C-layout Linux `atomic_t` 32-bit atomic integer.
pub struct AtomicT {
    /// Atomic signed 32-bit counter value.
    pub counter: AtomicI32,
}

/// `struct atomic64_t` (include/linux/atomic/atomic-long.h): one s64 counter.
#[repr(C, align(8))]
pub struct AtomicT64 {
    /// Atomic signed 64-bit counter value.
    pub counter: AtomicI64,
}
const _: [(); 8] = [(); core::mem::size_of::<AtomicT64>()];

#[repr(C)]
#[derive(Clone, Copy)]
/// Sequence counter used by Linux seqlocks to detect writer updates.
pub struct Seqcount {
    /// Sequence value; odd while a writer is active and even when stable.
    pub sequence: u32,
}

// CONFIG_LOCKDEP and CONFIG_PREEMPT_RT are disabled in the source kernel
// configuration used for this translation, so seqcount_mutex_t is seqcount_t.
/// Linux `seqcount_mutex_t`, reduced to [`Seqcount`] in this configuration.
pub type SeqcountMutex = Seqcount;

/// `rwlock_t` storage for the non-RT, non-debug x86_64 configuration
/// (asserted against the reference DWARF size of 8 bytes, align 4).
#[repr(C, align(4))]
#[derive(Clone, Copy)]
pub struct Rwlock {
    _opaque: [u8; 8],
}
const _: [(); 8] = [(); core::mem::size_of::<Rwlock>()];

/// `seqlock_t` (include/linux/seqlock_types.h): a seqcount plus a spinlock.
#[repr(C, align(4))]
#[derive(Clone, Copy)]
pub struct Seqlock {
    /// Sequence counter checked by readers before and after data access.
    pub seqcount: Seqcount,
    /// Spinlock serializing writers that update the sequence and payload.
    pub lock: Spinlock,
}
const _: [(); 8] = [(); core::mem::size_of::<Seqlock>()];

#[repr(C, align(4))]
#[derive(Clone, Copy)]
/// Four-byte C-layout Linux `spinlock_t` accessed through raw atomic helpers.
///
/// An all-zero value is unlocked.
pub struct Spinlock {
    _opaque: [u8; 4],
}

impl Spinlock {
    /// Creates an unlocked spinlock with the all-zero encoding.
    pub const fn new() -> Self {
        Self { _opaque: [0; 4] }
    }
}

impl Default for Spinlock {
    fn default() -> Self {
        Self::new()
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
/// Atomic notifier chain head protected by a spinlock.
pub struct AtomicNotifierHead {
    /// Spinlock serializing chain registration and dispatch.
    pub lock: Spinlock,
    /// Opaque pointer to the first notifier block, or null when empty.
    pub head: *mut c_void,
}

#[repr(C)]
/// Linux `refcount_t` wrapper around an atomic signed integer.
pub struct RefcountT {
    /// Reference counter; positive while live and zero after release.
    pub refs: AtomicT,
}

#[repr(C)]
/// Linux `struct kref` reference-count wrapper.
pub struct Kref {
    /// Underlying reference count controlling object lifetime.
    pub refcount: RefcountT,
}

#[repr(C, align(8))]
/// Header used by `call_rcu` to defer reclamation after a grace period.
pub struct RcuHead {
    /// Next callback in an RCU batch, or null at the end.
    pub next: *mut RcuHead,
    /// Callback invoked after the grace period, or `None` when unused.
    pub func: Option<unsafe extern "C" fn(*mut RcuHead)>,
}

#[repr(C)]
/// Storage union selecting an external or inline fence spinlock.
pub union DmaFenceLock {
    /// Pointer to an externally owned lock when the inline-lock bit is clear.
    pub extern_lock: *mut Spinlock,
    /// Embedded lock used when the fence's inline-lock flag is set.
    pub inline_lock: Spinlock,
}

#[repr(C)]
/// Union overlaying pending callbacks, signal timestamp, and RCU state.
///
/// The active member is selected by the fence flags and lifecycle: `cb_list`
/// while pending, `timestamp` after signaling, and `rcu` during deferred
/// reclamation.
pub union DmaFenceTimestamp {
    /// Intrusive list of callbacks waiting for the fence to signal.
    pub cb_list: ManuallyDrop<ListHead>,
    /// Signal timestamp in nanoseconds once the timestamp flag is published.
    pub timestamp: i64,
    /// RCU callback header used to reclaim the fence after a grace period.
    pub rcu: ManuallyDrop<RcuHead>,
}

#[repr(C)]
/// Source-layout Linux `struct dma_fence` synchronization record.
pub struct DmaFence {
    /// Active spinlock, either embedded or supplied externally.
    pub lock: DmaFenceLock,
    /// Opaque pointer to the fence's `DmaFenceOps` table.
    pub ops: *const c_void,
    /// Lifecycle-dependent callback list, timestamp, or RCU header storage.
    pub timestamp_union: DmaFenceTimestamp,
    /// Timeline context identifier assigned to the fence.
    pub context: u64,
    /// Sequence number within the fence's timeline context.
    pub seqno: u64,
    /// Atomic state bits including signaled, timestamp, and signaling flags.
    pub flags: c_ulong,
    /// Reference count controlling fence lifetime.
    pub refcount: Kref,
    /// Signaling error, or zero when pending or completed successfully.
    pub error: i32,
}

impl core::ops::Deref for DmaFence {
    type Target = DmaFenceTimestamp;

    fn deref(&self) -> &Self::Target {
        &self.timestamp_union
    }
}

#[repr(C)]
/// Callback node registered on a [`DmaFence`] signal transition.
pub struct DmaFenceCb {
    /// Intrusive linkage into the fence's callback list.
    pub node: ListHead,
    /// Function invoked with the signaling fence and this callback record.
    pub func: Option<unsafe extern "C" fn(*mut DmaFence, *mut DmaFenceCb)>,
}

#[repr(C)]
/// Chain-link fence that wraps a newly submitted fence after a predecessor.
pub struct DmaFenceChain {
    /// Embedded fence header representing this chain link.
    pub base: DmaFence,
    /// Previous fence in the chain, or null for the first link.
    pub prev: *mut DmaFence,
    /// Sequence number of [`prev`](Self::prev) captured at insertion time.
    pub prev_seqno: u64,
    /// Owned fence added by this link, or null when absent.
    pub fence: *mut DmaFence,
    // Linux overlays the chain callback and irq_work at this exact offset.
    /// Deferred callback and IRQ-work storage used to propagate signaling.
    pub work: IrqWork,
}
const _: [(); 120] = [(); core::mem::size_of::<DmaFenceChain>()];
const _: [(); 88] = [(); core::mem::offset_of!(DmaFenceChain, work)];

/// C-layout Linux `struct dma_fence_ops` callback table.
#[repr(C)]
pub struct DmaFenceOps {
    /// Returns the NUL-terminated driver name for the fence.
    pub get_driver_name: Option<unsafe extern "C" fn(*mut DmaFence) -> *const c_char>,
    /// Returns the NUL-terminated timeline name for the fence.
    pub get_timeline_name: Option<unsafe extern "C" fn(*mut DmaFence) -> *const c_char>,
    /// Arms signaling; returns false when the fence is already complete.
    pub enable_signaling: Option<unsafe extern "C" fn(*mut DmaFence) -> bool>,
    /// Returns whether the driver considers the fence completed.
    pub signaled: Option<unsafe extern "C" fn(*mut DmaFence) -> bool>,
    /// Waits for completion; the boolean selects interruptible mode and the
    /// `i64` timeout is in jiffies. Returns remaining ticks, zero on timeout,
    /// or a negative code when interrupted.
    pub wait: Option<unsafe extern "C" fn(*mut DmaFence, bool, i64) -> i64>,
    /// Releases driver-private resources when the final reference is dropped.
    pub release: Option<unsafe extern "C" fn(*mut DmaFence)>,
    /// Receives an absolute monotonic deadline hint in nanoseconds.
    pub set_deadline: Option<unsafe extern "C" fn(*mut DmaFence, i64)>,
}

// Linux v7.2.3 include/linux/dma-resv.h `struct dma_resv`: the embedded WW mutex
// and the native reservation-sidecar pointer.
#[repr(C, align(8))]
/// Linux `struct dma_resv` reservation object.
pub struct DmaResv {
    /// Embedded wound/wait mutex protecting reservation metadata.
    pub lock: crate::ww_mutex::WwMutex,
    /// Opaque pointer to the native reservation sidecar.
    pub fences: *mut c_void,
}

const _: () = assert!(core::mem::size_of::<DmaResv>() == 40);
const _: () = assert!(core::mem::align_of::<DmaResv>() == 8);
const _: () = assert!(core::mem::offset_of!(DmaResv, lock) == 0);
const _: () = assert!(core::mem::size_of::<crate::ww_mutex::WwMutex>() == 32);
const _: () = assert!(core::mem::offset_of!(DmaResv, fences) == 32);

#[repr(C)]
/// Linux `wait_queue_head_t`: a spinlock and circular entry list.
pub struct WaitQueueHead {
    /// Spinlock protecting the linked wait entries.
    pub lock: Spinlock,
    /// Circular list sentinel anchoring [`WaitQueueEntry::entry`] links.
    pub head: ListHead,
}

pub use crate::xarray::XArray;
const _: [(); 16] = [(); core::mem::size_of::<XArray>()];

// Linux v7.2.3 framework records embedded by value in DRM driver
// objects. Their storage is kernel-owned; only their ABI size/alignment
// is needed by this source file.
#[repr(C, align(8))]
/// Source-layout Linux `struct drm_mm_node` allocation or hole record.
pub struct DrmMmNode {
    /// Opaque driver color passed to the allocator's color-adjust callback.
    pub color: c_ulong,
    /// Start address of the node in allocator units.
    pub start: u64,
    /// Allocated size, or a two's-complement negative size for hole nodes.
    pub size: u64,
    /// Owning allocator, or null when the node is not attached.
    pub mm: *mut DrmMm,
    /// Intrusive ordered list of allocated nodes and holes by address.
    pub node_list: ListHead,
    /// Intrusive list of hole nodes used for eviction-order scans.
    pub hole_stack: ListHead,
    /// Interval-tree link keyed by node address range.
    pub rb: RbNode,
    /// Red-black tree link in the size-ordered hole tree.
    pub rb_hole_size: RbNode,
    /// Augmented red-black tree link in the address-ordered hole tree.
    pub rb_hole_addr: RbNode,
    /// Maximum interval end address in the node's augmented subtree.
    pub subtree_last: u64,
    /// Size of this hole node, or zero for an allocated node.
    pub hole_size: u64,
    /// Maximum hole size in the address-tree node's augmented subtree.
    pub subtree_max_hole: u64,
    /// Node state bits, including allocated and scan-visited flags.
    pub flags: c_ulong,
}
const _: [(); 168] = [(); core::mem::size_of::<DrmMmNode>()];
const _: [(); 160] = [(); core::mem::offset_of!(DrmMmNode, flags)];

#[repr(C, align(8))]
/// C-layout Linux `struct irq_work` deferred callback record.
pub struct IrqWork {
    /// Intrusive queue linkage and atomic state flags.
    pub node: IrqWorkNode,
    /// Callback invoked in task context, or `None` before initialization.
    pub func: Option<unsafe extern "C" fn(*mut IrqWork)>,
    /// Opaque waiter synchronization pointer; null when unused.
    pub irqwait: *mut c_void,
}

#[repr(C)]
/// Queue node and atomic state for one [`IrqWork`].
pub struct IrqWorkNode {
    /// Next queued node, or null at the end of the queue.
    pub next: *mut IrqWorkNode,
    /// Atomic word holding `IRQ_WORK_*` state flags.
    pub flags: AtomicT,
    /// Source CPU identifier recorded when the work was queued.
    pub src: u16,
    /// Destination CPU identifier selected for callback execution.
    pub dst: u16,
}

#[repr(C, align(8))]
/// Opaque 80-byte storage matching Linux `struct hrtimer` on this ABI.
pub struct Hrtimer {
    _opaque: [u8; 80],
}

#[repr(C, align(8))]
/// Entry in a Linux wait queue together with its wake callback.
pub struct WaitQueueEntry {
    /// Bitmask of `WQ_FLAG_*` state and wake flags.
    pub flags: u32,
    /// Opaque private token passed to the wake callback, often the task ID.
    pub private: *mut c_void,
    /// Optional callback that wakes the waiting owner.
    pub func: Option<unsafe extern "C" fn(*mut WaitQueueEntry, u32, i32, *mut c_void) -> i32>,
    /// Intrusive circular-list linkage within the owning wait queue.
    pub entry: ListHead,
}

#[repr(C)]
#[derive(Clone, Copy)]
/// Zero-sized lockdep pin token, carrying no state when lockdep is disabled.
pub struct PinCookie;

#[repr(C)]
/// Linux scatter-gather table header.
pub struct SgTable {
    /// Pointer to the first scatterlist entry.
    pub sgl: *mut Scatterlist,
    /// Number of entries currently present in the table.
    pub nents: u32,
    /// Original allocated entry count retained for table teardown.
    pub orig_nents: u32,
}
const _: [(); 16] = [(); core::mem::size_of::<SgTable>()];
const _: [(); 0] = [(); core::mem::offset_of!(SgTable, sgl)];
const _: [(); 8] = [(); core::mem::offset_of!(SgTable, nents)];

#[repr(C)]
/// C-layout Linux `struct radix_tree_root` header.
pub struct RadixTreeRoot {
    /// Logical radix-tree height; preserved for layout compatibility.
    pub height: u32,
    /// GFP mask Linux uses when growing nodes; preserved for layout.
    pub gfp_mask: u32,
    /// Opaque pointer to the map-backed storage, or null when empty.
    pub rnode: *mut c_void,
}
const _: [(); 16] = [(); core::mem::size_of::<RadixTreeRoot>()];

/// Source `struct drm_mm` from `include/drm/drm_mm.h`.
#[repr(C)]
pub struct DrmMm {
    /// Optional callback adjusting a hole's usable bounds for a node color.
    pub color_adjust: Option<unsafe extern "C" fn(*const DrmMmNode, c_ulong, *mut u64, *mut u64)>,
    /// List head anchoring all holes in eviction order.
    pub hole_stack: ListHead,
    /// Embedded sentinel node anchoring the ordered address list.
    pub head_node: DrmMmNode,
    /// Cached interval tree of allocated address ranges.
    pub interval_tree: RbRootCached,
    /// Cached red-black tree of holes ordered by size.
    pub holes_size: RbRootCached,
    /// Augmented red-black tree of holes ordered by address.
    pub holes_addr: RbRoot,
    /// Number of eviction scans currently active against this manager.
    pub scan_active: c_ulong,
}

#[repr(C)]
/// Linux `struct scatterlist` entry for one DMA segment.
pub struct Scatterlist {
    /// Encoded page pointer with `SG_CHAIN` and `SG_END` markers in low bits.
    pub page_link: usize,
    /// Byte offset within the first page of this segment.
    pub offset: u32,
    /// Segment length in bytes.
    pub length: u32,
    /// DMA bus address mapped for this segment.
    pub dma_address: u64,
    /// Total mapped length in bytes for this DMA segment.
    pub dma_length: u32,
    /// Architecture DMA attribute flags or alignment padding.
    pub _dma_flags_or_padding: u32,
}
const _: [(); 32] = [(); size_of::<Scatterlist>()];
const _: [(); 16] = [(); core::mem::offset_of!(Scatterlist, dma_address)];
const _: [(); 24] = [(); core::mem::offset_of!(Scatterlist, dma_length)];

#[repr(C)]
/// Union holding either a legacy or structured tasklet callback.
///
/// [`TaskletStruct::use_callback`] selects the active member.
pub union TaskletCallbacks {
    /// Legacy callback receiving the tasklet's opaque `data` word.
    pub func: Option<unsafe extern "C" fn(c_ulong)>,
    /// Structured callback receiving the owning tasklet pointer.
    pub callback: Option<unsafe extern "C" fn(*mut TaskletStruct)>,
}

/// `struct tasklet_struct` from linux/interrupt.h, embedded by the scheduler
/// engine header.
#[repr(C)]
pub struct TaskletStruct {
    /// Next tasklet in the pending queue, or null at the end.
    pub next: *mut TaskletStruct,
    /// Tasklet scheduling and running state bits.
    pub state: c_ulong,
    /// Atomic disable count; execution is suppressed while nonzero.
    pub count: AtomicT,
    /// Selects [`TaskletCallbacks::callback`] when true, otherwise `func`.
    pub use_callback: bool,
    /// Legacy or structured callback selected by `use_callback`.
    pub callbacks: TaskletCallbacks,
    /// Opaque word passed to the legacy callback.
    pub data: c_ulong,
}

#[repr(C)]
/// Opaque zero-sized placeholder for a Linux `struct page`.
///
/// Page storage is represented by registered kernel addresses and is never
/// dereferenced as this type.
pub struct Page {
    _opaque: [u8; 0],
}

// Linux forward declarations used only behind pointers in this header.
#[repr(C, align(8))]
/// Partial C-layout Linux `struct file` used by interfaces needing key offsets.
pub struct File {
    /// Opaque prefix bytes preceding `f_mapping` in the Linux layout.
    pub _before_f_mapping: [u8; 16],
    /// Opaque pointer to the file's address-space mapping.
    pub f_mapping: *mut c_void,
    /// Opaque private data pointer owned by the file implementation.
    pub private_data: *mut c_void,
    /// Opaque pointer to the file's inode.
    pub f_inode: *mut c_void,
    /// Open-file flags such as `O_CLOEXEC` and `O_NONBLOCK`.
    pub f_flags: c_uint,
    /// Opaque trailing bytes preserving the full 176-byte source layout.
    pub _tail: [u8; 132],
}
const _: [(); 176] = [(); core::mem::size_of::<File>()];
const _: [(); 16] = [(); core::mem::offset_of!(File, f_mapping)];
const _: [(); 24] = [(); core::mem::offset_of!(File, private_data)];
const _: [(); 40] = [(); core::mem::offset_of!(File, f_flags)];

/// `struct ww_acquire_ctx` storage for the selected x86_64 config:
/// RT/debug WW/lockdep disabled.
#[repr(C, align(8))]
pub struct WwAcquireCtx {
    /// Task pointer that owns this acquisition context.
    pub task: *mut c_void,
    /// Monotonic ticket stamp used to order wound/wait transactions.
    pub stamp: u64,
    /// Number of locks currently held through this context.
    pub acquired: u32,
    /// Nonzero when this context has been wounded and must back off.
    pub wounded: u16,
    /// Nonzero for wait/die semantics; zero for wound/wait semantics.
    pub is_wait_die: u16,
}
