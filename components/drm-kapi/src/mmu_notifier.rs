// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! LinuxKPI storage layout for an interval MMU-notifier embedded by a DRM
//! userptr object. This provides no notifier registration or invalidation work.

use core::ffi::c_ulong;

use crate::types::{HlistNode, RbNode};

#[repr(C)]
/// C-layout Linux `mmu_interval_notifier` embedded in a DRM userptr object.
pub struct MmuIntervalNotifier {
    /// Interval-tree link and augmented bounds for this notifier's VA range.
    pub interval_tree: IntervalTreeNode,
    /// Callback table invoked for overlapping invalidations.
    pub ops: *const MmuIntervalNotifierOps,
    /// Pointer to the address-space MM monitored by this notifier.
    pub mm: *mut MmStruct,
    /// List node used when invalidation is deferred.
    pub deferred_item: HlistNode,
    /// Sequence number observed or published during read-side validation.
    pub invalidate_seq: c_ulong,
}

#[repr(C)]
/// Intrusive interval-tree node storing a closed virtual-address interval.
pub struct IntervalTreeNode {
    /// Red-black tree linkage for the interval tree.
    pub rb: RbNode,
    /// First virtual address in the interval, inclusive.
    pub start: usize,
    /// Last virtual address in the interval, inclusive.
    pub last: usize,
    /// Maximum `last` value in the node's augmented subtree.
    pub subtree_last: usize,
}

#[repr(C)]
/// Callback table for interval-based MMU invalidation notifications.
pub struct MmuIntervalNotifierOps {
    /// Handles a complete invalidation range in one call; returns `false` if
    /// invalidation cannot proceed without blocking.
    pub invalidate: Option<
        unsafe extern "C" fn(*mut MmuIntervalNotifier, *const MmuNotifierRange, c_ulong) -> bool,
    >,
    /// Begins invalidation and may return a token through the final out-pointer
    /// for later completion.
    pub invalidate_start: Option<
        unsafe extern "C" fn(
            *mut MmuIntervalNotifier,
            *const MmuNotifierRange,
            c_ulong,
            *mut *mut MmuIntervalNotifierFinish,
        ) -> bool,
    >,
    /// Completes an invalidation begun by `invalidate_start`.
    pub invalidate_finish: Option<unsafe extern "C" fn(*mut MmuIntervalNotifierFinish)>,
}
#[repr(C)]
/// Opaque type for a Linux `struct mmu_notifier_range` passed by the host.
///
/// This compatibility layer only forwards pointers to this type and never
/// dereferences or interprets it.
pub struct MmuNotifierRange {
    _opaque: [u8; 0],
}
#[repr(C)]
/// Opaque completion token created by `invalidate_start`.
///
/// The token is passed back to `invalidate_finish` without being inspected.
pub struct MmuIntervalNotifierFinish {
    _opaque: [u8; 0],
}
pub use crate::{
    mm_native::{MmStruct, VmaIterator, current_mm, mmap_read_lock, mmap_read_unlock, vma_find},
    shmem::trylock_page,
};

const _: [(); 24] = [(); core::mem::size_of::<MmuIntervalNotifierOps>()];
const _: [(); 88] = [(); core::mem::size_of::<MmuIntervalNotifier>()];
const _: [(); 80] = [(); core::mem::offset_of!(MmuIntervalNotifier, invalidate_seq)];

const _: [(); 48] = [(); core::mem::size_of::<IntervalTreeNode>()];
const _: [(); 88] = [(); core::mem::size_of::<MmuIntervalNotifier>()];
const _: [(); 8] = [(); core::mem::align_of::<MmuIntervalNotifier>()];
const _: [(); 48] = [(); core::mem::offset_of!(MmuIntervalNotifier, ops)];
const _: [(); 56] = [(); core::mem::offset_of!(MmuIntervalNotifier, mm)];
const _: [(); 64] = [(); core::mem::offset_of!(MmuIntervalNotifier, deferred_item)];
const _: [(); 80] = [(); core::mem::offset_of!(MmuIntervalNotifier, invalidate_seq)];
