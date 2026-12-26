//! Immutable VMA descriptions and persistent snapshots.

use alloc::{sync::Arc, vec::Vec};
use core::{
    fmt,
    sync::atomic::{AtomicU64, Ordering},
};

use ax_memory_addr::{MemoryAddr, PAGE_SIZE_4K, VirtAddr, VirtAddrRange};
use ax_runtime::hal::paging::MappingFlags;
#[cfg(feature = "verus")]
use vstd::prelude::*;

use super::backend::{
    CachedFilePrefetchLease, MappingFileInfo, MappingOperation, SharedFileMappingLease,
    SharedMemoryObject,
};
use crate::{StarryError, StarryResult};

#[cfg(feature = "verus")]
mod verification;

#[cfg(feature = "verus")]
verus! {
pub closed spec fn map_tree_ok<R, O>(map: &VmaMap<R, O>) -> bool {
    verification::tree_ok(&map.root)
}

pub closed spec fn map_find_free_area_post<R, O>(
    map: &VmaMap<R, O>,
    hint: VirtAddr,
    size: usize,
    limit: VirtAddrRange,
    align: usize,
    ret: Option<VirtAddr>,
) -> bool {
    verification::find_free_area_post(map, hint, size, limit, align, ret)
}
}

/// Stable name for the permissions carried by a VMA.  The architecture
/// mapping implementation still supplies the bit layout, while callers no
/// longer need to depend on the page-table module's concrete type.
pub type MappingRights = MappingFlags;

/// Linux `si_code` values for SIGBUS faults produced by a memory mapping.
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusCode {
    Adraln = 1,
    AdrErr = 2,
    ObjErr = 3,
}

/// Result of resolving one user page fault.  Keeping this separate from the
/// boolean page-table handler preserves the distinction between an unmapped
/// address, a permissions fault, and a file mapping that extends past EOF.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultResult {
    Handled,
    Unmapped,
    PermissionDenied,
    /// Resolution was blocked by an in-flight eviction or shootdown.  The
    /// instruction may be retried after the owner releases its lease.
    Retry,
    /// Allocation failed after the backend's reclaim or base-page fallback.
    /// Kernel user copies must terminate instead of waiting on a transaction
    /// owner that does not exist.
    NoMemory,
    Sigbus(BusCode),
}

#[cfg_attr(feature = "verus", verus_verify)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VmaId(u64);

impl VmaId {
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

#[cfg_attr(feature = "verus", verus_verify)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MappingId(u64);

impl MappingId {
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

#[cfg_attr(feature = "verus", verus_verify)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct PageOrder(u8);

impl PageOrder {
    pub const BASE: Self = Self(0);

    pub const fn new(order: u8) -> Self {
        Self(order)
    }

    pub const fn get(self) -> u8 {
        self.0
    }
}

#[cfg_attr(feature = "verus", verus_verify)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct PageOffset(usize);

impl PageOffset {
    pub const ZERO: Self = Self(0);

    pub const fn new(value: usize) -> Self {
        Self(value)
    }

    pub const fn get(self) -> usize {
        self.0
    }
}

#[cfg_attr(feature = "verus", verus_verify)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PageSizePolicy {
    #[default]
    Base,
    /// A normal anonymous mapping that may materialize a PMD-sized leaf after
    /// `MADV_HUGEPAGE`. Allocation failure may fall back to the faulting base
    /// page, matching Linux's `VM_FAULT_FALLBACK` contract.
    Transparent { order: PageOrder },
    /// An explicit `MAP_HUGETLB` mapping. Failure is reported to userspace;
    /// silently changing its page size would violate the requested ABI.
    ExplicitHuge { order: PageOrder },
}

impl PageSizePolicy {
    pub const TRANSPARENT_2M: Self = Self::Transparent {
        order: PageOrder::new(9),
    };

    /// Derive an explicit materialization policy from a validated backend page
    /// size. Unsupported or non-power-of-two sizes conservatively use base
    /// pages; the syscall/backend boundary remains responsible for rejecting
    /// an invalid mapping request.
    pub const fn for_size(size: usize) -> Self {
        if size <= ax_memory_addr::PAGE_SIZE_4K || !size.is_power_of_two() {
            Self::Base
        } else {
            Self::ExplicitHuge {
                order: PageOrder::new((size.trailing_zeros() - 12) as u8),
            }
        }
    }

    /// Selects the preferred leaf for one fault after applying Linux's VMA and
    /// process-wide THP controls. Starry runs anonymous THP in `madvise` mode:
    /// default and `MADV_NOHUGEPAGE` use base pages, while `MADV_HUGEPAGE` may
    /// use the group's PMD order unless the MM is completely disabled.
    pub fn fault_leaf_size(
        self,
        advice: HugePageAdvice,
        mode: TransparentHugePageMode,
    ) -> Option<usize> {
        let order = match self {
            Self::Base => return Some(ax_memory_addr::PAGE_SIZE_4K),
            Self::Transparent { .. }
                if advice != HugePageAdvice::Prefer
                    || mode == TransparentHugePageMode::Disabled =>
            {
                return Some(ax_memory_addr::PAGE_SIZE_4K);
            }
            Self::Transparent { order } | Self::ExplicitHuge { order } => order,
        };
        ax_memory_addr::PAGE_SIZE_4K.checked_shl(u32::from(order.get()))
    }

    pub const fn permits_fault_fallback(self) -> bool {
        matches!(self, Self::Transparent { .. })
    }
}

/// Per-VMA transparent-huge-page advice.
///
/// This mirrors Linux's mutually exclusive `VM_HUGEPAGE` and
/// `VM_NOHUGEPAGE` flags.  It is intentionally separate from the mapping
/// group's materialized page-size policy: two fragments of one logical
/// mapping may receive different `madvise()` settings.
#[cfg_attr(feature = "verus", verus_verify)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HugePageAdvice {
    #[default]
    Default,
    Prefer,
    Avoid,
}

/// Process-wide transparent-huge-page policy stored with the MM identity.
///
/// The discriminants are the values returned by Linux
/// `prctl(PR_GET_THP_DISABLE)`: enabled (0), fully disabled (1), or disabled
/// except for explicitly advised VMAs (3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum TransparentHugePageMode {
    #[default]
    Enabled       = 0,
    Disabled      = 1,
    ExceptAdvised = 3,
}

impl TransparentHugePageMode {
    pub const fn prctl_value(self) -> u32 {
        self as u32
    }

    pub(crate) const fn from_storage(value: u8) -> Self {
        match value {
            0 => Self::Enabled,
            3 => Self::ExceptAdvised,
            // An unknown/corrupt value must not make a huge allocation more
            // permissive than the stored state intended.
            _ => Self::Disabled,
        }
    }
}

#[cfg_attr(feature = "verus", verus_verify)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct AnonymousSource;

#[cfg_attr(feature = "verus", verus_verify)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileSource {
    pub file_id: u64,
    pub epoch: u64,
    pub shared: bool,
}

#[cfg_attr(feature = "verus", verus_verify)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ExternalSource;

#[cfg_attr(feature = "verus", verus_verify)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct LinearSource;

/// Origin of a mapping.  The payload types keep source-specific metadata out
/// of the VMA interval tree while still making a source transition explicit.
#[cfg_attr(feature = "verus", verus_verify)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MappingSource {
    Anonymous(AnonymousSource),
    File(FileSource),
    External(ExternalSource),
    Linear(LinearSource),
}

impl MappingSource {
    /// Stable source key used to preserve a mapping group across VMA splits.
    /// The key is metadata-only; it never encodes a pointer or an allocator
    /// address, so it remains valid when a page-cache object is relocated.
    pub const fn key(self) -> u64 {
        match self {
            Self::Anonymous(_) => 1,
            Self::File(source) => {
                source.file_id
                    ^ source.epoch.rotate_left(17)
                    ^ (source.shared as u64).rotate_left(41)
            }
            Self::External(_) => 2,
            Self::Linear(_) => 3,
        }
    }
}

/// Mapping-source metadata needed to publish a VMA without borrowing the mutable
/// backend across a lock or I/O boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VmaDescriptor {
    pub mapping: MappingId,
    pub source: MappingSource,
    pub page_policy: PageSizePolicy,
    pub source_offset: PageOffset,
}

#[cfg_attr(feature = "verus", verus_verify)]
#[derive(Debug, Clone)]
pub struct MappingGroup {
    pub id: MappingId,
    pub source: Arc<MappingSource>,
    pub page_policy: PageSizePolicy,
}

impl MappingGroup {
    pub fn new(id: MappingId, source: MappingSource, page_policy: PageSizePolicy) -> Arc<Self> {
        Arc::new(Self {
            id,
            source: Arc::new(source),
            page_policy,
        })
    }
}

/// Stable metadata copied out of the mutable legacy backend.  A snapshot may
/// safely cross a lock boundary or a sleeping page-cache operation.
#[cfg_attr(feature = "verus", verus_verify)]
#[derive(Clone)]
pub struct VmaSnapshot<R = MappingFlags> {
    pub id: VmaId,
    pub range: VirtAddrRange,
    pub rights: R,
    pub reported_rights: R,
    pub max_rights: R,
    pub group: Arc<MappingGroup>,
    pub source_offset: PageOffset,
    pub huge_page_advice: HugePageAdvice,
    pub lock_mode: VmaLockMode,
    pub(crate) advice_policy: VmaAdvicePolicy,
}

/// Linux `VM_LOCKED`/`VM_LOCKONFAULT` policy carried by one immutable VMA.
///
/// This is metadata rather than a promise that every page is resident:
/// `Locked` requests eager population while `LockOnFault` pins pages only as
/// they fault in. Both modes reject `MS_INVALIDATE` until userspace applies
/// `munlock` to the corresponding range.
#[cfg_attr(feature = "verus", verus_verify)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum VmaLockMode {
    #[default]
    Unlocked,
    Locked,
    LockOnFault,
}

impl VmaLockMode {
    pub const fn is_locked(self) -> bool {
        !matches!(self, Self::Unlocked)
    }
}

/// Linux VMA-local access and inheritance policy changed by `madvise`.
///
/// The policy belongs to the immutable VMA root so split, merge, fork and
/// mremap all observe one published fact. Access-pattern advice is retained
/// even before a readahead consumer exists; it must not be represented as a
/// successful no-op that disappears at the next VMA mutation.
#[cfg_attr(feature = "verus", verus_verify)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct VmaAdvicePolicy {
    access_pattern: VmaAccessPattern,
    dont_fork: bool,
    wipe_on_fork: bool,
    dont_dump: bool,
}

impl VmaAdvicePolicy {
    pub const DEFAULT: Self = Self {
        access_pattern: VmaAccessPattern::Normal,
        dont_fork: false,
        wipe_on_fork: false,
        dont_dump: false,
    };

    pub const fn dont_fork(self) -> bool {
        self.dont_fork
    }

    pub const fn wipe_on_fork(self) -> bool {
        self.wipe_on_fork
    }

    pub const fn apply(self, update: VmaAdviceUpdate) -> Self {
        match update {
            VmaAdviceUpdate::AccessPattern(access_pattern) => Self {
                access_pattern,
                ..self
            },
            VmaAdviceUpdate::DontFork(dont_fork) => Self { dont_fork, ..self },
            VmaAdviceUpdate::WipeOnFork(wipe_on_fork) => Self {
                wipe_on_fork,
                ..self
            },
            VmaAdviceUpdate::DontDump(dont_dump) => Self { dont_dump, ..self },
        }
    }
}

#[cfg_attr(feature = "verus", verus_verify)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum VmaAccessPattern {
    #[default]
    Normal,
    Random,
    Sequential,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VmaAdviceUpdate {
    AccessPattern(VmaAccessPattern),
    DontFork(bool),
    WipeOnFork(bool),
    DontDump(bool),
}

/// Public name used by callers that do not need to know that snapshots are
/// copied out of the publication root.
pub type Vma = VmaSnapshot;

#[derive(Debug, Clone)]
pub(crate) struct VmaInspectionRecord {
    pub range: VirtAddrRange,
    pub rights: MappingRights,
    pub reported_rights: MappingRights,
    pub file: MappingFileInfo,
    lock_mode: VmaLockMode,
}

impl VmaInspectionRecord {
    pub fn start(&self) -> VirtAddr {
        self.range.start
    }

    pub fn end(&self) -> VirtAddr {
        self.range.end
    }

    pub fn size(&self) -> usize {
        self.range.size()
    }

    pub fn flags(&self) -> MappingRights {
        self.rights
    }

    pub fn reported_flags(&self) -> MappingRights {
        self.reported_rights
    }

    pub fn file_info(&self) -> &MappingFileInfo {
        &self.file
    }

    pub fn is_locked(&self) -> bool {
        self.lock_mode.is_locked()
    }
}

#[derive(Clone, Copy)]
enum AdviceMappingKind {
    SharedFile,
    ReclaimUnsupported,
    Invalid,
}

/// Owned capability snapshot for one `madvise`/`msync` fragment. It can cross
/// the VMA lock for filesystem work without retaining a general mapping
/// executor or a tree node.
#[derive(Clone)]
pub(crate) struct VmaAdviceFragment {
    pub gap_before: bool,
    pub range: VirtAddrRange,
    file: Option<SharedFileMappingLease>,
    willneed_file: Option<CachedFilePrefetchLease>,
    kind: AdviceMappingKind,
    private_anonymous: bool,
    lock_mode: VmaLockMode,
}

#[derive(Clone)]
pub(crate) struct SharedFileVmaRecord {
    pub range: VirtAddrRange,
    pub max_rights: MappingRights,
    pub file: SharedFileMappingLease,
}

/// Narrow, owned capability for lock-external mincore queries. It cannot
/// mutate a mapping or expose the backing executor.
#[derive(Clone)]
pub(crate) struct VmaResidencyProbe {
    operation: MappingOperation,
}

/// Immutable source capability for `mremap`. The syscall layer may inspect
/// Linux-visible range and policy, but relocation creates the executable
/// target only inside `AddrSpace`'s transaction entry.
#[derive(Clone)]
pub(crate) struct VmaMremapSource {
    snapshot: Arc<VmaSnapshot>,
    operation: MappingOperation,
}

impl VmaMremapSource {
    pub fn start(&self) -> VirtAddr {
        self.snapshot.start()
    }

    pub fn end(&self) -> VirtAddr {
        self.snapshot.end()
    }

    pub fn rights(&self) -> MappingRights {
        self.snapshot.rights
    }

    pub fn reported_rights(&self) -> MappingRights {
        self.snapshot.reported_rights
    }

    pub fn max_rights(&self) -> MappingRights {
        self.snapshot.max_rights
    }

    pub fn huge_page_advice(&self) -> HugePageAdvice {
        self.snapshot.huge_page_advice
    }

    pub fn lock_mode(&self) -> VmaLockMode {
        self.snapshot.lock_mode
    }

    pub(crate) fn advice_policy(&self) -> VmaAdvicePolicy {
        self.snapshot.advice_policy
    }

    pub fn alignment(&self) -> usize {
        self.operation.mremap_alignment()
    }

    pub fn supports_dontunmap(&self) -> bool {
        self.operation.supports_mremap_dontunmap()
    }

    pub fn is_linear(&self) -> bool {
        self.operation.is_linear()
    }

    pub fn shared_object(&self) -> Option<Arc<SharedMemoryObject>> {
        self.operation.shared_memory_object()
    }

    pub(super) fn relocated_operation(
        &self,
        target: VirtAddr,
        source_offset: usize,
        target_size: usize,
    ) -> StarryResult<MappingOperation> {
        self.operation
            .relocated(target, source_offset)?
            .resized(target_size)
    }
}

impl VmaResidencyProbe {
    pub fn mincore_resident(&self, address: VirtAddr, cred: &crate::task::Cred) -> bool {
        self.operation.mincore_resident(address, cred)
    }
}

impl VmaAdviceFragment {
    pub fn shared_file(&self) -> Option<&SharedFileMappingLease> {
        self.file.as_ref()
    }

    pub fn is_private_anonymous(&self) -> bool {
        self.private_anonymous
    }

    pub fn is_locked(&self) -> bool {
        self.lock_mode.is_locked()
    }

    pub fn is_special(&self) -> bool {
        matches!(self.kind, AdviceMappingKind::Invalid)
    }

    pub fn willneed(&self, should_stop: impl FnMut() -> bool) -> StarryResult {
        if let Some(prefetch) = &self.willneed_file {
            prefetch.prefetch(should_stop)?;
        }
        Ok(())
    }

    pub fn pageout(&self) -> StarryResult {
        match (&self.file, self.kind) {
            (Some(file), AdviceMappingKind::SharedFile) => {
                let outcome = file.pageout_range(self.range.start, self.range.end)?;
                if let Some(reason) = outcome.deferred_reason() {
                    debug!(
                        "file pageout deferred after reclaiming {} pages: {:?}",
                        outcome.reclaimed(),
                        reason
                    );
                }
                Ok(())
            }
            (None, AdviceMappingKind::ReclaimUnsupported) => {
                Err(StarryError::OperationNotSupported)
            }
            _ => Err(StarryError::InvalidInput),
        }
    }
}

impl VmaSnapshot {
    pub const fn start(&self) -> VirtAddr {
        self.range.start
    }

    pub const fn end(&self) -> VirtAddr {
        self.range.end
    }

    pub fn size(&self) -> usize {
        self.range.size()
    }

    pub const fn flags(&self) -> MappingFlags {
        self.rights
    }

    pub const fn reported_flags(&self) -> MappingFlags {
        self.reported_rights
    }

    pub const fn max_flags(&self) -> MappingFlags {
        self.max_rights
    }

    pub fn contains(&self, address: VirtAddr) -> bool {
        self.range.contains(address)
    }

    fn can_merge_with(&self, next: &Self) -> bool {
        self.range.end == next.range.start
            && self.rights == next.rights
            && self.reported_rights == next.reported_rights
            && self.max_rights == next.max_rights
            && Arc::ptr_eq(&self.group, &next.group)
            && self.huge_page_advice == next.huge_page_advice
            && self.lock_mode == next.lock_mode
            && self.advice_policy == next.advice_policy
            && self.source_offset.get().checked_add(self.range.size())
                == Some(next.source_offset.get())
    }

    fn merge_through(&self, last: &Self) -> Option<Self> {
        if self.range.end > last.range.end {
            return None;
        }
        Some(Self {
            id: self.id,
            range: VirtAddrRange::new(self.range.start, last.range.end),
            rights: self.rights,
            reported_rights: self.reported_rights,
            max_rights: self.max_rights,
            group: self.group.clone(),
            source_offset: self.source_offset,
            huge_page_advice: self.huge_page_advice,
            lock_mode: self.lock_mode,
            advice_policy: self.advice_policy,
        })
    }

    pub(crate) fn fragment(&self, start: VirtAddr, end: VirtAddr, id: VmaId) -> Option<Self> {
        if start >= end || start < self.range.start || end > self.range.end {
            return None;
        }
        let range = VirtAddrRange::new(start, end);
        let offset = start.checked_sub_addr(self.range.start)?;
        Some(Self {
            id,
            range,
            rights: self.rights,
            reported_rights: self.reported_rights,
            max_rights: self.max_rights,
            group: self.group.clone(),
            source_offset: PageOffset::new(self.source_offset.get().checked_add(offset)?),
            huge_page_advice: self.huge_page_advice,
            lock_mode: self.lock_mode,
            advice_policy: self.advice_policy,
        })
    }
}

/// Private executable half of one immutable VMA node.
///
/// Readers receive only [`VmaSnapshot`]. Retaining a procfs/fault metadata
/// snapshot therefore cannot accidentally pin a page-cache domain or shared
/// backing object after the VMA has been retired.
#[cfg_attr(feature = "verus", verus_verify)]
#[derive(Clone)]
pub(crate) struct VmaEntry<R = MappingFlags, O = MappingOperation> {
    pub(crate) snapshot: Arc<VmaSnapshot<R>>,
    pub(crate) operation: O,
}

#[cfg_attr(feature = "verus", verus_verify)]
impl<R, O> VmaEntry<R, O> {
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => ensures
                #[verifier::proof_note("vma_entry_nonempty")]
                match ret {
                    None => !verification::range_endpoints_ok(
                        snapshot.range.start@,
                        snapshot.range.end@,
                    ),
                    Some(entry) => verification::entry_range_ok(&entry)
                        && verification::entry_start(&entry) == snapshot.range.start@
                        && verification::entry_end(&entry) == snapshot.range.end@,
                },
        )
    )]
    fn from_parts_checked(snapshot: Arc<VmaSnapshot<R>>, operation: O) -> Option<Arc<Self>> {
        let start_value = snapshot.range.start.as_usize();
        let end_value = snapshot.range.end.as_usize();
        if start_value >= end_value {
            #[cfg(verus_only)]
            proof! {
                assert((start_value as int) == snapshot.range.start@);
                assert((end_value as int) == snapshot.range.end@);
                assert(!verification::range_endpoints_ok(
                    snapshot.range.start@,
                    snapshot.range.end@,
                ));
            }
            return None;
        }
        #[cfg(verus_only)]
        proof! {
            assert((start_value as int) == snapshot.range.start@);
            assert((end_value as int) == snapshot.range.end@);
            assert(0 <= (start_value as int)
                && (start_value as int) <= (usize::MAX as int));
            assert(0 <= (end_value as int)
                && (end_value as int) <= (usize::MAX as int));
            assert(verification::range_endpoints_ok(
                snapshot.range.start@,
                snapshot.range.end@,
            ));
        }
        let entry = Arc::new(Self {
            snapshot,
            operation,
        });
        #[cfg(verus_only)]
        proof! {
            assert(verification::entry_start(&entry) == start_value as int);
            assert(verification::entry_end(&entry) == end_value as int);
            assert(verification::entry_start(&entry) == snapshot.range.start@);
            assert(verification::entry_end(&entry) == snapshot.range.end@);
            assert(verification::entry_range_ok(&entry));
        }
        Some(entry)
    }

    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => ensures
                #[verifier::proof_note("vma_entry_nonempty")]
                match ret {
                    None => !verification::range_endpoints_ok(
                        snapshot.range.start@,
                        snapshot.range.end@,
                    ),
                    Some(entry) => verification::entry_range_ok(&entry)
                        && verification::entry_start(&entry) == snapshot.range.start@
                        && verification::entry_end(&entry) == snapshot.range.end@,
                },
        )
    )]
    fn new_checked(snapshot: VmaSnapshot<R>, operation: O) -> Option<Arc<Self>> {
        let start_value = snapshot.range.start.as_usize();
        let end_value = snapshot.range.end.as_usize();
        if start_value >= end_value {
            #[cfg(verus_only)]
            proof! {
                assert((start_value as int) == snapshot.range.start@);
                assert((end_value as int) == snapshot.range.end@);
                assert(!verification::range_endpoints_ok(
                    snapshot.range.start@,
                    snapshot.range.end@,
                ));
            }
            return None;
        }
        let ret = Self::from_parts_checked(Arc::new(snapshot), operation);
        #[cfg(verus_only)]
        proof! {
            match &ret {
                Some(entry) => {
                    assert(verification::entry_start(entry) == snapshot.range.start@);
                    assert(verification::entry_end(entry) == snapshot.range.end@);
                }
                None => {}
            }
        }
        ret
    }
}

impl VmaEntry {
    pub(super) fn snapshot(&self) -> &Arc<VmaSnapshot> {
        &self.snapshot
    }

    pub(super) fn operation(&self) -> &MappingOperation {
        &self.operation
    }

    pub(super) fn operation_clone(&self) -> MappingOperation {
        self.operation.clone()
    }

    pub(super) fn range(&self) -> VirtAddrRange {
        self.snapshot.range
    }

    pub(super) fn start(&self) -> VirtAddr {
        self.snapshot.range.start
    }

    pub(super) fn end(&self) -> VirtAddr {
        self.snapshot.range.end
    }

    pub(super) fn size(&self) -> usize {
        self.snapshot.range.size()
    }

    pub(super) fn rights(&self) -> MappingRights {
        self.snapshot.rights
    }

    pub(super) fn reported_rights(&self) -> MappingRights {
        self.snapshot.reported_rights
    }

    pub(super) fn max_rights(&self) -> MappingRights {
        self.snapshot.max_rights
    }

    pub(super) fn inspection_record(&self) -> StarryResult<VmaInspectionRecord> {
        Ok(VmaInspectionRecord {
            range: self.range(),
            rights: self.rights(),
            reported_rights: self.reported_rights(),
            file: self.operation.file_info()?,
            lock_mode: self.snapshot.lock_mode,
        })
    }

    pub(super) fn advice_fragment(
        &self,
        cursor: VirtAddr,
        end: VirtAddr,
    ) -> Option<VmaAdviceFragment> {
        let fragment_start = self.start().max(cursor);
        let fragment_end = self.end().min(end);
        let range = VirtAddrRange::try_new(fragment_start, fragment_end)?;
        let file = self.operation.shared_file_lease();
        let willneed_file = self.operation.willneed_prefetch_lease(range);
        let kind = if file.is_some() {
            AdviceMappingKind::SharedFile
        } else if self.operation.is_linear() {
            AdviceMappingKind::Invalid
        } else {
            AdviceMappingKind::ReclaimUnsupported
        };
        Some(VmaAdviceFragment {
            gap_before: self.start() > cursor,
            range,
            file,
            willneed_file,
            kind,
            private_anonymous: self.operation.is_private_anonymous(),
            lock_mode: self.snapshot.lock_mode,
        })
    }

    pub(super) fn residency_probe(&self) -> VmaResidencyProbe {
        VmaResidencyProbe {
            operation: self.operation.clone(),
        }
    }

    pub(super) fn mremap_source(&self) -> VmaMremapSource {
        VmaMremapSource {
            snapshot: self.snapshot.clone(),
            operation: self.operation.clone(),
        }
    }

    pub(super) fn shared_file_record(&self) -> Option<SharedFileVmaRecord> {
        Some(SharedFileVmaRecord {
            range: self.range(),
            max_rights: self.max_rights(),
            file: self.operation.shared_file_lease()?,
        })
    }

    fn fragment(&self, start: VirtAddr, end: VirtAddr, id: VmaId) -> Option<Arc<Self>> {
        let range = VirtAddrRange::new(start, end);
        let snapshot = self.snapshot.fragment(start, end, id)?;
        let operation = self.operation.fragment(self.snapshot.range, range).ok()?;
        Self::new_checked(snapshot, operation)
    }

    fn extended_right(&self, additional_size: usize) -> Option<Arc<Self>> {
        if additional_size == 0 {
            return Self::from_parts_checked(self.snapshot.clone(), self.operation.clone());
        }
        let new_end = self.snapshot.range.end.checked_add(additional_size)?;
        let mut snapshot = (*self.snapshot).clone();
        snapshot.range = VirtAddrRange::new(snapshot.range.start, new_end);
        Self::new_checked(snapshot, self.operation.clone())
    }
}

impl<R: fmt::Debug, O> fmt::Debug for VmaEntry<R, O> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VmaEntry")
            .field("snapshot", &self.snapshot)
            .finish_non_exhaustive()
    }
}

impl<R: fmt::Debug> fmt::Debug for VmaSnapshot<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VmaSnapshot")
            .field("id", &self.id)
            .field("range", &self.range)
            .field("rights", &self.rights)
            .field("reported_rights", &self.reported_rights)
            .field("max_rights", &self.max_rights)
            .field("group", &self.group)
            .field("source_offset", &self.source_offset)
            .field("huge_page_advice", &self.huge_page_advice)
            .field("lock_mode", &self.lock_mode)
            .field("advice_policy", &self.advice_policy)
            .finish_non_exhaustive()
    }
}

/// A persistent, path-copy interval tree.
///
/// Each update only allocates the nodes on the search path.  Readers retain an
/// `Arc<VmaMap>` (or an `Arc<VmaSnapshot>`) and therefore continue to observe a
/// coherent tree while another mutation publishes a successor root.
#[cfg_attr(feature = "verus", verus_verify)]
pub struct VmaMap<R = MappingFlags, O = MappingOperation> {
    pub(crate) root: Option<Arc<VmaNode<R, O>>>,
}

impl<R, O> Clone for VmaMap<R, O> {
    fn clone(&self) -> Self {
        Self {
            root: self.root.clone(),
        }
    }
}

impl<R, O> Default for VmaMap<R, O> {
    fn default() -> Self {
        Self { root: None }
    }
}

impl<R: fmt::Debug, O> fmt::Debug for VmaMap<R, O> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VmaMap").field("root", &self.root).finish()
    }
}

type RemoveMinResult<R, O> = (Option<Arc<VmaNode<R, O>>>, Arc<VmaNode<R, O>>);
type RemoveHereResult<R, O> = (Option<Arc<VmaNode<R, O>>>, Arc<VmaEntry<R, O>>);
type RemoveNodeResult<R, O> = (Option<Arc<VmaNode<R, O>>>, Option<Arc<VmaEntry<R, O>>>);

#[cfg_attr(feature = "verus", verus_verify)]
pub(crate) struct VmaNode<R = MappingFlags, O = MappingOperation> {
    pub(crate) entry: Arc<VmaEntry<R, O>>,
    pub(crate) left: Option<Arc<VmaNode<R, O>>>,
    pub(crate) right: Option<Arc<VmaNode<R, O>>>,
    pub(crate) height: u8,
    pub(crate) first_start: VirtAddr,
    pub(crate) last_end: VirtAddr,
    pub(crate) max_gap: usize,
    pub(crate) subtree_len: usize,
    pub(crate) locked_pages: Option<u64>,
    pub(crate) max_mapping_id: MappingId,
}

impl<R: fmt::Debug, O> fmt::Debug for VmaNode<R, O> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VmaNode")
            .field("entry", &self.entry)
            .field("left", &self.left)
            .field("right", &self.right)
            .field("height", &self.height)
            .field("first_start", &self.first_start)
            .field("last_end", &self.last_end)
            .field("max_gap", &self.max_gap)
            .field("subtree_len", &self.subtree_len)
            .field("locked_pages", &self.locked_pages)
            .field("max_mapping_id", &self.max_mapping_id)
            .finish()
    }
}

#[cfg_attr(feature = "verus", verus_verify)]
impl<R, O> VmaNode<R, O> {
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                verification::entry_range_ok(&entry),
            ensures
                #[verifier::proof_note("vma_update_tree_summary")]
                verification::with_children_post(&ret, &entry, &None, &None),
        )
    )]
    fn new(entry: Arc<VmaEntry<R, O>>) -> Arc<Self> {
        Self::with_children(entry, None, None)
    }

    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                verification::entry_range_ok(&entry),
                verification::tree_struct(&left),
                verification::tree_struct(&right),
                verification::height_of(&left) <= 127,
                verification::height_of(&right) <= 127,
                match &left {
                    None => true,
                    Some(l) => l.last_end@ <= verification::entry_start(&entry),
                },
                match &right {
                    None => true,
                    Some(r) => verification::entry_end(&entry) <= r.first_start@,
                },
            ensures
                #[verifier::proof_note("vma_update_tree_summary")]
                verification::with_children_post(&ret, &entry, &left, &right),
        )
    )]
    fn with_children(
        entry: Arc<VmaEntry<R, O>>,
        left: Option<Arc<VmaNode<R, O>>>,
        right: Option<Arc<VmaNode<R, O>>>,
    ) -> Arc<Self> {
        let range = entry.snapshot.range;
        let entry_start_value = range.start.as_usize();
        let entry_end_value = range.end.as_usize();
        let first_start = match &left {
            Some(node) => node.first_start,
            None => range.start,
        };
        let last_end = match &right {
            Some(node) => node.last_end,
            None => range.end,
        };
        let left_gap = match &left {
            Some(node) => {
                let node_end_value = node.last_end.as_usize();
                #[cfg(verus_only)]
                proof! {
                    assert(node.last_end@ <= range.start@);
                    assert((node_end_value as int) == node.last_end@);
                    assert((entry_start_value as int) == range.start@);
                    assert(node_end_value <= entry_start_value);
                }
                node.max_gap.max(entry_start_value - node_end_value)
            }
            None => 0,
        };
        let right_gap = match &right {
            Some(node) => {
                let node_start_value = node.first_start.as_usize();
                #[cfg(verus_only)]
                proof! {
                    assert(range.end@ <= node.first_start@);
                    assert((node_start_value as int) == node.first_start@);
                    assert((entry_end_value as int) == range.end@);
                    assert(entry_end_value <= node_start_value);
                }
                node.max_gap.max(node_start_value - entry_end_value)
            }
            None => 0,
        };
        let left_len = match &left {
            Some(node) => node.subtree_len,
            None => 0,
        };
        let right_len = match &right {
            Some(node) => node.subtree_len,
            None => 0,
        };
        let left_height_value = node_height(&left);
        let right_height_value = node_height(&right);
        #[cfg(verus_only)]
        proof! {
            let own_s: int = entry_start_value as int;
            let own_e: int = entry_end_value as int;
            assert(own_s == verification::entry_start(&entry));
            assert(own_e == verification::entry_end(&entry));
            verification::lemma_children_span_and_len(
                own_s, own_e, &left, &right,
            );
            assert((left_len as nat) == verification::len_of(&left));
            assert((right_len as nat) == verification::len_of(&right));
            assert((left_height_value as nat) == verification::height_of(&left));
            assert((right_height_value as nat) == verification::height_of(&right));
            assert(verification::height_of(&left) <= 127);
            assert(verification::height_of(&right) <= 127);
            assert(left_height_value <= 127);
            assert(right_height_value <= 127);
            assert((1 + left_len as nat + right_len as nat) <= usize::MAX as nat);
            assert(1 + left_len <= usize::MAX);
            assert(1 + left_len + right_len <= usize::MAX);
        }
        let subtree_len = 1 + left_len + right_len;
        let height_value = 1 + if left_height_value >= right_height_value {
            left_height_value
        } else {
            right_height_value
        };
        let own_locked_pages = match entry.snapshot.lock_mode {
            VmaLockMode::Unlocked => Some(0),
            VmaLockMode::Locked | VmaLockMode::LockOnFault => {
                u64::try_from(entry_end_value.wrapping_sub(entry_start_value) / PAGE_SIZE_4K).ok()
            }
        };
        let left_locked_pages = match &left {
            Some(node) => node.locked_pages,
            None => Some(0),
        };
        let right_locked_pages = match &right {
            Some(node) => node.locked_pages,
            None => Some(0),
        };
        let locked_pages = match (own_locked_pages, left_locked_pages, right_locked_pages) {
            (Some(pages), Some(left_pages), Some(right_pages)) => {
                match pages.checked_add(left_pages) {
                    Some(pages) => pages.checked_add(right_pages),
                    None => None,
                }
            }
            _ => None,
        };
        let max_mapping_id = match (&left, &right) {
            (Some(left), Some(right)) => entry
                .snapshot
                .group
                .id
                .max(left.max_mapping_id)
                .max(right.max_mapping_id),
            (Some(left), None) => entry.snapshot.group.id.max(left.max_mapping_id),
            (None, Some(right)) => entry.snapshot.group.id.max(right.max_mapping_id),
            (None, None) => entry.snapshot.group.id,
        };
        let created = Arc::new(Self {
            entry,
            height: height_value,
            left,
            right,
            first_start,
            last_end,
            max_gap: left_gap.max(right_gap),
            subtree_len,
            locked_pages,
            max_mapping_id,
        });
        #[cfg(verus_only)]
        proof! {
            let own_s: int = entry_start_value as int;
            let own_e: int = entry_end_value as int;
            assert(own_s == verification::entry_start(&created.entry));
            assert(own_e == verification::entry_end(&created.entry));
            assert(verification::entry_range_ok(&created.entry));
            assert(verification::tree_struct(&created.left));
            assert(verification::tree_struct(&created.right));
            assert(verification::height_of(&created.left) <= 127);
            assert(verification::height_of(&created.right) <= 127);
            verification::lemma_tree_struct_upto_reduce(
                &created.left, verification::FUEL(),
            );
            verification::lemma_tree_struct_upto_reduce(
                &created.right, verification::FUEL(),
            );
            assert(verification::tree_struct_upto(&created.left, 129));
            assert(verification::tree_struct_upto(&created.right, 129));
            assert(created.first_start@
                == verification::joined_first_start(own_s, &created.left));
            assert(created.last_end@
                == verification::joined_last_end(own_e, &created.right));
            assert((created.max_gap as int) == verification::max_int(
                verification::left_gap_formula(&created.left, own_s),
                verification::right_gap_formula(&created.right, own_e),
            ));
            assert((created.height as nat) == 1 + verification::max_nat(
                verification::height_of(&created.left),
                verification::height_of(&created.right),
            ));
            assert((created.subtree_len as nat)
                == 1 + verification::len_of(&created.left)
                    + verification::len_of(&created.right));
            assert(created.entry.snapshot.range.start@ == own_s);
            assert(created.entry.snapshot.range.end@ == own_e);
            assert forall|s: int, e: int| verification::node_member_range(
                &created, s, e,
            ) <==> (
                verification::member_range(&created.left, s, e)
                    || (s == own_s && e == own_e)
                    || verification::member_range(&created.right, s, e)
            ) by {
                verification::lemma_member_fuel_eq_height(
                    &created.left,
                    129,
                    verification::FUEL(),
                    s,
                    e,
                );
                verification::lemma_member_fuel_eq_height(
                    &created.right,
                    129,
                    verification::FUEL(),
                    s,
                    e,
                );
            };
            assert(verification::with_children_post(
                &created, &created.entry, &created.left, &created.right,
            ));
        }
        created
    }
}

#[inline]
#[cfg_attr(
    feature = "verus",
    verus_spec(ret => ensures ret == verification::is_power_of_two(value))
)]
fn is_power_of_two(value: usize) -> bool {
    value != 0 && (value & (value - 1)) == 0
}

/// A first-fit search over immutable subtree summaries. Raw gap lengths are
/// conservative bounds: alignment is checked only when considering a candidate.
#[cfg_attr(feature = "verus", verus_verify)]
pub(crate) struct FreeAreaSearch {
    pub(crate) candidate: Option<VirtAddr>,
    pub(crate) size: usize,
    pub(crate) align: usize,
    pub(crate) end: VirtAddr,
    #[cfg(test)]
    pub(crate) visited: usize,
}

#[cfg_attr(feature = "verus", verus_verify)]
impl FreeAreaSearch {
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => ensures
                #[verifier::proof_note("vma_search_lowest_address")]
                verification::search_new_acceptance_ok(
                    hint, size, limit, align, &ret,
                ),
                #[verifier::proof_note("vma_search_pruning_preserves_fit")]
                verification::search_new_initial_cursor_ok(
                    hint, size, limit, align, &ret,
                ),
        )
    )]
    fn new(hint: VirtAddr, size: usize, limit: VirtAddrRange, align: usize) -> Option<Self> {
        let hint_value = hint.as_usize();
        let limit_start_value = limit.start.as_usize();
        let limit_end_value = limit.end.as_usize();
        if limit_start_value >= limit_end_value
            || size == 0
            || !is_power_of_two(align)
            || !size.is_multiple_of(align)
        {
            #[cfg(verus_only)]
            proof! {
                assert(!verification::request_is_valid(hint, size, limit, align));
            }
            return None;
        }
        let base_value = hint_value.max(limit_start_value);
        let base = VirtAddr::from_usize(base_value);
        let mut search = Self {
            candidate: Some(base),
            size,
            align,
            end: limit.end,
            #[cfg(test)]
            visited: 0,
        };
        #[cfg(verus_only)]
        proof! {
            assert(verification::request_is_valid(hint, size, limit, align));
            assert(verification::search_params_ok(size, align));
            assert((hint_value as int) == hint@);
            assert((limit_start_value as int) == limit.start@);
            assert((limit_end_value as int) == limit.end@);
            assert((base_value as int) == verification::max_int(hint@, limit.start@));
            assert(base@ == base_value as int);
            assert(0 <= search.end@ && search.end@ <= verification::MAX_ADDR());
            assert(verification::search_params_ok(search.size, search.align));
            assert(verification::candidate_value(&search) is Some);
            assert(verification::candidate_value(&search)->0 == base_value as int);
            assert(verification::candidate_le_address(&search, base@));
        }
        search.advance(base);
        #[cfg(verus_only)]
        proof! {
            assert(verification::search_wf(&search));
            assert(verification::candidate_value(&search)
                == verification::advance_result(
                    verification::max_int(hint@, limit.start@),
                    size as int,
                    align as int,
                    limit.end@,
                ));
            assert(search.size == size);
            assert(search.align == align);
            assert(search.end@ == limit.end@);
        }
        Some(search)
    }

    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                verification::search_wf(self),
            ensures
                #[verifier::proof_note("vma_search_lowest_address")]
                verification::fits_before_post(self, end, ret),
        )
    )]
    fn fits_before(&self, end: VirtAddr) -> Option<VirtAddr> {
        let end_value = end.as_usize();
        let self_end_value = self.end.as_usize();
        match self.candidate {
            Some(candidate) => {
                let candidate_value = candidate.as_usize();
                match candidate_value.checked_add(self.size) {
                    Some(after) if after <= end_value.min(self_end_value) => {
                        #[cfg(verus_only)]
                        proof! {
                            assert((end_value as int) == end@);
                            assert((self_end_value as int) == self.end@);
                            assert((candidate_value as int) == candidate@);
                            assert((after as int) == candidate_value as int + self.size as int);
                            assert((after as int) <= end@);
                            assert((after as int) <= self.end@);
                            assert(verification::fits_before_post(
                                self, end, Some(candidate),
                            ));
                        }
                        Some(candidate)
                    }
                    Some(_after) => {
                        #[cfg(verus_only)]
                        proof! {
                            assert((end_value as int) == end@);
                            assert((self_end_value as int) == self.end@);
                            assert((candidate_value as int) == candidate@);
                            assert((_after as int) == candidate_value as int + self.size as int);
                            assert(!((_after as int) <= end@ && (_after as int) <= self.end@));
                            assert(verification::fits_before_post(self, end, None));
                        }
                        None
                    }
                    None => {
                        #[cfg(verus_only)]
                        proof! {
                            assert((end_value as int) == end@);
                            assert((self_end_value as int) == self.end@);
                            assert((candidate_value as int) == candidate@);
                            assert(candidate_value as int + (self.size as int) > verification::MAX_ADDR());
                            assert(!(candidate_value as int + (self.size as int) <= end@
                                && candidate_value as int + (self.size as int) <= self.end@));
                            assert(verification::fits_before_post(self, end, None));
                        }
                        None
                    }
                }
            }
            None => {
                #[cfg(verus_only)]
                proof! {
                    assert(verification::fits_before_post(self, end, None));
                }
                None
            }
        }
    }

    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                verification::search_params_ok(self.size, self.align),
                verification::candidate_value(self) is Some,
                verification::candidate_le_address(self, address@),
                0 <= self.end@,
                self.end@ <= verification::MAX_ADDR(),
            ensures
                #[verifier::proof_note("vma_search_lowest_address")]
                verification::search_wf(final(self)),
                #[verifier::proof_note("vma_search_pruning_preserves_fit")]
                verification::advance_cursor_ok(final(self), address@),
                verification::advance_monotone_ok(
                    verification::candidate_value(old(self)),
                    verification::candidate_value(final(self)),
                ),
                final(self).size == old(self).size,
                final(self).align == old(self).align,
                final(self).end@ == old(self).end@,
        )
    )]
    fn advance(&mut self, address: VirtAddr) {
        let address_value = address.as_usize();
        let end_value = self.end.as_usize();
        let _previous_candidate = self.candidate;
        #[cfg(verus_only)]
        proof! {
            verification::lemma_next_multiple_props(
                address_value as int,
                self.align as int,
            );
            assert((address_value as int) == address@);
            assert((end_value as int) == self.end@);
        }
        self.candidate = match address_value.checked_next_multiple_of(self.align) {
            Some(aligned) => match aligned.checked_add(self.size) {
                Some(after) if after <= end_value => Some(VirtAddr::from_usize(aligned)),
                _ => None,
            },
            None => None,
        };
        #[cfg(verus_only)]
        proof! {
            verification::lemma_checked_next_multiple_math(
                address_value as int,
                self.align as int,
            );
            assert(verification::candidate_value(self)
                == verification::advance_result(
                    address@, self.size as int, self.align as int, self.end@,
                ));
            assert(verification::search_wf(self));
            assert(verification::opt_candidate(_previous_candidate)
                is Some);
            if verification::candidate_value(self) is Some {
                assert(verification::candidate_value(self)->0
                    >= address_value as int);
                assert(verification::candidate_value(self)->0
                    >= verification::opt_candidate(_previous_candidate)->0);
            }
        }
    }

    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                verification::search_wf(self),
                verification::tree_ok(node),
            ensures
                #[verifier::proof_note("vma_search_lowest_address")]
                verification::search_wf(final(self)),
                #[verifier::proof_note("vma_search_pruning_preserves_fit")]
                verification::visit_post(
                    final(self),
                    node,
                    verification::candidate_value(old(self)),
                    ret,
                ),
                final(self).size == old(self).size,
                final(self).align == old(self).align,
                final(self).end@ == old(self).end@,
            decreases verification::height_of(node),
        )
    )]
    fn visit<R, O>(&mut self, node: &Option<Arc<VmaNode<R, O>>>) -> Option<VirtAddr> {
        let initial_candidate = self.candidate;
        let entry_candidate = match initial_candidate {
            Some(candidate) => candidate,
            None => {
                #[cfg(verus_only)]
                proof! {
                    assert(verification::candidate_value(self) is None);
                    assert(verification::visit_post(
                        self,
                        node,
                        verification::opt_candidate(initial_candidate),
                        None,
                    ));
                }
                return None;
            }
        };
        let current = match node {
            Some(current) => current,
            None => {
                #[cfg(verus_only)]
                proof! {
                    verification::lemma_visit_empty_node(
                        node,
                        entry_candidate@,
                        self.size as int,
                        self.align as int,
                        self.end@,
                    );
                    assert(verification::visit_post(
                        self,
                        node,
                        verification::opt_candidate(initial_candidate),
                        None,
                    ));
                }
                return None;
            }
        };
        #[cfg(test)]
        {
            self.visited += 1;
        }
        let last_end_value = current.last_end.as_usize();
        let entry_candidate_value = entry_candidate.as_usize();
        #[cfg(verus_only)]
        proof! {
            verification::lemma_tree_ok_unfold(node);
            assert(verification::node_ok_when_some(node));
            assert(verification::node_local_ok(current));
            assert(verification::tree_ok(&current.left));
            assert(verification::tree_ok(&current.right));
            assert(verification::search_wf(self));
            assert((last_end_value as int) == current.last_end@);
            assert((entry_candidate_value as int) == entry_candidate@);
        }
        if last_end_value <= entry_candidate_value {
            #[cfg(verus_only)]
            proof! {
                assert(entry_candidate@ >= current.last_end@);
                assert(verification::after_last(node, entry_candidate@));
                verification::lemma_visit_after_last(
                    node,
                    entry_candidate@,
                    self.size as int,
                    self.align as int,
                    self.end@,
                );
                assert(verification::visit_post(
                    self,
                    node,
                    verification::opt_candidate(initial_candidate),
                    None,
                ));
            }
            return None;
        }
        let before_first_result = self.fits_before(current.first_start);
        if let Some(found) = before_first_result {
            #[cfg(verus_only)]
            proof! {
                assert(verification::fits_before_post(
                    self,
                    current.first_start,
                    before_first_result,
                ));
                assert(found@ == entry_candidate@);
                assert(found@ + (self.size as int) <= current.first_start@);
                assert(verification::before_first(
                    node,
                    found@,
                    self.size as int,
                ));
                verification::lemma_visit_some_before_first(
                    node,
                    found@,
                    entry_candidate@,
                    self.size as int,
                    self.align as int,
                    self.end@,
                );
                assert(verification::visit_post(
                    self,
                    node,
                    verification::opt_candidate(initial_candidate),
                    Some(found),
                ));
            }
            return Some(found);
        }
        #[cfg(verus_only)]
        proof! {
            assert(before_first_result is None);
            assert(verification::fits_before_post(
                self,
                current.first_start,
                before_first_result,
            ));
            assert(entry_candidate@ + (self.size as int) <= self.end@);
            assert(entry_candidate@ + (self.size as int) > current.first_start@);
            assert(entry_candidate@ < current.last_end@);
        }
        if current.max_gap < self.size {
            #[cfg(verus_only)]
            proof! {
                assert(entry_candidate@ < current.last_end@);
                assert(verification::candidate_le_address(
                    self,
                    current.last_end@,
                ));
                assert(verification::search_params_ok(self.size, self.align));
                assert(verification::candidate_value(self) is Some);
                assert(0 <= self.end@);
                assert(self.end@ <= verification::MAX_ADDR());
            }
            self.advance(current.last_end);
            #[cfg(verus_only)]
            proof! {
                assert(verification::candidate_value(self)
                    == verification::advance_result(
                        current.last_end@,
                        self.size as int,
                        self.align as int,
                        self.end@,
                    ));
                assert(verification::last_end_of(node) == current.last_end@);
                verification::lemma_visit_pruned(
                    node,
                    entry_candidate@,
                    self.size as int,
                    self.align as int,
                    self.end@,
                    verification::candidate_value(self),
                );
                assert(verification::visit_post(
                    self,
                    node,
                    verification::opt_candidate(initial_candidate),
                    None,
                ));
            }
            return None;
        }
        #[cfg(verus_only)]
        proof! {
            verification::lemma_node_height_children(current);
            assert(verification::height_of(&current.left)
                == verification::left_height(current));
            assert(verification::height_of(&current.right)
                == verification::right_height(current));
            assert(verification::height_of(node)
                == current.height as nat);
            assert(verification::height_of(&current.left)
                < verification::height_of(node));
            assert(verification::height_of(&current.right)
                < verification::height_of(node));
            assert(verification::tree_ok(&current.left));
            assert(verification::tree_ok(&current.right));
            assert(verification::search_wf(self));
        }
        let left_result = self.visit(&current.left);
        if let Some(found) = left_result {
            #[cfg(verus_only)]
            proof! {
                assert(verification::visit_some_post(
                    found@,
                    entry_candidate@,
                    self.size as int,
                    self.align as int,
                    self.end@,
                    &current.left,
                ));
                verification::lemma_left_some_parent(
                    node,
                    entry_candidate@,
                    found@,
                    self.size as int,
                    self.align as int,
                    self.end@,
                );
                assert(verification::visit_post(
                    self,
                    node,
                    verification::opt_candidate(initial_candidate),
                    Some(found),
                ));
            }
            return Some(found);
        }
        let after_left = self.candidate;
        #[cfg(verus_only)]
        proof! {
            assert(verification::opt_candidate(after_left)
                == verification::candidate_value(self));
            assert(verification::visit_none_post(
                entry_candidate@,
                verification::candidate_value(self),
                self.size as int,
                self.align as int,
                self.end@,
                &current.left,
            ));
            verification::lemma_left_none_prefix(
                node,
                entry_candidate@,
                verification::opt_candidate(after_left),
                self.size as int,
                self.align as int,
                self.end@,
            );
        }
        let next_candidate = match after_left {
            Some(candidate) => candidate,
            None => {
                #[cfg(verus_only)]
                proof! {
                    assert(verification::no_candidate_from(
                        entry_candidate@,
                        self.size as int,
                        self.align as int,
                        self.end@,
                        node,
                    ));
                    assert(verification::visit_post(
                        self,
                        node,
                        verification::opt_candidate(initial_candidate),
                        None,
                    ));
                }
                return None;
            }
        };
        #[cfg(verus_only)]
        proof! {
            assert(verification::prefix_excluded(
                node,
                entry_candidate@,
                Some(next_candidate@),
                self.size as int,
                self.align as int,
                self.end@,
            ));
            assert(verification::is_candidate(
                next_candidate@,
                self.size as int,
                self.align as int,
                self.end@,
                &current.left,
            ));
            assert(next_candidate@ >= entry_candidate@);
            assert(next_candidate@ + (self.size as int) <= self.end@);
        }
        let range = current.entry.snapshot.range;
        let before_own_result = self.fits_before(range.start);
        if let Some(found) = before_own_result {
            #[cfg(verus_only)]
            proof! {
                assert(verification::fits_before_post(
                    self,
                    range.start,
                    before_own_result,
                ));
                assert(found@ == next_candidate@);
                assert(found@ + (self.size as int) <= range.start@);
                assert(verification::own_start_of(node) == range.start@);
                assert(verification::is_candidate(
                    next_candidate@,
                    self.size as int,
                    self.align as int,
                    self.end@,
                    &current.left,
                ));
                assert(verification::prefix_excluded(
                    node,
                    entry_candidate@,
                    Some(next_candidate@),
                    self.size as int,
                    self.align as int,
                    self.end@,
                ));
                verification::lemma_some_after_left_none_before_own(
                    node,
                    entry_candidate@,
                    next_candidate@,
                    self.size as int,
                    self.align as int,
                    self.end@,
                );
                assert(verification::visit_post(
                    self,
                    node,
                    verification::opt_candidate(initial_candidate),
                    Some(found),
                ));
            }
            return Some(found);
        }
        #[cfg(verus_only)]
        proof! {
            assert(before_own_result is None);
            assert(verification::fits_before_post(
                self,
                range.start,
                before_own_result,
            ));
            assert(next_candidate@ + (self.size as int) <= self.end@);
            assert(next_candidate@ + (self.size as int) > range.start@);
            assert(verification::own_start_of(node) == range.start@);
        }
        let c1_value = next_candidate.as_usize();
        let own_end_value = range.end.as_usize();
        #[cfg(verus_only)]
        proof! {
            assert((c1_value as int) == next_candidate@);
            assert((own_end_value as int) == range.end@);
            assert(verification::own_end_of(node) == range.end@);
        }
        if own_end_value > c1_value {
            #[cfg(verus_only)]
            proof! {
                assert(verification::candidate_le_address(
                    self,
                    range.end@,
                ));
                assert(next_candidate@ <= range.end@);
                assert(verification::search_params_ok(self.size, self.align));
                assert(verification::candidate_value(self) is Some);
                assert(0 <= self.end@);
                assert(self.end@ <= verification::MAX_ADDR());
            }
            self.advance(range.end);
        } else {
            #[cfg(verus_only)]
            proof! {
                assert(range.end@ <= next_candidate@);
            }
        }
        let after_own = self.candidate;
        #[cfg(verus_only)]
        proof! {
            assert(verification::opt_candidate(after_own)
                == verification::candidate_value(self));
            if own_end_value > c1_value {
                assert(verification::candidate_value(self)
                    == verification::advance_result(
                        range.end@,
                        self.size as int,
                        self.align as int,
                        self.end@,
                    ));
            }
            assert((verification::own_end_of(node) > next_candidate@)
                == (own_end_value > c1_value));
            verification::lemma_prefix_after_own_advance(
                node,
                entry_candidate@,
                next_candidate@,
                verification::opt_candidate(after_own),
                self.size as int,
                self.align as int,
                self.end@,
            );
        }
        let _right_cursor = match after_own {
            Some(candidate) => candidate,
            None => {
                #[cfg(verus_only)]
                proof! {
                    assert(verification::no_candidate_from(
                        entry_candidate@,
                        self.size as int,
                        self.align as int,
                        self.end@,
                        node,
                    ));
                    assert(verification::visit_post(
                        self,
                        node,
                        verification::opt_candidate(initial_candidate),
                        None,
                    ));
                }
                return None;
            }
        };
        #[cfg(verus_only)]
        proof! {
            assert(verification::opt_candidate(after_own)
                == Some(_right_cursor@));
            assert(verification::prefix_excluded(
                node,
                entry_candidate@,
                Some(_right_cursor@),
                self.size as int,
                self.align as int,
                self.end@,
            ));
            assert(_right_cursor@ >= entry_candidate@);
            assert(_right_cursor@ >= verification::own_end_of(node));
            assert(_right_cursor@ % (self.align as int) == 0);
            assert(_right_cursor@ + (self.size as int) <= self.end@);
            assert(verification::search_wf(self));
            assert(verification::tree_ok(&current.right));
        }
        let right_result = self.visit(&current.right);
        if let Some(found) = right_result {
            #[cfg(verus_only)]
            proof! {
                assert(verification::visit_some_post(
                    found@,
                    _right_cursor@,
                    self.size as int,
                    self.align as int,
                    self.end@,
                    &current.right,
                ));
                verification::lemma_right_some_parent(
                    node,
                    entry_candidate@,
                    _right_cursor@,
                    found@,
                    self.size as int,
                    self.align as int,
                    self.end@,
                );
                assert(verification::visit_post(
                    self,
                    node,
                    verification::opt_candidate(initial_candidate),
                    Some(found),
                ));
            }
            return Some(found);
        }
        #[cfg(verus_only)]
        proof! {
            assert(right_result is None);
            assert(verification::visit_none_post(
                        _right_cursor@,
                        verification::candidate_value(self),
                        self.size as int,
                        self.align as int,
                        self.end@,
                        &current.right,
                    ));
                    verification::lemma_right_none_parent_cursor(
                        node,
                        entry_candidate@,
                        _right_cursor@,
                        verification::candidate_value(self),
                        self.size as int,
                        self.align as int,
                        self.end@,
                    );
                    assert(verification::visit_post(
                        self,
                        node,
                        verification::opt_candidate(initial_candidate),
                        None,
                    ));
        }
        None
    }
}

#[cfg_attr(
    feature = "verus",
    verus_spec(ret => ensures (ret as nat) == verification::height_of(node))
)]
fn node_height<R, O>(node: &Option<Arc<VmaNode<R, O>>>) -> u8 {
    match node {
        None => 0,
        Some(node) => node.height,
    }
}

#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => ensures
            ret as int == (verification::left_height(node) as int)
                - (verification::right_height(node) as int),
    )
)]
fn balance_factor<R, O>(node: &VmaNode<R, O>) -> i16 {
    let left = node_height(&node.left);
    let right = node_height(&node.right);
    #[cfg(verus_only)]
    proof! {
        assert(left as nat == verification::height_of(&node.left));
        assert(right as nat == verification::height_of(&node.right));
        assert(left as nat == verification::left_height(node));
        assert(right as nat == verification::right_height(node));
    }
    i16::from(left) - i16::from(right)
}

#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            verification::node_fields_ok(&node),
            verification::tree_ok(&node.right),
            match &node.left {
                None => verification::tree_ok_node(&node),
                Some(pivot) => {
                    &&& verification::tree_local_struct(pivot)
                    &&& verification::abs_int(
                        (verification::height_of(&pivot.right) as int)
                            - (verification::height_of(&node.right) as int),
                    ) <= 1
                    &&& (pivot.height as nat)
                        >= (verification::height_of(&node.right) as nat) + 1
                },
            },
        ensures
            #[verifier::proof_note("vma_update_tree_summary")]
            verification::rotate_right_post(&node, &ret),
    )
)]
fn rotate_right<R, O>(node: Arc<VmaNode<R, O>>) -> Arc<VmaNode<R, O>> {
    let Some(pivot) = node.left.clone() else {
        return node;
    };
    #[cfg(verus_only)]
    proof! {
        assert(node.left == Some(pivot));
        assert(verification::node_fields_ok(&node));
        assert(verification::tree_ok(&node.right));
        assert(verification::tree_local_struct(&pivot));
        assert(verification::node_fields_ok(&pivot));
        assert(verification::tree_ok(&pivot.left));
        assert(verification::tree_ok(&pivot.right));
        assert(verification::entry_range_ok(&node.entry));
        assert((pivot.height as nat)
            >= (verification::height_of(&node.right) as nat) + 1);
        verification::lemma_tree_ok_implies_struct(&pivot.left);
        verification::lemma_tree_ok_implies_struct(&pivot.right);
        verification::lemma_tree_ok_implies_struct(&node.right);
        verification::lemma_tree_ok_height_le_127(&pivot.left);
        verification::lemma_tree_ok_height_le_127(&pivot.right);
        verification::lemma_tree_ok_height_le_127(&node.right);
        assert(verification::tree_struct(&pivot.left));
        assert(verification::tree_struct(&pivot.right));
        assert(verification::tree_struct(&node.right));
        assert(verification::height_of(&pivot.left) <= 127);
        assert(verification::height_of(&pivot.right) <= 127);
        assert(verification::height_of(&node.right) <= 127);
        match &pivot.right {
            None => {},
            Some(c) => {
                assert(pivot.last_end@ == c.last_end@);
                assert(pivot.last_end@ <= verification::own_start(&node));
                assert(c.last_end@ <= verification::entry_start(&node.entry));
            },
        }
        assert(match &node.right {
            None => true,
            Some(r) => verification::entry_end(&node.entry) <= r.first_start@,
        });
    }
    let new_right =
        VmaNode::with_children(node.entry.clone(), pivot.right.clone(), node.right.clone());
    #[cfg(verus_only)]
    proof! {
        assert(verification::with_children_post(
            &new_right, &node.entry, &pivot.right, &node.right,
        ));
        assert(new_right.left == pivot.right);
        assert(new_right.right == node.right);
        assert(verification::tree_ok(&new_right.left));
        assert(verification::tree_ok(&new_right.right));
        assert((new_right.height as nat) == 1 + verification::max_nat(
            verification::height_of(&pivot.right),
            verification::height_of(&node.right),
        ));
        assert(verification::left_height(&new_right)
            == verification::height_of(&new_right.left));
        assert(verification::right_height(&new_right)
            == verification::height_of(&new_right.right));
        assert((verification::height_of(&new_right.left) as nat)
            == verification::height_of(&pivot.right));
        assert((verification::height_of(&new_right.right) as nat)
            == verification::height_of(&node.right));
        assert(verification::abs_int(
            (verification::left_height(&new_right) as int)
                - (verification::right_height(&new_right) as int),
        ) <= 1);
        assert(verification::avl_ok(&new_right));
        assert(verification::tree_ok_node(&new_right));
    }
    let right_option = Some(new_right);
    #[cfg(verus_only)]
    proof! {
        verification::lemma_tree_ok_option_iff_node(&right_option);
        assert(verification::tree_ok(&right_option));
        verification::lemma_tree_ok_implies_struct(&right_option);
        verification::lemma_tree_ok_height_le_127(&right_option);
        assert(verification::tree_struct(&right_option));
        assert(verification::height_of(&right_option) <= 127);
        assert(verification::entry_range_ok(&pivot.entry));
        assert(new_right.first_start@ == match &pivot.right {
            None => verification::own_start(&node),
            Some(c) => c.first_start@,
        });
        match &right_option {
            None => {},
            Some(r) => {
                assert(r == new_right);
                match &pivot.right {
                    None => {
                        assert(verification::own_end(&pivot) <= pivot.last_end@);
                        assert(pivot.last_end@ <= verification::own_start(&node));
                        assert(new_right.first_start@ == verification::own_start(&node));
                    },
                    Some(c) => {
                        assert(verification::own_end(&pivot) <= c.first_start@);
                        assert(new_right.first_start@ == c.first_start@);
                    },
                }
                assert(verification::entry_end(&pivot.entry) <= r.first_start@);
            },
        }
        assert(match &pivot.left {
            None => true,
            Some(l) => l.last_end@ <= verification::entry_start(&pivot.entry),
        });
    }
    let created = VmaNode::with_children(pivot.entry.clone(), pivot.left.clone(), right_option);
    #[cfg(verus_only)]
    proof! {
        assert(verification::with_children_post(
            &created, &pivot.entry, &pivot.left, &right_option,
        ));
        assert(created.left == pivot.left);
        assert(created.right == right_option);
        assert((verification::height_of(&created.left) as nat)
            == verification::height_of(&pivot.left));
        assert((verification::height_of(&created.right) as nat)
            == 1 + verification::max_nat(
                verification::height_of(&pivot.right),
                verification::height_of(&node.right),
            ));
        assert(verification::tree_ok(&created.left));
        assert(verification::tree_ok(&created.right));
        assert(verification::tree_local_struct(&created));
        assert((verification::height_of(&pivot.right) as nat)
            <= (verification::height_of(&node.right) as nat) + 1);
        assert((pivot.height as nat) == 1 + verification::max_nat(
            verification::height_of(&pivot.left),
            verification::height_of(&pivot.right),
        ));
        assert((verification::height_of(&pivot.left) as nat) + 1
            <= (pivot.height as nat));
        assert((verification::height_of(&pivot.right) as nat) + 1
            <= (pivot.height as nat));
        assert((verification::height_of(&node.right) as nat) + 1
            <= (pivot.height as nat));
        assert(1 + verification::max_nat(
            verification::height_of(&pivot.right),
            verification::height_of(&node.right),
        ) <= (pivot.height as nat));
        assert((created.height as nat) == 1 + verification::max_nat(
            verification::height_of(&pivot.left),
            1 + verification::max_nat(
                verification::height_of(&pivot.right),
                verification::height_of(&node.right),
            ),
        ));
        assert((verification::height_of(&created.left) as nat)
            == verification::height_of(&pivot.left));
        assert((verification::height_of(&created.right) as nat)
            == 1 + verification::max_nat(
                verification::height_of(&pivot.right),
                verification::height_of(&node.right),
            ));
        assert((node.height as nat) == 1 + verification::max_nat(
            verification::height_of(&node.left),
            verification::height_of(&node.right),
        ));
        assert((verification::height_of(&node.left) as nat)
            == (pivot.height as nat));
        assert((node.height as nat) == 1 + (pivot.height as nat));
        assert((created.height as nat) <= (node.height as nat));
        if verification::abs_int(
            (verification::height_of(&pivot.left) as int)
                - ((1 + verification::max_nat(
                    verification::height_of(&pivot.right),
                    verification::height_of(&node.right),
                )) as int),
        ) <= 1 {
            assert(verification::left_height(&created)
                == verification::height_of(&created.left));
            assert(verification::right_height(&created)
                == verification::height_of(&created.right));
            assert((verification::left_height(&created) as nat)
                == verification::height_of(&pivot.left));
            assert((verification::right_height(&created) as nat)
                == 1 + verification::max_nat(
                    verification::height_of(&pivot.right),
                    verification::height_of(&node.right),
                ));
            assert(verification::avl_ok(&created));
            assert(verification::tree_ok_node(&created));
        }
        assert(created.first_start@ == match &pivot.left {
            None => verification::entry_start(&pivot.entry),
            Some(l) => l.first_start@,
        });
        assert(pivot.first_start@ == match &pivot.left {
            None => verification::own_start(&pivot),
            Some(l) => l.first_start@,
        });
        assert(verification::own_start(&pivot)
            == verification::entry_start(&pivot.entry));
        assert(node.first_start@ == pivot.first_start@);
        assert(created.last_end@ == match &right_option {
            None => verification::entry_end(&pivot.entry),
            Some(r) => r.last_end@,
        });
        assert(right_option is Some);
        assert(created.last_end@ == new_right.last_end@);
        assert(new_right.last_end@ == match &node.right {
            None => verification::entry_end(&node.entry),
            Some(r) => r.last_end@,
        });
        assert(node.last_end@ == match &node.right {
            None => verification::own_end(&node),
            Some(r) => r.last_end@,
        });
        assert(verification::own_end(&node)
            == verification::entry_end(&node.entry));
        assert(created.first_start@ == node.first_start@);
        assert(created.last_end@ == node.last_end@);
        verification::lemma_tree_ok_height_le_127(&pivot.left);
        verification::lemma_tree_ok_height_le_127(&pivot.right);
        verification::lemma_tree_ok_height_le_127(&node.right);
        assert forall|s: int, e: int|
            verification::node_member_range(&created, s, e)
                <==> verification::node_member_range(&node, s, e)
        by {
            assert(verification::node_member_range(&created, s, e)
                <==> (
                    verification::member_range(&pivot.left, s, e)
                        || (s == verification::entry_start(&pivot.entry)
                            && e == verification::entry_end(&pivot.entry))
                        || verification::member_range(&right_option, s, e)
                ));
            assert(verification::member_range(&right_option, s, e)
                <==> verification::node_member_range(&new_right, s, e));
            assert(verification::node_member_range(&new_right, s, e)
                <==> (
                    verification::member_range(&pivot.right, s, e)
                        || (s == verification::entry_start(&node.entry)
                            && e == verification::entry_end(&node.entry))
                        || verification::member_range(&node.right, s, e)
                ));
            assert(verification::node_member_range(&node, s, e)
                <==> (
                    verification::member_range_upto(&node.left, 129, s, e)
                        || (s == verification::entry_start(&node.entry)
                            && e == verification::entry_end(&node.entry))
                        || verification::member_range_upto(&node.right, 129, s, e)
                ));
            assert(verification::member_range_upto(&node.left, 129, s, e)
                <==> (
                    verification::member_range_upto(&pivot.left, 128, s, e)
                        || (s == verification::entry_start(&pivot.entry)
                            && e == verification::entry_end(&pivot.entry))
                        || verification::member_range_upto(&pivot.right, 128, s, e)
                ));
            verification::lemma_tree_ok_member_wide(&pivot.left, 128, s, e);
            verification::lemma_tree_ok_member_wide(&pivot.right, 128, s, e);
            verification::lemma_tree_ok_member_wide(&node.right, 129, s, e);
            assert((verification::member_range(&pivot.left, s, e)
                    == verification::member_range_upto(&pivot.left, 128, s, e))
                && (verification::member_range(&pivot.right, s, e)
                    == verification::member_range_upto(&pivot.right, 128, s, e))
                && (verification::member_range(&node.right, s, e)
                    == verification::member_range_upto(&node.right, 129, s, e)));
            assert((s == verification::entry_start(&pivot.entry)
                    && e == verification::entry_end(&pivot.entry))
                == (verification::own_start(&pivot) == s
                    && verification::own_end(&pivot) == e));
        };
    }
    created
}

#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            verification::node_fields_ok(&node),
            verification::tree_ok(&node.left),
            match &node.right {
                None => verification::tree_ok_node(&node),
                Some(pivot) => {
                    &&& verification::tree_local_struct(pivot)
                    &&& verification::abs_int(
                        (verification::height_of(&pivot.left) as int)
                            - (verification::height_of(&node.left) as int),
                    ) <= 1
                    &&& (pivot.height as nat)
                        >= (verification::height_of(&node.left) as nat) + 1
                },
            },
        ensures
            #[verifier::proof_note("vma_update_tree_summary")]
            verification::rotate_left_post(&node, &ret),
    )
)]
fn rotate_left<R, O>(node: Arc<VmaNode<R, O>>) -> Arc<VmaNode<R, O>> {
    let Some(pivot) = node.right.clone() else {
        return node;
    };
    #[cfg(verus_only)]
    proof! {
        assert(node.right == Some(pivot));
        assert(verification::node_fields_ok(&node));
        assert(verification::tree_ok(&node.left));
        assert(verification::tree_local_struct(&pivot));
        assert(verification::node_fields_ok(&pivot));
        assert(verification::tree_ok(&pivot.left));
        assert(verification::tree_ok(&pivot.right));
        assert(verification::entry_range_ok(&node.entry));
        assert(verification::abs_int(
            (verification::height_of(&pivot.left) as int)
                - (verification::height_of(&node.left) as int),
        ) <= 1);
        assert((pivot.height as nat)
            >= (verification::height_of(&node.left) as nat) + 1);
        verification::lemma_tree_ok_implies_struct(&pivot.left);
        verification::lemma_tree_ok_implies_struct(&pivot.right);
        verification::lemma_tree_ok_implies_struct(&node.left);
        verification::lemma_tree_ok_height_le_127(&pivot.left);
        verification::lemma_tree_ok_height_le_127(&pivot.right);
        verification::lemma_tree_ok_height_le_127(&node.left);
        assert(verification::tree_struct(&pivot.left));
        assert(verification::tree_struct(&pivot.right));
        assert(verification::tree_struct(&node.left));
        assert(verification::height_of(&pivot.left) <= 127);
        assert(verification::height_of(&pivot.right) <= 127);
        assert(verification::height_of(&node.left) <= 127);
        assert(match &node.left {
            None => true,
            Some(l) => l.last_end@ <= verification::own_start(&node),
        });
        assert(verification::entry_end(&node.entry) <= pivot.first_start@);
        assert(pivot.first_start@ <= verification::own_start(&pivot));
        assert(verification::entry_end(&node.entry)
            <= verification::entry_start(&pivot.entry));
        match &pivot.left {
            None => {
                assert(pivot.first_start@
                    == verification::own_start(&pivot));
                assert(verification::entry_end(&node.entry)
                    <= verification::entry_start(&pivot.entry));
            },
            Some(c) => {
                assert(pivot.first_start@ == c.first_start@);
                assert(verification::entry_end(&node.entry) <= c.first_start@);
                assert(c.first_start@ <= c.last_end@);
                assert(c.last_end@ <= verification::entry_start(&pivot.entry));
            },
        }
    }
    let new_left =
        VmaNode::with_children(node.entry.clone(), node.left.clone(), pivot.left.clone());
    #[cfg(verus_only)]
    proof! {
        assert(verification::with_children_post(
            &new_left, &node.entry, &node.left, &pivot.left,
        ));
        assert(new_left.left == node.left);
        assert(new_left.right == pivot.left);
        assert(verification::tree_ok(&new_left.left));
        assert(verification::tree_ok(&new_left.right));
        assert((new_left.height as nat) == 1 + verification::max_nat(
            verification::height_of(&node.left),
            verification::height_of(&pivot.left),
        ));
        assert(verification::left_height(&new_left)
            == verification::height_of(&new_left.left));
        assert(verification::right_height(&new_left)
            == verification::height_of(&new_left.right));
        assert((verification::height_of(&new_left.left) as nat)
            == verification::height_of(&node.left));
        assert((verification::height_of(&new_left.right) as nat)
            == verification::height_of(&pivot.left));
        assert(verification::abs_int(
            (verification::left_height(&new_left) as int)
                - (verification::right_height(&new_left) as int),
        ) <= 1);
        assert(verification::avl_ok(&new_left));
        assert(verification::tree_ok_node(&new_left));
    }
    let new_left_option = Some(new_left);
    #[cfg(verus_only)]
    proof! {
        verification::lemma_tree_ok_option_iff_node(&new_left_option);
        assert(verification::tree_ok(&new_left_option));
        verification::lemma_tree_ok_implies_struct(&new_left_option);
        verification::lemma_tree_ok_height_le_127(&new_left_option);
        assert(verification::tree_struct(&new_left_option));
        assert(verification::height_of(&new_left_option) <= 127);
        assert(verification::entry_range_ok(&pivot.entry));
        assert(new_left.last_end@ == match &pivot.left {
            None => verification::entry_end(&node.entry),
            Some(c) => c.last_end@,
        });
        assert(verification::entry_end(&node.entry)
            <= verification::entry_start(&pivot.entry));
        match &pivot.left {
            None => {
                assert(verification::entry_end(&node.entry)
                    <= verification::entry_start(&pivot.entry));
                assert(new_left.last_end@
                    <= verification::entry_start(&pivot.entry));
            },
            Some(c) => {
                assert(c.last_end@ <= verification::entry_start(&pivot.entry));
                assert(new_left.last_end@ == c.last_end@);
                assert(new_left.last_end@
                    <= verification::entry_start(&pivot.entry));
            },
        }
        match &new_left_option {
            None => {},
            Some(r) => {
                assert(r == new_left);
                assert(r.last_end@ <= verification::entry_start(&pivot.entry));
            },
        }
        assert(match &pivot.right {
            None => true,
            Some(r) => verification::entry_end(&pivot.entry) <= r.first_start@,
        });
    }
    let created = VmaNode::with_children(pivot.entry.clone(), new_left_option, pivot.right.clone());
    #[cfg(verus_only)]
    proof! {
        assert(verification::with_children_post(
            &created, &pivot.entry, &new_left_option, &pivot.right,
        ));
        assert(created.left == new_left_option);
        assert(created.right == pivot.right);
        assert((verification::height_of(&created.left) as nat)
            == 1 + verification::max_nat(
                verification::height_of(&node.left),
                verification::height_of(&pivot.left),
            ));
        assert((verification::height_of(&created.right) as nat)
            == verification::height_of(&pivot.right));
        assert(verification::tree_ok(&created.left));
        assert(verification::tree_ok(&created.right));
        assert(verification::tree_local_struct(&created));
        assert((created.height as nat) == 1 + verification::max_nat(
            1 + verification::max_nat(
                verification::height_of(&node.left),
                verification::height_of(&pivot.left),
            ),
            verification::height_of(&pivot.right),
        ));
        assert((verification::height_of(&created.left) as nat)
            == 1 + verification::max_nat(
                verification::height_of(&node.left),
                verification::height_of(&pivot.left),
            ));
        assert((verification::height_of(&created.right) as nat)
            == verification::height_of(&pivot.right));
        assert((verification::height_of(&new_left_option) as nat)
            == 1 + verification::max_nat(
                verification::height_of(&node.left),
                verification::height_of(&pivot.left),
            ));
        assert((node.height as nat) == 1 + verification::max_nat(
            verification::height_of(&node.left),
            verification::height_of(&node.right),
        ));
        assert((verification::height_of(&node.right) as nat)
            == (pivot.height as nat));
        assert((pivot.height as nat) == 1 + verification::max_nat(
            verification::height_of(&pivot.left),
            verification::height_of(&pivot.right),
        ));
        assert((verification::height_of(&node.left) as nat)
            <= (verification::height_of(&node.right) as nat));
        assert((verification::height_of(&pivot.left) as nat)
            <= (verification::height_of(&node.left) as nat) + 1);
        assert((verification::height_of(&pivot.left) as nat)
            <= (pivot.height as nat));
        assert((pivot.height as nat) <= (verification::height_of(&node.right) as nat));
        assert((verification::height_of(&node.right) as nat)
            == (pivot.height as nat));
        assert((created.height as nat) <= (node.height as nat));
        assert(created.first_start@ == match &new_left_option {
            None => verification::entry_start(&pivot.entry),
            Some(l) => l.first_start@,
        });
        assert(new_left_option is Some);
        assert(created.first_start@ == new_left.first_start@);
        assert(new_left.first_start@ == match &node.left {
            None => verification::entry_start(&node.entry),
            Some(l) => l.first_start@,
        });
        assert(node.first_start@ == match &node.left {
            None => verification::own_start(&node),
            Some(l) => l.first_start@,
        });
        assert(verification::own_start(&node)
            == verification::entry_start(&node.entry));
        assert(created.last_end@ == match &pivot.right {
            None => verification::entry_end(&pivot.entry),
            Some(r) => r.last_end@,
        });
        assert(pivot.last_end@ == match &pivot.right {
            None => verification::own_end(&pivot),
            Some(r) => r.last_end@,
        });
        assert(verification::own_end(&pivot)
            == verification::entry_end(&pivot.entry));
        assert(node.last_end@ == pivot.last_end@);
        assert(created.first_start@ == node.first_start@);
        assert(created.last_end@ == node.last_end@);
        if verification::abs_int(
            (verification::height_of(&pivot.right) as int)
                - ((1 + verification::max_nat(
                    verification::height_of(&node.left),
                    verification::height_of(&pivot.left),
                )) as int),
        ) <= 1 {
            assert(verification::left_height(&created)
                == verification::height_of(&created.left));
            assert(verification::right_height(&created)
                == verification::height_of(&created.right));
            assert((verification::left_height(&created) as nat)
                == 1 + verification::max_nat(
                    verification::height_of(&node.left),
                    verification::height_of(&pivot.left),
                ));
            assert((verification::right_height(&created) as nat)
                == verification::height_of(&pivot.right));
            assert(verification::avl_ok(&created));
            assert(verification::tree_ok_node(&created));
        }
        assert forall|s: int, e: int|
            verification::node_member_range(&created, s, e)
                <==> verification::node_member_range(&node, s, e)
        by {
            assert(verification::node_member_range(&created, s, e)
                <==> (
                    verification::member_range(&new_left_option, s, e)
                        || (s == verification::entry_start(&pivot.entry)
                            && e == verification::entry_end(&pivot.entry))
                        || verification::member_range(&pivot.right, s, e)
                ));
            assert(verification::member_range(&new_left_option, s, e)
                <==> verification::node_member_range(&new_left, s, e));
            assert(verification::node_member_range(&new_left, s, e)
                <==> (
                    verification::member_range(&node.left, s, e)
                        || (s == verification::entry_start(&node.entry)
                            && e == verification::entry_end(&node.entry))
                        || verification::member_range(&pivot.left, s, e)
                ));
            assert(verification::node_member_range(&node, s, e)
                <==> (
                    verification::member_range_upto(&node.left, 129, s, e)
                        || (s == verification::entry_start(&node.entry)
                            && e == verification::entry_end(&node.entry))
                        || verification::member_range_upto(&node.right, 129, s, e)
                ));
            assert(verification::member_range_upto(&node.right, 129, s, e)
                <==> (
                    verification::member_range_upto(&pivot.left, 128, s, e)
                        || (s == verification::entry_start(&pivot.entry)
                            && e == verification::entry_end(&pivot.entry))
                        || verification::member_range_upto(&pivot.right, 128, s, e)
                ));
            verification::lemma_tree_ok_member_wide(&node.left, 129, s, e);
            verification::lemma_tree_ok_member_wide(&pivot.left, 128, s, e);
            verification::lemma_tree_ok_member_wide(&pivot.right, 128, s, e);
            assert((verification::member_range(&node.left, s, e)
                    == verification::member_range_upto(&node.left, 129, s, e))
                && (verification::member_range(&pivot.left, s, e)
                    == verification::member_range_upto(&pivot.left, 128, s, e))
                && (verification::member_range(&pivot.right, s, e)
                    == verification::member_range_upto(&pivot.right, 128, s, e)));
            assert((s == verification::entry_start(&pivot.entry)
                    && e == verification::entry_end(&pivot.entry))
                == (verification::own_start(&pivot) == s
                    && verification::own_end(&pivot) == e));
        };
    }
    created
}

#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            verification::node_fields_ok(&node),
            verification::tree_ok(&node.left),
            verification::tree_ok(&node.right),
            verification::abs_int(
                (verification::left_height(&node) as int)
                    - (verification::right_height(&node) as int),
            ) <= 2,
            (verification::left_height(&node) as int)
                - (verification::right_height(&node) as int) > 1,
        ensures
            #[verifier::proof_note("vma_update_tree_summary")]
            verification::rebalance_post(&node, &ret),
    )
)]
fn rebalance_left_heavy<R, O>(node: Arc<VmaNode<R, O>>) -> Arc<VmaNode<R, O>> {
    #[cfg(verus_only)]
    proof! {
        assert((verification::left_height(&node) as int)
            - (verification::right_height(&node) as int) > 1);
        assert(verification::abs_int(
            (verification::left_height(&node) as int)
                - (verification::right_height(&node) as int),
        ) <= 2);
        assert(verification::left_height(&node) as int
            - verification::right_height(&node) as int == 2);
        assert(verification::left_height(&node)
            == verification::right_height(&node) + 2);
    }
    #[cfg(verus_only)]
    proof! {
        assert((verification::left_height(&node) as int)
                - (verification::right_height(&node) as int) > 1);
        assert(verification::left_height(&node) as int
            - verification::right_height(&node) as int == 2);
        assert(verification::left_height(&node)
            == verification::right_height(&node) + 2);
        assert(node.left is Some);
        verification::lemma_tree_ok_height_le_127(&node.left);
        verification::lemma_tree_ok_height_le_127(&node.right);
    }
    match node.left.as_ref() {
        Some(left) => {
            #[cfg(verus_only)]
            proof! {
                verification::lemma_tree_ok_option_iff_node(&node.left);
                assert(verification::tree_ok_node(left));
                assert(verification::tree_local_struct(left));
                assert(verification::node_fields_ok(left));
                assert(verification::avl_ok(left));
                assert(verification::height_ok(left));
                assert(verification::tree_ok(&left.left));
                assert(verification::tree_ok(&left.right));
                assert((left.height as nat)
                    == verification::height_of(&node.left));
                assert((left.height as nat)
                    == (verification::height_of(&node.right) as nat) + 2);
                assert((verification::left_height(left) as nat)
                    == verification::height_of(&left.left));
                assert((verification::right_height(left) as nat)
                    == verification::height_of(&left.right));
                assert((left.height as nat) == 1 + verification::max_nat(
                    verification::height_of(&left.left),
                    verification::height_of(&left.right),
                ));
            }
            let left_balance = balance_factor(left);
            if left_balance < 0 {
                #[cfg(verus_only)]
                proof! {
                    assert(left_balance < 0);
                    assert((left_balance as int) < 0);
                    assert(left_balance as int
                        == (verification::left_height(left) as int)
                            - (verification::right_height(left) as int));
                    assert(verification::right_height(left)
                        == verification::left_height(left) + 1);
                    assert((left.height as nat)
                        == (verification::height_of(&node.right) as nat) + 2);
                    assert((left.height as nat) == 1 + verification::max_nat(
                        verification::height_of(&left.left),
                        verification::height_of(&left.right),
                    ));
                    assert((verification::height_of(&left.right) as nat)
                        == (verification::height_of(&node.right) as nat) + 1);
                    assert((verification::height_of(&left.left) as nat)
                        == verification::height_of(&node.right));
                    assert(left.right is Some);
                    verification::lemma_tree_ok_option_iff_node(&left.right);
                    match &left.right {
                        None => {},
                        Some(q) => {
                            assert(verification::tree_ok_node(q));
                            assert(verification::tree_local_struct(q));
                            assert(verification::node_fields_ok(q));
                            assert(verification::avl_ok(q));
                            assert(verification::height_ok(q));
                            assert(verification::tree_ok(&q.left));
                            assert(verification::tree_ok(&q.right));
                            assert((q.height as nat)
                                == verification::height_of(&left.right));
                            assert((q.height as nat)
                                == (verification::height_of(&node.right) as nat) + 1);
                            assert((q.height as nat) == 1
                                + verification::max_nat(
                                    verification::height_of(&q.left),
                                    verification::height_of(&q.right),
                                ));
                            assert((verification::max_nat(
                                verification::height_of(&q.left),
                                verification::height_of(&q.right),
                            ) as nat)
                                == verification::height_of(&node.right));
                            assert(verification::abs_int(
                                (verification::height_of(&q.left) as int)
                                    - (verification::height_of(&left.left) as int),
                            ) <= 1);
                            assert((q.height as nat)
                                >= verification::height_of(&left.left) + 1);
                        },
                    }
                }
                let rotated = rotate_left(left.clone());
                #[cfg(verus_only)]
                proof! {
                    assert(verification::rotate_left_post(left, &rotated));
                    assert(verification::tree_local_struct(&rotated));
                    assert(verification::node_membership_same(left, &rotated));
                    assert(rotated.first_start@ == left.first_start@);
                    assert(rotated.last_end@ == left.last_end@);
                    assert((rotated.height as nat) <= (left.height as nat));
                    match &left.right {
                        None => {},
                        Some(q) => {
                            assert((verification::height_of(&rotated.left) as nat)
                                == 1 + verification::max_nat(
                                    verification::height_of(&left.left),
                                    verification::height_of(&q.left),
                                ));
                            assert((verification::height_of(&rotated.right) as nat)
                                == verification::height_of(&q.right));
                            assert((rotated.height as nat) == 1
                                + verification::max_nat(
                                    verification::height_of(&rotated.left),
                                    verification::height_of(&rotated.right),
                                ));
                            assert((verification::height_of(&left.left) as nat)
                                == verification::height_of(&node.right));
                            assert((verification::height_of(&q.left) as nat)
                                <= verification::height_of(&node.right));
                            assert((verification::height_of(&q.right) as nat)
                                <= verification::height_of(&node.right));
                            assert((verification::height_of(&q.left) as nat)
                                + 1 >= verification::height_of(&node.right));
                            assert((verification::height_of(&q.right) as nat)
                                + 1 >= verification::height_of(&node.right));
                            assert((verification::height_of(&rotated.left) as nat)
                                == (verification::height_of(&node.right) as nat) + 1);
                            assert((verification::height_of(&rotated.right) as nat)
                                <= verification::height_of(&node.right));
                            assert((verification::height_of(&rotated.right) as nat)
                                + 1 >= verification::height_of(&node.right));
                            assert((rotated.height as nat)
                                == (verification::height_of(&node.right) as nat) + 2);
                            assert((rotated.height as nat)
                                <= (left.height as nat));
                        },
                    }
                    verification::lemma_tree_ok_implies_struct(&rotated.left);
                    verification::lemma_tree_ok_implies_struct(&rotated.right);
                    verification::lemma_tree_ok_height_le_127(&rotated.left);
                    verification::lemma_tree_ok_height_le_127(&rotated.right);
                    assert(verification::tree_struct(&rotated.left));
                    assert(verification::tree_struct(&rotated.right));
                    assert(verification::height_of(&rotated.left) < 130);
                    assert(verification::height_of(&rotated.right) < 130);
                    verification::lemma_tree_struct_upto_reduce(&rotated.left, 130);
                    verification::lemma_tree_struct_upto_reduce(&rotated.right, 130);
                    assert(verification::tree_struct_node(&rotated));
                    assert(verification::tree_struct(&Some(rotated)));
                    assert((rotated.height as nat) <= 127);
                    assert(verification::entry_range_ok(&node.entry));
                    assert(rotated.last_end@ <= verification::own_start(&node));
                    assert(verification::entry_end(&node.entry)
                        <= verification::entry_start(&node.entry) + 0
                        || verification::entry_end(&node.entry)
                            <= verification::own_end(&node));
                    match &node.right {
                        None => {
                            assert(verification::entry_end(&node.entry)
                                <= verification::own_end(&node));
                        },
                        Some(r) => {
                            assert(verification::entry_end(&node.entry)
                                <= r.first_start@);
                        },
                    }
                    verification::lemma_tree_ok_implies_struct(&node.right);
                    verification::lemma_tree_ok_height_le_127(&node.right);
                    assert(verification::tree_struct(&node.right));
                    assert(verification::height_of(&node.right) <= 127);
                }
                let intermediate =
                    VmaNode::with_children(node.entry.clone(), Some(rotated), node.right.clone());
                #[cfg(verus_only)]
                proof! {
                    assert(verification::with_children_post(
                        &intermediate, &node.entry, &intermediate.left, &node.right,
                    ));
                    assert(intermediate.left is Some);
                    assert(intermediate.right == node.right);
                    assert(verification::tree_ok(&intermediate.right));
                    assert(verification::node_fields_ok(&intermediate));
                    assert((intermediate.height as nat) == 1
                        + verification::max_nat(
                            verification::height_of(&intermediate.left),
                            verification::height_of(&node.right),
                        ));
                    match &intermediate.left {
                        None => {},
                        Some(rot) => {
                            assert(verification::tree_local_struct(rot));
                            match &left.right {
                                None => {},
                                Some(q) => {
                                    assert((verification::height_of(&rot.left) as nat)
                                        == 1 + verification::max_nat(
                                            verification::height_of(&left.left),
                                            verification::height_of(&q.left),
                                        ));
                                    assert((verification::height_of(&rot.right) as nat)
                                        == verification::height_of(&q.right));
                                    assert((verification::height_of(&q.left) as nat)
                                        <= verification::height_of(&node.right));
                                    assert((verification::height_of(&q.right) as nat)
                                        <= verification::height_of(&node.right));
                                    assert((verification::height_of(&q.left) as nat)
                                        + 1 >= verification::height_of(&node.right));
                                    assert((verification::height_of(&q.right) as nat)
                                        + 1 >= verification::height_of(&node.right));
                                    assert((verification::height_of(&left.left) as nat)
                                        == verification::height_of(&node.right));
                                    assert((verification::height_of(&rot.left) as nat)
                                        == (verification::height_of(&node.right) as nat) + 1);
                                    assert((verification::height_of(&rot.right) as nat)
                                        + 1 >= verification::height_of(&node.right));
                                    assert(verification::abs_int(
                                        (verification::height_of(&rot.right) as int)
                                            - (verification::height_of(&node.right) as int),
                                    ) <= 1);
                                    assert(verification::abs_int(
                                        (verification::height_of(&rot.left) as int)
                                            - ((1 + verification::max_nat(
                                                verification::height_of(&rot.right),
                                                verification::height_of(&node.right),
                                            )) as int),
                                    ) <= 1);
                                    assert((rot.height as nat)
                                        == (verification::height_of(&node.right) as nat) + 2);
                                    assert((rot.height as nat)
                                        >= verification::height_of(&node.right) + 1);
                                    assert((intermediate.height as nat)
                                        == (rot.height as nat) + 1);
                                    assert((intermediate.height as nat)
                                        == (node.height as nat));
                                },
                            }
                        },
                    }
                    assert(verification::tree_struct(&intermediate.left));
                    assert(verification::height_of(&intermediate.left) < 129);
                    assert(verification::height_of(&node.left) < 129);
                    assert(verification::tree_ok(&node.left));
                    assert(verification::entry_start(&intermediate.entry)
                        == verification::entry_start(&node.entry));
                    assert(verification::entry_end(&intermediate.entry)
                        == verification::entry_end(&node.entry));
                    assert(match (&node.left, &intermediate.left) {
                        (Some(a), Some(b)) => verification::node_membership_same(a, b),
                        _ => false,
                    });
                    verification::lemma_replace_left_membership_same(&node, &intermediate);
                }
                let ret = rotate_right(intermediate);
                #[cfg(verus_only)]
                proof! {
                    assert(verification::rotate_right_post(&intermediate, &ret));
                    assert(ret.first_start@ == intermediate.first_start@);
                    assert(ret.last_end@ == intermediate.last_end@);
                    assert(intermediate.first_start@ == node.first_start@);
                    assert(intermediate.last_end@ == node.last_end@);
                    assert(ret.first_start@ == node.first_start@);
                    assert(ret.last_end@ == node.last_end@);
                    assert(verification::tree_ok_node(&ret));
                    assert((ret.height as nat) + 1 == (node.height as nat));
                    assert(verification::abs_int(
                        (verification::left_height(&node) as int)
                            - (verification::right_height(&node) as int),
                    ) == 2);
                    verification::lemma_membership_same_trans(&node, &intermediate, &ret);
                    assert(verification::node_membership_same(&node, &ret));
                    assert(verification::rebalance_post(&node, &ret));
                }
                ret
            } else {
                #[cfg(verus_only)]
                proof! {
                    assert(left_balance >= 0);
                    assert((verification::left_height(left) as nat)
                        == verification::height_of(&left.left));
                    assert((verification::right_height(left) as nat)
                        == verification::height_of(&left.right));
                    assert((verification::height_of(&left.left) as nat)
                        >= verification::height_of(&left.right));
                    assert(verification::max_nat(
                        verification::height_of(&left.left),
                        verification::height_of(&left.right),
                    ) == verification::height_of(&left.left));
                    assert((left.height as nat)
                        == 1 + verification::height_of(&left.left));
                    assert((verification::height_of(&left.left) as nat)
                        == (verification::height_of(&node.right) as nat) + 1);
                    assert((verification::height_of(&left.right) as nat)
                        == (verification::height_of(&node.right) as nat)
                        || (verification::height_of(&left.right) as nat)
                            == (verification::height_of(&node.right) as nat) + 1);
                    assert(verification::abs_int(
                        (verification::height_of(&left.right) as int)
                            - (verification::height_of(&node.right) as int),
                    ) <= 1);
                    assert((left.height as nat)
                        >= verification::height_of(&node.right) + 1);
                    assert(verification::abs_int(
                        (verification::height_of(&left.left) as int)
                            - ((1 + verification::max_nat(
                                verification::height_of(&left.right),
                                verification::height_of(&node.right),
                            )) as int),
                    ) <= 1);
                }
                let ret = rotate_right(node);
                #[cfg(verus_only)]
                proof! {
                    assert(verification::rotate_right_post(&node, &ret));
                    assert(verification::tree_ok_node(&ret));
                    assert(verification::node_membership_same(&node, &ret));
                    assert(ret.first_start@ == node.first_start@);
                    assert(ret.last_end@ == node.last_end@);
                    assert((ret.height as nat) == 1 + verification::max_nat(
                        verification::height_of(&left.left),
                        1 + verification::max_nat(
                            verification::height_of(&left.right),
                            verification::height_of(&node.right),
                        ),
                    ));
                    assert((ret.height as nat) <= (node.height as nat));
                    assert((ret.height as nat) == (node.height as nat)
                        || (ret.height as nat) + 1 == (node.height as nat));
                    assert(verification::abs_int(
                        (verification::left_height(&node) as int)
                            - (verification::right_height(&node) as int),
                    ) == 2);
                    assert(verification::rebalance_post(&node, &ret));
                }
                ret
            }
        }
        None => {
            #[cfg(verus_only)]
            proof! {
                assert(false);
            }
            node
        }
    }
}

#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            verification::node_fields_ok(&node),
            verification::tree_ok(&node.left),
            verification::tree_ok(&node.right),
            verification::abs_int(
                (verification::left_height(&node) as int)
                    - (verification::right_height(&node) as int),
            ) <= 2,
            (verification::left_height(&node) as int)
                - (verification::right_height(&node) as int) < -1,
        ensures
            #[verifier::proof_note("vma_update_tree_summary")]
            verification::rebalance_post(&node, &ret),
    )
)]
fn rebalance_right_heavy<R, O>(node: Arc<VmaNode<R, O>>) -> Arc<VmaNode<R, O>> {
    #[cfg(verus_only)]
    proof! {
        assert((verification::left_height(&node) as int)
            - (verification::right_height(&node) as int) < -1);
        assert(verification::abs_int(
            (verification::left_height(&node) as int)
                - (verification::right_height(&node) as int),
        ) <= 2);
        assert(verification::left_height(&node) as int
            - verification::right_height(&node) as int == -2);
        assert(verification::right_height(&node)
            == verification::left_height(&node) + 2);
    }
    #[cfg(verus_only)]
    proof! {
        assert((verification::left_height(&node) as int)
                - (verification::right_height(&node) as int) < -1);
        assert(verification::left_height(&node) as int
            - verification::right_height(&node) as int == -2);
        assert(verification::right_height(&node)
            == verification::left_height(&node) + 2);
        assert(node.right is Some);
        verification::lemma_tree_ok_height_le_127(&node.left);
        verification::lemma_tree_ok_height_le_127(&node.right);
    }
    match node.right.as_ref() {
        Some(right) => {
            #[cfg(verus_only)]
            proof! {
                verification::lemma_tree_ok_option_iff_node(&node.right);
                assert(verification::tree_ok_node(right));
                assert(verification::tree_local_struct(right));
                assert(verification::node_fields_ok(right));
                assert(verification::avl_ok(right));
                assert(verification::height_ok(right));
                assert(verification::tree_ok(&right.left));
                assert(verification::tree_ok(&right.right));
                assert((right.height as nat)
                    == verification::height_of(&node.right));
                assert((right.height as nat)
                    == (verification::height_of(&node.left) as nat) + 2);
                assert((verification::left_height(right) as nat)
                    == verification::height_of(&right.left));
                assert((verification::right_height(right) as nat)
                    == verification::height_of(&right.right));
                assert((right.height as nat) == 1 + verification::max_nat(
                    verification::height_of(&right.left),
                    verification::height_of(&right.right),
                ));
            }
            let right_balance = balance_factor(right);
            if right_balance > 0 {
                #[cfg(verus_only)]
                proof! {
                    assert(right_balance > 0);
                    assert((right_balance as int) > 0);
                    assert(right_balance as int
                        == (verification::left_height(right) as int)
                            - (verification::right_height(right) as int));
                    assert(verification::left_height(right)
                        == verification::right_height(right) + 1);
                    assert((right.height as nat)
                        == (verification::height_of(&node.left) as nat) + 2);
                    assert((right.height as nat) == 1 + verification::max_nat(
                        verification::height_of(&right.left),
                        verification::height_of(&right.right),
                    ));
                    assert((verification::height_of(&right.left) as nat)
                        == (verification::height_of(&node.left) as nat) + 1);
                    assert((verification::height_of(&right.right) as nat)
                        == verification::height_of(&node.left));
                    assert(right.left is Some);
                    verification::lemma_tree_ok_option_iff_node(&right.left);
                    match &right.left {
                        None => {},
                        Some(q) => {
                            assert(verification::tree_ok_node(q));
                            assert(verification::tree_local_struct(q));
                            assert(verification::node_fields_ok(q));
                            assert(verification::avl_ok(q));
                            assert(verification::height_ok(q));
                            assert(verification::tree_ok(&q.left));
                            assert(verification::tree_ok(&q.right));
                            assert((q.height as nat)
                                == verification::height_of(&right.left));
                            assert((q.height as nat)
                                == (verification::height_of(&node.left) as nat) + 1);
                            assert((q.height as nat) == 1
                                + verification::max_nat(
                                    verification::height_of(&q.left),
                                    verification::height_of(&q.right),
                                ));
                            assert((verification::max_nat(
                                verification::height_of(&q.left),
                                verification::height_of(&q.right),
                            ) as nat)
                                == verification::height_of(&node.left));
                            assert(verification::abs_int(
                                (verification::height_of(&q.right) as int)
                                    - (verification::height_of(&right.right) as int),
                            ) <= 1);
                            assert((q.height as nat)
                                >= verification::height_of(&right.right) + 1);
                        },
                    }
                }
                let rotated = rotate_right(right.clone());
                #[cfg(verus_only)]
                proof! {
                    assert(verification::rotate_right_post(right, &rotated));
                    assert(verification::tree_local_struct(&rotated));
                    assert(verification::node_membership_same(right, &rotated));
                    assert(rotated.first_start@ == right.first_start@);
                    assert(rotated.last_end@ == right.last_end@);
                    assert((rotated.height as nat) <= (right.height as nat));
                    match &right.left {
                        None => {},
                        Some(q) => {
                            assert((verification::height_of(&rotated.left) as nat)
                                == verification::height_of(&q.left));
                            assert((verification::height_of(&rotated.right) as nat)
                                == 1 + verification::max_nat(
                                    verification::height_of(&q.right),
                                    verification::height_of(&right.right),
                                ));
                            assert((rotated.height as nat) == 1
                                + verification::max_nat(
                                    verification::height_of(&rotated.left),
                                    verification::height_of(&rotated.right),
                                ));
                            assert((verification::height_of(&right.right) as nat)
                                == verification::height_of(&node.left));
                            assert((verification::height_of(&q.left) as nat)
                                <= verification::height_of(&node.left));
                            assert((verification::height_of(&q.right) as nat)
                                <= verification::height_of(&node.left));
                            assert((verification::height_of(&q.left) as nat)
                                + 1 >= verification::height_of(&node.left));
                            assert((verification::height_of(&q.right) as nat)
                                + 1 >= verification::height_of(&node.left));
                            assert((verification::height_of(&rotated.left) as nat)
                                <= verification::height_of(&node.left));
                            assert((verification::height_of(&rotated.left) as nat)
                                + 1 >= verification::height_of(&node.left));
                            assert((verification::height_of(&rotated.right) as nat)
                                == (verification::height_of(&node.left) as nat) + 1);
                            assert((rotated.height as nat)
                                == (verification::height_of(&node.left) as nat) + 2);
                            assert((rotated.height as nat)
                                <= (right.height as nat));
                        },
                    }
                    verification::lemma_tree_ok_implies_struct(&rotated.left);
                    verification::lemma_tree_ok_implies_struct(&rotated.right);
                    verification::lemma_tree_ok_height_le_127(&rotated.left);
                    verification::lemma_tree_ok_height_le_127(&rotated.right);
                    assert(verification::tree_struct(&rotated.left));
                    assert(verification::tree_struct(&rotated.right));
                    assert(verification::height_of(&rotated.left) < 130);
                    assert(verification::height_of(&rotated.right) < 130);
                    verification::lemma_tree_struct_upto_reduce(&rotated.left, 130);
                    verification::lemma_tree_struct_upto_reduce(&rotated.right, 130);
                    assert(verification::tree_struct_node(&rotated));
                    assert(verification::tree_struct(&Some(rotated)));
                    assert((rotated.height as nat) <= 127);
                    assert(verification::entry_range_ok(&node.entry));
                    match &node.left {
                        None => {},
                        Some(l) => {
                            assert(l.last_end@ <= verification::own_start(&node));
                        },
                    }
                    assert(verification::entry_end(&node.entry)
                        <= rotated.first_start@);
                    verification::lemma_tree_ok_implies_struct(&node.left);
                    verification::lemma_tree_ok_height_le_127(&node.left);
                    assert(verification::tree_struct(&node.left));
                    assert(verification::height_of(&node.left) <= 127);
                }
                let intermediate =
                    VmaNode::with_children(node.entry.clone(), node.left.clone(), Some(rotated));
                #[cfg(verus_only)]
                proof! {
                    assert(verification::with_children_post(
                        &intermediate, &node.entry, &node.left, &intermediate.right,
                    ));
                    assert(intermediate.right is Some);
                    assert(intermediate.left == node.left);
                    assert(verification::tree_ok(&intermediate.left));
                    assert(verification::node_fields_ok(&intermediate));
                    assert((intermediate.height as nat) == 1
                        + verification::max_nat(
                            verification::height_of(&node.left),
                            verification::height_of(&intermediate.right),
                        ));
                    match &intermediate.right {
                        None => {},
                        Some(rot) => {
                            assert(verification::tree_local_struct(rot));
                            match &right.left {
                                None => {},
                                Some(q) => {
                                    assert((verification::height_of(&rot.left) as nat)
                                        == verification::height_of(&q.left));
                                    assert((verification::height_of(&rot.right) as nat)
                                        == 1 + verification::max_nat(
                                            verification::height_of(&q.right),
                                            verification::height_of(&right.right),
                                        ));
                                    assert((verification::height_of(&q.left) as nat)
                                        <= verification::height_of(&node.left));
                                    assert((verification::height_of(&q.right) as nat)
                                        <= verification::height_of(&node.left));
                                    assert((verification::height_of(&q.left) as nat)
                                        + 1 >= verification::height_of(&node.left));
                                    assert((verification::height_of(&q.right) as nat)
                                        + 1 >= verification::height_of(&node.left));
                                    assert((verification::height_of(&right.right) as nat)
                                        == verification::height_of(&node.left));
                                    assert((verification::height_of(&rot.left) as nat)
                                        + 1 >= verification::height_of(&node.left));
                                    assert((verification::height_of(&rot.left) as nat)
                                        <= verification::height_of(&node.left));
                                    assert((verification::height_of(&rot.right) as nat)
                                        == (verification::height_of(&node.left) as nat) + 1);
                                    assert(verification::abs_int(
                                        (verification::height_of(&rot.left) as int)
                                            - (verification::height_of(&node.left) as int),
                                    ) <= 1);
                                    assert(verification::abs_int(
                                        (verification::height_of(&rot.right) as int)
                                            - ((1 + verification::max_nat(
                                                verification::height_of(&node.left),
                                                verification::height_of(&rot.left),
                                            )) as int),
                                    ) <= 1);
                                    assert((rot.height as nat)
                                        == (verification::height_of(&node.left) as nat) + 2);
                                    assert((rot.height as nat)
                                        >= verification::height_of(&node.left) + 1);
                                    assert((intermediate.height as nat)
                                        == (rot.height as nat) + 1);
                                    assert((intermediate.height as nat)
                                        == (node.height as nat));
                                },
                            }
                        },
                    }
                    assert(verification::tree_struct(&intermediate.right));
                    assert(verification::height_of(&intermediate.right) < 129);
                    assert(verification::height_of(&node.right) < 129);
                    assert(verification::tree_ok(&node.right));
                    assert(verification::entry_start(&intermediate.entry)
                        == verification::entry_start(&node.entry));
                    assert(verification::entry_end(&intermediate.entry)
                        == verification::entry_end(&node.entry));
                    assert(match (&node.right, &intermediate.right) {
                        (Some(a), Some(b)) => verification::node_membership_same(a, b),
                        _ => false,
                    });
                    verification::lemma_replace_right_membership_same(&node, &intermediate);
                }
                let ret = rotate_left(intermediate);
                #[cfg(verus_only)]
                proof! {
                    assert(verification::rotate_left_post(&intermediate, &ret));
                    assert(ret.first_start@ == intermediate.first_start@);
                    assert(ret.last_end@ == intermediate.last_end@);
                    assert(intermediate.first_start@ == node.first_start@);
                    assert(intermediate.last_end@ == node.last_end@);
                    assert(ret.first_start@ == node.first_start@);
                    assert(ret.last_end@ == node.last_end@);
                    assert(verification::tree_ok_node(&ret));
                    assert((ret.height as nat) + 1 == (node.height as nat));
                    assert(verification::abs_int(
                        (verification::left_height(&node) as int)
                            - (verification::right_height(&node) as int),
                    ) == 2);
                    verification::lemma_membership_same_trans(&node, &intermediate, &ret);
                    assert(verification::node_membership_same(&node, &ret));
                    assert(verification::rebalance_post(&node, &ret));
                }
                ret
            } else {
                #[cfg(verus_only)]
                proof! {
                    assert(right_balance <= 0);
                    assert((verification::left_height(right) as nat)
                        == verification::height_of(&right.left));
                    assert((verification::right_height(right) as nat)
                        == verification::height_of(&right.right));
                    assert((verification::height_of(&right.left) as nat)
                        <= verification::height_of(&right.right));
                    assert(verification::max_nat(
                        verification::height_of(&right.left),
                        verification::height_of(&right.right),
                    ) == verification::height_of(&right.right));
                    assert((right.height as nat)
                        == 1 + verification::height_of(&right.right));
                    assert((verification::height_of(&right.right) as nat)
                        == (verification::height_of(&node.left) as nat) + 1);
                    assert((verification::height_of(&right.left) as nat)
                        == (verification::height_of(&node.left) as nat)
                        || (verification::height_of(&right.left) as nat)
                            == (verification::height_of(&node.left) as nat) + 1);
                    assert(verification::abs_int(
                        (verification::height_of(&right.left) as int)
                            - (verification::height_of(&node.left) as int),
                    ) <= 1);
                    assert((right.height as nat)
                        >= verification::height_of(&node.left) + 1);
                    assert(verification::abs_int(
                        (verification::height_of(&right.right) as int)
                            - ((1 + verification::max_nat(
                                verification::height_of(&node.left),
                                verification::height_of(&right.left),
                            )) as int),
                    ) <= 1);
                }
                let ret = rotate_left(node);
                #[cfg(verus_only)]
                proof! {
                    assert(verification::rotate_left_post(&node, &ret));
                    assert(verification::tree_ok_node(&ret));
                    assert(verification::node_membership_same(&node, &ret));
                    assert(ret.first_start@ == node.first_start@);
                    assert(ret.last_end@ == node.last_end@);
                    assert((ret.height as nat) == 1 + verification::max_nat(
                        1 + verification::max_nat(
                            verification::height_of(&node.left),
                            verification::height_of(&right.left),
                        ),
                        verification::height_of(&right.right),
                    ));
                    assert((ret.height as nat) <= (node.height as nat));
                    assert((ret.height as nat) == (node.height as nat)
                        || (ret.height as nat) + 1 == (node.height as nat));
                    assert(verification::abs_int(
                        (verification::left_height(&node) as int)
                            - (verification::right_height(&node) as int),
                    ) == 2);
                    assert(verification::rebalance_post(&node, &ret));
                }
                ret
            }
        }
        None => {
            #[cfg(verus_only)]
            proof! {
                assert(false);
            }
            node
        }
    }
}

#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            verification::node_fields_ok(&node),
            verification::tree_ok(&node.left),
            verification::tree_ok(&node.right),
            verification::abs_int(
                (verification::left_height(&node) as int)
                    - (verification::right_height(&node) as int),
            ) <= 2,
        ensures
            #[verifier::proof_note("vma_update_tree_summary")]
            verification::rebalance_post(&node, &ret),
    )
)]
fn rebalance<R, O>(node: Arc<VmaNode<R, O>>) -> Arc<VmaNode<R, O>> {
    let balance = balance_factor(&node);
    #[cfg(verus_only)]
    proof! {
        assert(balance as int
            == (verification::left_height(&node) as int)
                - (verification::right_height(&node) as int));
        assert(verification::node_fields_ok(&node));
        assert(verification::height_ok(&node));
        assert((node.height as nat) == 1 + verification::max_nat(
            verification::height_of(&node.left),
            verification::height_of(&node.right),
        ));
        assert((verification::left_height(&node) as nat)
            == verification::height_of(&node.left));
        assert((verification::right_height(&node) as nat)
            == verification::height_of(&node.right));
        assert(verification::abs_int(
            (verification::left_height(&node) as int)
                - (verification::right_height(&node) as int),
        ) <= 2);
    }
    if balance > 1 {
        #[cfg(verus_only)]
        proof! {
            assert((balance as int) > 1);
            assert((verification::left_height(&node) as int)
                - (verification::right_height(&node) as int) > 1);
            assert(verification::abs_int(
                (verification::left_height(&node) as int)
                    - (verification::right_height(&node) as int),
            ) <= 2);
        }
        return rebalance_left_heavy(node);
    }
    if balance < -1 {
        #[cfg(verus_only)]
        proof! {
            assert((balance as int) < -1);
            assert((verification::left_height(&node) as int)
                - (verification::right_height(&node) as int) < -1);
            assert(verification::abs_int(
                (verification::left_height(&node) as int)
                    - (verification::right_height(&node) as int),
            ) <= 2);
        }
        return rebalance_right_heavy(node);
    }
    #[cfg(verus_only)]
    proof! {
        assert(-1 <= (balance as int) && (balance as int) <= 1);
        assert(verification::abs_int(
            (verification::left_height(&node) as int)
                - (verification::right_height(&node) as int),
        ) <= 1);
        verification::lemma_tree_ok_option_iff_node(&node.left);
        verification::lemma_tree_ok_option_iff_node(&node.right);
        assert(verification::tree_ok_node(&node));
        assert(verification::tree_ok_node(&node));
        assert(verification::node_membership_same(&node, &node));
        assert((node.height as nat) <= (node.height as nat));
        assert(verification::abs_int(
            (verification::left_height(&node) as int)
                - (verification::right_height(&node) as int),
        ) <= 1
            ==> (node.height as nat) == (node.height as nat));
        assert(verification::rebalance_post(&node, &node));
    }
    node
}

#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            verification::entry_range_ok(&entry),
            verification::tree_ok(&node),
        ensures
            #[verifier::proof_note("vma_update_tree_summary")]
            verification::insert_node_post(&node, &entry, ret),
            #[verifier::proof_note("vma_insert_nonoverlap")]
            verification::insert_node_post(&node, &entry, ret),
        decreases verification::height_of(&node),
    )
)]
fn insert_node<R, O>(
    node: Option<Arc<VmaNode<R, O>>>,
    entry: Arc<VmaEntry<R, O>>,
) -> Result<Arc<VmaNode<R, O>>, ()> {
    #[cfg(verus_only)]
    proof! {
        verification::lemma_tree_ok_unfold(&node);
    }
    let Some(current) = node.as_ref() else {
        let root = VmaNode::new(entry);
        #[cfg(verus_only)]
        proof! {
            assert(verification::with_children_post(&root, &entry, &None, &None));
            assert(verification::tree_ok_node(&root));
            assert(verification::height_of(&node) == 0);
            assert((root.height as nat) == 1);
            assert(!verification::overlaps_tree(
                &node,
                verification::entry_start(&entry),
                verification::entry_end(&entry),
            ));
            assert(root.first_start@ == verification::entry_start(&entry));
            assert(root.last_end@ == verification::entry_end(&entry));
            assert(verification::entry_start(&entry)
                < verification::entry_end(&entry));
            assert(verification::node_member_range(&root, 0, 0)
                == false);
            assert forall|s: int, e: int|
                verification::node_member_range(&root, s, e) <==> (
                    verification::member_range(&node, s, e)
                        || (s == verification::entry_start(&entry)
                            && e == verification::entry_end(&entry))
                )
            by {
                assert(!verification::member_range(&node, s, e));
                assert(verification::member_range::<R, O>(&None, s, e) == false);
                assert(verification::node_member_range(&root, s, e)
                    <==> (verification::own_start(&root) == s
                        && verification::own_end(&root) == e));
                assert(verification::own_start(&root)
                    == verification::entry_start(&entry));
                assert(verification::own_end(&root)
                    == verification::entry_end(&entry));
            };
            assert(verification::insert_success_post(&node, &entry, &root));
        }
        return Ok(root);
    };
    #[cfg(verus_only)]
    proof! {
        assert(verification::tree_ok_node(current));
        assert(verification::tree_local_struct(current));
        assert(verification::node_fields_ok(current));
        assert(verification::avl_ok(current));
        assert(verification::tree_ok(&current.left));
        assert(verification::tree_ok(&current.right));
        assert(verification::entry_range_ok(&current.entry));
        verification::lemma_tree_ok_height_le_127(&current.left);
        verification::lemma_tree_ok_height_le_127(&current.right);
        assert(verification::height_of(&current.left) <= 127);
        assert(verification::height_of(&current.right) <= 127);
        assert((verification::left_height(current) as nat)
            == verification::height_of(&current.left));
        assert((verification::right_height(current) as nat)
            == verification::height_of(&current.right));
        assert(verification::height_ok(current));
        assert((current.height as nat) == 1 + verification::max_nat(
            verification::height_of(&current.left),
            verification::height_of(&current.right),
        ));
    }
    let entry_end_value = entry.snapshot.range.end.as_usize();
    let current_start_value = current.entry.snapshot.range.start.as_usize();
    if entry_end_value <= current_start_value {
        #[cfg(verus_only)]
        proof! {
            assert((entry_end_value as int)
                == verification::entry_end(&entry));
            assert((current_start_value as int)
                == verification::own_start(current));
            assert(verification::entry_end(&entry)
                <= verification::own_start(current));
            assert(verification::entry_start(&entry)
                < verification::entry_end(&entry));
            assert(verification::entry_end(&entry)
                <= verification::entry_start(&current.entry));
        }
        let left_option = current.left.clone();
        #[cfg(verus_only)]
        proof! {
            assert(left_option == current.left);
            assert(verification::tree_ok(&left_option));
        }
        let left_result = insert_node(left_option, entry);
        let left = match left_result {
            Ok(left) => left,
            Err(()) => {
                #[cfg(verus_only)]
                proof! {
                    assert(verification::overlaps_tree(
                        &current.left,
                        verification::entry_start(&entry),
                        verification::entry_end(&entry),
                    ));
                    verification::lemma_overlaps_tree_wide(
                        &current.left,
                        verification::entry_start(&entry),
                        verification::entry_end(&entry),
                    );
                    assert(verification::overlaps_tree_upto(
                        &current.left,
                        129,
                        verification::entry_start(&entry),
                        verification::entry_end(&entry),
                    ));
                    assert(verification::overlaps_tree(
                        &node,
                        verification::entry_start(&entry),
                        verification::entry_end(&entry),
                    ));
                }
                return Err(());
            }
        };
        #[cfg(verus_only)]
        proof! {
            assert(verification::insert_success_post(&current.left, &entry, &left));
            assert(verification::tree_ok_node(&left));
            assert(verification::height_of(&current.left)
                <= (left.height as nat));
            assert((left.height as nat)
                <= verification::height_of(&current.left) + 1);
            assert(verification::overlaps_tree(
                &current.left,
                verification::entry_start(&entry),
                verification::entry_end(&entry),
            ) == false);
            let left_opt = Some(left.clone());
            verification::lemma_tree_ok_option_iff_node(&left_opt);
            assert(verification::tree_ok(&left_opt));
            verification::lemma_tree_ok_implies_struct(&left_opt);
            verification::lemma_tree_ok_height_le_127(&left_opt);
            assert(verification::tree_struct(&Some(left)));
            assert(verification::height_of(&Some(left)) <= 127);
            verification::lemma_tree_ok_implies_struct(&current.right);
            assert(verification::tree_struct(&current.right));
            assert(verification::height_of(&current.right) <= 127);
            assert(match &current.right {
                None => true,
                Some(right) => verification::entry_end(&current.entry)
                    <= right.first_start@,
            });
            assert(left.last_end@ == verification::inserted_last_end(
                &current.left,
                &entry,
            ));
            match &current.left {
                None => {
                    assert(left.last_end@ == verification::entry_end(&entry));
                },
                Some(old_left) => {
                    assert(left.last_end@ == verification::max_int(
                        old_left.last_end@,
                        verification::entry_end(&entry),
                    ));
                    assert(old_left.last_end@
                        <= verification::own_start(current));
                },
            }
            assert(left.last_end@ <= verification::entry_start(&current.entry));
        }
        let new_node =
            VmaNode::with_children(current.entry.clone(), Some(left), current.right.clone());
        #[cfg(verus_only)]
        proof! {
            assert(verification::with_children_post(
                &new_node,
                &current.entry,
                &new_node.left,
                &new_node.right,
            ));
            assert(new_node.left is Some);
            assert(new_node.right == current.right);
            verification::lemma_tree_ok_option_iff_node(&new_node.left);
            assert(verification::tree_ok(&new_node.left));
            assert(verification::tree_ok(&new_node.right));
            assert((new_node.height as nat) == 1 + verification::max_nat(
                verification::height_of(&new_node.left),
                verification::height_of(&new_node.right),
            ));
            assert((verification::left_height(&new_node) as nat)
                == verification::height_of(&new_node.left));
            assert((verification::right_height(&new_node) as nat)
                == verification::height_of(&new_node.right));
            assert(verification::height_of(&new_node.left)
                >= verification::height_of(&current.left));
            assert(verification::height_of(&new_node.left)
                <= verification::height_of(&current.left) + 1);
            assert((verification::height_of(&new_node.right) as nat)
                == verification::height_of(&current.right));
            assert(verification::abs_int(
                (verification::left_height(current) as int)
                    - (verification::right_height(current) as int),
            ) <= 1);
            assert(verification::abs_int(
                (verification::left_height(&new_node) as int)
                    - (verification::right_height(&new_node) as int),
            ) <= 2);
            assert((new_node.height as nat) >= (current.height as nat));
            assert((new_node.height as nat) <= (current.height as nat) + 1);
        }
        let ret = rebalance(new_node);
        #[cfg(verus_only)]
        proof! {
            assert(verification::rebalance_post(&new_node, &ret));
            assert(verification::tree_ok_node(&ret));
            assert(verification::node_membership_same(&new_node, &ret));
            assert(ret.first_start@ == new_node.first_start@);
            assert(ret.last_end@ == new_node.last_end@);
            assert((ret.height as nat) <= (new_node.height as nat));
            assert((ret.height as nat) == (new_node.height as nat)
                || (ret.height as nat) + 1 == (new_node.height as nat));
            assert((new_node.height as nat) == (current.height as nat)
                || (new_node.height as nat) == (current.height as nat) + 1);
            assert((ret.height as nat) >= (current.height as nat));
            assert((ret.height as nat) <= (current.height as nat) + 1);
            assert(ret.first_start@ == verification::inserted_first_start(
                &node,
                &entry,
            ));
            assert(ret.last_end@ == verification::inserted_last_end(
                &node,
                &entry,
            ));
            verification::lemma_tree_ok_node_member_decompose(current);
            assert forall|s: int, e: int|
                verification::node_member_range(&ret, s, e) <==> (
                    verification::member_range(&node, s, e)
                        || (s == verification::entry_start(&entry)
                            && e == verification::entry_end(&entry))
                )
            by {
                assert(verification::node_member_range(&ret, s, e)
                    <==> verification::node_member_range(&new_node, s, e));
                assert(verification::node_member_range(&new_node, s, e)
                    <==> (
                        verification::member_range(&new_node.left, s, e)
                            || (s == verification::entry_start(&current.entry)
                                && e == verification::entry_end(&current.entry))
                            || verification::member_range(&new_node.right, s, e)
                    ));
                assert(verification::member_range(&new_node.left, s, e)
                    <==> verification::node_member_range(&left, s, e));
                assert(verification::member_range(&new_node.right, s, e)
                    <==> verification::member_range(&current.right, s, e));
                assert(verification::node_member_range(&left, s, e)
                    <==> (
                        verification::member_range(&current.left, s, e)
                            || (s == verification::entry_start(&entry)
                                && e == verification::entry_end(&entry))
                    ));
                assert(verification::member_range(&node, s, e)
                    <==> verification::node_member_range(current, s, e));
                assert(verification::node_member_range(current, s, e)
                    <==> (
                        verification::member_range(&current.left, s, e)
                            || (s == verification::entry_start(&current.entry)
                                && e == verification::entry_end(&current.entry))
                            || verification::member_range(&current.right, s, e)
                    ));
            };
            assert(!verification::overlaps_tree(
                &current.left,
                verification::entry_start(&entry),
                verification::entry_end(&entry),
            ));
            verification::lemma_overlaps_tree_wide(
                &current.left,
                verification::entry_start(&entry),
                verification::entry_end(&entry),
            );
            match &current.right {
                None => {
                    assert(!verification::overlaps_tree(
                        &current.right,
                        verification::entry_start(&entry),
                        verification::entry_end(&entry),
                    ));
                },
                Some(right_node) => {
                    assert(verification::entry_end(&entry) <= right_node.first_start@);
                    assert(verification::entry_end(&entry)
                        <= verification::first_start_of(&current.right));
                    verification::lemma_no_overlap_before_first(
                        &current.right,
                        verification::entry_start(&entry),
                        verification::entry_end(&entry),
                    );
                    assert(!verification::overlaps_tree(
                        &current.right,
                        verification::entry_start(&entry),
                        verification::entry_end(&entry),
                    ));
                },
            }
            verification::lemma_overlaps_tree_wide(
                &current.right,
                verification::entry_start(&entry),
                verification::entry_end(&entry),
            );
            assert(!(verification::entry_start(&entry)
                < verification::own_end(&current)
                && verification::own_start(&current)
                    < verification::entry_end(&entry)));
            assert(!verification::overlaps_tree(
                &node,
                verification::entry_start(&entry),
                verification::entry_end(&entry),
            ));
            assert(verification::insert_success_post(&node, &entry, &ret));
        }
        return Ok(ret);
    }
    let entry_start_value = entry.snapshot.range.start.as_usize();
    let current_end_value = current.entry.snapshot.range.end.as_usize();
    if entry_start_value >= current_end_value {
        #[cfg(verus_only)]
        proof! {
            assert((entry_start_value as int)
                == verification::entry_start(&entry));
            assert((current_end_value as int)
                == verification::own_end(current));
            assert(verification::entry_start(&entry)
                >= verification::own_end(current));
            assert(verification::entry_start(&entry)
                < verification::entry_end(&entry));
            assert(verification::entry_start(&entry)
                >= verification::entry_end(&current.entry));
        }
        let right_option = current.right.clone();
        #[cfg(verus_only)]
        proof! {
            assert(right_option == current.right);
            assert(verification::tree_ok(&right_option));
        }
        let right_result = insert_node(right_option, entry);
        let right = match right_result {
            Ok(right) => right,
            Err(()) => {
                #[cfg(verus_only)]
                proof! {
                    assert(verification::overlaps_tree(
                        &current.right,
                        verification::entry_start(&entry),
                        verification::entry_end(&entry),
                    ));
                    verification::lemma_overlaps_tree_wide(
                        &current.right,
                        verification::entry_start(&entry),
                        verification::entry_end(&entry),
                    );
                    assert(verification::overlaps_tree_upto(
                        &current.right,
                        129,
                        verification::entry_start(&entry),
                        verification::entry_end(&entry),
                    ));
                    assert(verification::overlaps_tree(
                        &node,
                        verification::entry_start(&entry),
                        verification::entry_end(&entry),
                    ));
                }
                return Err(());
            }
        };
        #[cfg(verus_only)]
        proof! {
            assert(verification::insert_success_post(&current.right, &entry, &right));
            assert(verification::tree_ok_node(&right));
            assert(verification::height_of(&current.right)
                <= (right.height as nat));
            assert((right.height as nat)
                <= verification::height_of(&current.right) + 1);
            let right_opt = Some(right.clone());
            verification::lemma_tree_ok_option_iff_node(&right_opt);
            assert(verification::tree_ok(&right_opt));
            verification::lemma_tree_ok_implies_struct(&right_opt);
            verification::lemma_tree_ok_height_le_127(&right_opt);
            assert(verification::tree_struct(&Some(right)));
            assert(verification::height_of(&Some(right)) <= 127);
            verification::lemma_tree_ok_implies_struct(&current.left);
            assert(verification::tree_struct(&current.left));
            assert(verification::height_of(&current.left) <= 127);
            assert(match &current.left {
                None => true,
                Some(left) => left.last_end@ <= verification::own_start(current),
            });
            assert(right.first_start@ == verification::inserted_first_start(
                &current.right,
                &entry,
            ));
            match &current.right {
                None => {
                    assert(right.first_start@ == verification::entry_start(&entry));
                },
                Some(old_right) => {
                    assert(right.first_start@ == verification::min_int(
                        old_right.first_start@,
                        verification::entry_start(&entry),
                    ));
                    assert(verification::entry_end(&current.entry)
                        <= old_right.first_start@);
                },
            }
            assert(verification::entry_end(&current.entry)
                <= right.first_start@);
        }
        let new_node =
            VmaNode::with_children(current.entry.clone(), current.left.clone(), Some(right));
        #[cfg(verus_only)]
        proof! {
            assert(verification::with_children_post(
                &new_node,
                &current.entry,
                &new_node.left,
                &new_node.right,
            ));
            assert(new_node.right is Some);
            assert(new_node.left == current.left);
            verification::lemma_tree_ok_option_iff_node(&new_node.right);
            assert(verification::tree_ok(&new_node.left));
            assert(verification::tree_ok(&new_node.right));
            assert((new_node.height as nat) == 1 + verification::max_nat(
                verification::height_of(&new_node.left),
                verification::height_of(&new_node.right),
            ));
            assert((verification::left_height(&new_node) as nat)
                == verification::height_of(&new_node.left));
            assert((verification::right_height(&new_node) as nat)
                == verification::height_of(&new_node.right));
            assert((verification::height_of(&new_node.left) as nat)
                == verification::height_of(&current.left));
            assert(verification::height_of(&new_node.right)
                >= verification::height_of(&current.right));
            assert(verification::height_of(&new_node.right)
                <= verification::height_of(&current.right) + 1);
            assert(verification::abs_int(
                (verification::left_height(current) as int)
                    - (verification::right_height(current) as int),
            ) <= 1);
            assert(verification::abs_int(
                (verification::left_height(&new_node) as int)
                    - (verification::right_height(&new_node) as int),
            ) <= 2);
            assert((new_node.height as nat) >= (current.height as nat));
            assert((new_node.height as nat) <= (current.height as nat) + 1);
        }
        let ret = rebalance(new_node);
        #[cfg(verus_only)]
        proof! {
            assert(verification::rebalance_post(&new_node, &ret));
            assert(verification::tree_ok_node(&ret));
            assert(verification::node_membership_same(&new_node, &ret));
            assert(ret.first_start@ == new_node.first_start@);
            assert(ret.last_end@ == new_node.last_end@);
            assert((ret.height as nat) <= (new_node.height as nat));
            assert((ret.height as nat) == (new_node.height as nat)
                || (ret.height as nat) + 1 == (new_node.height as nat));
            assert((new_node.height as nat) == (current.height as nat)
                || (new_node.height as nat) == (current.height as nat) + 1);
            assert((ret.height as nat) >= (current.height as nat));
            assert((ret.height as nat) <= (current.height as nat) + 1);
            assert(ret.first_start@ == verification::inserted_first_start(
                &node,
                &entry,
            ));
            assert(ret.last_end@ == verification::inserted_last_end(
                &node,
                &entry,
            ));
            verification::lemma_tree_ok_node_member_decompose(current);
            assert forall|s: int, e: int|
                verification::node_member_range(&ret, s, e) <==> (
                    verification::member_range(&node, s, e)
                        || (s == verification::entry_start(&entry)
                            && e == verification::entry_end(&entry))
                )
            by {
                assert(verification::node_member_range(&ret, s, e)
                    <==> verification::node_member_range(&new_node, s, e));
                assert(verification::node_member_range(&new_node, s, e)
                    <==> (
                        verification::member_range(&new_node.left, s, e)
                            || (s == verification::entry_start(&current.entry)
                                && e == verification::entry_end(&current.entry))
                            || verification::member_range(&new_node.right, s, e)
                    ));
                assert(verification::member_range(&new_node.left, s, e)
                    <==> verification::member_range(&current.left, s, e));
                assert(verification::member_range(&new_node.right, s, e)
                    <==> verification::node_member_range(&right, s, e));
                assert(verification::node_member_range(&right, s, e)
                    <==> (
                        verification::member_range(&current.right, s, e)
                            || (s == verification::entry_start(&entry)
                                && e == verification::entry_end(&entry))
                    ));
                assert(verification::member_range(&node, s, e)
                    <==> verification::node_member_range(current, s, e));
                assert(verification::node_member_range(current, s, e)
                    <==> (
                        verification::member_range(&current.left, s, e)
                            || (s == verification::entry_start(&current.entry)
                                && e == verification::entry_end(&current.entry))
                            || verification::member_range(&current.right, s, e)
                    ));
            };
            assert(!verification::overlaps_tree(
                &current.right,
                verification::entry_start(&entry),
                verification::entry_end(&entry),
            ));
            verification::lemma_overlaps_tree_wide(
                &current.right,
                verification::entry_start(&entry),
                verification::entry_end(&entry),
            );
            match &current.left {
                None => {
                    assert(!verification::overlaps_tree(
                        &current.left,
                        verification::entry_start(&entry),
                        verification::entry_end(&entry),
                    ));
                },
                Some(left_node) => {
                    assert(left_node.last_end@ <= verification::own_start(&current));
                    assert(verification::last_end_of(&current.left)
                        <= verification::own_start(&current));
                    assert(verification::last_end_of(&current.left)
                        <= verification::entry_start(&entry));
                    verification::lemma_no_overlap_after_last(
                        &current.left,
                        verification::entry_start(&entry),
                        verification::entry_end(&entry),
                    );
                    assert(!verification::overlaps_tree(
                        &current.left,
                        verification::entry_start(&entry),
                        verification::entry_end(&entry),
                    ));
                },
            }
            verification::lemma_overlaps_tree_wide(
                &current.left,
                verification::entry_start(&entry),
                verification::entry_end(&entry),
            );
            assert(!(verification::entry_start(&entry)
                < verification::own_end(&current)
                && verification::own_start(&current)
                    < verification::entry_end(&entry)));
            assert(!verification::overlaps_tree(
                &node,
                verification::entry_start(&entry),
                verification::entry_end(&entry),
            ));
            assert(verification::insert_success_post(&node, &entry, &ret));
        }
        return Ok(ret);
    }
    #[cfg(verus_only)]
    proof! {
        assert((entry_end_value as int)
            == verification::entry_end(&entry));
        assert((entry_start_value as int)
            == verification::entry_start(&entry));
        assert((current_start_value as int)
            == verification::own_start(current));
        assert((current_end_value as int)
            == verification::own_end(current));
        assert(verification::entry_end(&entry)
            > verification::own_start(current));
        assert(verification::entry_start(&entry)
            < verification::own_end(current));
        assert(verification::entry_start(&entry)
            < verification::entry_end(&current.entry));
        assert(verification::entry_start(&current.entry)
            < verification::entry_end(&entry));
        assert(verification::overlaps_tree(
            &node,
            verification::entry_start(&entry),
            verification::entry_end(&entry),
        ));
    }
    Err(())
}

#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            verification::tree_ok_node(&node),
        ensures
            #[verifier::proof_note("vma_update_tree_summary")]
            verification::remove_min_post(&node, &ret.0, &ret.1),
            #[verifier::proof_note("vma_remove_preserves_set")]
            verification::remove_min_post(&node, &ret.0, &ret.1),
        decreases (node.height as nat),
    )
)]
fn remove_min<R, O>(node: Arc<VmaNode<R, O>>) -> RemoveMinResult<R, O> {
    #[cfg(verus_only)]
    proof! {
        assert(verification::tree_local_struct(&node));
        assert(verification::node_fields_ok(&node));
        assert(verification::avl_ok(&node));
        assert(verification::tree_ok(&node.left));
        assert(verification::tree_ok(&node.right));
        assert(verification::entry_range_ok(&node.entry));
        assert(verification::height_ok(&node));
        assert((node.height as nat) == 1 + verification::max_nat(
            verification::height_of(&node.left),
            verification::height_of(&node.right),
        ));
        verification::lemma_tree_ok_height_le_127(&node.left);
        verification::lemma_tree_ok_height_le_127(&node.right);
        assert(verification::height_of(&node.left) <= 127);
        assert(verification::height_of(&node.right) <= 127);
    }
    let Some(left) = node.left.as_ref() else {
        let new_root = node.right.clone();
        #[cfg(verus_only)]
        proof! {
            assert(node.left is None);
            assert(new_root == node.right);
            assert(verification::tree_ok(&new_root));
            verification::lemma_tree_ok_option_iff_node(&new_root);
            verification::lemma_tree_ok_height_le_127(&node.right);
            assert(verification::first_start_ok(&node));
            assert(node.first_start@ == verification::own_start(&node));
            assert(verification::own_start(&node) == node.first_start@);
            assert(verification::node_member_range(
                &node,
                verification::own_start(&node),
                verification::own_end(&node),
            ));
            assert(verification::height_of(&new_root)
                == verification::height_of(&node.right));
            assert((node.height as nat) == 1 + verification::height_of(&node.right));
            assert(verification::height_of(&new_root) <= (node.height as nat));
            assert(verification::height_of(&new_root) + 1 >= (node.height as nat));
            match &new_root {
                None => {},
                Some(right) => {
                    assert(verification::tree_ok_node(right));
                    assert(verification::right_boundary_ok(&node));
                    assert(verification::own_end(&node) <= right.first_start@);
                    assert(verification::own_end(&node)
                        == verification::entry_end(&node.entry));
                    assert(verification::own_start(&node)
                        < verification::own_end(&node));
                    assert(node.first_start@ <= verification::own_start(&node));
                    assert(node.first_start@ <= right.first_start@);
                    assert(verification::last_end_ok(&node));
                    assert(node.last_end@ == right.last_end@);
                    assert(right.last_end@ <= node.last_end@);
                },
            }
            if verification::member_range(
                &new_root,
                verification::own_start(&node),
                verification::own_end(&node),
            ) {
                verification::lemma_member_range_bounds(
                    &new_root,
                    verification::own_start(&node),
                    verification::own_end(&node),
                );
                match &new_root {
                    None => {},
                    Some(right) => {
                        assert(verification::first_start_of(&new_root)
                            == right.first_start@);
                        assert(right.first_start@ <= verification::own_start(&node));
                        assert(verification::right_boundary_ok(&node));
                        assert(verification::own_end(&node) <= right.first_start@);
                    },
                }
                assert(verification::own_start(&node)
                    < verification::own_end(&node));
                assert(false);
            }
            assert(!verification::member_range(
                &new_root,
                verification::own_start(&node),
                verification::own_end(&node),
            ));
            assert forall|s: int, e: int|
                verification::node_member_range(&node, s, e) <==> (
                    verification::member_range(&new_root, s, e)
                        || (s == verification::entry_start(&node.entry)
                            && e == verification::entry_end(&node.entry))
                )
            by {
                verification::lemma_tree_ok_member_wide(&node.right, 129, s, e);
                assert(node.left is None);
                assert(!verification::member_range_upto(&node.left, 129, s, e));
                assert(verification::node_member_range(&node, s, e)
                    <==> (
                        (s == verification::own_start(&node)
                            && e == verification::own_end(&node))
                            || verification::member_range_upto(
                                &node.right, 129, s, e,
                            )
                    ));
                assert(verification::member_range_upto(&node.right, 129, s, e)
                    <==> verification::member_range(&node.right, s, e));
                assert(verification::member_range(&new_root, s, e)
                    <==> verification::member_range(&node.right, s, e));
                assert(verification::own_start(&node)
                    == verification::entry_start(&node.entry));
                assert(verification::own_end(&node)
                    == verification::entry_end(&node.entry));
            };
            assert(verification::remove_min_post(&node, &new_root, &node));
        }
        return (new_root, node);
    };
    #[cfg(verus_only)]
    proof! {
        verification::lemma_tree_ok_option_iff_node(&node.left);
        assert(verification::tree_ok_node(left));
        assert(verification::node_fields_ok(left));
        assert(verification::tree_ok(&left.left));
        assert(verification::tree_ok(&left.right));
        assert(left.last_end@ <= verification::own_start(&node));
        assert(verification::tree_ok_node(left));
    }
    let left_arc = left.clone();
    let (new_left, minimum) = remove_min(left_arc);
    #[cfg(verus_only)]
    proof! {
        assert(verification::remove_min_post(left, &new_left, &minimum));
        assert(verification::tree_ok_node(&minimum));
        assert(minimum.left is None);
        assert(verification::own_start(&minimum) == left.first_start@);
        assert(verification::node_member_range(
            left,
            verification::own_start(&minimum),
            verification::own_end(&minimum),
        ));
        assert(verification::own_start(&minimum) == verification::entry_start(&minimum.entry));
        assert(verification::own_end(&minimum) == verification::entry_end(&minimum.entry));
        assert(verification::node_fields_ok(&minimum));
        assert(verification::own_start(&minimum) < verification::own_end(&minimum));
        verification::lemma_tree_ok_option_iff_node(&new_left);
        assert(verification::tree_ok(&new_left));
        verification::lemma_tree_ok_implies_struct(&new_left);
        verification::lemma_tree_ok_height_le_127(&new_left);
        assert(verification::tree_struct(&new_left));
        assert(verification::height_of(&new_left) <= 127);
        assert(verification::height_of(&new_left)
            <= (left.height as nat));
        assert(verification::height_of(&new_left) + 1 >= (left.height as nat));
        assert((left.height as nat) == verification::height_of(&node.left));
        verification::lemma_tree_ok_implies_struct(&node.right);
        verification::lemma_tree_ok_height_le_127(&node.right);
        assert(verification::tree_struct(&node.right));
        assert(verification::height_of(&node.right) <= 127);
        match &new_left {
            None => {},
            Some(new_left_node) => {
                assert(verification::tree_ok_node(new_left_node));
                assert(new_left_node.last_end@ <= left.last_end@);
                assert(left.last_end@ <= verification::own_start(&node));
                assert(new_left_node.last_end@ <= verification::own_start(&node));
            },
        }
        assert(match &new_left {
            None => true,
            Some(new_left_node) => new_left_node.last_end@
                <= verification::own_start(&node),
        });
        assert(verification::right_boundary_ok(&node));
        assert(verification::entry_range_ok(&node.entry));
        assert(verification::entry_range_ok(&node.entry));
    }
    let rebuilt = VmaNode::with_children(node.entry.clone(), new_left, node.right.clone());
    #[cfg(verus_only)]
    proof! {
        assert(verification::with_children_post(
            &rebuilt,
            &node.entry,
            &rebuilt.left,
            &rebuilt.right,
        ));
        assert(rebuilt.left == new_left);
        assert(rebuilt.right == node.right);
        assert(verification::tree_ok(&rebuilt.left));
        assert(verification::tree_ok(&rebuilt.right));
        assert(verification::node_fields_ok(&rebuilt));
        assert((rebuilt.height as nat) == 1 + verification::max_nat(
            verification::height_of(&rebuilt.left),
            verification::height_of(&rebuilt.right),
        ));
        assert((verification::height_of(&rebuilt.left) as nat)
            == verification::height_of(&new_left));
        assert((verification::height_of(&rebuilt.right) as nat)
            == verification::height_of(&node.right));
        assert((verification::height_of(&rebuilt.left) as nat)
            + 1 >= verification::height_of(&node.left));
        assert((verification::height_of(&rebuilt.left) as nat)
            <= verification::height_of(&node.left));
        assert(verification::abs_int(
            (verification::left_height(&node) as int)
                - (verification::right_height(&node) as int),
        ) <= 1);
        assert(verification::abs_int(
            (verification::left_height(&rebuilt) as int)
                - (verification::right_height(&rebuilt) as int),
        ) <= 2);
        assert((rebuilt.height as nat) <= (node.height as nat));
        assert((rebuilt.height as nat) + 1 >= (node.height as nat));
    }
    #[cfg(verus_only)]
    proof! {
        assert(verification::own_start(&minimum) == verification::entry_start(&minimum.entry));
        assert(verification::own_end(&minimum) == verification::entry_end(&minimum.entry));
        assert(verification::node_fields_ok(&minimum));
        assert(verification::own_start(&minimum) < verification::own_end(&minimum));
        assert(verification::entry_start(&minimum.entry)
            < verification::entry_end(&minimum.entry));
        assert(rebuilt.first_start@ == match &rebuilt.left {
            None => verification::entry_start(&node.entry),
            Some(new_left_node) => new_left_node.first_start@,
        });
        match &rebuilt.left {
            None => {
                verification::lemma_node_member_bounds(
                    left,
                    verification::own_start(&minimum),
                    verification::own_end(&minimum),
                );
                assert(verification::own_end(&minimum) <= left.last_end@);
                assert(left.last_end@ <= verification::own_start(&node));
                assert(verification::own_end(&minimum)
                    <= verification::entry_start(&node.entry));
                assert(verification::own_end(&minimum) <= rebuilt.first_start@);
            },
            Some(new_left_node) => {
                assert(verification::own_end(&minimum)
                    <= new_left_node.first_start@);
                assert(verification::own_end(&minimum) <= rebuilt.first_start@);
            },
        }
        assert(!verification::member_range(
            &rebuilt.left,
            verification::entry_start(&minimum.entry),
            verification::entry_end(&minimum.entry),
        ));
        assert(verification::node_member_range(&rebuilt,
            verification::entry_start(&minimum.entry),
            verification::entry_end(&minimum.entry)) <==> (
            verification::member_range(&rebuilt.left,
                verification::entry_start(&minimum.entry),
                verification::entry_end(&minimum.entry))
            || (verification::entry_start(&minimum.entry)
                    == verification::entry_start(&node.entry)
                && verification::entry_end(&minimum.entry)
                    == verification::entry_end(&node.entry))
            || verification::member_range(&rebuilt.right,
                verification::entry_start(&minimum.entry),
                verification::entry_end(&minimum.entry))
        ));
        match &rebuilt.right {
            None => {
                assert(!verification::member_range(
                    &rebuilt.right,
                    verification::entry_start(&minimum.entry),
                    verification::entry_end(&minimum.entry),
                ));
            },
            Some(right_node) => {
                if verification::member_range(
                    &rebuilt.right,
                    verification::entry_start(&minimum.entry),
                    verification::entry_end(&minimum.entry),
                ) {
                    verification::lemma_member_range_bounds(
                        &rebuilt.right,
                        verification::entry_start(&minimum.entry),
                        verification::entry_end(&minimum.entry),
                    );
                    assert(verification::first_start_of(&rebuilt.right)
                        == right_node.first_start@);
                    assert(verification::right_boundary_ok(&node));
                    assert(verification::own_end(&node)
                        <= right_node.first_start@);
                    assert(verification::own_end(&node)
                        <= verification::entry_start(&minimum.entry));
                    verification::lemma_node_member_bounds(
                        left,
                        verification::own_start(&minimum),
                        verification::own_end(&minimum),
                    );
                    assert(verification::entry_end(&minimum.entry)
                        <= left.last_end@);
                    assert(left.last_end@ <= verification::own_start(&node));
                    assert(verification::entry_end(&minimum.entry)
                        <= verification::own_start(&node));
                    assert(verification::own_start(&node)
                        < verification::own_end(&node));
                    assert(verification::entry_start(&minimum.entry)
                        < verification::entry_end(&minimum.entry));
                    assert(false);
                }
                assert(!verification::member_range(
                    &rebuilt.right,
                    verification::entry_start(&minimum.entry),
                    verification::entry_end(&minimum.entry),
                ));
            },
        }
        if verification::entry_start(&minimum.entry)
            == verification::entry_start(&node.entry)
            && verification::entry_end(&minimum.entry)
                == verification::entry_end(&node.entry)
        {
            verification::lemma_node_member_bounds(
                left,
                verification::own_start(&minimum),
                verification::own_end(&minimum),
            );
            assert(verification::entry_end(&minimum.entry) <= left.last_end@);
            assert(left.last_end@ <= verification::own_start(&node));
            assert(verification::entry_end(&minimum.entry)
                <= verification::own_start(&node));
            assert(verification::own_start(&node)
                < verification::own_end(&node));
            assert(verification::entry_start(&minimum.entry)
                < verification::entry_end(&minimum.entry));
            assert(false);
        }
        assert(verification::own_start(&node)
            == verification::entry_start(&node.entry));
        assert(verification::own_end(&node)
            == verification::entry_end(&node.entry));
        assert(!verification::node_member_range(
            &rebuilt,
            verification::entry_start(&minimum.entry),
            verification::entry_end(&minimum.entry),
        ));
        assert(((rebuilt.height as nat) + 1 == (node.height as nat))
            ==> verification::abs_int(
                (verification::left_height(&rebuilt) as int)
                    - (verification::right_height(&rebuilt) as int),
            ) <= 1);
    }
    let ret_root = rebalance(rebuilt);
    let root_option = Some(ret_root);
    #[cfg(verus_only)]
    proof! {
        assert(verification::rebalance_post(&rebuilt, &ret_root));
        assert(verification::tree_ok_node(&ret_root));
        assert(verification::node_membership_same(&rebuilt, &ret_root));
        assert(ret_root.first_start@ == rebuilt.first_start@);
        assert(ret_root.last_end@ == rebuilt.last_end@);
        assert((verification::height_of(&root_option) as nat)
            == (ret_root.height as nat));
        assert(ret_root.height as nat <= rebuilt.height as nat);
        assert((ret_root.height as nat) + 1 >= (rebuilt.height as nat));
        assert(verification::first_start_ok(&node));
        assert(node.first_start@ == left.first_start@);
        assert(verification::own_start(&minimum) == node.first_start@);
        verification::lemma_tree_ok_node_member_decompose(&node);
        assert(verification::member_range(
            &node.left,
            verification::own_start(&minimum),
            verification::own_end(&minimum),
        ) <==> verification::node_member_range(
            left,
            verification::own_start(&minimum),
            verification::own_end(&minimum),
        ));
        assert(verification::node_member_range(
            &node,
            verification::own_start(&minimum),
            verification::own_end(&minimum),
        ) <==> (
            verification::member_range(
                &node.left,
                verification::own_start(&minimum),
                verification::own_end(&minimum),
            )
                || (verification::own_start(&minimum)
                        == verification::own_start(&node)
                    && verification::own_end(&minimum)
                        == verification::own_end(&node))
                || verification::member_range(
                    &node.right,
                    verification::own_start(&minimum),
                    verification::own_end(&minimum),
                )
        ));
        assert(verification::node_member_range(
            &node,
            verification::own_start(&minimum),
            verification::own_end(&minimum),
        ));
        assert(verification::own_end(&minimum) <= rebuilt.first_start@);
        assert(verification::own_end(&minimum) <= ret_root.first_start@);
        assert(verification::last_end_ok(&node));
        assert(node.last_end@ == rebuilt.last_end@);
        assert((ret_root.last_end@ as int) <= (node.last_end@ as int));
        assert(((rebuilt.height as nat) + 1 == (node.height as nat))
            ==> ((ret_root.height as nat) == (rebuilt.height as nat)));
        assert((ret_root.height as nat) <= (node.height as nat));
        assert((ret_root.height as nat) + 1 >= (node.height as nat));
        assert(!verification::node_member_range(
            &rebuilt,
            verification::entry_start(&minimum.entry),
            verification::entry_end(&minimum.entry),
        ));
        assert(verification::node_member_range(&rebuilt,
            verification::entry_start(&minimum.entry),
            verification::entry_end(&minimum.entry))
            <==> verification::node_member_range(&ret_root,
                verification::entry_start(&minimum.entry),
                verification::entry_end(&minimum.entry)));
        assert(verification::member_range(&root_option,
            verification::entry_start(&minimum.entry),
            verification::entry_end(&minimum.entry))
            <==> verification::node_member_range(&ret_root,
                verification::entry_start(&minimum.entry),
                verification::entry_end(&minimum.entry)));
        assert(!verification::member_range(
            &root_option,
            verification::entry_start(&minimum.entry),
            verification::entry_end(&minimum.entry),
        ));
        assert forall|s: int, e: int|
            verification::node_member_range(&node, s, e) <==> (
                verification::member_range(&root_option, s, e)
                    || (s == verification::entry_start(&minimum.entry)
                        && e == verification::entry_end(&minimum.entry))
            )
        by {
            assert(verification::node_member_range(&node, s, e) <==> (
                verification::member_range(&node.left, s, e)
                    || (s == verification::own_start(&node)
                        && e == verification::own_end(&node))
                    || verification::member_range(&node.right, s, e)
            ));
            assert(verification::member_range(&node.left, s, e)
                <==> verification::node_member_range(left, s, e));
            assert(verification::node_member_range(left, s, e) <==> (
                verification::member_range(&new_left, s, e)
                    || (s == verification::entry_start(&minimum.entry)
                        && e == verification::entry_end(&minimum.entry))
            ));
            assert(verification::member_range(&rebuilt.left, s, e)
                <==> verification::member_range(&new_left, s, e));
            assert(verification::member_range(&rebuilt.right, s, e)
                <==> verification::member_range(&node.right, s, e));
            assert(verification::node_member_range(&rebuilt, s, e) <==> (
                verification::member_range(&rebuilt.left, s, e)
                    || (s == verification::entry_start(&node.entry)
                        && e == verification::entry_end(&node.entry))
                    || verification::member_range(&rebuilt.right, s, e)
            ));
            assert(verification::node_member_range(&rebuilt, s, e)
                <==> verification::node_member_range(&ret_root, s, e));
            assert(verification::member_range(&root_option, s, e)
                <==> verification::node_member_range(&ret_root, s, e));
            assert(verification::own_start(&node)
                == verification::entry_start(&node.entry));
            assert(verification::own_end(&node)
                == verification::entry_end(&node.entry));
        };
        assert(verification::remove_min_post(&node, &root_option, &minimum));
    }
    (root_option, minimum)
}

#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            verification::tree_ok_node(current),
            _start@ == verification::own_start(current),
        ensures
            #[verifier::proof_note("vma_update_tree_summary")]
            verification::remove_here_post(current, _start@, &ret.0, &ret.1),
            #[verifier::proof_note("vma_remove_preserves_set")]
            verification::remove_here_post(current, _start@, &ret.0, &ret.1),
    )
)]
fn remove_here_node<R, O>(
    current: &Arc<VmaNode<R, O>>,
    _start: VirtAddr,
) -> RemoveHereResult<R, O> {
    #[cfg(verus_only)]
    proof! {
        assert(verification::tree_local_struct(current));
        assert(verification::node_fields_ok(current));
        assert(verification::avl_ok(current));
        assert(verification::tree_ok(&current.left));
        assert(verification::tree_ok(&current.right));
        assert(verification::entry_range_ok(&current.entry));
        assert(verification::height_ok(current));
        assert((current.height as nat) == 1 + verification::max_nat(
            verification::height_of(&current.left),
            verification::height_of(&current.right),
        ));
        verification::lemma_tree_ok_height_le_127(&current.left);
        verification::lemma_tree_ok_height_le_127(&current.right);
        assert(verification::height_of(&current.left) <= 127);
        assert(verification::height_of(&current.right) <= 127);
    }
    #[cfg(verus_only)]
    proof! {
        assert(_start@ == verification::own_start(current));
        assert(verification::entry_start(&current.entry) == _start@);
        assert(verification::own_start(current)
            == verification::entry_start(&current.entry));
    }
    let removed = current.entry.clone();
    match (&current.left, &current.right) {
        (None, right) => {
            let new_root = right.clone();
            #[cfg(verus_only)]
            proof! {
                assert(current.left is None);
                assert(new_root == current.right);
                assert(verification::tree_ok(&new_root));
                verification::lemma_tree_ok_option_iff_node(&new_root);
                verification::lemma_tree_ok_node_member_decompose(current);
                assert((current.height as nat)
                    == 1 + verification::height_of(&current.right));
                assert(verification::height_of(&new_root)
                    == verification::height_of(&current.right));
                assert(verification::height_of(&new_root)
                    <= (current.height as nat));
                assert(verification::height_of(&new_root) + 1
                    >= (current.height as nat));
                assert(verification::entry_start(&removed) == _start@);
                assert(verification::entry_start(&current.entry)
                    == verification::own_start(current));
                assert(verification::entry_end(&current.entry)
                    == verification::own_end(current));
                match &new_root {
                    None => {},
                    Some(new_right) => {
                        assert(verification::tree_ok_node(new_right));
                        assert(verification::right_boundary_ok(current));
                        assert(verification::own_end(current)
                            <= new_right.first_start@);
                        assert(current.first_start@
                            <= verification::own_start(current));
                        assert(current.first_start@ <= new_right.first_start@);
                        assert(verification::last_end_ok(current));
                        assert(current.last_end@ == new_right.last_end@);
                        assert(new_right.last_end@ <= current.last_end@);
                    },
                }
                if verification::member_range(
                    &new_root,
                    verification::entry_start(&current.entry),
                    verification::entry_end(&current.entry),
                ) {
                    verification::lemma_member_range_bounds(
                        &new_root,
                        verification::entry_start(&current.entry),
                        verification::entry_end(&current.entry),
                    );
                    match &new_root {
                        None => {},
                        Some(new_right) => {
                            assert(verification::first_start_of(&new_root)
                                == new_right.first_start@);
                            assert(new_right.first_start@
                                <= verification::entry_start(&current.entry));
                            assert(verification::own_end(current)
                                <= new_right.first_start@);
                            assert(verification::entry_start(&current.entry)
                                < verification::entry_end(&current.entry));
                            assert(verification::own_end(current)
                                == verification::entry_end(&current.entry));
                            assert(false);
                        },
                    }
                }
                assert(!verification::member_range(
                    &new_root,
                    verification::entry_start(&current.entry),
                    verification::entry_end(&current.entry),
                ));
                assert forall|s: int, e: int|
                    verification::node_member_range(current, s, e) <==> (
                        verification::member_range(&new_root, s, e)
                            || (s == verification::entry_start(&current.entry)
                                && e == verification::entry_end(&current.entry))
                    )
                by {
                    verification::lemma_tree_ok_member_wide(&current.right, 129, s, e);
                    assert(verification::node_member_range(current, s, e) <==> (
                        (s == verification::own_start(current)
                            && e == verification::own_end(current))
                            || verification::member_range_upto(
                                &current.right, 129, s, e,
                            )
                    ));
                    assert(verification::member_range_upto(
                        &current.right, 129, s, e,
                    ) <==> verification::member_range(&current.right, s, e));
                    assert(verification::member_range(&new_root, s, e)
                        <==> verification::member_range(&current.right, s, e));
                    assert(verification::own_start(current)
                        == verification::entry_start(&current.entry));
                    assert(verification::own_end(current)
                        == verification::entry_end(&current.entry));
                };
                assert(verification::remove_here_post(
                    current, _start@, &new_root, &removed,
                ));
            }
            (new_root, removed)
        }
        (Some(left), None) => {
            let new_root = Some(left.clone());
            #[cfg(verus_only)]
            proof! {
                assert(current.right is None);
                assert(current.left is Some);
                assert(new_root == current.left);
                assert(verification::tree_ok(&new_root));
                verification::lemma_tree_ok_option_iff_node(&new_root);
                verification::lemma_tree_ok_node_member_decompose(current);
                assert(verification::tree_ok_node(left));
                assert((current.height as nat)
                    == 1 + verification::height_of(&current.left));
                assert(verification::height_of(&new_root)
                    == verification::height_of(&current.left));
                assert(verification::height_of(&new_root)
                    <= (current.height as nat));
                assert(verification::height_of(&new_root) + 1
                    >= (current.height as nat));
                assert(verification::entry_start(&removed) == _start@);
                assert(verification::first_start_of(&new_root)
                    == left.first_start@);
                assert(current.first_start@ == left.first_start@);
                assert(verification::first_start_of(&new_root)
                    >= current.first_start@);
                assert(verification::last_end_ok(current));
                assert(current.last_end@ == verification::own_end(current));
                assert(left.last_end@ <= verification::own_start(current));
                assert(verification::own_start(current)
                    < verification::own_end(current));
                assert(left.last_end@ <= current.last_end@);
                if verification::member_range(
                    &new_root,
                    verification::entry_start(&current.entry),
                    verification::entry_end(&current.entry),
                ) {
                    verification::lemma_member_range_bounds(
                        &new_root,
                        verification::entry_start(&current.entry),
                        verification::entry_end(&current.entry),
                    );
                    assert(verification::last_end_of(&new_root) == left.last_end@);
                    assert(verification::entry_end(&current.entry)
                        <= left.last_end@);
                    assert(verification::own_end(current)
                        == verification::entry_end(&current.entry));
                    assert(left.last_end@ <= verification::own_start(current));
                    assert(verification::own_start(current)
                        < verification::own_end(current));
                    assert(false);
                }
                assert(!verification::member_range(
                    &new_root,
                    verification::entry_start(&current.entry),
                    verification::entry_end(&current.entry),
                ));
                assert forall|s: int, e: int|
                    verification::node_member_range(current, s, e) <==> (
                        verification::member_range(&new_root, s, e)
                            || (s == verification::entry_start(&current.entry)
                                && e == verification::entry_end(&current.entry))
                    )
                by {
                    verification::lemma_tree_ok_member_wide(&current.left, 129, s, e);
                    assert(verification::node_member_range(current, s, e) <==> (
                        verification::member_range_upto(&current.left, 129, s, e)
                            || (s == verification::own_start(current)
                                && e == verification::own_end(current))
                    ));
                    assert(verification::member_range_upto(
                        &current.left, 129, s, e,
                    ) <==> verification::member_range(&current.left, s, e));
                    assert(verification::member_range(&new_root, s, e)
                        <==> verification::member_range(&current.left, s, e));
                    assert(verification::own_start(current)
                        == verification::entry_start(&current.entry));
                    assert(verification::own_end(current)
                        == verification::entry_end(&current.entry));
                };
                assert(verification::remove_here_post(
                    current, _start@, &new_root, &removed,
                ));
            }
            (new_root, removed)
        }
        (Some(left), Some(right)) => {
            #[cfg(verus_only)]
            proof! {
                verification::lemma_tree_ok_option_iff_node(&current.left);
                verification::lemma_tree_ok_option_iff_node(&current.right);
                assert(verification::tree_ok_node(left));
                assert(verification::tree_ok_node(right));
            }
            let right_arc = right.clone();
            let (new_right, successor) = remove_min(right_arc);
            let left_option = Some(left.clone());
            #[cfg(verus_only)]
            proof! {
                assert(verification::remove_min_post(right, &new_right, &successor));
                assert(verification::tree_ok_node(&successor));
                assert(verification::own_start(&successor) == right.first_start@);
                assert(verification::node_member_range(
                    right,
                    verification::own_start(&successor),
                    verification::own_end(&successor),
                ));
                assert(verification::node_fields_ok(&successor));
                assert(verification::entry_start(&successor.entry)
                    == verification::own_start(&successor));
                assert(verification::entry_end(&successor.entry)
                    == verification::own_end(&successor));
                assert(verification::own_start(&successor)
                    < verification::own_end(&successor));
                assert(verification::entry_range_ok(&successor.entry));
                verification::lemma_tree_ok_option_iff_node(&left_option);
                assert(verification::tree_ok(&left_option));
                verification::lemma_tree_ok_implies_struct(&left_option);
                verification::lemma_tree_ok_height_le_127(&left_option);
                assert(verification::tree_struct(&left_option));
                assert(verification::height_of(&left_option) <= 127);
                assert(left_option == current.left);
                verification::lemma_tree_ok_option_iff_node(&new_right);
                assert(verification::tree_ok(&new_right));
                verification::lemma_tree_ok_implies_struct(&new_right);
                verification::lemma_tree_ok_height_le_127(&new_right);
                assert(verification::tree_struct(&new_right));
                assert(verification::height_of(&new_right) <= 127);
                assert(verification::height_of(&new_right)
                    <= verification::height_of(&current.right));
                assert(verification::height_of(&new_right) + 1
                    >= verification::height_of(&current.right));
                assert(left.last_end@ <= verification::own_start(current));
                assert(verification::own_start(current) < verification::own_end(current));
                assert(verification::own_end(current)
                    <= right.first_start@);
                assert(verification::own_start(&successor)
                    == verification::entry_start(&successor.entry));
                assert(verification::own_start(&successor) == right.first_start@);
                assert(left.last_end@
                    <= verification::entry_start(&successor.entry));
                match &new_right {
                    None => {},
                    Some(new_right_node) => {
                        assert(verification::own_end(&successor)
                            <= new_right_node.first_start@);
                        assert(verification::own_end(&successor)
                            == verification::entry_end(&successor.entry));
                        assert(verification::entry_end(&successor.entry)
                            <= new_right_node.first_start@);
                    },
                }
                assert(match &new_right {
                    None => true,
                    Some(new_right_node) => verification::entry_end(&successor.entry)
                        <= new_right_node.first_start@,
                });
                assert(verification::entry_range_ok(&successor.entry));
            }
            let rebuilt = VmaNode::with_children(successor.entry.clone(), left_option, new_right);
            #[cfg(verus_only)]
            proof! {
                assert(verification::with_children_post(
                    &rebuilt,
                    &successor.entry,
                    &rebuilt.left,
                    &rebuilt.right,
                ));
                assert(rebuilt.left == left_option);
                assert(rebuilt.right == new_right);
                assert(verification::tree_ok(&rebuilt.left));
                assert(verification::tree_ok(&rebuilt.right));
                assert(verification::node_fields_ok(&rebuilt));
                assert((rebuilt.height as nat) == 1 + verification::max_nat(
                    verification::height_of(&rebuilt.left),
                    verification::height_of(&rebuilt.right),
                ));
                assert((verification::height_of(&rebuilt.left) as nat)
                    == verification::height_of(&current.left));
                assert((verification::height_of(&rebuilt.right) as nat)
                    == verification::height_of(&new_right));
                verification::lemma_tree_ok_node_member_decompose(current);
                verification::lemma_tree_ok_node_member_decompose(right);
                assert(verification::abs_int(
                    (verification::left_height(current) as int)
                        - (verification::right_height(current) as int),
                ) <= 1);
                assert(verification::height_of(&new_right)
                    <= verification::height_of(&current.right));
                assert(verification::height_of(&new_right) + 1
                    >= verification::height_of(&current.right));
                assert((rebuilt.height as nat) <= (current.height as nat));
                assert((rebuilt.height as nat) + 1 >= (current.height as nat));
                assert(verification::abs_int(
                    (verification::left_height(&rebuilt) as int)
                        - (verification::right_height(&rebuilt) as int),
                ) <= 2);
                assert(rebuilt.first_start@ >= current.first_start@);
                assert(rebuilt.last_end@ <= current.last_end@);
                match &rebuilt.left {
                    None => {
                        assert(current.left is None);
                        assert(current.first_start@
                            == verification::own_start(current));
                        assert(rebuilt.first_start@
                            == verification::entry_start(&successor.entry));
                        assert(verification::own_start(current) < verification::own_end(current));
                        assert(verification::own_end(current)
                            <= right.first_start@);
                        assert(verification::own_start(&successor)
                            == right.first_start@);
                        assert(verification::entry_start(&successor.entry)
                            == verification::own_start(&successor));
                    },
                    Some(left_node) => {
                        assert(verification::first_start_of(&left_option)
                            == left_node.first_start@);
                        match &current.left {
                            None => {},
                            Some(old_left) => {
                                assert(verification::first_start_of(&current.left)
                                    == old_left.first_start@);
                                assert(current.first_start@ == old_left.first_start@);
                            },
                        }
                        assert(rebuilt.first_start@ == left_node.first_start@);
                        assert(current.first_start@ == left_node.first_start@);
                    },
                }
                match &rebuilt.right {
                    None => {
                        assert(verification::last_end_of(&new_right) == 0);
                        assert(rebuilt.last_end@
                            == verification::entry_end(&successor.entry));
                        assert(verification::entry_end(&successor.entry)
                            <= right.last_end@);
                        assert(current.last_end@ == right.last_end@);
                        assert(rebuilt.last_end@ <= current.last_end@);
                    },
                    Some(right_node) => {
                        assert(right_node.last_end@
                            <= verification::last_end_of(&current.right));
                        assert(verification::last_end_of(&current.right)
                            == right.last_end@);
                        assert(current.last_end@ == right.last_end@);
                        assert(rebuilt.last_end@ == right_node.last_end@);
                        assert(rebuilt.last_end@ <= current.last_end@);
                    },
                }
                if verification::member_range(
                    &rebuilt.left,
                    verification::entry_start(&current.entry),
                    verification::entry_end(&current.entry),
                ) {
                    verification::lemma_member_range_bounds(
                        &rebuilt.left,
                        verification::entry_start(&current.entry),
                        verification::entry_end(&current.entry),
                    );
                    match &current.left {
                        None => {},
                        Some(old_left) => {
                            assert(verification::last_end_of(&rebuilt.left)
                                == old_left.last_end@);
                            assert(verification::entry_end(&current.entry)
                                <= old_left.last_end@);
                            assert(old_left.last_end@
                                <= verification::own_start(current));
                            assert(verification::own_start(current)
                                < verification::own_end(current));
                            assert(verification::own_end(current)
                                == verification::entry_end(&current.entry));
                            assert(false);
                        },
                    }
                }
                assert(!verification::member_range(
                    &rebuilt.left,
                    verification::entry_start(&current.entry),
                    verification::entry_end(&current.entry),
                ));
                assert(verification::entry_start(&successor.entry)
                    >= verification::own_end(current));
                assert(verification::own_start(&successor)
                    < verification::own_end(&successor));
                assert(verification::own_end(current)
                    <= verification::own_end(&successor));
                if verification::member_range(
                    &rebuilt.right,
                    verification::entry_start(&current.entry),
                    verification::entry_end(&current.entry),
                ) {
                    verification::lemma_member_range_bounds(
                        &rebuilt.right,
                        verification::entry_start(&current.entry),
                        verification::entry_end(&current.entry),
                    );
                    match &rebuilt.right {
                        None => {},
                        Some(new_right_node) => {
                            assert(verification::first_start_of(&rebuilt.right)
                                == new_right_node.first_start@);
                            assert(verification::own_end(&successor)
                                <= new_right_node.first_start@);
                            assert(verification::entry_start(&current.entry)
                                < verification::entry_end(&current.entry));
                            assert(verification::own_end(current)
                                == verification::entry_end(&current.entry));
                            assert(verification::first_start_of(&rebuilt.right)
                                <= verification::entry_start(&current.entry));
                            assert(verification::entry_end(&current.entry)
                                <= verification::first_start_of(&rebuilt.right));
                            assert(false);
                        },
                    }
                }
                assert(!verification::member_range(
                    &rebuilt.right,
                    verification::entry_start(&current.entry),
                    verification::entry_end(&current.entry),
                ));
                assert(!(verification::entry_start(&successor.entry)
                        == verification::entry_start(&current.entry)
                    && verification::entry_end(&successor.entry)
                        == verification::entry_end(&current.entry)));
                assert(verification::node_member_range(&rebuilt,
                    verification::entry_start(&current.entry),
                    verification::entry_end(&current.entry)) <==> (
                    verification::member_range(&rebuilt.left,
                        verification::entry_start(&current.entry),
                        verification::entry_end(&current.entry))
                    || (verification::entry_start(&current.entry)
                            == verification::entry_start(&successor.entry)
                        && verification::entry_end(&current.entry)
                            == verification::entry_end(&successor.entry))
                    || verification::member_range(&rebuilt.right,
                        verification::entry_start(&current.entry),
                        verification::entry_end(&current.entry))
                ));
                assert(!verification::node_member_range(
                    &rebuilt,
                    verification::entry_start(&current.entry),
                    verification::entry_end(&current.entry),
                ));
                assert forall|s: int, e: int|
                    verification::node_member_range(current, s, e) <==> (
                        verification::node_member_range(&rebuilt, s, e)
                            || (s == verification::entry_start(&current.entry)
                                && e == verification::entry_end(&current.entry))
                    )
                by {
                    assert(verification::node_member_range(current, s, e) <==> (
                        verification::member_range(&current.left, s, e)
                            || (verification::own_start(current) == s
                                && verification::own_end(current) == e)
                            || verification::member_range(&current.right, s, e)
                    ));
                    assert(verification::member_range(&current.right, s, e)
                        <==> verification::node_member_range(right, s, e));
                    assert(verification::node_member_range(right, s, e) <==> (
                        verification::member_range(&new_right, s, e)
                            || (s == verification::entry_start(&successor.entry)
                                && e == verification::entry_end(&successor.entry))
                    ));
                    assert(verification::node_member_range(&rebuilt, s, e) <==> (
                        verification::member_range(&rebuilt.left, s, e)
                            || (s == verification::entry_start(&successor.entry)
                                && e == verification::entry_end(&successor.entry))
                            || verification::member_range(&rebuilt.right, s, e)
                    ));
                    assert(verification::member_range(&rebuilt.left, s, e)
                        <==> verification::member_range(&current.left, s, e));
                    assert(verification::member_range(&rebuilt.right, s, e)
                        <==> verification::member_range(&new_right, s, e));
                    assert(verification::own_start(current)
                        == verification::entry_start(&current.entry));
                    assert(verification::own_end(current)
                        == verification::entry_end(&current.entry));
                };
                assert(((rebuilt.height as nat) + 1 == (current.height as nat))
                    ==> verification::abs_int(
                        (verification::left_height(&rebuilt) as int)
                            - (verification::right_height(&rebuilt) as int),
                    ) <= 1);
            }
            let ret_root = rebalance(rebuilt);
            let root_option = Some(ret_root);
            #[cfg(verus_only)]
            proof! {
                assert(verification::rebalance_post(&rebuilt, &ret_root));
                assert(verification::tree_ok_node(&ret_root));
                assert(verification::node_membership_same(&rebuilt, &ret_root));
                assert(ret_root.first_start@ == rebuilt.first_start@);
                assert(ret_root.last_end@ == rebuilt.last_end@);
                assert((ret_root.height as nat) <= (rebuilt.height as nat));
                assert((ret_root.height as nat) + 1 >= (rebuilt.height as nat));
                assert(((rebuilt.height as nat) + 1 == (current.height as nat))
                    ==> ((ret_root.height as nat) == (rebuilt.height as nat)));
                verification::lemma_tree_ok_option_iff_node(&root_option);
                assert(verification::tree_ok(&root_option));
                assert(verification::member_range(&root_option, 0, 0)
                    == verification::node_member_range(&ret_root, 0, 0));
                assert(verification::entry_start(&removed) == _start@);
                assert(ret_root.first_start@ >= current.first_start@);
                assert(ret_root.last_end@ <= current.last_end@);
                assert((ret_root.height as nat) <= (current.height as nat));
                assert((ret_root.height as nat) + 1 >= (current.height as nat));
                assert(!verification::node_member_range(&rebuilt,
                    verification::entry_start(&current.entry),
                    verification::entry_end(&current.entry)));
                assert(!verification::member_range(&root_option,
                    verification::entry_start(&current.entry),
                    verification::entry_end(&current.entry)));
                assert forall|s: int, e: int|
                    verification::node_member_range(current, s, e) <==> (
                        verification::member_range(&root_option, s, e)
                            || (s == verification::entry_start(&current.entry)
                                && e == verification::entry_end(&current.entry))
                    )
                by {
                    assert(verification::node_member_range(current, s, e) <==> (
                        verification::node_member_range(&rebuilt, s, e)
                            || (s == verification::entry_start(&current.entry)
                                && e == verification::entry_end(&current.entry))
                    ));
                    assert(verification::node_member_range(&rebuilt, s, e)
                        <==> verification::node_member_range(&ret_root, s, e));
                    assert(verification::member_range(&root_option, s, e)
                        <==> verification::node_member_range(&ret_root, s, e));
                };
                assert(verification::remove_here_post(
                    current, _start@, &root_option, &removed,
                ));
            }
            (root_option, removed)
        }
    }
}

#[cfg_attr(feature = "verus", verus_verify(rlimit(100)))]
#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            verification::tree_ok(&node),
        ensures
            #[verifier::proof_note("vma_update_tree_summary")]
            verification::remove_node_post(&node, start@, &ret.0, &ret.1),
            #[verifier::proof_note("vma_remove_preserves_set")]
            verification::remove_node_post(&node, start@, &ret.0, &ret.1),
        decreases verification::height_of(&node),
    )
)]
fn remove_node<R, O>(node: Option<Arc<VmaNode<R, O>>>, start: VirtAddr) -> RemoveNodeResult<R, O> {
    #[cfg(verus_only)]
    proof! {
        verification::lemma_tree_ok_unfold(&node);
    }
    let Some(current) = node.as_ref() else {
        let ret: RemoveNodeResult<R, O> = (None, None);
        #[cfg(verus_only)]
        proof! {
            assert(node is None);
            assert(verification::tree_ok::<R, O>(&None));
            assert(verification::height_of::<R, O>(&None) == 0);
            assert(verification::first_start_of::<R, O>(&None) == 0);
            assert(verification::last_end_of::<R, O>(&None) == 0);
            assert(verification::height_of(&node) == 0);
            assert(verification::first_start_of(&node) == 0);
            assert(verification::last_end_of(&node) == 0);
            assert forall|s: int, e: int|
                verification::member_range(&node, s, e)
                    <==> verification::member_range::<R, O>(&None, s, e)
            by {
                assert(!verification::member_range(&node, s, e));
                assert(!verification::member_range::<R, O>(&None, s, e));
            };
            assert(verification::remove_node_post(
                &node, start@, &ret.0, &ret.1,
            ));
        }
        return ret;
    };
    #[cfg(verus_only)]
    proof! {
        assert(verification::tree_ok_node(current));
        assert(verification::tree_local_struct(current));
        assert(verification::node_fields_ok(current));
        assert(verification::avl_ok(current));
        assert(verification::tree_ok(&current.left));
        assert(verification::tree_ok(&current.right));
        assert(verification::entry_range_ok(&current.entry));
        assert(verification::height_ok(current));
        assert((current.height as nat) == 1 + verification::max_nat(
            verification::height_of(&current.left),
            verification::height_of(&current.right),
        ));
        verification::lemma_tree_ok_height_le_127(&current.left);
        verification::lemma_tree_ok_height_le_127(&current.right);
        assert(verification::height_of(&current.left) <= 127);
        assert(verification::height_of(&current.right) <= 127);
        assert(verification::left_height(current)
            == verification::height_of(&current.left));
        assert(verification::right_height(current)
            == verification::height_of(&current.right));
    }
    let start_value = start.as_usize();
    let current_start_value = current.entry.snapshot.range.start.as_usize();
    if start_value < current_start_value {
        #[cfg(verus_only)]
        proof! {
            assert((start_value as int) == start@);
            assert((current_start_value as int) == verification::own_start(current));
            assert(start@ < verification::own_start(current));
            assert(verification::tree_ok(&current.left));
            verification::lemma_tree_ok_option_iff_node(&current.left);
        }
        let left_option = current.left.clone();
        #[cfg(verus_only)]
        proof! {
            assert(left_option == current.left);
            assert(verification::tree_ok(&left_option));
        }
        let (new_left, removed) = remove_node(left_option, start);
        #[cfg(verus_only)]
        proof! {
            assert(verification::remove_node_post(
                &current.left, start@, &new_left, &removed,
            ));
            verification::lemma_tree_ok_option_iff_node(&new_left);
            match &removed {
                None => {
                    assert(verification::tree_ok(&new_left));
                },
                Some(rem) => {
                    match &new_left {
                        None => {},
                        Some(new_left_node) => {
                            assert(verification::tree_ok_node(new_left_node));
                        },
                    }
                },
            }
            assert(verification::tree_ok(&new_left));
            verification::lemma_tree_ok_implies_struct(&new_left);
            verification::lemma_tree_ok_height_le_127(&new_left);
            assert(verification::tree_struct(&new_left));
            assert(verification::height_of(&new_left) <= 127);
            match &removed {
                None => {
                    assert(verification::height_of(&new_left)
                        == verification::height_of(&current.left));
                    assert(verification::first_start_of(&new_left)
                        == verification::first_start_of(&current.left));
                    assert(verification::last_end_of(&new_left)
                        == verification::last_end_of(&current.left));
                },
                Some(rem) => {
                    assert(verification::height_of(&new_left)
                        <= verification::height_of(&current.left));
                    assert(verification::height_of(&new_left) + 1
                        >= verification::height_of(&current.left));
                },
            }
            verification::lemma_tree_ok_implies_struct(&current.right);
            verification::lemma_tree_ok_height_le_127(&current.right);
            assert(verification::tree_struct(&current.right));
            assert(verification::height_of(&current.right) <= 127);
            match &new_left {
                None => {},
                Some(new_left_node) => {
                    assert(new_left_node.last_end@
                        <= verification::last_end_of(&current.left));
                    match &current.left {
                        None => {},
                        Some(old_left) => {
                            assert(verification::last_end_of(&current.left)
                                == old_left.last_end@);
                            assert(old_left.last_end@
                                <= verification::own_start(current));
                        },
                    }
                    assert(new_left_node.last_end@
                        <= verification::own_start(current));
                },
            }
            assert(match &new_left {
                None => true,
                Some(new_left_node) => new_left_node.last_end@
                    <= verification::own_start(current),
            });
            assert(match &current.right {
                None => true,
                Some(right) => verification::entry_end(&current.entry)
                    <= right.first_start@,
            });
        }
        let rebuilt =
            VmaNode::with_children(current.entry.clone(), new_left, current.right.clone());
        #[cfg(verus_only)]
        proof! {
            assert(verification::with_children_post(
                &rebuilt,
                &current.entry,
                &rebuilt.left,
                &rebuilt.right,
            ));
            assert(rebuilt.left == new_left);
            assert(rebuilt.right == current.right);
            assert(verification::tree_ok(&rebuilt.left));
            assert(verification::tree_ok(&rebuilt.right));
            assert(verification::node_fields_ok(&rebuilt));
            assert((rebuilt.height as nat) == 1 + verification::max_nat(
                verification::height_of(&rebuilt.left),
                verification::height_of(&rebuilt.right),
            ));
            assert((verification::height_of(&rebuilt.left) as nat)
                == verification::height_of(&new_left));
            assert((verification::height_of(&rebuilt.right) as nat)
                == verification::height_of(&current.right));
            verification::lemma_tree_ok_node_member_decompose(current);
            assert(verification::abs_int(
                (verification::left_height(current) as int)
                    - (verification::right_height(current) as int),
            ) <= 1);
            match &removed {
                None => {
                    assert((verification::height_of(&rebuilt.left) as nat)
                        == verification::height_of(&current.left));
                    assert((rebuilt.height as nat) == (current.height as nat));
                    assert(verification::abs_int(
                        (verification::left_height(&rebuilt) as int)
                            - (verification::right_height(&rebuilt) as int),
                    ) <= 1);
                    assert(rebuilt.first_start@ == current.first_start@);
                    match &rebuilt.left {
                        None => {
                            assert(current.left is None);
                            assert(current.first_start@
                                == verification::own_start(current));
                            assert(rebuilt.first_start@
                                == verification::entry_start(&current.entry));
                            assert(verification::own_start(current)
                                == verification::entry_start(&current.entry));
                        },
                        Some(new_left_node) => {
                            assert(verification::first_start_of(&new_left)
                                == new_left_node.first_start@);
                            assert(verification::first_start_of(&new_left)
                                == verification::first_start_of(&current.left));
                            match &current.left {
                                None => {},
                                Some(old_left) => {
                                    assert(verification::first_start_of(&current.left)
                                        == old_left.first_start@);
                                    assert(current.first_start@ == old_left.first_start@);
                                },
                            }
                            assert(rebuilt.first_start@
                                == new_left_node.first_start@);
                            assert(rebuilt.first_start@ == current.first_start@);
                        },
                    }
                    assert forall|s: int, e: int|
                        verification::node_member_range(&rebuilt, s, e)
                            ==> s != start@
                    by {
                        assert(verification::node_member_range(&rebuilt, s, e)
                            <==> (
                                verification::member_range(&rebuilt.left, s, e)
                                    || (s == verification::entry_start(&current.entry)
                                        && e == verification::entry_end(&current.entry))
                                    || verification::member_range(&rebuilt.right, s, e)
                            ));
                        if verification::member_range(&rebuilt.left, s, e) {
                            assert(verification::member_range(&new_left, s, e));
                            assert(s != start@);
                        }
                        if s == verification::entry_start(&current.entry)
                            && e == verification::entry_end(&current.entry)
                        {
                            assert(verification::own_start(current)
                                == verification::entry_start(&current.entry));
                            assert(start@ < verification::own_start(current));
                            assert(s != start@);
                        }
                        if verification::member_range(&rebuilt.right, s, e) {
                            verification::lemma_member_range_bounds(
                                &rebuilt.right, s, e,
                            );
                            assert(rebuilt.right is Some);
                            match &rebuilt.right {
                                None => {},
                                Some(right_node) => {
                                    assert(verification::first_start_of(&rebuilt.right)
                                        == right_node.first_start@);
                                    assert(verification::own_end(current)
                                        <= right_node.first_start@);
                                    assert(verification::own_start(current)
                                        < verification::own_end(current));
                                    assert(s >= right_node.first_start@);
                                    assert(start@ < verification::own_start(current));
                                    assert(start@ < right_node.first_start@);
                                    assert(s != start@);
                                },
                            }
                        }
                    };
                },
                Some(rem) => {
                    assert((verification::height_of(&rebuilt.left) as nat)
                        <= verification::height_of(&current.left));
                    assert((verification::height_of(&rebuilt.left) as nat)
                        + 1 >= verification::height_of(&current.left));
                    assert((rebuilt.height as nat) <= (current.height as nat));
                    assert((rebuilt.height as nat) + 1 >= (current.height as nat));
                    assert(verification::abs_int(
                        (verification::left_height(&rebuilt) as int)
                            - (verification::right_height(&rebuilt) as int),
                    ) <= 2);
                    assert(rebuilt.first_start@ >= current.first_start@);
                    match &rebuilt.left {
                        None => {
                            assert(rebuilt.first_start@
                                == verification::entry_start(&current.entry));
                            assert(current.first_start@
                                <= verification::own_start(current));
                        },
                        Some(new_left_node) => {
                            assert(verification::first_start_of(&current.left)
                                <= new_left_node.first_start@);
                            match &current.left {
                                None => {},
                                Some(old_left) => {
                                    assert(verification::first_start_of(&current.left)
                                        == old_left.first_start@);
                                    assert(current.first_start@
                                        == old_left.first_start@);
                                },
                            }
                            assert(rebuilt.first_start@
                                == new_left_node.first_start@);
                            assert(rebuilt.first_start@ >= current.first_start@);
                        },
                    }
                    assert(rebuilt.right == current.right);
                    assert(rebuilt.last_end@ == current.last_end@);
                    match &current.right {
                        None => {
                            assert(current.last_end@
                                == verification::entry_end(&current.entry));
                            assert(rebuilt.last_end@
                                == verification::entry_end(&current.entry));
                        },
                        Some(right_node) => {
                            assert(current.last_end@ == right_node.last_end@);
                            assert(rebuilt.last_end@ == right_node.last_end@);
                        },
                    }
                    assert(rebuilt.last_end@ <= current.last_end@);
                },
            }
            assert(rebuilt.last_end@ <= current.last_end@);
            match &removed {
                None => {},
                Some(rem) => {
                    assert(verification::member_range(
                        &current.left,
                        verification::entry_start(rem),
                        verification::entry_end(rem),
                    ));
                    assert(current.left is Some);
                    verification::lemma_tree_ok_option_iff_node(&current.left);
                    assert(verification::tree_ok_node(&current.left->0));
                    verification::lemma_member_range_bounds(
                        &current.left,
                        verification::entry_start(rem),
                        verification::entry_end(rem),
                    );
                    assert(verification::entry_start(rem)
                        < verification::entry_end(rem));
                    match &current.left {
                        None => {},
                        Some(old_left) => {
                            assert(verification::first_start_of(&current.left)
                                == old_left.first_start@);
                            assert(verification::last_end_of(&current.left)
                                == old_left.last_end@);
                            assert(verification::entry_end(rem)
                                <= old_left.last_end@);
                            assert(old_left.last_end@
                                <= verification::own_start(current));
                            assert(verification::entry_end(rem)
                                <= verification::own_start(current));
                            assert(verification::own_start(current)
                                < verification::own_end(current));
                            assert(verification::entry_end(rem)
                                < verification::own_end(current));
                        },
                    }
                    assert(!verification::member_range(
                        &rebuilt.left,
                        verification::entry_start(rem),
                        verification::entry_end(rem),
                    ));
                    if verification::member_range(
                        &rebuilt.right,
                        verification::entry_start(rem),
                        verification::entry_end(rem),
                    ) {
                        verification::lemma_member_range_bounds(
                            &rebuilt.right,
                            verification::entry_start(rem),
                            verification::entry_end(rem),
                        );
                        match &rebuilt.right {
                            None => {},
                            Some(right_node) => {
                                assert(verification::first_start_of(&rebuilt.right)
                                    == right_node.first_start@);
                                assert(verification::own_end(current)
                                    <= right_node.first_start@);
                                assert(verification::own_end(current)
                                    <= verification::entry_start(rem));
                                assert(verification::own_start(current)
                                    < verification::own_end(current));
                                assert(verification::entry_start(rem)
                                    < verification::entry_end(rem));
                                assert(verification::entry_end(rem)
                                    <= verification::own_start(current));
                                assert(false);
                            },
                        }
                    }
                    assert(!verification::member_range(
                        &rebuilt.right,
                        verification::entry_start(rem),
                        verification::entry_end(rem),
                    ));
                    assert(!(verification::entry_start(rem)
                            == verification::entry_start(&current.entry)
                        && verification::entry_end(rem)
                            == verification::entry_end(&current.entry)));
                    assert(!verification::node_member_range(
                        &rebuilt,
                        verification::entry_start(rem),
                        verification::entry_end(rem),
                    ));
                },
            }
            assert forall|s: int, e: int|
                verification::node_member_range(current, s, e) <==> (
                    verification::node_member_range(&rebuilt, s, e)
                        || match &removed {
                            None => false,
                            Some(rem) => (
                                s == verification::entry_start(rem)
                                    && e == verification::entry_end(rem)
                            ),
                        }
                )
            by {
                assert(verification::node_member_range(current, s, e) <==> (
                    verification::member_range(&current.left, s, e)
                        || (verification::own_start(current) == s
                            && verification::own_end(current) == e)
                        || verification::member_range(&current.right, s, e)
                ));
                assert(verification::node_member_range(&rebuilt, s, e) <==> (
                    verification::member_range(&rebuilt.left, s, e)
                        || (verification::entry_start(&current.entry) == s
                            && verification::entry_end(&current.entry) == e)
                        || verification::member_range(&rebuilt.right, s, e)
                ));
                assert(verification::own_start(current)
                    == verification::entry_start(&current.entry));
                assert(verification::own_end(current)
                    == verification::entry_end(&current.entry));
                assert(verification::member_range(&rebuilt.left, s, e)
                    <==> verification::member_range(&new_left, s, e));
                assert(verification::member_range(&rebuilt.right, s, e)
                    <==> verification::member_range(&current.right, s, e));
                match &removed {
                    None => {
                        assert(verification::member_range(&current.left, s, e)
                            <==> verification::member_range(&new_left, s, e));
                    },
                    Some(rem) => {
                        assert(verification::member_range(&current.left, s, e)
                            <==> (
                                verification::member_range(&new_left, s, e)
                                    || (s == verification::entry_start(rem)
                                        && e == verification::entry_end(rem))
                            ));
                    },
                }
            };
            assert(((rebuilt.height as nat) + 1 == (current.height as nat))
                ==> verification::abs_int(
                    (verification::left_height(&rebuilt) as int)
                        - (verification::right_height(&rebuilt) as int),
                ) <= 1);
        }
        let ret_root = rebalance(rebuilt);
        let root_option = Some(ret_root);
        #[cfg(verus_only)]
        proof! {
            assert(verification::rebalance_post(&rebuilt, &ret_root));
            assert(verification::tree_ok_node(&ret_root));
            assert(verification::node_membership_same(&rebuilt, &ret_root));
            assert(ret_root.first_start@ == rebuilt.first_start@);
            assert(ret_root.last_end@ == rebuilt.last_end@);
            assert((ret_root.height as nat) <= (rebuilt.height as nat));
            assert((ret_root.height as nat) + 1 >= (rebuilt.height as nat));
            assert(((rebuilt.height as nat) + 1 == (current.height as nat))
                ==> ((ret_root.height as nat) == (rebuilt.height as nat)));
            verification::lemma_tree_ok_option_iff_node(&root_option);
            assert(verification::tree_ok(&root_option));
            assert(verification::height_of(&node) == (current.height as nat));
            assert(verification::first_start_of(&node) == current.first_start@);
            assert(verification::last_end_of(&node) == current.last_end@);
            assert(verification::member_range(&root_option, 0, 0)
                == verification::node_member_range(&ret_root, 0, 0));
            match &removed {
                None => {
                    assert((ret_root.height as nat) == (current.height as nat));
                    assert(ret_root.first_start@ == current.first_start@);
                    assert(ret_root.last_end@ == current.last_end@);
                    assert forall|s: int, e: int|
                        verification::member_range(&node, s, e)
                            <==> verification::member_range(&root_option, s, e)
                    by {
                        assert(verification::member_range(&node, s, e)
                            <==> verification::node_member_range(current, s, e));
                        assert(verification::node_member_range(current, s, e)
                            <==> verification::node_member_range(&rebuilt, s, e));
                        assert(verification::node_member_range(&rebuilt, s, e)
                            <==> verification::node_member_range(&ret_root, s, e));
                        assert(verification::member_range(&root_option, s, e)
                            <==> verification::node_member_range(&ret_root, s, e));
                    };
                    assert forall|s: int, e: int|
                        verification::member_range(&root_option, s, e)
                            ==> s != start@
                    by {
                        assert(verification::member_range(&root_option, s, e)
                            <==> verification::node_member_range(&ret_root, s, e));
                        assert(verification::node_member_range(&ret_root, s, e)
                            <==> verification::node_member_range(&rebuilt, s, e));
                    };
                    assert(verification::remove_node_post(
                        &node, start@, &root_option, &removed,
                    ));
                },
                Some(rem) => {
                    assert(verification::entry_start(rem) == start@);
                    assert(ret_root.first_start@ >= current.first_start@);
                    assert(ret_root.last_end@ <= current.last_end@);
                    assert((ret_root.height as nat) <= (current.height as nat));
                    assert((ret_root.height as nat) + 1 >= (current.height as nat));
                    assert(!verification::node_member_range(&rebuilt,
                        verification::entry_start(rem),
                        verification::entry_end(rem)));
                    assert(!verification::member_range(&root_option,
                        verification::entry_start(rem),
                        verification::entry_end(rem)));
                    assert forall|s: int, e: int|
                        verification::member_range(&node, s, e) <==> (
                            verification::member_range(&root_option, s, e)
                                || (s == verification::entry_start(rem)
                                    && e == verification::entry_end(rem))
                        )
                    by {
                        assert(verification::member_range(&node, s, e)
                            <==> verification::node_member_range(current, s, e));
                        assert(verification::node_member_range(current, s, e) <==> (
                            verification::node_member_range(&rebuilt, s, e)
                                || (s == verification::entry_start(rem)
                                    && e == verification::entry_end(rem))
                        ));
                        assert(verification::node_member_range(&rebuilt, s, e)
                            <==> verification::node_member_range(&ret_root, s, e));
                        assert(verification::member_range(&root_option, s, e)
                            <==> verification::node_member_range(&ret_root, s, e));
                    };
                    assert(verification::remove_node_post(
                        &node, start@, &root_option, &removed,
                    ));
                },
            }
            assert(verification::remove_node_post(
                &node, start@, &root_option, &removed,
            ));
        }
        return (root_option, removed);
    }
    if start_value > current_start_value {
        #[cfg(verus_only)]
        proof! {
            assert((start_value as int) == start@);
            assert((current_start_value as int) == verification::own_start(current));
            assert(start@ > verification::own_start(current));
            assert(verification::tree_ok(&current.right));
            verification::lemma_tree_ok_option_iff_node(&current.right);
        }
        let right_option = current.right.clone();
        #[cfg(verus_only)]
        proof! {
            assert(right_option == current.right);
            assert(verification::tree_ok(&right_option));
        }
        let (new_right, removed) = remove_node(right_option, start);
        #[cfg(verus_only)]
        proof! {
            assert(verification::remove_node_post(
                &current.right, start@, &new_right, &removed,
            ));
            verification::lemma_tree_ok_option_iff_node(&new_right);
            assert(verification::tree_ok(&new_right));
            verification::lemma_tree_ok_implies_struct(&new_right);
            verification::lemma_tree_ok_height_le_127(&new_right);
            assert(verification::tree_struct(&new_right));
            assert(verification::height_of(&new_right) <= 127);
            verification::lemma_tree_ok_implies_struct(&current.left);
            verification::lemma_tree_ok_height_le_127(&current.left);
            assert(verification::tree_struct(&current.left));
            assert(verification::height_of(&current.left) <= 127);
            match &removed {
                None => {
                    assert(verification::height_of(&new_right)
                        == verification::height_of(&current.right));
                    assert(verification::first_start_of(&new_right)
                        == verification::first_start_of(&current.right));
                    assert(verification::last_end_of(&new_right)
                        == verification::last_end_of(&current.right));
                },
                Some(rem) => {
                    assert(verification::height_of(&new_right)
                        <= verification::height_of(&current.right));
                    assert(verification::height_of(&new_right) + 1
                        >= verification::height_of(&current.right));
                },
            }
            match &new_right {
                None => {},
                Some(new_right_node) => {
                    assert(verification::first_start_of(&current.right)
                        <= new_right_node.first_start@);
                    match &current.right {
                        None => {},
                        Some(old_right) => {
                            assert(old_right.first_start@
                                == verification::first_start_of(&current.right));
                            assert(verification::entry_end(&current.entry)
                                <= old_right.first_start@);
                        },
                    }
                    assert(verification::entry_end(&current.entry)
                        <= new_right_node.first_start@);
                },
            }
            assert(match &new_right {
                None => true,
                Some(new_right_node) => verification::entry_end(&current.entry)
                    <= new_right_node.first_start@,
            });
            assert(match &current.left {
                None => true,
                Some(left) => left.last_end@ <= verification::own_start(current),
            });
        }
        let rebuilt =
            VmaNode::with_children(current.entry.clone(), current.left.clone(), new_right);
        #[cfg(verus_only)]
        proof! {
            assert(verification::with_children_post(
                &rebuilt,
                &current.entry,
                &rebuilt.left,
                &rebuilt.right,
            ));
            assert(rebuilt.left == current.left);
            assert(rebuilt.right == new_right);
            assert(verification::tree_ok(&rebuilt.left));
            assert(verification::tree_ok(&rebuilt.right));
            assert(verification::node_fields_ok(&rebuilt));
            assert((rebuilt.height as nat) == 1 + verification::max_nat(
                verification::height_of(&rebuilt.left),
                verification::height_of(&rebuilt.right),
            ));
            assert((verification::height_of(&rebuilt.left) as nat)
                == verification::height_of(&current.left));
            assert((verification::height_of(&rebuilt.right) as nat)
                == verification::height_of(&new_right));
            verification::lemma_tree_ok_node_member_decompose(current);
            assert(verification::abs_int(
                (verification::left_height(current) as int)
                    - (verification::right_height(current) as int),
            ) <= 1);
            match &removed {
                None => {
                    assert((verification::height_of(&rebuilt.right) as nat)
                        == verification::height_of(&current.right));
                    assert((rebuilt.height as nat) == (current.height as nat));
                    assert(verification::abs_int(
                        (verification::left_height(&rebuilt) as int)
                            - (verification::right_height(&rebuilt) as int),
                    ) <= 1);
                    assert(rebuilt.last_end@ == current.last_end@);
                    match &rebuilt.right {
                        None => {
                            assert(current.right is None);
                            assert(current.last_end@
                                == verification::own_end(current));
                            assert(rebuilt.last_end@
                                == verification::entry_end(&current.entry));
                            assert(verification::own_end(current)
                                == verification::entry_end(&current.entry));
                        },
                        Some(new_right_node) => {
                            assert(verification::last_end_of(&new_right)
                                == new_right_node.last_end@);
                            assert(verification::last_end_of(&new_right)
                                == verification::last_end_of(&current.right));
                            match &current.right {
                                None => {},
                                Some(old_right) => {
                                    assert(verification::last_end_of(&current.right)
                                        == old_right.last_end@);
                                    assert(current.last_end@ == old_right.last_end@);
                                },
                            }
                            assert(rebuilt.last_end@
                                == new_right_node.last_end@);
                            assert(rebuilt.last_end@ == current.last_end@);
                        },
                    }
                    assert(rebuilt.first_start@ == current.first_start@);
                    assert forall|s: int, e: int|
                        verification::node_member_range(&rebuilt, s, e)
                            ==> s != start@
                    by {
                        assert(verification::node_member_range(&rebuilt, s, e)
                            <==> (
                                verification::member_range(&rebuilt.left, s, e)
                                    || (s == verification::entry_start(&current.entry)
                                        && e == verification::entry_end(&current.entry))
                                    || verification::member_range(&rebuilt.right, s, e)
                            ));
                        if verification::member_range(&rebuilt.left, s, e) {
                            verification::lemma_member_range_bounds(
                                &rebuilt.left, s, e,
                            );
                            assert(rebuilt.left is Some);
                            match &rebuilt.left {
                                None => {},
                                Some(left_node) => {
                                    assert(verification::last_end_of(&rebuilt.left)
                                        == left_node.last_end@);
                                    assert(left_node.last_end@
                                        <= verification::own_start(current));
                                    assert(s < e);
                                    assert(e <= left_node.last_end@);
                                    assert(verification::own_start(current)
                                        < start@);
                                    assert(s < start@);
                                    assert(s != start@);
                                },
                            }
                        }
                        if s == verification::entry_start(&current.entry)
                            && e == verification::entry_end(&current.entry)
                        {
                            assert(verification::own_start(current)
                                == verification::entry_start(&current.entry));
                            assert(verification::own_start(current) < start@);
                            assert(s != start@);
                        }
                        if verification::member_range(&rebuilt.right, s, e) {
                            assert(verification::member_range(&new_right, s, e));
                            assert(s != start@);
                        }
                    };
                },
                Some(rem) => {
                    assert((verification::height_of(&rebuilt.right) as nat)
                        <= verification::height_of(&current.right));
                    assert((verification::height_of(&rebuilt.right) as nat)
                        + 1 >= verification::height_of(&current.right));
                    assert((rebuilt.height as nat) <= (current.height as nat));
                    assert((rebuilt.height as nat) + 1 >= (current.height as nat));
                    assert(verification::abs_int(
                        (verification::left_height(&rebuilt) as int)
                            - (verification::right_height(&rebuilt) as int),
                    ) <= 2);
                    assert(rebuilt.last_end@ <= current.last_end@);
                    match &rebuilt.right {
                        None => {
                            assert(current.right is Some);
                            assert(verification::last_end_of(&new_right) == 0);
                            assert(rebuilt.last_end@
                                == verification::entry_end(&current.entry));
                            assert(verification::own_end(current)
                                == verification::entry_end(&current.entry));
                            assert(verification::own_end(current)
                                <= current.last_end@);
                        },
                        Some(new_right_node) => {
                            assert(new_right_node.last_end@
                                <= verification::last_end_of(&current.right));
                            match &current.right {
                                None => {},
                                Some(old_right) => {
                                    assert(verification::last_end_of(&current.right)
                                        == old_right.last_end@);
                                    assert(current.last_end@ == old_right.last_end@);
                                },
                            }
                            assert(rebuilt.last_end@ == new_right_node.last_end@);
                            assert(rebuilt.last_end@ <= current.last_end@);
                        },
                    }
                    assert(rebuilt.first_start@ == current.first_start@);
                },
            }
            assert(rebuilt.first_start@ == current.first_start@);
            match &removed {
                None => {},
                Some(rem) => {
                    assert(!verification::member_range(
                        &rebuilt.right,
                        verification::entry_start(rem),
                        verification::entry_end(rem),
                    ));
                    assert(verification::member_range(&current.right,
                        verification::entry_start(rem),
                        verification::entry_end(rem)));
                    assert(current.right is Some);
                    verification::lemma_tree_ok_option_iff_node(&current.right);
                    assert(verification::tree_ok_node(&current.right->0));
                    verification::lemma_member_range_bounds(
                        &current.right,
                        verification::entry_start(rem),
                        verification::entry_end(rem),
                    );
                    assert(verification::entry_start(rem)
                        < verification::entry_end(rem));
                    assert(verification::node_member_range(&rebuilt,
                        verification::entry_start(rem),
                        verification::entry_end(rem)) <==> (
                        verification::member_range(&rebuilt.left,
                            verification::entry_start(rem),
                            verification::entry_end(rem))
                        || (verification::entry_start(rem)
                                == verification::entry_start(&current.entry)
                            && verification::entry_end(rem)
                                == verification::entry_end(&current.entry))
                        || verification::member_range(&rebuilt.right,
                            verification::entry_start(rem),
                            verification::entry_end(rem))
                    ));
                    match &current.right {
                        None => {},
                        Some(old_right) => {
                            assert(verification::first_start_of(&current.right)
                                == old_right.first_start@);
                            assert(verification::entry_end(&current.entry)
                                <= old_right.first_start@);
                            assert(verification::entry_end(&current.entry)
                                <= verification::entry_start(rem));
                            assert(verification::own_end(current)
                                == verification::entry_end(&current.entry));
                            assert((verification::entry_start(rem) as int)
                                < verification::entry_end(rem));
                        },
                    }
                    if verification::member_range(
                        &rebuilt.left,
                        verification::entry_start(rem),
                        verification::entry_end(rem),
                    ) {
                        verification::lemma_member_range_bounds(
                            &rebuilt.left,
                            verification::entry_start(rem),
                            verification::entry_end(rem),
                        );
                        match &rebuilt.left {
                            None => {},
                            Some(left_node) => {
                                assert(verification::last_end_of(&rebuilt.left)
                                    == left_node.last_end@);
                                assert(verification::entry_end(rem)
                                    <= left_node.last_end@);
                                assert(left_node.last_end@
                                    <= verification::own_start(current));
                                assert(verification::own_start(current)
                                    < verification::own_end(current));
                                assert(verification::entry_end(&current.entry)
                                    <= verification::entry_start(rem));
                                assert(verification::own_end(current)
                                    == verification::entry_end(&current.entry));
                                assert(verification::own_start(current)
                                    < verification::own_end(current));
                                assert(verification::entry_start(rem)
                                    < verification::entry_end(rem));
                                assert(false);
                            },
                        }
                    }
                    assert(!verification::member_range(
                        &rebuilt.left,
                        verification::entry_start(rem),
                        verification::entry_end(rem),
                    ));
                    assert(!(verification::entry_start(rem)
                            == verification::entry_start(&current.entry)
                        && verification::entry_end(rem)
                            == verification::entry_end(&current.entry)));
                    assert(!verification::node_member_range(
                        &rebuilt,
                        verification::entry_start(rem),
                        verification::entry_end(rem),
                    ));
                },
            }
            assert forall|s: int, e: int|
                verification::node_member_range(current, s, e) <==> (
                    verification::node_member_range(&rebuilt, s, e)
                        || match &removed {
                            None => false,
                            Some(rem) => (
                                s == verification::entry_start(rem)
                                    && e == verification::entry_end(rem)
                            ),
                        }
                )
            by {
                assert(verification::node_member_range(current, s, e) <==> (
                    verification::member_range(&current.left, s, e)
                        || (verification::own_start(current) == s
                            && verification::own_end(current) == e)
                        || verification::member_range(&current.right, s, e)
                ));
                assert(verification::node_member_range(&rebuilt, s, e) <==> (
                    verification::member_range(&rebuilt.left, s, e)
                        || (verification::entry_start(&current.entry) == s
                            && verification::entry_end(&current.entry) == e)
                        || verification::member_range(&rebuilt.right, s, e)
                ));
                assert(verification::own_start(current)
                    == verification::entry_start(&current.entry));
                assert(verification::own_end(current)
                    == verification::entry_end(&current.entry));
                assert(verification::member_range(&rebuilt.left, s, e)
                    <==> verification::member_range(&current.left, s, e));
                assert(verification::member_range(&rebuilt.right, s, e)
                    <==> verification::member_range(&new_right, s, e));
                match &removed {
                    None => {
                        assert(verification::member_range(&current.right, s, e)
                            <==> verification::member_range(&new_right, s, e));
                    },
                    Some(rem) => {
                        assert(verification::member_range(&current.right, s, e)
                            <==> (
                                verification::member_range(&new_right, s, e)
                                    || (s == verification::entry_start(rem)
                                        && e == verification::entry_end(rem))
                            ));
                    },
                }
            };
            assert(((rebuilt.height as nat) + 1 == (current.height as nat))
                ==> verification::abs_int(
                    (verification::left_height(&rebuilt) as int)
                        - (verification::right_height(&rebuilt) as int),
                ) <= 1);
        }
        let ret_root = rebalance(rebuilt);
        let root_option = Some(ret_root);
        #[cfg(verus_only)]
        proof! {
            assert(verification::rebalance_post(&rebuilt, &ret_root));
            assert(verification::tree_ok_node(&ret_root));
            assert(verification::node_membership_same(&rebuilt, &ret_root));
            assert(ret_root.first_start@ == rebuilt.first_start@);
            assert(ret_root.last_end@ == rebuilt.last_end@);
            assert((ret_root.height as nat) <= (rebuilt.height as nat));
            assert((ret_root.height as nat) + 1 >= (rebuilt.height as nat));
            assert(((rebuilt.height as nat) + 1 == (current.height as nat))
                ==> ((ret_root.height as nat) == (rebuilt.height as nat)));
            verification::lemma_tree_ok_option_iff_node(&root_option);
            assert(verification::tree_ok(&root_option));
            assert(verification::height_of(&node) == (current.height as nat));
            assert(verification::first_start_of(&node) == current.first_start@);
            assert(verification::last_end_of(&node) == current.last_end@);
            assert(verification::member_range(&root_option, 0, 0)
                == verification::node_member_range(&ret_root, 0, 0));
            match &removed {
                None => {
                    assert((ret_root.height as nat) == (current.height as nat));
                    assert(ret_root.first_start@ == current.first_start@);
                    assert(ret_root.last_end@ == current.last_end@);
                    assert forall|s: int, e: int|
                        verification::member_range(&node, s, e)
                            <==> verification::member_range(&root_option, s, e)
                    by {
                        assert(verification::member_range(&node, s, e)
                            <==> verification::node_member_range(current, s, e));
                        assert(verification::node_member_range(current, s, e)
                            <==> verification::node_member_range(&rebuilt, s, e));
                        assert(verification::node_member_range(&rebuilt, s, e)
                            <==> verification::node_member_range(&ret_root, s, e));
                        assert(verification::member_range(&root_option, s, e)
                            <==> verification::node_member_range(&ret_root, s, e));
                    };
                    assert forall|s: int, e: int|
                        verification::member_range(&root_option, s, e)
                            ==> s != start@
                    by {
                        assert(verification::member_range(&root_option, s, e)
                            <==> verification::node_member_range(&ret_root, s, e));
                        assert(verification::node_member_range(&ret_root, s, e)
                            <==> verification::node_member_range(&rebuilt, s, e));
                    };
                    assert(verification::remove_node_post(
                        &node, start@, &root_option, &removed,
                    ));
                },
                Some(rem) => {
                    assert(verification::entry_start(rem) == start@);
                    assert(ret_root.first_start@ >= current.first_start@);
                    assert(ret_root.last_end@ <= current.last_end@);
                    assert((ret_root.height as nat) <= (current.height as nat));
                    assert((ret_root.height as nat) + 1 >= (current.height as nat));
                    assert(!verification::node_member_range(&rebuilt,
                        verification::entry_start(rem),
                        verification::entry_end(rem)));
                    assert(!verification::member_range(&root_option,
                        verification::entry_start(rem),
                        verification::entry_end(rem)));
                    assert forall|s: int, e: int|
                        verification::member_range(&node, s, e) <==> (
                            verification::member_range(&root_option, s, e)
                                || (s == verification::entry_start(rem)
                                    && e == verification::entry_end(rem))
                        )
                    by {
                        assert(verification::member_range(&node, s, e)
                            <==> verification::node_member_range(current, s, e));
                        assert(verification::node_member_range(current, s, e) <==> (
                            verification::node_member_range(&rebuilt, s, e)
                                || (s == verification::entry_start(rem)
                                    && e == verification::entry_end(rem))
                        ));
                        assert(verification::node_member_range(&rebuilt, s, e)
                            <==> verification::node_member_range(&ret_root, s, e));
                        assert(verification::member_range(&root_option, s, e)
                            <==> verification::node_member_range(&ret_root, s, e));
                    };
                    assert(verification::remove_node_post(
                        &node, start@, &root_option, &removed,
                    ));
                },
            }
            assert(verification::remove_node_post(
                &node, start@, &root_option, &removed,
            ));
        }
        return (root_option, removed);
    }
    #[cfg(verus_only)]
    proof! {
        assert((start_value as int) == start@);
        assert((current_start_value as int) == verification::own_start(current));
        assert(start@ == verification::own_start(current));
    }
    let (new_root, removed_entry) = remove_here_node(current, start);
    let removed = Some(removed_entry);
    #[cfg(verus_only)]
    proof! {
        assert(verification::remove_here_post(
            current, start@, &new_root, &removed->0,
        ));
        assert(verification::tree_ok_node(current));
        assert(verification::entry_start(&removed_entry) == start@);
        assert(verification::height_of(&node) == (current.height as nat));
        assert(verification::first_start_of(&node) == current.first_start@);
        assert(verification::last_end_of(&node) == current.last_end@);
        match &new_root {
            None => {},
            Some(new_root_node) => {
                assert(verification::tree_ok_node(new_root_node));
                assert(new_root_node.first_start@ >= current.first_start@);
                assert(new_root_node.last_end@ <= current.last_end@);
            },
        }
        assert(verification::height_of(&new_root) <= (current.height as nat));
        assert(verification::height_of(&new_root) + 1
            >= (current.height as nat));
        assert(!verification::member_range(
            &new_root,
            verification::entry_start(&removed_entry),
            verification::entry_end(&removed_entry),
        ));
        assert forall|s: int, e: int|
            verification::member_range(&node, s, e) <==> (
                verification::member_range(&new_root, s, e)
                    || (s == verification::entry_start(&removed_entry)
                        && e == verification::entry_end(&removed_entry))
            )
        by {
            assert(verification::member_range(&node, s, e)
                <==> verification::node_member_range(current, s, e));
            assert(verification::node_member_range(current, s, e) <==> (
                verification::member_range(&new_root, s, e)
                    || (s == verification::entry_start(&removed_entry)
                        && e == verification::entry_end(&removed_entry))
            ));
        };
        assert(verification::remove_node_post(
            &node, start@, &new_root, &removed,
        ));
    }
    (new_root, removed)
}

impl VmaMap {
    pub fn len(&self) -> usize {
        self.root.as_ref().map_or(0, |root| root.subtree_len)
    }

    pub fn is_empty(&self) -> bool {
        self.root.is_none()
    }

    /// Derives Linux `mm->locked_vm` from the immutable VMA root.
    ///
    /// Subtree totals are derived when path-copy nodes are constructed, so
    /// old roots retain their own totals without a mutable charge ledger.
    pub(crate) fn locked_pages(&self) -> Option<u64> {
        self.root.as_ref().map_or(Some(0), |root| root.locked_pages)
    }

    pub fn lookup(&self, address: VirtAddr) -> Option<Arc<VmaSnapshot>> {
        self.lookup_entry(address)
            .map(|entry| entry.snapshot.clone())
    }

    pub(super) fn lookup_entry(&self, address: VirtAddr) -> Option<Arc<VmaEntry>> {
        let mut node = self.root.clone();
        let mut candidate = None;
        while let Some(current) = node {
            if address < current.entry.snapshot.range.start {
                node = current.left.clone();
            } else {
                candidate = Some(current.entry.clone());
                node = current.right.clone();
            }
        }
        candidate.filter(|entry| entry.snapshot.contains(address))
    }

    /// Visits every VMA intersecting `range` in ascending order, stopping as
    /// soon as `visit` returns `false`.
    ///
    /// VMAs never overlap, so each subtree covers one contiguous stretch of
    /// address space and two facts prune the descent: a left subtree ends at
    /// or before its parent's start, so it can only reach `range` when the
    /// parent starts after `range.start`; a right subtree starts at or after
    /// its parent's end, so it holds nothing once `range` ends there. What is
    /// left is the search path plus the matches, without materialising the
    /// tree or touching a single reference count for a VMA that does not
    /// intersect.
    pub fn for_each_overlapping(
        &self,
        range: VirtAddrRange,
        mut visit: impl FnMut(&Arc<VmaSnapshot>) -> bool,
    ) {
        self.for_each_overlapping_entry(range, |entry| visit(&entry.snapshot));
    }

    /// [`Self::for_each_overlapping`] over the entries, for the callers that
    /// need the mapping operation and not just the snapshot.
    pub(super) fn for_each_overlapping_entry(
        &self,
        range: VirtAddrRange,
        mut visit: impl FnMut(&Arc<VmaEntry>) -> bool,
    ) {
        let mut visited = 0;
        Self::visit_overlapping(&self.root, range, &mut visited, &mut visit);
    }

    /// `for_each_overlapping` with the node count the descent paid, which is
    /// what the regression test asserts on: the result of a range lookup is
    /// the same whether or not the tree was walked in full, so only the cost
    /// distinguishes them.
    fn visit_overlapping(
        node: &Option<Arc<VmaNode>>,
        range: VirtAddrRange,
        visited: &mut usize,
        visit: &mut impl FnMut(&Arc<VmaEntry>) -> bool,
    ) -> bool {
        let Some(current) = node else {
            return true;
        };
        *visited += 1;
        let vma = current.entry.snapshot.range;
        if range.start < vma.start && !Self::visit_overlapping(&current.left, range, visited, visit)
        {
            return false;
        }
        if vma.overlaps(range) && !visit(&current.entry) {
            return false;
        }
        if range.end > vma.end && !Self::visit_overlapping(&current.right, range, visited, visit) {
            return false;
        }
        true
    }

    /// Looks up every VMA intersecting a checked range.  Returned snapshots
    /// own their metadata and can safely be used after the publication lock is
    /// released or while a backend performs I/O.
    pub fn lookup_range(&self, range: VirtAddrRange) -> Vec<Arc<VmaSnapshot>> {
        let mut found = Vec::new();
        self.for_each_overlapping(range, |vma| {
            found.push(vma.clone());
            true
        });
        found
    }

    pub fn contains_range(&self, start: VirtAddr, size: usize) -> bool {
        let Some(request) = VirtAddrRange::try_from_start_size(start, size) else {
            return false;
        };
        if request.is_empty() {
            return false;
        }
        let mut cursor = request.start;
        let mut covered = false;
        self.for_each_overlapping(request, |vma| {
            if vma.range.end <= cursor {
                return true;
            }
            if vma.range.start > cursor {
                return false;
            }
            // A VMA may extend beyond the requested range.  Clamp the
            // progress marker instead of constructing an invalid
            // `AddrRange` whose start is greater than its end.
            cursor = vma.range.end.min(request.end);
            if cursor >= request.end {
                covered = true;
                return false;
            }
            true
        });
        covered
    }

    fn fragment_with_huge_page_advice(
        source: &VmaEntry,
        start: VirtAddr,
        end: VirtAddr,
        id: VmaId,
        advice: HugePageAdvice,
    ) -> Option<Arc<VmaEntry>> {
        let fragment = source.fragment(start, end, id)?;
        let mut snapshot = (*fragment.snapshot).clone();
        snapshot.huge_page_advice = advice;
        VmaEntry::new_checked(snapshot, fragment.operation.clone())
    }

    fn update_one_huge_page_advice(
        &self,
        source: &Arc<VmaEntry>,
        range: VirtAddrRange,
        advice: HugePageAdvice,
    ) -> Option<Self> {
        if range.start < source.snapshot.range.start || range.end > source.snapshot.range.end {
            return None;
        }
        if source.snapshot.huge_page_advice == advice {
            return Some(self.clone());
        }

        let (mut updated, removed) = self.remove_entry(source.snapshot.range.start)?;
        if removed.snapshot.id != source.snapshot.id {
            return None;
        }
        let mut retained_id = Some(source.snapshot.id);
        if source.snapshot.range.start < range.start {
            let head = Self::fragment_with_huge_page_advice(
                source,
                source.snapshot.range.start,
                range.start,
                retained_id.take().unwrap_or_else(allocate_vma_id),
                source.snapshot.huge_page_advice,
            )?;
            updated = updated.insert_entry(head)?;
        }
        let body = Self::fragment_with_huge_page_advice(
            source,
            range.start,
            range.end,
            retained_id.take().unwrap_or_else(allocate_vma_id),
            advice,
        )?;
        updated = updated.insert_entry(body)?;
        if range.end < source.snapshot.range.end {
            let tail = Self::fragment_with_huge_page_advice(
                source,
                range.end,
                source.snapshot.range.end,
                retained_id.take().unwrap_or_else(allocate_vma_id),
                source.snapshot.huge_page_advice,
            )?;
            updated = updated.insert_entry(tail)?;
        }
        Some(updated)
    }

    /// Returns a successor root with every VMA fragment intersecting `range`
    /// removed.  Executable operations are split together with their public
    /// metadata, so source coordinates and backing-object ownership cannot
    /// diverge during a partial `munmap`.
    pub(super) fn without_range(&self, range: VirtAddrRange) -> Option<Self> {
        if range.is_empty() {
            return Some(self.clone());
        }

        let mut affected = Vec::new();
        self.for_each_overlapping_entry(range, |entry| {
            affected.push(entry.clone());
            true
        });
        let mut updated = self.clone();
        for source in affected {
            let (next, removed) = updated.remove_entry(source.snapshot.range.start)?;
            if removed.snapshot.id != source.snapshot.id {
                return None;
            }
            updated = next;

            let mut retained_id = Some(source.snapshot.id);
            if source.snapshot.range.start < range.start {
                let head = source.fragment(
                    source.snapshot.range.start,
                    source.snapshot.range.end.min(range.start),
                    retained_id.take().unwrap_or_else(allocate_vma_id),
                )?;
                updated = updated.insert_entry(head)?;
            }
            if source.snapshot.range.end > range.end {
                let tail = source.fragment(
                    source.snapshot.range.start.max(range.end),
                    source.snapshot.range.end,
                    retained_id.take().unwrap_or_else(allocate_vma_id),
                )?;
                updated = updated.insert_entry(tail)?;
            }
        }
        Some(updated)
    }

    /// Returns a successor root with `range` assigned new current and
    /// userspace-reported permissions.  The maximum Linux `VM_MAY*` envelope
    /// remains unchanged and every executable operation is carved at the same
    /// boundaries as its immutable snapshot.
    pub(super) fn with_permissions(
        &self,
        range: VirtAddrRange,
        rights: MappingRights,
        reported_rights: MappingRights,
    ) -> Option<Self> {
        if range.is_empty() || !self.contains_range(range.start, range.size()) {
            return None;
        }

        let mut affected = Vec::new();
        self.for_each_overlapping_entry(range, |entry| {
            affected.push(entry.clone());
            true
        });
        let mut updated = self.clone();
        for source in affected {
            let (next, removed) = updated.remove_entry(source.snapshot.range.start)?;
            if removed.snapshot.id != source.snapshot.id {
                return None;
            }
            updated = next;

            let intersection = VirtAddrRange::new(
                source.snapshot.range.start.max(range.start),
                source.snapshot.range.end.min(range.end),
            );
            let mut retained_id = Some(source.snapshot.id);
            if source.snapshot.range.start < intersection.start {
                let head = source.fragment(
                    source.snapshot.range.start,
                    intersection.start,
                    retained_id.take().unwrap_or_else(allocate_vma_id),
                )?;
                updated = updated.insert_entry(head)?;
            }

            let body = source.fragment(
                intersection.start,
                intersection.end,
                retained_id.take().unwrap_or_else(allocate_vma_id),
            )?;
            let mut body_snapshot = (*body.snapshot).clone();
            body_snapshot.rights = rights;
            body_snapshot.reported_rights = reported_rights;
            let body_entry = VmaEntry::new_checked(body_snapshot, body.operation.clone())?;
            updated = updated.insert_entry(body_entry)?;

            if intersection.end < source.snapshot.range.end {
                let tail = source.fragment(
                    intersection.end,
                    source.snapshot.range.end,
                    retained_id.take().unwrap_or_else(allocate_vma_id),
                )?;
                updated = updated.insert_entry(tail)?;
            }
        }
        updated.coalesce_compatible_near(range)
    }

    /// Returns a successor root with Linux VMA locking policy applied to a
    /// fully mapped range. Partial updates path-copy the affected VMA into
    /// head/body/tail fragments; only fragments with identical lock policy may
    /// coalesce again.
    pub(super) fn with_lock_mode(
        &self,
        range: VirtAddrRange,
        lock_mode: VmaLockMode,
    ) -> Option<Self> {
        if range.is_empty() || !self.contains_range(range.start, range.size()) {
            return None;
        }

        let mut affected = Vec::new();
        self.for_each_overlapping_entry(range, |entry| {
            affected.push(entry.clone());
            true
        });
        let mut updated = self.clone();
        for source in affected {
            let (next, removed) = updated.remove_entry(source.snapshot.range.start)?;
            if removed.snapshot.id != source.snapshot.id {
                return None;
            }
            updated = next;

            let intersection = VirtAddrRange::new(
                source.snapshot.range.start.max(range.start),
                source.snapshot.range.end.min(range.end),
            );
            let mut retained_id = Some(source.snapshot.id);
            if source.snapshot.range.start < intersection.start {
                let head = source.fragment(
                    source.snapshot.range.start,
                    intersection.start,
                    retained_id.take().unwrap_or_else(allocate_vma_id),
                )?;
                updated = updated.insert_entry(head)?;
            }

            let body = source.fragment(
                intersection.start,
                intersection.end,
                retained_id.take().unwrap_or_else(allocate_vma_id),
            )?;
            let mut body_snapshot = (*body.snapshot).clone();
            body_snapshot.lock_mode = lock_mode;
            let body_entry = VmaEntry::new_checked(body_snapshot, body.operation.clone())?;
            updated = updated.insert_entry(body_entry)?;

            if intersection.end < source.snapshot.range.end {
                let tail = source.fragment(
                    intersection.end,
                    source.snapshot.range.end,
                    retained_id.take().unwrap_or_else(allocate_vma_id),
                )?;
                updated = updated.insert_entry(tail)?;
            }
        }
        updated.coalesce_compatible_near(range)
    }

    /// Returns a successor root with one Linux VMA advice policy update
    /// applied to every VMA fragment in `range`.
    pub(super) fn with_advice_update(
        &self,
        range: VirtAddrRange,
        update: VmaAdviceUpdate,
    ) -> Option<Self> {
        if range.is_empty() || !self.contains_range(range.start, range.size()) {
            return None;
        }

        let mut affected = Vec::new();
        self.for_each_overlapping_entry(range, |entry| {
            affected.push(entry.clone());
            true
        });
        let mut updated = self.clone();
        for source in affected {
            let (next, removed) = updated.remove_entry(source.snapshot.range.start)?;
            if removed.snapshot.id != source.snapshot.id {
                return None;
            }
            updated = next;

            let intersection = VirtAddrRange::new(
                source.snapshot.range.start.max(range.start),
                source.snapshot.range.end.min(range.end),
            );
            let mut retained_id = Some(source.snapshot.id);
            if source.snapshot.range.start < intersection.start {
                let head = source.fragment(
                    source.snapshot.range.start,
                    intersection.start,
                    retained_id.take().unwrap_or_else(allocate_vma_id),
                )?;
                updated = updated.insert_entry(head)?;
            }

            let body = source.fragment(
                intersection.start,
                intersection.end,
                retained_id.take().unwrap_or_else(allocate_vma_id),
            )?;
            let mut body_snapshot = (*body.snapshot).clone();
            body_snapshot.advice_policy = body_snapshot.advice_policy.apply(update);
            let body_entry = VmaEntry::new_checked(body_snapshot, body.operation.clone())?;
            updated = updated.insert_entry(body_entry)?;

            if intersection.end < source.snapshot.range.end {
                let tail = source.fragment(
                    intersection.end,
                    source.snapshot.range.end,
                    retained_id.take().unwrap_or_else(allocate_vma_id),
                )?;
                updated = updated.insert_entry(tail)?;
            }
        }
        updated.coalesce_compatible_near(range)
    }

    /// Merges adjacent fragments only when the public mapping identity,
    /// permissions, policy, advice and source coordinates all agree.  The
    /// first fragment's operation starts at the merged range and therefore
    /// remains the executable owner for the combined VMA.
    fn coalesce_compatible_near(&self, changed: VirtAddrRange) -> Option<Self> {
        let mut first = self.lookup_entry(changed.start)?;
        // Only compatible neighbors can join a run changed by this update.
        // Look them up by address instead of scanning unrelated mappings.
        while let Some(address) = first.start().checked_sub(1) {
            let Some(previous) = self.lookup_entry(address) else {
                break;
            };
            if !previous.snapshot.can_merge_with(&first.snapshot) {
                break;
            }
            first = previous;
        }
        let mut ordered = Vec::new();
        self.for_each_overlapping_entry(VirtAddrRange::new(first.start(), changed.end), |entry| {
            ordered.push(entry.clone());
            true
        });
        while let Some(last) = ordered.last() {
            let Some(next) = self.lookup_entry(last.end()) else {
                break;
            };
            if !last.snapshot.can_merge_with(&next.snapshot) {
                break;
            }
            ordered.push(next);
        }
        let mut updated = self.clone();
        let mut index = 0;
        while index < ordered.len() {
            let first = index;
            while index + 1 < ordered.len()
                && ordered[index]
                    .snapshot
                    .can_merge_with(ordered[index + 1].snapshot.as_ref())
            {
                index += 1;
            }
            if index > first {
                for entry in &ordered[first..=index] {
                    let (next, removed) = updated.remove_entry(entry.snapshot.range.start)?;
                    if removed.snapshot.id != entry.snapshot.id {
                        return None;
                    }
                    updated = next;
                }
                let merged = ordered[first]
                    .snapshot
                    .merge_through(ordered[index].snapshot.as_ref())?;
                updated =
                    updated.insert_with_operation(merged, ordered[first].operation.clone())?;
            }
            index += 1;
        }
        Some(updated)
    }

    /// Returns a successor root with `advice` applied to a fully mapped range.
    ///
    /// Every affected interval is replaced through path-copy updates.  The
    /// original root remains a complete rollback preimage until the caller
    /// publishes the successor through its address-space mutation gate.
    pub fn with_huge_page_advice(
        &self,
        range: VirtAddrRange,
        advice: HugePageAdvice,
    ) -> Option<Self> {
        if range.is_empty() || !self.contains_range(range.start, range.size()) {
            return None;
        }
        let mut affected = Vec::new();
        self.for_each_overlapping_entry(range, |entry| {
            affected.push(entry.clone());
            true
        });
        let mut updated = self.clone();
        for source in affected {
            let fragment = VirtAddrRange::new(
                source.snapshot.range.start.max(range.start),
                source.snapshot.range.end.min(range.end),
            );
            updated = updated.update_one_huge_page_advice(&source, fragment, advice)?;
        }
        updated.coalesce_compatible_near(range)
    }
}

#[cfg_attr(feature = "verus", verus_verify)]
impl<R, O> VmaMap<R, O> {
    /// Finds a free, aligned interval without exposing mutable tree nodes.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                map_tree_ok(self),
            ensures
                #[verifier::proof_note("vma_search_lowest_address")]
                map_find_free_area_post(
                    self, hint, size, limit, align, ret
                ),
                #[verifier::proof_note("vma_search_pruning_preserves_fit")]
                map_find_free_area_post(
                    self, hint, size, limit, align, ret
                ),
        )
    )]
    pub fn find_free_area(
        &self,
        hint: VirtAddr,
        size: usize,
        limit: VirtAddrRange,
        align: usize,
    ) -> Option<VirtAddr> {
        let created = FreeAreaSearch::new(hint, size, limit, align);
        let mut search = match created {
            Some(search) => search,
            None => {
                #[cfg(verus_only)]
                proof! {
                    assert(!verification::request_is_valid(
                        hint, size, limit, align,
                    ));
                    assert(verification::find_free_area_post(
                        self, hint, size, limit, align, None,
                    ));
                }
                return None;
            }
        };
        #[cfg(verus_only)]
        proof! {
            ax_memory_addr::lemma_virt_addr_bounds(hint);
            ax_memory_addr::lemma_virt_addr_bounds(limit.start);
            ax_memory_addr::lemma_virt_addr_bounds(limit.end);
            assert(0 <= hint@ && hint@ <= verification::MAX_ADDR());
            assert(0 <= limit.start@ && limit.start@ <= verification::MAX_ADDR());
            assert(0 <= limit.end@ && limit.end@ <= verification::MAX_ADDR());
            assert(verification::search_wf(&search));
            assert(search.size == size);
            assert(search.align == align);
            assert(search.end@ == limit.end@);
            assert(verification::candidate_value(&search)
                == verification::advance_result(
                    verification::max_int(hint@, limit.start@),
                    size as int,
                    align as int,
                    limit.end@,
                ));
        }
        let _old_candidate = search.candidate;
        let visit_result = search.visit(&self.root);
        match visit_result {
            Some(found) => {
                #[cfg(verus_only)]
                proof! {
                    assert(verification::opt_candidate(_old_candidate)
                        == verification::advance_result(
                            verification::max_int(hint@, limit.start@),
                            size as int,
                            align as int,
                            limit.end@,
                        ));
                    assert(match verification::opt_candidate(_old_candidate) {
                        None => false,
                        Some(c0) => verification::visit_some_post(
                            found@,
                            c0,
                            size as int,
                            align as int,
                            limit.end@,
                            &self.root,
                        ),
                    });
                    verification::lemma_find_some_from_visit(
                        &self.root,
                        hint,
                        size,
                        limit,
                        align,
                        verification::opt_candidate(_old_candidate),
                        found@,
                    );
                    assert(verification::find_free_area_post(
                        self, hint, size, limit, align, Some(found),
                    ));
                }
                Some(found)
            }
            None => {
                let _after_visit = search.candidate;
                #[cfg(verus_only)]
                proof! {
                    assert(verification::opt_candidate(_after_visit)
                        == verification::candidate_value(&search));
                    assert(verification::search_wf(&search));
                    assert(search.size == size);
                    assert(search.align == align);
                    assert(search.end@ == limit.end@);
                    assert(match verification::opt_candidate(_old_candidate) {
                        None => verification::opt_candidate(_after_visit) is None,
                        Some(c0) => verification::visit_none_post(
                            c0,
                            verification::opt_candidate(_after_visit),
                            size as int,
                            align as int,
                            limit.end@,
                            &self.root,
                        ),
                    });
                }
                let fits = search.fits_before(limit.end);
                #[cfg(verus_only)]
                proof! {
                    assert(verification::fits_before_post(
                        &search, limit.end, fits,
                    ));
                    verification::lemma_find_none_from_visit(
                        &search,
                        &self.root,
                        hint,
                        size,
                        limit,
                        align,
                        verification::opt_candidate(_old_candidate),
                        verification::opt_candidate(_after_visit),
                        fits,
                    );
                    assert(verification::find_free_area_post(
                        self, hint, size, limit, align, fits,
                    ));
                }
                fits
            }
        }
    }

    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                verification::tree_ok(&self.root),
                verification::entry_range_ok(&entry),
            ensures
                #[verifier::proof_note("vma_update_tree_summary")]
                verification::insert_entry_post(self, &entry, &ret),
                #[verifier::proof_note("vma_insert_nonoverlap")]
                verification::insert_entry_post(self, &entry, &ret),
        )
    )]
    pub(super) fn insert_entry(&self, entry: Arc<VmaEntry<R, O>>) -> Option<Self> {
        let root_arg = self.root.clone();
        #[cfg(verus_only)]
        proof! {
            assert(root_arg == self.root);
            assert(verification::tree_ok(&root_arg));
        }
        let result = insert_node(root_arg, entry);
        match result {
            Ok(root) => {
                let ret = Some(Self { root: Some(root) });
                #[cfg(verus_only)]
                proof! {
                    assert(verification::insert_node_post(
                        &self.root,
                        &entry,
                        Ok(root),
                    ));
                    assert(verification::insert_entry_post(self, &entry, &ret));
                }
                ret
            }
            Err(()) => {
                #[cfg(verus_only)]
                proof! {
                    assert(verification::insert_node_post(
                        &self.root,
                        &entry,
                        Err(()),
                    ));
                    assert(verification::insert_entry_post(self, &entry, &None));
                }
                None
            }
        }
    }

    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                verification::tree_ok(&self.root),
            ensures
                #[verifier::proof_note("vma_update_tree_summary")]
                verification::remove_entry_post(self, start@, &ret),
                #[verifier::proof_note("vma_remove_preserves_set")]
                verification::remove_entry_post(self, start@, &ret),
        )
    )]
    fn remove_entry(&self, start: VirtAddr) -> Option<(Self, Arc<VmaEntry<R, O>>)> {
        let root_arg = self.root.clone();
        #[cfg(verus_only)]
        proof! {
            assert(root_arg == self.root);
            assert(verification::tree_ok(&root_arg));
        }
        let (new_root, removed) = remove_node(root_arg, start);
        #[cfg(verus_only)]
        proof! {
            assert(verification::remove_node_post(
                &self.root, start@, &new_root, &removed,
            ));
        }
        match removed {
            None => {
                #[cfg(verus_only)]
                proof! {
                    assert forall|s: int, e: int|
                        verification::member_range(&self.root, s, e)
                            ==> s != start@
                    by {
                        assert(verification::member_range(&self.root, s, e)
                            <==> verification::member_range(&new_root, s, e));
                    };
                    assert(verification::remove_entry_post(self, start@, &None));
                }
                None
            }
            Some(entry) => {
                let ret = Some((Self { root: new_root }, entry));
                #[cfg(verus_only)]
                proof! {
                    assert(verification::remove_entry_post(self, start@, &ret));
                }
                ret
            }
        }
    }
}

impl VmaMap {
    fn group_for_descriptor(&self, descriptor: VmaDescriptor) -> Arc<MappingGroup> {
        // Fresh mapping IDs normally exceed every ID in this immutable root.
        // The bound is derived from actual entries, so skipping the walk is
        // valid even when callers provide IDs out of allocation order.
        if self
            .root
            .as_ref()
            .is_some_and(|root| descriptor.mapping <= root.max_mapping_id)
            && let Some(entry) = self
                .entry_refs()
                .find(|entry| same_mapping_group(&entry.snapshot, descriptor))
        {
            return entry.snapshot.group.clone();
        }
        MappingGroup::new(
            descriptor.mapping,
            descriptor.source,
            descriptor.page_policy,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn prepare_mapping_entry(
        &self,
        range: VirtAddrRange,
        rights: MappingRights,
        reported_rights: MappingRights,
        max_rights: MappingRights,
        huge_page_advice: HugePageAdvice,
        lock_mode: VmaLockMode,
        advice_policy: VmaAdvicePolicy,
        operation: MappingOperation,
    ) -> Option<Arc<VmaEntry>> {
        if range.is_empty() {
            return None;
        }
        let descriptor = operation.vma_descriptor(range.start);
        VmaEntry::new_checked(
            VmaSnapshot {
                id: allocate_vma_id(),
                range,
                rights,
                reported_rights,
                max_rights,
                group: self.group_for_descriptor(descriptor),
                source_offset: descriptor.source_offset,
                huge_page_advice,
                lock_mode,
                advice_policy,
            },
            operation,
        )
    }

    pub(super) fn prepare_fork_mapping_entry(
        &self,
        parent: &VmaEntry,
        operation: MappingOperation,
    ) -> Option<Arc<VmaEntry>> {
        let snapshot = parent.snapshot();
        if snapshot.range.is_empty() {
            return None;
        }
        let descriptor = operation.vma_descriptor(snapshot.range.start);
        // Mapping groups are immutable metadata. Retain the parent's group
        // when the cloned backend still describes the same mapping.
        let group = if same_mapping_group(snapshot, descriptor) {
            snapshot.group.clone()
        } else {
            self.group_for_descriptor(descriptor)
        };
        VmaEntry::new_checked(
            VmaSnapshot {
                id: allocate_vma_id(),
                group,
                source_offset: descriptor.source_offset,
                lock_mode: VmaLockMode::Unlocked,
                ..(**snapshot).clone()
            },
            operation,
        )
    }

    /// Prepares the complete metadata successor for a fresh mapping or a
    /// `MAP_FIXED` replacement. No PTE or externally visible root is changed.
    pub(super) fn with_mapping_entry(&self, entry: Arc<VmaEntry>, replace: bool) -> Option<Self> {
        if !replace {
            // insert_node rejects intersecting intervals without a separate
            // traversal of the current tree.
            return self.insert_entry(entry);
        }
        let range = entry.range();
        let base = if self.overlaps(range) {
            self.without_range(range)?
        } else {
            self.clone()
        };
        base.insert_entry(entry)
    }

    /// Prepares a successor in which the VMA containing `address` has been
    /// extended to the right. The interval-tree insertion is the overlap
    /// check, while the caller separately validates/maps the new suffix.
    pub(super) fn with_extended_right(
        &self,
        address: VirtAddr,
        additional_size: usize,
    ) -> Option<Self> {
        let source = self.lookup_entry(address)?;
        let (without_source, removed) = self.remove_entry(source.start())?;
        if removed.snapshot.id != source.snapshot.id {
            return None;
        }
        let extended = source.extended_right(additional_size)?;
        let grown = extended.snapshot.range;
        without_source
            .insert_entry(extended)?
            .coalesce_compatible_near(grown)
    }

    pub(super) fn insert_with_operation(
        &self,
        vma: VmaSnapshot,
        operation: MappingOperation,
    ) -> Option<Self> {
        self.insert_entry(VmaEntry::new_checked(vma, operation)?)
    }

    pub fn remove(&self, start: VirtAddr) -> Option<(Self, Arc<VmaSnapshot>)> {
        self.remove_entry(start)
            .map(|(map, entry)| (map, entry.snapshot.clone()))
    }

    pub fn iter(&self) -> impl Iterator<Item = Arc<VmaSnapshot>> {
        self.entry_refs().map(|entry| entry.snapshot.clone())
    }

    pub(super) fn iter_entries(&self) -> impl Iterator<Item = Arc<VmaEntry>> {
        self.entry_refs().cloned()
    }

    /// Borrows the immutable root for an ordered walk. Only the search stack
    /// is allocated; callers clone metadata only when they retain an item.
    fn entry_refs(&self) -> impl Iterator<Item = &Arc<VmaEntry>> {
        let height = self
            .root
            .as_ref()
            .map_or(0, |root| usize::from(root.height));
        let mut stack = Vec::with_capacity(height);
        let mut node = self.root.as_deref();
        core::iter::from_fn(move || {
            while let Some(current) = node {
                node = current.left.as_deref();
                stack.push(current);
            }
            let current = stack.pop()?;
            node = current.right.as_deref();
            Some(&current.entry)
        })
    }

    pub(super) fn overlaps(&self, range: VirtAddrRange) -> bool {
        if self.lookup_entry(range.start).is_some() {
            return true;
        }
        let mut found = false;
        self.for_each_overlapping_entry(range, |_| {
            found = true;
            false
        });
        found
    }
}

fn same_mapping_group(candidate: &VmaSnapshot, descriptor: VmaDescriptor) -> bool {
    candidate.group.id == descriptor.mapping
        && candidate.group.source.as_ref() == &descriptor.source
        && candidate.group.page_policy == descriptor.page_policy
}

/// Creates a process-wide unique VMA identifier.
pub fn allocate_vma_id() -> VmaId {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    VmaId::new(NEXT_ID.fetch_add(1, Ordering::Relaxed))
}

/// Creates a process-wide unique logical mapping-group identifier.
pub fn allocate_mapping_id() -> MappingId {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    MappingId::new(NEXT_ID.fetch_add(1, Ordering::Relaxed))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(start: usize, size: usize) -> (VmaSnapshot, MappingOperation) {
        let start = VirtAddr::from_usize(start);
        let operation =
            MappingOperation::new_alloc(start, ax_memory_addr::PAGE_SIZE_4K, "vma-test");
        (
            VmaSnapshot {
                id: allocate_vma_id(),
                range: VirtAddrRange::from_start_size(start, size),
                rights: MappingFlags::READ,
                reported_rights: MappingFlags::READ,
                max_rights: MappingFlags::READ,
                group: MappingGroup::new(
                    MappingId::new(1),
                    MappingSource::Anonymous(AnonymousSource),
                    PageSizePolicy::Base,
                ),
                source_offset: PageOffset::ZERO,
                huge_page_advice: HugePageAdvice::Default,
                lock_mode: VmaLockMode::Unlocked,
                advice_policy: VmaAdvicePolicy::default(),
            },
            operation,
        )
    }

    fn insert(map: &VmaMap, start: usize, size: usize) -> Option<VmaMap> {
        let (snapshot, operation) = snapshot(start, size);
        map.insert_with_operation(snapshot, operation)
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn checked_constructor_rejects_empty_and_reversed_ranges() {
        let (valid, operation) = snapshot(0x1000, 0x1000);
        assert!(VmaEntry::new_checked(valid, operation).is_some());

        let (empty, operation) = snapshot(0x1000, 0);
        assert!(VmaEntry::new_checked(empty, operation).is_none());

        let (mut reversed, operation) = snapshot(0x1000, 0x1000);
        reversed.range.start = VirtAddr::from_usize(0x2000);
        reversed.range.end = VirtAddr::from_usize(0x1000);
        assert!(VmaEntry::new_checked(reversed, operation).is_none());
    }

    /// One VMA per 0x2000, so VMA `i` covers `[0x1000 + i * 0x2000, +0x1000)`.
    fn map_of(count: usize) -> VmaMap {
        let mut map = VmaMap::default();
        for i in 0..count {
            map = insert(&map, 0x1000 + i * 0x2000, 0x1000).unwrap();
        }
        map
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn mapping_group_reuse_survives_path_copy_and_removal() {
        let mut map = VmaMap::default();
        let mut groups = Vec::new();
        for index in 0..64 {
            let (mut vma, operation) = snapshot(0x1000 + index * 0x2000, 0x1000);
            let descriptor = operation.vma_descriptor(vma.range.start);
            vma.group = MappingGroup::new(
                descriptor.mapping,
                descriptor.source,
                descriptor.page_policy,
            );
            groups.push((vma.range.start, descriptor, vma.group.clone()));
            map = map.insert_with_operation(vma, operation).unwrap();
        }
        let original = map.clone();
        for index in [0, 31, 63] {
            map = map.remove(groups[index].0).unwrap().0;
        }
        for (index, (_, descriptor, group)) in groups.iter().enumerate() {
            assert!(Arc::ptr_eq(
                &original.group_for_descriptor(*descriptor),
                group
            ));
            assert_eq!(
                Arc::ptr_eq(&map.group_for_descriptor(*descriptor), group),
                ![0, 31, 63].contains(&index),
            );
        }
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn ordered_iteration_does_not_retain_unvisited_snapshots() {
        let map = map_of(64);
        let last = map.lookup(VirtAddr::from_usize(0x7f000)).unwrap();
        let retained = Arc::strong_count(&last);
        let mut entries = map.iter();
        assert_eq!(
            Arc::strong_count(&last),
            retained,
            "starting iteration must not clone every VMA snapshot",
        );
        assert_eq!(
            entries.next().unwrap().range.start,
            VirtAddr::from_usize(0x1000),
        );
        assert_eq!(Arc::strong_count(&last), retained);
        let mut visited = 1;
        for (index, entry) in entries.enumerate() {
            visited += 1;
            assert_eq!(
                entry.range.start,
                VirtAddr::from_usize(0x1000 + (index + 1) * 0x2000),
            );
        }
        assert_eq!(visited, 64);
        assert_eq!(Arc::strong_count(&last), retained);
    }

    fn walked_count(map: &VmaMap) -> usize {
        let everything =
            VirtAddrRange::new(VirtAddr::from_usize(0), VirtAddr::from_usize(usize::MAX));
        let mut counted = 0;
        map.for_each_overlapping_entry(everything, |_| {
            counted += 1;
            true
        });
        counted
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn the_vma_count_matches_a_walk_after_every_mutation() {
        // The small mappings are one page each, so the carves and splits below
        // work on a wider one placed past them.
        let base = 0x1000 + 64 * 0x2000;
        let map = insert(&map_of(64), base, 0x4000).unwrap();
        assert_eq!(map.len(), 65);
        assert_eq!(map.len(), walked_count(&map));

        let (shrunk, _) = map
            .remove_entry(VirtAddr::from_usize(0x1000 + 7 * 0x2000))
            .unwrap();
        assert_eq!(shrunk.len(), 64);
        assert_eq!(shrunk.len(), walked_count(&shrunk));

        let carved = shrunk
            .without_range(VirtAddrRange::from_start_size(
                VirtAddr::from_usize(base + 0x1000),
                0x1000,
            ))
            .unwrap();
        assert_eq!(carved.len(), 65);
        assert_eq!(carved.len(), walked_count(&carved));

        let split = carved
            .with_permissions(
                VirtAddrRange::from_start_size(VirtAddr::from_usize(base + 0x2000), 0x1000),
                MappingFlags::READ | MappingFlags::WRITE,
                MappingFlags::READ | MappingFlags::WRITE,
            )
            .unwrap();
        assert_eq!(split.len(), carved.len() + 1);
        assert_eq!(split.len(), walked_count(&split));

        let merged = split
            .with_permissions(
                VirtAddrRange::from_start_size(VirtAddr::from_usize(base + 0x2000), 0x1000),
                MappingFlags::READ,
                MappingFlags::READ,
            )
            .unwrap();
        assert_eq!(merged.len(), carved.len());
        assert_eq!(merged.len(), walked_count(&merged));
        assert_eq!(map.len(), 65);
    }

    fn assert_maximally_merged(map: &VmaMap, context: &str) {
        let ordered: Vec<_> = map.iter().collect();
        for pair in ordered.windows(2) {
            assert!(
                !pair[0].can_merge_with(pair[1].as_ref()),
                "{context}: {:?} and {:?} are adjacent and mergeable",
                pair[0].range,
                pair[1].range
            );
        }
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn a_grown_vma_merges_with_the_fragment_it_reaches() {
        let base = 0x1000 + 8 * 0x2000;
        let map = insert(&map_of(8), base, 0x4000).unwrap();
        let holed = map
            .without_range(VirtAddrRange::from_start_size(
                VirtAddr::from_usize(base + 0x1000),
                0x1000,
            ))
            .unwrap();
        assert_eq!(holed.len(), 10);

        let grown = holed
            .with_extended_right(VirtAddr::from_usize(base), 0x1000)
            .unwrap();
        assert_maximally_merged(&grown, "growing into the hole");
        assert_eq!(grown.len(), 9);
        assert_eq!(
            grown.lookup(VirtAddr::from_usize(base)).unwrap().range,
            VirtAddrRange::from_start_size(VirtAddr::from_usize(base), 0x4000)
        );
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn a_windowed_merge_restores_every_fragment_it_split() {
        let base = 0x1000 + 64 * 0x2000;
        // Unrelated VMAs give a full scan something to walk; the merge must not
        // depend on reaching them.
        let map = insert(&map_of(64), base, 0x4000).unwrap();

        // Left edge, right edge, middle, and the whole VMA.
        for (offset, size) in [
            (0usize, 0x1000usize),
            (0x3000, 0x1000),
            (0x1000, 0x2000),
            (0, 0x4000),
        ] {
            let changed = VirtAddrRange::from_start_size(VirtAddr::from_usize(base + offset), size);
            let split = map
                .with_lock_mode(changed, VmaLockMode::LockOnFault)
                .unwrap();
            let restored = split
                .with_lock_mode(changed, VmaLockMode::Unlocked)
                .unwrap();

            assert_eq!(
                restored.len(),
                map.len(),
                "offset {offset:#x} size {size:#x}"
            );
            assert_eq!(
                restored.lookup(VirtAddr::from_usize(base)).unwrap().range,
                VirtAddrRange::from_start_size(VirtAddr::from_usize(base), 0x4000),
                "offset {offset:#x} size {size:#x}"
            );
        }

        // A neighbour from another mapping is adjacent but must stay separate.
        let neighboured = insert(&map, base + 0x4000, 0x1000).unwrap();
        let changed = VirtAddrRange::from_start_size(VirtAddr::from_usize(base + 0x3000), 0x1000);
        let split = neighboured
            .with_lock_mode(changed, VmaLockMode::LockOnFault)
            .unwrap();
        let restored = split
            .with_lock_mode(changed, VmaLockMode::Unlocked)
            .unwrap();
        assert_eq!(restored.len(), neighboured.len());
        assert_eq!(
            restored
                .lookup(VirtAddr::from_usize(base + 0x4000))
                .unwrap()
                .range,
            VirtAddrRange::from_start_size(VirtAddr::from_usize(base + 0x4000), 0x1000)
        );
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn every_mutation_leaves_no_mergeable_neighbours() {
        const PAGES: usize = 32;
        let base = 0x1000 + 8 * 0x2000;
        let mut map = insert(&map_of(8), base, PAGES * 0x1000).unwrap();
        let rights = [MappingFlags::READ, MappingFlags::READ | MappingFlags::WRITE];
        let locks = [
            VmaLockMode::Unlocked,
            VmaLockMode::Locked,
            VmaLockMode::LockOnFault,
        ];
        let advice = [
            HugePageAdvice::Default,
            HugePageAdvice::Prefer,
            HugePageAdvice::Avoid,
        ];

        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move |bound: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % bound as u64) as usize
        };

        let mut applied = 0;
        for step in 0..2000 {
            let first = next(PAGES);
            let count = 1 + next(4.min(PAGES - first));
            let start = VirtAddr::from_usize(base + first * 0x1000);
            let range = VirtAddrRange::from_start_size(start, count * 0x1000);
            let (kind, successor) = match next(8) {
                0 | 1 => {
                    let wanted = rights[next(2)];
                    ("protect", map.with_permissions(range, wanted, wanted))
                }
                2 | 3 => ("lock", map.with_lock_mode(range, locks[next(3)])),
                4 => ("advise", map.with_huge_page_advice(range, advice[next(3)])),
                5 => ("unmap", map.without_range(range)),
                6 => ("map", insert(&map, start.as_usize(), count * 0x1000)),
                _ => ("grow", map.with_extended_right(start, 0x1000)),
            };
            let Some(successor) = successor else {
                continue;
            };
            assert_maximally_merged(&successor, &alloc::format!("step {step} {kind} {range:?}"));
            map = successor;
            applied += 1;
        }
        assert!(applied > 500, "only {applied} mutations applied");
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn free_area_search_preserves_first_fit_across_path_copy_mutations() {
        let original = insert(&map_of(12), 0x1b000, 0x4000).unwrap();
        let original = insert(&original, 0x21000, 0x4000).unwrap();
        let removed = original.remove(VirtAddr::from_usize(0x7000)).unwrap().0;
        let carved = removed
            .without_range(VirtAddrRange::new(
                VirtAddr::from_usize(0x1c000),
                VirtAddr::from_usize(0x1d000),
            ))
            .unwrap();
        let split = carved
            .with_permissions(
                VirtAddrRange::new(VirtAddr::from_usize(0x22000), VirtAddr::from_usize(0x23000)),
                MappingFlags::empty(),
                MappingFlags::empty(),
            )
            .unwrap();
        let limit = VirtAddrRange::new(VirtAddr::from_usize(0x800), VirtAddr::from_usize(0x27800));
        for map in [&original, &removed, &carved, &split] {
            for align in [0x800, 0x1000, 0x4000] {
                for size in [align, align * 2, align * 4] {
                    for hint in (0..0x29000).step_by(0x800) {
                        // Exhaust the aligned addresses, independently of the
                        // tree summaries and traversal order under test.
                        let expected = (0..limit.end.as_usize())
                            .step_by(align)
                            .filter(|address| *address >= hint.max(limit.start.as_usize()))
                            .map(VirtAddr::from_usize)
                            .find(|start| {
                                let range = VirtAddrRange::from_start_size(*start, size);
                                range.end <= limit.end
                                    && map.iter().all(|vma| !vma.range.overlaps(range))
                            });
                        assert_eq!(
                            map.find_free_area(VirtAddr::from_usize(hint), size, limit, align),
                            expected,
                            "hint={hint:#x}, size={size:#x}, align={align:#x}"
                        );
                    }
                }
            }
        }
        let empty: VmaMap = VmaMap::default();
        assert_eq!(empty.find_free_area(limit.start, 0, limit, 0x1000), None);
        assert_eq!(empty.find_free_area(limit.start, 0x1000, limit, 0), None);
        assert_eq!(empty.find_free_area(limit.start, 0x1000, limit, 3), None);
        assert_eq!(
            empty.find_free_area(limit.start, 0x800, limit, 0x1000),
            None
        );
        assert_eq!(
            empty.find_free_area(
                limit.start,
                0x1000,
                VirtAddrRange::new(limit.end, limit.end),
                0x1000
            ),
            None
        );
        assert_eq!(
            empty.find_free_area(
                VirtAddr::from_usize(usize::MAX - 0x7ff),
                0x1000,
                VirtAddrRange::new(VirtAddr::from_usize(0), VirtAddr::from_usize(usize::MAX)),
                0x1000,
            ),
            None
        );
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn free_area_search_skips_subtrees_with_only_small_gaps() {
        let map = map_of(256);
        let limit =
            VirtAddrRange::new(VirtAddr::from_usize(0x1000), VirtAddr::from_usize(0x300000));
        let mut search = FreeAreaSearch::new(limit.start, 0x2000, limit, 0x1000).unwrap();
        let found = search
            .visit(&map.root)
            .or_else(|| search.fits_before(limit.end));
        assert_eq!(found, Some(VirtAddr::from_usize(0x200000)));
        assert!(search.visited <= 24, "walked {} nodes", search.visited);
        assert_eq!(
            map.find_free_area(limit.start, 0x2000, limit, 0x1000),
            found
        );
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn a_range_lookup_walks_the_search_path_not_the_whole_tree() {
        let map = map_of(256);
        let target = 0x1000 + 128 * 0x2000;
        let range = VirtAddrRange::from_start_size(VirtAddr::from_usize(target), 0x1000);

        let mut visited = 0;
        let mut found = 0;
        let mut first = None;
        VmaMap::visit_overlapping(&map.root, range, &mut visited, &mut |entry| {
            found += 1;
            first.get_or_insert(entry.snapshot.range.start);
            true
        });

        assert_eq!(found, 1);
        assert_eq!(first, Some(VirtAddr::from_usize(target)));
        assert!(
            visited <= 24,
            "a one-VMA lookup walked {visited} nodes of a 256-VMA tree",
        );
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn a_spanning_lookup_returns_every_intersecting_vma_in_order() {
        let map = map_of(64);
        let start = 0x1000 + 10 * 0x2000;
        let end = 0x1000 + 20 * 0x2000;
        let range = VirtAddrRange::from_start_size(VirtAddr::from_usize(start), end - start);

        let found = map.lookup_range(range);

        assert_eq!(found.len(), 10);
        for (offset, vma) in found.iter().enumerate() {
            assert_eq!(
                vma.range.start,
                VirtAddr::from_usize(0x1000 + (10 + offset) * 0x2000),
            );
        }
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn a_lookup_starting_inside_a_vma_still_reaches_its_predecessor() {
        let map = map_of(32);
        // Start halfway through VMA 7 so the match lies to the left of the
        // node the descent lands on.
        let start = 0x1000 + 7 * 0x2000 + 0x800;
        let range = VirtAddrRange::from_start_size(VirtAddr::from_usize(start), 0x400);

        let found = map.lookup_range(range);

        assert_eq!(found.len(), 1);
        assert_eq!(
            found[0].range.start,
            VirtAddr::from_usize(0x1000 + 7 * 0x2000),
        );
    }

    #[test]
    fn snapshots_are_not_mutated_by_path_copy() {
        let first = insert(&VmaMap::default(), 0x1000, 0x1000).unwrap();
        let second = insert(&first, 0x3000, 0x1000).unwrap();
        assert!(first.lookup(VirtAddr::from_usize(0x3000)).is_none());
        assert!(second.lookup(VirtAddr::from_usize(0x3000)).is_some());
    }

    #[test]
    fn remove_is_path_copy_and_rejects_overlap() {
        let first = insert(&VmaMap::default(), 0x1000, 0x2000).unwrap();
        assert!(insert(&first, 0x2000, 0x1000).is_none());
        let second = insert(&first, 0x5000, 0x1000).unwrap();
        let (third, removed) = second.remove(VirtAddr::from_usize(0x1000)).unwrap();
        assert_eq!(removed.range.start, VirtAddr::from_usize(0x1000));
        assert!(second.lookup(VirtAddr::from_usize(0x1800)).is_some());
        assert!(third.lookup(VirtAddr::from_usize(0x1800)).is_none());
        assert!(third.lookup(VirtAddr::from_usize(0x5000)).is_some());
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn partial_lock_is_path_copied_and_unlock_coalesces_fragments() {
        let original = insert(&VmaMap::default(), 0x1000, 0x3000).unwrap();
        let middle = VirtAddrRange::from_start_size(VirtAddr::from_usize(0x2000), 0x1000);
        let locked = original
            .with_lock_mode(middle, VmaLockMode::LockOnFault)
            .unwrap();

        assert_eq!(original.len(), 1);
        assert_eq!(locked.len(), 3);
        assert_eq!(original.locked_pages(), Some(0));
        assert_eq!(locked.locked_pages(), Some(1));
        assert_eq!(
            original
                .lookup(VirtAddr::from_usize(0x2000))
                .unwrap()
                .lock_mode,
            VmaLockMode::Unlocked
        );
        assert_eq!(
            locked
                .lookup(VirtAddr::from_usize(0x1000))
                .unwrap()
                .lock_mode,
            VmaLockMode::Unlocked
        );
        assert_eq!(
            locked
                .lookup(VirtAddr::from_usize(0x2000))
                .unwrap()
                .lock_mode,
            VmaLockMode::LockOnFault
        );
        assert_eq!(
            locked
                .lookup(VirtAddr::from_usize(0x3000))
                .unwrap()
                .lock_mode,
            VmaLockMode::Unlocked
        );

        let unlocked = locked
            .with_lock_mode(middle, VmaLockMode::Unlocked)
            .unwrap();
        assert_eq!(unlocked.len(), 1);
        assert_eq!(unlocked.locked_pages(), Some(0));
        assert_eq!(locked.locked_pages(), Some(1));
        let removed = locked.without_range(middle).unwrap();
        assert_eq!(removed.len(), 2);
        assert_eq!(removed.locked_pages(), Some(0));
        assert_eq!(
            unlocked.lookup(VirtAddr::from_usize(0x2000)).unwrap().range,
            VirtAddrRange::from_start_size(VirtAddr::from_usize(0x1000), 0x3000)
        );
    }

    #[test]
    fn unmap_successor_carves_middle_and_preserves_source_coordinates() {
        let original = insert(&VmaMap::default(), 0x1000, 0x4000).unwrap();
        let successor = original
            .without_range(VirtAddrRange::from_start_size(
                VirtAddr::from_usize(0x2000),
                0x2000,
            ))
            .unwrap();

        assert_eq!(original.len(), 1);
        assert_eq!(successor.len(), 2);
        let head = successor.lookup(VirtAddr::from_usize(0x1000)).unwrap();
        let tail = successor.lookup(VirtAddr::from_usize(0x4000)).unwrap();
        assert_eq!(
            head.range,
            VirtAddrRange::from_start_size(VirtAddr::from_usize(0x1000), 0x1000)
        );
        assert_eq!(head.source_offset, PageOffset::ZERO);
        assert_eq!(
            tail.range,
            VirtAddrRange::from_start_size(VirtAddr::from_usize(0x4000), 0x1000)
        );
        assert_eq!(tail.source_offset, PageOffset::new(0x3000));
        assert!(successor.lookup(VirtAddr::from_usize(0x2000)).is_none());
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn protection_successor_changes_only_the_intersection() {
        let original = insert(&VmaMap::default(), 0x1000, 0x4000).unwrap();
        let successor = original
            .with_permissions(
                VirtAddrRange::from_start_size(VirtAddr::from_usize(0x2000), 0x1000),
                MappingFlags::READ | MappingFlags::WRITE,
                MappingFlags::READ,
            )
            .unwrap();

        assert_eq!(original.len(), 1);
        assert_eq!(successor.len(), 3);
        assert_eq!(
            successor
                .lookup(VirtAddr::from_usize(0x1000))
                .unwrap()
                .rights,
            MappingFlags::READ
        );
        let body = successor.lookup(VirtAddr::from_usize(0x2000)).unwrap();
        assert_eq!(body.rights, MappingFlags::READ | MappingFlags::WRITE);
        assert_eq!(body.reported_rights, MappingFlags::READ);
        assert_eq!(
            successor
                .lookup(VirtAddr::from_usize(0x3000))
                .unwrap()
                .rights,
            MappingFlags::READ
        );
        assert_eq!(original.len(), 1);
        let restored = successor
            .with_permissions(
                VirtAddrRange::from_start_size(VirtAddr::from_usize(0x2000), 0x1000),
                MappingFlags::READ,
                MappingFlags::READ,
            )
            .unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(successor.len(), 3);
        assert_eq!(
            restored.lookup(VirtAddr::from_usize(0x2000)).unwrap().range,
            original.lookup(VirtAddr::from_usize(0x2000)).unwrap().range,
        );
    }

    fn huge_page_advice_is_vma_local_and_path_copied_for_test() {
        let original = insert(&VmaMap::default(), 0x1000, 0x4000).unwrap();
        let advised = original
            .with_huge_page_advice(
                VirtAddrRange::from_start_size(VirtAddr::from_usize(0x2000), 0x1000),
                HugePageAdvice::Avoid,
            )
            .unwrap();

        assert_eq!(original.len(), 1);
        assert_eq!(
            original
                .lookup(VirtAddr::from_usize(0x2000))
                .unwrap()
                .huge_page_advice,
            HugePageAdvice::Default
        );
        assert_eq!(advised.len(), 3);
        assert_eq!(
            advised
                .lookup(VirtAddr::from_usize(0x1000))
                .unwrap()
                .huge_page_advice,
            HugePageAdvice::Default
        );
        assert_eq!(
            advised
                .lookup(VirtAddr::from_usize(0x2000))
                .unwrap()
                .huge_page_advice,
            HugePageAdvice::Avoid
        );
        assert_eq!(
            advised
                .lookup(VirtAddr::from_usize(0x3000))
                .unwrap()
                .huge_page_advice,
            HugePageAdvice::Default
        );

        let restored = advised
            .with_huge_page_advice(
                VirtAddrRange::from_start_size(VirtAddr::from_usize(0x2000), 0x1000),
                HugePageAdvice::Default,
            )
            .unwrap();
        assert_eq!(restored.len(), 1);
        let restored_vma = restored.lookup(VirtAddr::from_usize(0x3000)).unwrap();
        assert_eq!(restored_vma.range, original.iter().next().unwrap().range);
        assert_eq!(restored_vma.huge_page_advice, HugePageAdvice::Default);
        assert_eq!(advised.len(), 3);
    }

    fn process_thp_disable_overrides_vma_preference_for_test() {
        assert_eq!(
            PageSizePolicy::TRANSPARENT_2M
                .fault_leaf_size(HugePageAdvice::Prefer, TransparentHugePageMode::Disabled,),
            Some(ax_memory_addr::PAGE_SIZE_4K)
        );
        assert_eq!(
            PageSizePolicy::TRANSPARENT_2M.fault_leaf_size(
                HugePageAdvice::Prefer,
                TransparentHugePageMode::ExceptAdvised,
            ),
            Some(ax_memory_addr::PAGE_SIZE_2M)
        );
    }

    #[cfg(all(test, not(axtest)))]
    #[test]
    fn huge_page_advice_is_vma_local_and_path_copied() {
        huge_page_advice_is_vma_local_and_path_copied_for_test();
    }

    #[cfg(all(test, not(axtest)))]
    #[test]
    fn process_thp_disable_overrides_vma_preference() {
        process_thp_disable_overrides_vma_preference_for_test();
    }

    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn huge_page_advice_is_vma_local_and_path_copied() {
        huge_page_advice_is_vma_local_and_path_copied_for_test();
    }

    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn process_thp_disable_overrides_vma_preference() {
        process_thp_disable_overrides_vma_preference_for_test();
    }
}
