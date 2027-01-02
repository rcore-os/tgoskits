mod backing;
mod fill;
mod mapping;
mod pages;
mod prefetch;
mod read;
mod readahead;
#[cfg(feature = "vfs")]
mod reclaim;
mod resize;
mod update;
mod writeback;
#[cfg(feature = "vfs")]
mod writeback_worker;
use alloc::{
    collections::BTreeMap,
    sync::{Arc, Weak},
    vec::Vec,
};
#[cfg(feature = "vfs")]
use core::sync::atomic::AtomicUsize;
use core::{
    num::NonZeroUsize,
    ops::Deref,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

use ax_io::prelude::*;
use axfs_ng_vfs::{
    AccessPolicy, AllowAllPolicy, FileNode, FileRangeOperation, FilesystemCapabilities,
    FilesystemId, InodeId, Location, VfsError, VfsResult,
};
#[cfg(feature = "native-block")]
use axfs_ng_vfs::{CacheHost, CacheWriteback};
use pages::CachedPages;
pub(crate) use prefetch::start_background_readahead;
use readahead::ReadAheadState;
#[cfg(feature = "vfs")]
pub use reclaim::{page_cache_reclaim, sync_all_cached_files, sync_filesystem_cached_files};
use resize::GrowOutcome;

enum ExtendWriteOutcome {
    Committed(u64),
    NoSpace,
    PrepareFailed(VfsError),
}
#[cfg(feature = "vfs")]
pub(crate) use writeback_worker::start_background_writeback;

use super::{
    handle::{apply_file_modified_metadata, touch_mmap_write_time},
    page::{CachedPageBacking, OwnedPage, PageCache},
};
use crate::os::{
    memory::PAGE_SIZE,
    sync::{Mutex, MutexGuard},
};

const MIN_DISK_PAGE_CACHE_PAGES: usize = 512;
const MAX_DISK_PAGE_CACHE_BYTES: u64 = 256 * 1024 * 1024;
const DISK_PAGE_CACHE_CAP: usize = MIN_DISK_PAGE_CACHE_PAGES;
const DIRTY_PAGE_BACKGROUND_WATERMARK: usize = DISK_PAGE_CACHE_CAP * 3 / 4;
#[cfg(feature = "vfs")]
const DIRTY_PAGE_HARD_WATERMARK: usize = DISK_PAGE_CACHE_CAP * 7 / 8;
const DIRTY_PAGE_LOW_WATERMARK: usize = DISK_PAGE_CACHE_CAP / 2;

type CachedFileKey = (FilesystemId, InodeId);
type InodeCacheIndex = BTreeMap<CachedFileKey, Weak<CachedFileShared>>;

static CACHED_FILE_BY_INODE: ax_lazyinit::LazyLock<Mutex<InodeCacheIndex>> =
    ax_lazyinit::LazyLock::new(|| Mutex::new_initialized(BTreeMap::new()));

/// Stable identity of one page-cache ownership domain.
///
/// Clones and independently opened handles that resolve to the same
/// [`CachedFileShared`] carry the same identity.  A newly created cache owner
/// always receives a fresh identity, so users such as shared-futex lookup do
/// not need to turn an `Arc` address into a public integer key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CachedFileIdentity(u64);

impl CachedFileIdentity {
    fn allocate() -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let Ok(identity) = NEXT_ID.try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
            current.checked_add(1)
        }) else {
            panic!("cached-file identity space exhausted");
        };
        Self(identity)
    }

    /// Returns the numeric component of this opaque identity.
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Physical identity of a frame currently owned by one [`CachedFile`].
///
/// This is an observation token, not ownership.  The cache keeps the matching
/// [`PageCache`] indexed, pinned, or detached in a local eviction batch while a
/// mapping endpoint processes the event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CachedFrameIdentity(usize);

impl CachedFrameIdentity {
    const fn new(paddr: usize) -> Self {
        Self(paddr)
    }

    /// Returns the physical address of the cached frame.
    pub const fn paddr(self) -> usize {
        self.0
    }
}

/// Exact file-cache page named by a mapping lifecycle event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CachePageIdentity {
    file: CachedFileIdentity,
    file_epoch: u64,
    page_number: u32,
    frame: CachedFrameIdentity,
}

impl CachePageIdentity {
    const fn new(
        file: CachedFileIdentity,
        file_epoch: u64,
        page_number: u32,
        frame: CachedFrameIdentity,
    ) -> Self {
        Self {
            file,
            file_epoch,
            page_number,
            frame,
        }
    }

    /// Returns the stable identity of the cached file.
    pub const fn file(self) -> CachedFileIdentity {
        self.file
    }

    /// Returns the file mapping generation at which this page was identified.
    pub const fn file_epoch(self) -> u64 {
        self.file_epoch
    }

    /// Returns the page index within the file.
    pub const fn page_number(self) -> u32 {
        self.page_number
    }

    /// Returns the physical frame identity observed for this page.
    pub const fn frame(self) -> CachedFrameIdentity {
        self.frame
    }
}

/// Mapping operation published after releasing page-cache and cached-I/O locks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheMappingEvent {
    /// Requests retirement of all mappings for the identified cache page.
    Evict(
        /// File, epoch, page, and frame identity to retire.
        CachePageIdentity,
    ),
    /// Requests write protection before the identified page is written back.
    WritebackProtect(
        /// File, epoch, page, and frame identity to protect.
        CachePageIdentity,
    ),
}

impl CacheMappingEvent {
    /// Returns the cached page identity associated with this event.
    pub const fn page(self) -> CachePageIdentity {
        match self {
            Self::Evict(page) | Self::WritebackProtect(page) => page,
        }
    }

    const fn no_endpoint_result(self) -> CacheMappingResult {
        match self {
            Self::Evict(_) => CacheMappingResult::Retired,
            Self::WritebackProtect(_) => CacheMappingResult::Protected,
        }
    }
}

/// Completion state returned by the sole mapping owner for a cached file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheMappingResult {
    /// All mappings were removed and their TLB obligations were completed.
    Retired,
    /// Writable mappings were protected for a subsequent writeback.
    Protected,
    /// The mapping owner could not complete the operation immediately.
    Busy,
    /// The PTE was unpublished but its TLB obligation is not acknowledged yet.
    Quarantined,
    /// The endpoint could not prove either completion or an exact rollback.
    Failed,
}

/// Why a best-effort file-cache pageout could not reclaim every candidate.
///
/// The cache retains every candidate it could not reclaim.  Linux
/// `MADV_PAGEOUT` deliberately does not expose these transient reclaim
/// failures as syscall errors, while internal callers still need a typed fact
/// for metrics, retry policy, and invariant auditing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CachePageoutDeferred {
    /// Writing back a dirty candidate failed, so reclamation was deferred.
    Writeback(
        /// Underlying writeback error.
        VfsError,
    ),
    /// Mapping eviction of a clean candidate was deferred.
    Eviction(
        /// Underlying eviction error.
        VfsError,
    ),
}

/// Result of one bounded, best-effort pageout request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CachePageoutResult {
    reclaimed: usize,
    deferred: Option<CachePageoutDeferred>,
}

impl CachePageoutResult {
    const fn complete(reclaimed: usize) -> Self {
        Self {
            reclaimed,
            deferred: None,
        }
    }

    const fn deferred(reclaimed: usize, reason: CachePageoutDeferred) -> Self {
        Self {
            reclaimed,
            deferred: Some(reason),
        }
    }

    /// Returns the number of pages successfully reclaimed by this request.
    pub const fn reclaimed(self) -> usize {
        self.reclaimed
    }

    /// Returns the reason reclamation stopped early, if any candidate was deferred.
    pub const fn deferred_reason(self) -> Option<CachePageoutDeferred> {
        self.deferred
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct InvalidateCleanOutcome {
    invalidated: usize,
    busy: bool,
}

/// Reverse-mapping boundary owned by the VM subsystem using this page cache.
///
/// One live endpoint is installed per [`CachedFileIdentity`].  Implementations
/// must not enter cached I/O from `publish`; the cache invokes it without any
/// page-cache, cached-I/O, or endpoint-publication lock held. A mapping-layout
/// serialization guard may remain held so buffered I/O cannot republish stale
/// cache contents before the event either commits or rolls back.
pub trait CacheMappingEndpoint: Send + Sync {
    /// Applies `event` to the reverse mappings owned by this endpoint.
    ///
    /// The cache invokes this method without holding page-cache, cached-I/O, or
    /// endpoint-publication locks. Implementations must not perform cached I/O.
    fn publish(&self, event: CacheMappingEvent) -> CacheMappingResult;
}

/// A transient, typed pin on one page-cache frame.
///
/// Prevents reclaim or truncate from detaching the indexed page during PTE
/// publication. Its independently retained backing can outlive this transient
/// pin without blocking subsequent mapping invalidation or cache eviction.
pub struct CachedPagePin {
    pin: ResidentPin,
    paddr: usize,
}

struct ResidentPin {
    shared: Arc<CachedFileShared>,
    page_number: u32,
    backing: CachedPageBacking,
}

impl ResidentPin {
    fn new(shared: Arc<CachedFileShared>, page_number: u32, backing: CachedPageBacking) -> Self {
        #[cfg(feature = "vfs")]
        shared.active_pins.fetch_add(1, Ordering::SeqCst);
        Self {
            shared,
            page_number,
            backing,
        }
    }
}

impl CachedPagePin {
    fn new(
        shared: Arc<CachedFileShared>,
        page_number: u32,
        paddr: usize,
        backing: CachedPageBacking,
    ) -> Self {
        Self {
            pin: ResidentPin::new(shared, page_number, backing),
            paddr,
        }
    }

    /// Returns the physical address of the pinned frame.
    pub const fn paddr(&self) -> usize {
        self.paddr
    }

    /// Returns an independently retained backing handle for this page's bytes.
    pub fn backing(&self) -> CachedPageBacking {
        self.pin.backing.clone()
    }
}

impl Drop for ResidentPin {
    fn drop(&mut self) {
        {
            let mut cache = self.shared.page_cache.lock();
            if let Some(mut page) = cache.get_mut(&self.page_number) {
                if !page.matches_backing(&self.backing) {
                    warn!(
                        "cached page identity changed before pin release for page {}",
                        self.page_number
                    );
                } else if page.pins == 0 {
                    warn!("cached page pin underflow for page {}", self.page_number);
                } else {
                    page.pins -= 1;
                }
            } else {
                // Reclaim/truncate must reject pinned entries, so disappearance is
                // an ownership protocol violation.  The underlying frame cannot be
                // repaired here because its cache owner is already unknown.
                warn!(
                    "pinned cached page {} disappeared before pin release",
                    self.page_number
                );
            }
        }
        #[cfg(feature = "vfs")]
        {
            let prev = self.shared.active_pins.fetch_sub(1, Ordering::SeqCst);
            debug_assert!(prev > 0);
        }
    }
}

/// Serializes a file mapping-layout change against buffered cache publication.
///
/// Linux uses `address_space::invalidate_lock` for the same boundary: buffered
/// cache population takes the shared side while truncate and hole-punch take
/// the exclusive side. `ax-sync` does not yet provide a sleepable RW lock, so
/// cached I/O and layout mutation use this exclusive sleepable lock. Faults do
/// not acquire it while holding address-space state; they observe the atomic
/// publication barrier and retry instead.
struct MappingUpdateGuard<'a> {
    shared: &'a CachedFileShared,
    _layout: MutexGuard<'a, ()>,
}

#[cfg(all(test, feature = "native-block", feature = "vfs"))]
type RetirementObserver = Arc<dyn Fn() + Send + Sync>;

impl Drop for MappingUpdateGuard<'_> {
    fn drop(&mut self) {
        self.shared
            .mapping_update_in_progress
            .store(false, Ordering::Release);
    }
}

struct CachedFileShared {
    identity: CachedFileIdentity,
    page_cache: Mutex<CachedPages>,
    pending_fills: fill::PendingFills,
    updating: AtomicBool,
    mapping_layout_lock: Mutex<()>,
    io_lock: Mutex<()>,
    writeback_lock: Mutex<()>,
    mapping_endpoint: Mutex<Option<Weak<dyn CacheMappingEndpoint>>>,
    backing: Option<FileNode>,
    #[cfg(feature = "vfs")]
    filesystem_id: Option<FilesystemId>,
    #[cfg(feature = "vfs")]
    inode_key: Option<CachedFileKey>,
    len: AtomicU64,
    /// Generation of mapping-changing file operations (truncate, hole punch,
    /// collapse/insert).  File-backed VMAs snapshot this value so stale page
    /// objects cannot be mistaken for the current file view.
    mapping_epoch: AtomicU64,
    mapping_update_in_progress: AtomicBool,
    /// Directory link count reached zero; writeback remains allowed while open
    /// handles exist, and dirty pages are discarded once the last owner leaves.
    #[cfg(feature = "vfs")]
    zero_link: AtomicBool,
    /// Number of external cache owners (cached dentries and open/mapped handles),
    /// excluding `GLOBAL_CACHED_FILES` and transient writeback snapshots.
    #[cfg(feature = "vfs")]
    active_owners: AtomicUsize,
    /// Number of live `ResidentPin` guards so immediate zero-link retirement
    /// never turns `ResidentPin::drop` into the final backing-inode drop.
    #[cfg(feature = "vfs")]
    active_pins: AtomicUsize,
    unlinked: AtomicBool,
    #[cfg(feature = "vfs")]
    retired: AtomicBool,
    #[cfg(feature = "vfs")]
    background_writeback_requested: AtomicBool,
    #[cfg(all(test, feature = "native-block", feature = "vfs"))]
    retirement_observer: Mutex<Option<RetirementObserver>>,
}

impl CachedFileShared {
    pub fn new(
        len: u64,
        backing: FileNode,
        #[cfg(feature = "vfs")] filesystem_id: FilesystemId,
        #[cfg(feature = "vfs")] inode_key: Option<CachedFileKey>,
    ) -> Self {
        Self {
            identity: CachedFileIdentity::allocate(),
            page_cache: Mutex::new_initialized(CachedPages::new(Self::disk_reclaim_target(len))),
            pending_fills: fill::PendingFills::new(),
            updating: AtomicBool::new(false),
            mapping_layout_lock: Mutex::new_initialized(()),
            io_lock: Mutex::new_initialized(()),
            writeback_lock: Mutex::new_initialized(()),
            mapping_endpoint: Mutex::new_initialized(None),
            backing: Some(backing),
            #[cfg(feature = "vfs")]
            filesystem_id: Some(filesystem_id),
            #[cfg(feature = "vfs")]
            inode_key,
            len: AtomicU64::new(len),
            mapping_epoch: AtomicU64::new(0),
            mapping_update_in_progress: AtomicBool::new(false),
            #[cfg(feature = "vfs")]
            zero_link: AtomicBool::new(false),
            #[cfg(feature = "vfs")]
            active_owners: AtomicUsize::new(0),
            #[cfg(feature = "vfs")]
            active_pins: AtomicUsize::new(0),
            unlinked: AtomicBool::new(false),
            #[cfg(feature = "vfs")]
            retired: AtomicBool::new(false),
            #[cfg(feature = "vfs")]
            background_writeback_requested: AtomicBool::new(false),
            #[cfg(all(test, feature = "native-block", feature = "vfs"))]
            retirement_observer: Mutex::new_initialized(None),
        }
    }

    pub fn new_unbounded(len: u64) -> Self {
        Self {
            identity: CachedFileIdentity::allocate(),
            page_cache: Mutex::new_initialized(CachedPages::unbounded()),
            pending_fills: fill::PendingFills::new(),
            updating: AtomicBool::new(false),
            mapping_layout_lock: Mutex::new_initialized(()),
            io_lock: Mutex::new_initialized(()),
            writeback_lock: Mutex::new_initialized(()),
            mapping_endpoint: Mutex::new_initialized(None),
            backing: None,
            #[cfg(feature = "vfs")]
            filesystem_id: None,
            #[cfg(feature = "vfs")]
            inode_key: None,
            len: AtomicU64::new(len),
            mapping_epoch: AtomicU64::new(0),
            mapping_update_in_progress: AtomicBool::new(false),
            #[cfg(feature = "vfs")]
            zero_link: AtomicBool::new(false),
            #[cfg(feature = "vfs")]
            active_owners: AtomicUsize::new(0),
            #[cfg(feature = "vfs")]
            active_pins: AtomicUsize::new(0),
            unlinked: AtomicBool::new(false),
            #[cfg(feature = "vfs")]
            retired: AtomicBool::new(false),
            #[cfg(feature = "vfs")]
            background_writeback_requested: AtomicBool::new(false),
            #[cfg(all(test, feature = "native-block", feature = "vfs"))]
            retirement_observer: Mutex::new_initialized(None),
        }
    }

    fn len(&self) -> u64 {
        self.len.load(Ordering::Acquire)
    }

    fn update_len_max(&self, len: u64) {
        let mut current = self.len();
        while len > current {
            match self
                .len
                .compare_exchange_weak(current, len, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => {
                    self.update_disk_reclaim_target(len);
                    break;
                }
                Err(observed) => current = observed,
            }
        }
    }

    fn ensure_writeback_owner_active(&self) -> VfsResult<()> {
        #[cfg(feature = "vfs")]
        if self.retired.load(Ordering::Acquire) {
            return Err(VfsError::BadState);
        }
        Ok(())
    }

    fn prepare_mapping_epoch(&self) -> VfsResult<u64> {
        self.mapping_epoch
            .load(Ordering::Acquire)
            .checked_add(1)
            .ok_or(VfsError::ValueOverflow)
    }

    fn publish_mapping_epoch(&self, epoch: u64) {
        self.mapping_epoch.store(epoch, Ordering::Release);
    }

    fn prepared_mapping_epoch_is_current(&self, epoch: u64) -> bool {
        self.mapping_epoch.load(Ordering::Acquire) == epoch - 1
    }

    fn set_len(&self, len: u64) {
        self.len.store(len, Ordering::Release);
        self.update_disk_reclaim_target(len);
    }

    fn disk_reclaim_target(len: u64) -> NonZeroUsize {
        let pages = len
            .min(MAX_DISK_PAGE_CACHE_BYTES)
            .div_ceil(PAGE_SIZE as u64) as usize;
        NonZeroUsize::new(pages.max(DISK_PAGE_CACHE_CAP))
            .expect("the minimum file-cache retention is nonzero")
    }

    fn update_disk_reclaim_target(&self, len: u64) {
        if self.backing.is_some() {
            self.page_cache
                .lock()
                .set_reclaim_target(Self::disk_reclaim_target(len));
        }
    }

    // Callers hold page_cache, so a newly installed endpoint cannot pin
    // the page between this check and removal from the index.
    fn has_live_mapping_endpoint(&self) -> bool {
        self.mapping_endpoint
            .lock()
            .as_ref()
            .is_some_and(|endpoint| endpoint.strong_count() != 0)
    }

    fn detach_clean_capacity_victim(&self, cache: &mut CachedPages) -> Option<PageCache> {
        let can_evict = cache.len() >= cache.cap().get()
            && !self.has_live_mapping_endpoint()
            && cache
                .peek_lru()
                .is_some_and(|(_, page)| !page.dirty && page.pins == 0);
        if can_evict {
            cache.pop_lru().map(|(_, page)| page)
        } else {
            None
        }
    }

    fn backing(&self) -> VfsResult<&FileNode> {
        self.backing.as_ref().ok_or(VfsError::InvalidInput)
    }

    /// Takes a strong snapshot of the endpoint capability and releases the
    /// publication lock before any VM code can run.
    fn mapping_endpoint(&self) -> Option<Arc<dyn CacheMappingEndpoint>> {
        let (endpoint, stale) = {
            let mut installed = self.mapping_endpoint.lock();
            match installed.as_ref().and_then(Weak::upgrade) {
                Some(endpoint) => (Some(endpoint), None),
                None => (None, installed.take()),
            }
        };
        // Dropping the final weak control-block owner can deallocate. Keep it
        // outside the endpoint publication lock just like detached pages.
        drop(stale);
        endpoint
    }

    fn has_mapping_endpoint(&self) -> bool {
        self.mapping_endpoint().is_some()
    }

    #[cfg(feature = "vfs")]
    fn request_background_writeback(&self) -> bool {
        !self
            .background_writeback_requested
            .swap(true, Ordering::AcqRel)
    }

    #[cfg(feature = "vfs")]
    fn take_background_writeback_request(&self) -> bool {
        self.background_writeback_requested
            .swap(false, Ordering::AcqRel)
    }

    fn publish_mapping_event(&self, event: CacheMappingEvent) -> CacheMappingResult {
        let Some(endpoint) = self.mapping_endpoint() else {
            return event.no_endpoint_result();
        };
        endpoint.publish(event)
    }

    fn cache_page_identity(&self, page_number: u32, paddr: usize) -> CachePageIdentity {
        CachePageIdentity::new(
            self.identity,
            self.mapping_epoch.load(Ordering::Acquire),
            page_number,
            CachedFrameIdentity::new(paddr),
        )
    }

    #[cfg(feature = "vfs")]
    pub(super) fn mark_zero_link(&self) {
        self.zero_link.store(true, Ordering::SeqCst);
    }

    /// Returns whether no external owner, page pin, or raw backing-node clone
    /// remains on an unlinked inode. If a raw `FileNode` clone or `CachedPagePin`
    /// outlives the final `CachedFileOwner`, reclamation defers until the next
    /// `prune_cached_files()` pass or mount retirement.
    #[cfg(feature = "vfs")]
    pub(super) fn is_closed_zero_link(&self) -> bool {
        self.zero_link.load(Ordering::SeqCst)
            && self.active_owners.load(Ordering::SeqCst) == 0
            && self.active_pins.load(Ordering::SeqCst) == 0
            && self
                .backing
                .as_ref()
                .is_none_or(|file| Arc::strong_count(file.inner()) == 1)
    }

    #[cfg(feature = "vfs")]
    fn is_unlinked(&self) -> bool {
        self.unlinked.load(Ordering::Acquire)
    }

    #[cfg(feature = "vfs")]
    pub(super) fn mark_unlinked(&self) {
        // Serialize publication with the worker's final lifecycle check and
        // backing I/O. Once this returns, no writeback that observed the old
        // inode registration can still begin or remain in flight.
        let _io = self.io_lock.lock();
        self.unlinked.store(true, Ordering::Release);
    }

    #[cfg(test)]
    fn invoke_writeback_protect_for_test(&self, pns: &[u32]) -> VfsResult<()> {
        self.protect_dirty_pages_before_writeback(pns)
    }

    #[cfg(test)]
    fn io_lock_is_free_for_test(&self) -> bool {
        self.io_lock.try_lock().is_some()
    }

    #[cfg(test)]
    fn mapping_layout_lock_is_free_for_test(&self) -> bool {
        self.mapping_layout_lock.try_lock().is_some()
    }

    #[cfg(test)]
    fn endpoint_lock_is_free_for_test(&self) -> bool {
        self.mapping_endpoint.try_lock().is_some()
    }

    #[cfg(test)]
    fn page_cache_lock_is_free_for_test(&self) -> bool {
        self.page_cache.try_lock().is_some()
    }

    #[cfg(all(test, feature = "native-block", feature = "vfs"))]
    fn set_retirement_observer(&self, observer: Option<RetirementObserver>) {
        *self.retirement_observer.lock() = observer;
    }

    #[cfg(all(test, feature = "native-block", feature = "vfs"))]
    fn notify_retirement_lock_attempt(&self) {
        let observer = self.retirement_observer.lock().clone();
        if let Some(observer) = observer {
            observer();
        }
    }
}

impl Drop for CachedFileShared {
    fn drop(&mut self) {
        if !self.unlinked.load(Ordering::Acquire) {
            return;
        }
        for (_, mut page) in self.page_cache.lock().iter_mut() {
            page.dirty = false;
        }
    }
}

/// A mounted regular file with buffered I/O and shared mappings.
#[derive(Clone)]
pub struct CachedFile {
    location: Location,
    io: CacheIo,
}

impl core::ops::Deref for CachedFile {
    type Target = CacheIo;

    fn deref(&self) -> &Self::Target {
        &self.io
    }
}

/// RAII external owner lease for [`CachedFileShared`] (dentries and open/mapped handles).
///
/// Releasing the final external owner on a zero-link file retires it from
/// `GLOBAL_CACHED_FILES` immediately so dirty pages are discarded and backing
/// ext4 blocks are reaped without waiting for background writeback.
struct CachedFileOwner(Arc<CachedFileShared>);

impl CachedFileOwner {
    fn acquire(shared: Arc<CachedFileShared>) -> Self {
        #[cfg(feature = "vfs")]
        shared.active_owners.fetch_add(1, Ordering::SeqCst);
        Self(shared)
    }
}

impl Clone for CachedFileOwner {
    fn clone(&self) -> Self {
        #[cfg(feature = "vfs")]
        self.0.active_owners.fetch_add(1, Ordering::SeqCst);
        Self(self.0.clone())
    }
}

impl Deref for CachedFileOwner {
    type Target = Arc<CachedFileShared>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for CachedFileOwner {
    fn drop(&mut self) {
        #[cfg(feature = "vfs")]
        {
            let prev = self.0.active_owners.fetch_sub(1, Ordering::SeqCst);
            debug_assert!(prev > 0);
            if prev == 1 && self.0.is_closed_zero_link() {
                reclaim::reclaim_closed_zero_link(&self.0);
            }
        }
    }
}

/// Buffered I/O and mapping state associated with a regular inode.
#[derive(Clone)]
pub struct CacheIo {
    file: FileNode,
    shared: CachedFileOwner,
    readahead: Arc<Mutex<ReadAheadState>>,
    resident_resize: Option<Arc<ResidentResize>>,
}

struct ResidentResize {
    charged: AtomicU64,
    account: alloc::boxed::Box<dyn Fn(u64, u64) -> VfsResult<()> + Send + Sync>,
}

impl ResidentResize {
    // Cache mutation locks serialize size changes, including rollback.
    fn set_len(&self, len: u64) -> VfsResult<()> {
        let previous = self.charged.load(Ordering::Relaxed);
        (self.account)(previous, len)?;
        self.charged.store(len, Ordering::Release);
        Ok(())
    }
}

/// Non-reclaimable pages that belong to a memory filesystem inode.
#[derive(Clone)]
pub struct ResidentPages {
    shared: Arc<CachedFileShared>,
    resize: Arc<ResidentResize>,
}

impl ResidentPages {
    /// Creates a page owner with an accounting callback for committed sizes.
    pub fn new(resize: impl Fn(u64, u64) -> VfsResult<()> + Send + Sync + 'static) -> Self {
        Self {
            shared: Arc::new(CachedFileShared::new_unbounded(0)),
            resize: Arc::new(ResidentResize {
                charged: AtomicU64::new(0),
                account: alloc::boxed::Box::new(resize),
            }),
        }
    }

    /// Returns the current logical file size.
    pub fn len(&self) -> u64 {
        self.shared.len()
    }

    /// Returns whether the inode has zero length.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the number of bytes occupied by resident cached pages.
    pub fn allocated_bytes(&self) -> u64 {
        self.shared.page_cache.lock().len() as u64 * PAGE_SIZE as u64
    }

    /// Binds resident I/O to the inode being accessed.
    pub fn bind(&self, file: FileNode) -> CacheIo {
        CacheIo {
            file,
            shared: CachedFileOwner::acquire(self.shared.clone()),
            readahead: Arc::new(Mutex::new_initialized(ReadAheadState::new())),
            resident_resize: Some(self.resize.clone()),
        }
    }
}

#[derive(Clone)]
enum FileUserData {
    Strong(CachedFileOwner),
}

impl FileUserData {
    pub fn get(&self) -> CachedFileOwner {
        match self {
            FileUserData::Strong(strong) => strong.clone(),
        }
    }
}

impl CachedFile {
    /// Returns an existing cached file for `location`, or creates a new one.
    pub fn get_or_create(location: Location) -> VfsResult<Self> {
        let capabilities = location.filesystem().capabilities();
        let file = location.entry().as_file()?.clone();
        let resident = location.user_data().get::<ResidentPages>();
        if let Some(pages) = resident {
            let io = pages.bind(file);
            return Ok(Self { location, io });
        }

        let existing = {
            let guard = location.user_data();
            guard
                .get::<FileUserData>()
                .as_deref()
                .map(FileUserData::get)
        };
        if let Some(shared) = existing {
            #[cfg(feature = "vfs")]
            {
                debug_assert!(!shared.is_unlinked());
                if shared.retired.swap(false, Ordering::AcqRel) {
                    reclaim::register_cached_file(&shared);
                }
            }
            return Ok(Self::disk(location, file, shared));
        }

        let len = location.len()?;
        let filesystem_id = location.mountpoint().filesystem_id();
        let inode_key = capabilities
            .contains(FilesystemCapabilities::SHARED_INODE_CACHE)
            .then(|| (filesystem_id, InodeId::new(location.inode())));
        let candidate = Arc::new(CachedFileShared::new(
            len,
            file.clone(),
            #[cfg(feature = "vfs")]
            filesystem_id,
            #[cfg(feature = "vfs")]
            inode_key,
        ));
        let (created, owner_created) = if let Some(key) = inode_key {
            publish_inode_cached_file(key, candidate)
        } else {
            (CachedFileOwner::acquire(candidate), true)
        };
        let mut pending_user_data = Some(FileUserData::Strong(created.clone()));

        let shared = {
            let mut guard = location.user_data();
            if let Some(shared) = guard
                .get::<FileUserData>()
                .as_deref()
                .map(FileUserData::get)
            {
                shared
            } else {
                guard.insert(pending_user_data.take().unwrap());
                created.clone()
            }
        };
        // Drop any unused owner handles strictly outside the user_data spinlock.
        drop(pending_user_data);
        drop(created);

        // If the inode already reached zero links with no other backend inode
        // references before publication into CACHED_FILE_BY_INODE, mark it
        // after publication so closing the final owner reclaims it immediately.
        #[cfg(feature = "vfs")]
        if owner_created
            && let Some((_, inode)) = inode_key
            && location.filesystem().is_sole_unlinked_inode(inode)
        {
            shared.mark_zero_link();
        }

        #[cfg(feature = "vfs")]
        {
            debug_assert!(!shared.is_unlinked());
            if owner_created || shared.retired.swap(false, Ordering::AcqRel) {
                reclaim::register_cached_file(&shared);
            }
        }
        #[cfg(not(feature = "vfs"))]
        let _ = owner_created;

        Ok(Self::disk(location, file, shared))
    }

    fn disk(location: Location, file: FileNode, shared: CachedFileOwner) -> Self {
        Self {
            location,
            io: CacheIo {
                file,
                shared,
                readahead: Arc::new(Mutex::new_initialized(ReadAheadState::new())),
                resident_resize: None,
            },
        }
    }

    /// Writes at a fixed offset using the default set-id policy.
    pub fn write_at(&self, buf: impl Read + IoBuf, offset: u64) -> VfsResult<usize> {
        self.write_with_completion(
            buf,
            Some(offset),
            || apply_file_modified_metadata(&self.location, &AllowAllPolicy),
            |_| Ok(()),
        )
        .map(|(n, _)| n)
    }

    /// Appends using the default set-id policy.
    pub fn append(&self, buf: impl Read + IoBuf) -> VfsResult<(usize, u64)> {
        self.write_with_completion(
            buf,
            None,
            || apply_file_modified_metadata(&self.location, &AllowAllPolicy),
            |_| Ok(()),
        )
    }

    /// Resizes using the default set-id policy.
    pub fn set_len(&self, len: u64) -> VfsResult<()> {
        self.set_len_with_policy(len, &AllowAllPolicy)
    }

    pub(super) fn set_len_with_policy(&self, len: u64, policy: &dyn AccessPolicy) -> VfsResult<()> {
        // Check metadata admission before an irreversible shrink. The
        // transaction rechecks the mount when committing the timestamps.
        if self.location.is_readonly() {
            return Err(VfsError::ReadOnlyFilesystem);
        }
        if self.location.node_type() == axfs_ng_vfs::NodeType::RegularFile
            && self.io.file.inner().metadata_lock().is_none()
        {
            return Err(VfsError::OperationNotSupported);
        }
        self.io
            .set_len_with_commit(len, || apply_file_modified_metadata(&self.location, policy))
    }

    /// Admits a shared write fault before granting writable access to the frame.
    pub fn mark_mmap_dirty_page(&self, pn: u32) -> VfsResult<()> {
        let _write = axfs_ng_vfs::CachedWriteGuard::acquire(self.file.filesystem())?;
        let _pin = self.with_mmap_write(|| self.pin_cached_page(pn))?;
        // Keep the frame pinned, but release cache locks for inode metadata I/O.
        touch_mmap_write_time(&self.location)?;
        self.with_mmap_write(|| {
            let mut cache = self.shared.page_cache.lock();
            let mut page = cache.get_mut(&pn).ok_or(VfsError::BadState)?;
            if !self.in_memory() {
                page.mark_dirty();
            }
            Ok(())
        })
    }

    fn with_mmap_write<T>(&self, f: impl FnOnce() -> VfsResult<T>) -> VfsResult<T> {
        let busy = &self.shared.mapping_update_in_progress;
        if busy.load(Ordering::Acquire) {
            return Err(VfsError::ResourceBusy);
        }
        let _io = self.shared.io_lock.lock();
        self.shared.ensure_writeback_owner_active()?;
        if busy.load(Ordering::Acquire) {
            return Err(VfsError::ResourceBusy);
        }
        f()
    }

    /// Returns the mounted location of this inode.
    pub fn location(&self) -> &Location {
        &self.location
    }
}

impl CacheIo {
    fn resize_backing(&self, len: u64) -> VfsResult<()> {
        match &self.resident_resize {
            Some(resize) => resize.set_len(len),
            None => self.file.set_len(len),
        }
    }

    fn operate_backing(
        &self,
        offset: u64,
        len: u64,
        operation: FileRangeOperation,
    ) -> VfsResult<()> {
        if self.resident_resize.is_none() {
            return self.file.operate_range(offset, len, operation);
        }
        use axfs_ng_vfs::{FileRangeOperation::*, PreallocationMode::*};
        match operation {
            Allocate(ExtendSize) | ZeroRange(ExtendSize) => {
                let end = offset.checked_add(len).ok_or(VfsError::FileTooLarge)?;
                self.resize_backing(self.shared.len().max(end))
            }
            PunchHole | ZeroRange(KeepSize) => Ok(()),
            Allocate(KeepSize) | CollapseRange | InsertRange => {
                Err(VfsError::OperationNotSupported)
            }
        }
    }

    /// Returns `true` if both handles refer to the same shared state.
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.shared, &other.shared)
    }

    /// Returns the stable identity of the shared page-cache owner.
    pub fn identity(&self) -> CachedFileIdentity {
        self.shared.identity
    }

    /// Returns the current cached file length.
    pub fn len(&self) -> u64 {
        self.shared.len()
    }

    /// Returns whether a file page currently has a page-cache object.
    ///
    /// This is a snapshot query for `mincore`; it does not update LRU order,
    /// perform I/O, or manufacture a cache entry.
    pub fn is_page_cached(&self, page_number: u32) -> bool {
        self.shared.page_cache.lock().contains(&page_number)
    }

    /// Returns whether the current cached file length is zero.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns `true` if this file is backed by an in-memory filesystem (e.g. tmpfs).
    pub fn in_memory(&self) -> bool {
        self.resident_resize.is_some()
    }

    /// Returns the current length (in bytes) of the backing file.
    pub fn file_len(&self) -> VfsResult<u64> {
        self.file.len()
    }

    /// Current generation of the file's page-to-offset mapping.
    pub fn mapping_epoch(&self) -> u64 {
        self.shared.mapping_epoch.load(Ordering::Acquire)
    }

    fn cache_page_identity(&self, page_number: u32, paddr: usize) -> CachePageIdentity {
        self.shared.cache_page_identity(page_number, paddr)
    }

    /// Installs the sole VM reverse-mapping endpoint for this cached file.
    ///
    /// Reinstalling the same endpoint is idempotent.  A different live endpoint
    /// is rejected because two independent mapping owners would make truncate,
    /// eviction, and writeback protection impossible to complete atomically.
    /// The cache stores only a `Weak` capability; dropping the VM domain proves
    /// that no mappings remain and allows a later owner to be installed.
    pub fn install_mapping_endpoint(
        &self,
        endpoint: &Arc<dyn CacheMappingEndpoint>,
    ) -> VfsResult<()> {
        let mut installed = self.shared.mapping_endpoint.lock();
        match installed.as_ref().and_then(Weak::upgrade) {
            Some(current) if Arc::ptr_eq(&current, endpoint) => Ok(()),
            Some(_) => Err(VfsError::AlreadyExists),
            None => {
                *installed = Some(Arc::downgrade(endpoint));
                Ok(())
            }
        }
    }

    /// Invokes the endpoint for an indexed page while holding a transient cache
    /// pin. A cache miss means no PTE can still own that frame and is therefore
    /// already retired.
    pub(crate) fn invalidate_page_mappings(&self, pn: u32) -> VfsResult<bool> {
        let pin = {
            let mut cache = self.shared.page_cache.lock();
            let Some(mut page) = cache.get_mut(&pn) else {
                return Ok(true);
            };
            self.pin_page(pn, &mut page)?
        };
        let event = CacheMappingEvent::Evict(self.cache_page_identity(pn, pin.paddr()));
        let result = self.shared.publish_mapping_event(event);
        drop(pin);
        match result {
            CacheMappingResult::Retired => Ok(true),
            CacheMappingResult::Busy | CacheMappingResult::Quarantined => Ok(false),
            CacheMappingResult::Protected | CacheMappingResult::Failed => Err(VfsError::BadState),
        }
    }

    /// Invalidates clean, unpinned cache pages in `[start_pn, end_pn)`.
    ///
    /// Candidates are detached from the cache index first. Mapping listeners
    /// are invoked only after releasing that lock, and a page is restored when
    /// any listener cannot retire all of its reverse mappings. Dirty or pinned
    /// pages make the request busy rather than being dropped behind an active
    /// writer or PTE publisher.
    fn invalidate_clean_pages_inner(
        &self,
        start_pn: u32,
        end_pn: u32,
    ) -> VfsResult<InvalidateCleanOutcome> {
        if start_pn > end_pn {
            return Err(VfsError::InvalidInput);
        }
        if start_pn == end_pn {
            return Ok(InvalidateCleanOutcome {
                invalidated: 0,
                busy: false,
            });
        }
        if self.in_memory() {
            // The page cache is the backing store for tmpfs-like files.  With
            // no swap object to retain the contents, dropping a clean page
            // would lose file data rather than merely invalidate a cache copy.
            return Ok(InvalidateCleanOutcome {
                invalidated: 0,
                busy: false,
            });
        }

        // Detaching and retiring pages must exclude fault publication: a fault
        // published between a page's retirement and the drop below would leave
        // a page table owning frames this invalidation is releasing. In-flight
        // faults are drained under `io_lock`, which is released before the
        // mapping callbacks because those re-enter the page cache.
        let _mapping_update = self.begin_mapping_update()?;
        let io = self.shared.io_lock.lock();
        let candidates = self.cached_pages_in(u64::from(start_pn), u64::from(end_pn))?;
        let mut pending = Vec::new();
        pending
            .try_reserve_exact(candidates.len())
            .map_err(|_| VfsError::NoMemory)?;
        let mut busy = false;
        {
            let mut cache = self.shared.page_cache.lock();
            for pn in candidates {
                let Some(page) = cache.get_mut(&pn) else {
                    continue;
                };
                if page.dirty || page.pins != 0 {
                    busy = true;
                } else {
                    drop(page);
                    let page = cache.pop(&pn).ok_or(VfsError::BadState)?;
                    pending.push((pn, page));
                }
            }
        }
        drop(io);

        let mut invalidated = 0;
        let mut first_error = None;
        for (pn, page) in pending {
            let result = match page.paddr() {
                Ok(paddr) => self.shared.publish_mapping_event(CacheMappingEvent::Evict(
                    self.cache_page_identity(pn, paddr),
                )),
                Err(error) => {
                    first_error.get_or_insert(error);
                    CacheMappingResult::Failed
                }
            };
            match result {
                CacheMappingResult::Retired => invalidated += 1,
                CacheMappingResult::Busy | CacheMappingResult::Quarantined => {
                    busy = true;
                    let replaced = self.shared.page_cache.lock().put(pn, page);
                    drop(replaced);
                }
                CacheMappingResult::Protected | CacheMappingResult::Failed => {
                    first_error.get_or_insert(VfsError::BadState);
                    let replaced = self.shared.page_cache.lock().put(pn, page);
                    drop(replaced);
                }
            }
        }

        first_error.map_or(Ok(InvalidateCleanOutcome { invalidated, busy }), Err)
    }

    /// Invalidates clean, unpinned pages in the half-open range `[start_pn, end_pn)`.
    ///
    /// In-memory files keep their pages because the page cache is their backing
    /// store. Returns the number of pages retired. Candidates already retired
    /// remain invalidated if a later candidate is dirty, pinned, or refused by
    /// the mapping endpoint; the encountered conflict is reported as
    /// [`VfsError::ResourceBusy`] or [`VfsError::BadState`].
    pub fn invalidate_clean_pages(&self, start_pn: u32, end_pn: u32) -> VfsResult<usize> {
        let outcome = self.invalidate_clean_pages_inner(start_pn, end_pn)?;
        if outcome.busy {
            Err(VfsError::ResourceBusy)
        } else {
            Ok(outcome.invalidated)
        }
    }

    /// Writes back dirty candidates and then attempts typed rmap eviction.
    ///
    /// Operational writeback or eviction failures are returned as `Deferred`:
    /// no dirty cache owner is discarded, and a later reclaimer may retry.
    /// Ownership/protocol corruption remains an error rather than being hidden
    /// behind Linux's best-effort syscall semantics.
    pub fn pageout_pages(&self, start_pn: u32, end_pn: u32) -> VfsResult<CachePageoutResult> {
        if start_pn > end_pn {
            return Err(VfsError::InvalidInput);
        }
        if self.in_memory() {
            return Err(VfsError::OperationNotSupported);
        }

        let dirty = self.dirty_pages_in_range(start_pn, end_pn)?;
        if !dirty.is_empty()
            && let Err(error) = self.writeback_pages(&dirty)
        {
            return match error {
                VfsError::BadState
                | VfsError::FilesystemCorrupted
                | VfsError::InvalidData
                | VfsError::InvalidInput
                | VfsError::ValueOverflow => Err(error),
                _ => Ok(CachePageoutResult::deferred(
                    0,
                    CachePageoutDeferred::Writeback(error),
                )),
            };
        }

        match self.invalidate_clean_pages_inner(start_pn, end_pn) {
            Ok(outcome) if outcome.busy => Ok(CachePageoutResult::deferred(
                outcome.invalidated,
                CachePageoutDeferred::Eviction(VfsError::ResourceBusy),
            )),
            Ok(outcome) => Ok(CachePageoutResult::complete(outcome.invalidated)),
            Err(
                error @ (VfsError::BadState
                | VfsError::FilesystemCorrupted
                | VfsError::InvalidData
                | VfsError::InvalidInput
                | VfsError::ValueOverflow),
            ) => Err(error),
            Err(error) => Ok(CachePageoutResult::deferred(
                0,
                CachePageoutDeferred::Eviction(error),
            )),
        }
    }

    fn prepare_cache_page(
        &self,
        file: &FileNode,
        pn: u32,
        read_backing: bool,
    ) -> VfsResult<PageCache> {
        if self.in_memory() || !read_backing {
            return PageCache::new();
        }
        // Only the returned prefix is valid, even if the backend touched the tail.
        let mut page = OwnedPage::zeroed()?;
        let bytes = page.bytes_mut();
        let read = file.read_at(bytes, pn as u64 * PAGE_SIZE as u64)?;
        bytes.get_mut(read..).ok_or(VfsError::Io)?.fill(0);
        Ok(PageCache::from_page(page))
    }

    /// Updates an existing page or publishes one fully prepared cache page.
    ///
    /// Frame allocation and backing I/O happen before taking the cache-index
    /// lock. The lock section only rechecks identity, mutates page bytes, and
    /// installs the prepared owner. A losing candidate or capacity eviction is
    /// dropped after unlocking, so frame reclaim cannot re-enter this index.
    /// Callers serialize cache insertion with `io_lock`.
    fn with_page_or_insert<R>(
        &self,
        file: &FileNode,
        pn: u32,
        read_backing: bool,
        update: impl FnOnce(&mut PageCache, bool) -> R,
    ) -> VfsResult<R> {
        if let Some(mut page) = self.shared.page_cache.lock().get_mut(&pn) {
            return Ok(update(&mut page, false));
        }
        let page = self.prepare_cache_page(file, pn, read_backing)?;
        Ok(self.install_page_locked(pn, page, update))
    }

    fn install_page_locked<R>(
        &self,
        pn: u32,
        mut prepared: PageCache,
        update: impl FnOnce(&mut PageCache, bool) -> R,
    ) -> R {
        let mut cache = self.shared.page_cache.lock();
        if let Some(mut page) = cache.get_mut(&pn) {
            return update(&mut page, false);
        }
        let retired = self.shared.detach_clean_capacity_victim(&mut cache);
        let result = update(&mut prepared, true);
        let replaced = cache.put(pn, prepared);
        debug_assert!(replaced.is_none(), "cache insertion holds index exclusion");
        drop(cache);
        drop(retired);
        result
    }

    fn ensure_page_locked(&self, file: &FileNode, pn: u32, read_backing: bool) -> VfsResult<()> {
        self.with_page_or_insert(file, pn, read_backing, |_, _| {})
    }

    /// Loads and transiently pins one cache page for PTE publication.
    ///
    /// Backing I/O happens without the page-cache index lock.  The returned pin
    /// carries only frame identity, so callers cannot invoke unknown code while
    /// borrowing mutable cache state.
    pub fn pin_page_or_insert(&self, pn: u32) -> VfsResult<CachedPagePin> {
        // A resident fault needs only the index lock, even during backing I/O.
        {
            let mut cache = self.shared.page_cache.lock();
            if self
                .shared
                .mapping_update_in_progress
                .load(Ordering::Acquire)
            {
                return Err(VfsError::ResourceBusy);
            }
            self.shared.ensure_writeback_owner_active()?;
            if let Some(mut page) = cache.get_mut(&pn) {
                return self.pin_page(pn, &mut page);
            }
        }
        if !self.populate_page_for_pin(pn)? {
            return Err(VfsError::ResourceBusy);
        }
        let mut cache = self.shared.page_cache.lock();
        if self
            .shared
            .mapping_update_in_progress
            .load(Ordering::Acquire)
        {
            return Err(VfsError::ResourceBusy);
        }
        let mut page = cache.get_mut(&pn).ok_or(VfsError::ResourceBusy)?;
        self.pin_page(pn, &mut page)
    }

    fn begin_mapping_update(&self) -> VfsResult<MappingUpdateGuard<'_>> {
        self.begin_mapping_update_inner(true)
    }

    fn begin_mapping_reclaim(&self) -> VfsResult<MappingUpdateGuard<'_>> {
        // Reclaim changes only cache ownership, not file contents. An active
        // fill cannot cover an indexed candidate: admission stops before the
        // first cached page, and the I/O lock serializes its publication with
        // candidate detachment. Keep unrelated fills valid across eviction.
        self.begin_mapping_update_inner(false)
    }

    fn begin_mapping_update_inner(
        &self,
        invalidate_fills: bool,
    ) -> VfsResult<MappingUpdateGuard<'_>> {
        let layout = self.shared.mapping_layout_lock.lock();
        self.shared
            .mapping_update_in_progress
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| VfsError::ResourceBusy)?;
        if invalidate_fills {
            self.shared.pending_fills.invalidate();
        }
        Ok(MappingUpdateGuard {
            shared: &self.shared,
            _layout: layout,
        })
    }

    /// Pins an already-resident cache page without performing backing I/O.
    ///
    /// Address-space retirement uses this after validating an installed PTE:
    /// the pin keeps the cache-owned frame alive until that PTE's tagged TLB
    /// receipt is acknowledged.  A missing entry is an ownership mismatch,
    /// not a request to fault the page back in while holding MM metadata.
    pub fn pin_cached_page(&self, pn: u32) -> VfsResult<CachedPagePin> {
        let mut cache = self.shared.page_cache.lock();
        let mut page = cache.get_mut(&pn).ok_or(VfsError::BadState)?;
        self.pin_page(pn, &mut page)
    }

    fn pin_page(&self, pn: u32, page: &mut PageCache) -> VfsResult<CachedPagePin> {
        let paddr = page.paddr()?;
        let pin = self.pin_resident_page(pn, page)?;
        Ok(CachedPagePin { pin, paddr })
    }

    fn pin_resident_page(&self, pn: u32, page: &mut PageCache) -> VfsResult<ResidentPin> {
        page.pins = page.pins.checked_add(1).ok_or(VfsError::ValueOverflow)?;
        Ok(ResidentPin::new(
            Arc::clone(&self.shared),
            pn,
            page.backing(),
        ))
    }

    fn pin_resident_page_if_present(&self, pn: u32) -> VfsResult<Option<ResidentPin>> {
        let mut cache = self.shared.page_cache.lock();
        let Some(mut page) = cache.get_mut(&pn) else {
            return Ok(None);
        };
        self.pin_resident_page(pn, &mut page).map(Some)
    }

    /// Storage write for resident inodes without a mounted location.
    pub fn write_at(&self, buf: impl Read + IoBuf, offset: u64) -> VfsResult<usize> {
        self.write_with_completion(buf, Some(offset), || Ok(()), |_| Ok(()))
            .map(|(n, _)| n)
    }

    /// Storage append for resident inodes without a mounted location.
    pub fn append(&self, buf: impl Read + IoBuf) -> VfsResult<(usize, u64)> {
        self.write_with_completion(buf, None, || Ok(()), |_| Ok(()))
    }

    pub(super) fn write_with_completion(
        &self,
        buf: impl Read + IoBuf,
        offset: Option<u64>,
        prepare_write: impl FnOnce() -> VfsResult<()>,
        complete: impl FnOnce(usize) -> VfsResult<()>,
    ) -> VfsResult<(usize, u64)> {
        let _write = axfs_ng_vfs::CachedWriteGuard::acquire(self.file.filesystem())?;
        let (written, end) = {
            let _layout = self.shared.mapping_layout_lock.lock();
            let mut update = self.shared.lock_for_update();
            let start = offset.unwrap_or_else(|| self.shared.len());
            let written = self.write_at_locked(buf, start, &mut update, prepare_write)?;
            (written, start + written as u64)
        };
        complete(written)?;
        Ok((written, end))
    }

    fn write_at_locked(
        &self,
        mut buf: impl Read + IoBuf,
        offset: u64,
        update: &mut update::CacheUpdateGuard<'_>,
        prepare_write: impl FnOnce() -> VfsResult<()>,
    ) -> VfsResult<usize> {
        self.shared.ensure_writeback_owner_active()?;
        if buf.is_empty() {
            return Ok(0);
        }
        u32::try_from(offset / PAGE_SIZE as u64).map_err(|_| VfsError::FileTooLarge)?;
        let mut scratch = OwnedPage::zeroed()?;
        let mut prepare = Some(prepare_write);
        let mut end = offset.saturating_add(buf.remaining() as u64);
        let mut current = offset;
        while current < end && !buf.is_empty() {
            let Ok(pn) = u32::try_from(current / PAGE_SIZE as u64) else {
                break;
            };
            let page_start = u64::from(pn) * PAGE_SIZE as u64;
            let page_offset = (current - page_start) as usize;
            let chunk_len = (PAGE_SIZE - page_offset)
                .min(buf.remaining())
                .min((end - current) as usize);
            // The source may fault on a mapping of this same file.
            let bytes = scratch.bytes_mut();
            let n = match update.without_io(|| buf.read(&mut bytes[..chunk_len])) {
                Ok(0) => break,
                Ok(n) => n,
                Err(_) if current != offset => break,
                Err(err) => return Err(crate::io_error_to_vfs_error(err)),
            };

            let chunk_end = current + n as u64;
            let growing = chunk_end > self.shared.len();
            if growing {
                current = match update.without_io(|| {
                    self.extend_write_locked(
                        current,
                        &bytes[..n],
                        &mut buf,
                        &mut end,
                        prepare.take(),
                    )
                })? {
                    ExtendWriteOutcome::Committed(next) => next,
                    ExtendWriteOutcome::NoSpace if current != offset => break,
                    ExtendWriteOutcome::NoSpace => return Err(VfsError::StorageFull),
                    ExtendWriteOutcome::PrepareFailed(_) if current != offset => break,
                    ExtendWriteOutcome::PrepareFailed(err) => return Err(err),
                };
            } else {
                let (pin, prepared) = if let Some(prepare) = prepare.take() {
                    self.prepare_overwrite(pn, n != PAGE_SIZE, update, prepare)?
                } else {
                    let target = match self.pin_resident_page_if_present(pn) {
                        Ok(Some(pin)) => Ok((Some(pin), None)),
                        Ok(None) => self
                            .prepare_cache_page(&self.file, pn, n != PAGE_SIZE)
                            .map(|page| (None, Some(page))),
                        Err(err) => Err(err),
                    };
                    match target {
                        Ok(target) => target,
                        Err(_) if current != offset => break,
                        Err(err) => return Err(err),
                    }
                };
                self.commit_or_install_write_chunk(pn, page_offset, &bytes[..n], prepared);
                drop(pin);
                current = chunk_end;
            }
            if !self.in_memory() {
                update.without_io(|| self.shared.balance_dirty_pages(growing))?;
            }
        }
        Ok((current - offset) as usize)
    }

    fn extend_write_locked(
        &self,
        start: u64,
        bytes: &[u8],
        buf: &mut (impl Read + IoBuf),
        end: &mut u64,
        prepare: Option<impl FnOnce() -> VfsResult<()>>,
    ) -> VfsResult<ExtendWriteOutcome> {
        let pn = (start / PAGE_SIZE as u64) as u32;
        let offset = (start % PAGE_SIZE as u64) as usize;
        let mut cursor = start + bytes.len() as u64;
        let mut pages = Vec::new();
        if !self.in_memory() && offset + bytes.len() == PAGE_SIZE {
            cursor = Self::stage_growth(buf, pn, cursor, end, &mut pages);
        }
        // Layout exclusion spans the request. Take writeback before I/O so a
        // worker cannot persist the tentative tail between resize and rollback.
        let _writeback = self.shared.writeback_lock.lock();
        let mut update = self.shared.lock_for_update();
        let existing_pin = match self.pin_resident_page_if_present(pn) {
            Ok(pin) => pin,
            Err(err) => return Ok(ExtendWriteOutcome::PrepareFailed(err)),
        };
        let old_len = self.shared.len();
        let zeroed_by_grow = self.gap_tail(start, old_len) == Some(pn);
        let prepared = if existing_pin.is_none() && !zeroed_by_grow {
            let read_backing =
                u64::from(pn) * (PAGE_SIZE as u64) < old_len && bytes.len() != PAGE_SIZE;
            match self.prepare_cache_page(&self.file, pn, read_backing) {
                Ok(page) => Some(page),
                Err(err) => return Ok(ExtendWriteOutcome::PrepareFailed(err)),
            }
        } else {
            None
        };
        if let Err(err) = self.shared.prepare_mapping_epoch() {
            return Ok(ExtendWriteOutcome::PrepareFailed(err));
        }
        // A private replacement of the old EOF page leaves the entire old
        // view intact. Readers may fill it while the backing length changes.
        let private_overwrite =
            !self.in_memory() && prepared.is_some() && start < old_len && bytes.len() == PAGE_SIZE;
        let result = self.grow_locked(
            start..cursor,
            private_overwrite.then_some(&mut update),
            || {
                if let Some(prepare) = prepare {
                    prepare()?;
                }
                self.commit_or_install_write_chunk(pn, offset, bytes, prepared);
                for (number, page) in pages {
                    self.install_write_locked(number, page);
                }
                Ok(())
            },
        );
        drop(existing_pin);
        match result? {
            GrowOutcome::Committed(()) => Ok(ExtendWriteOutcome::Committed(cursor)),
            GrowOutcome::NoSpace => Ok(ExtendWriteOutcome::NoSpace),
        }
    }

    // Stage only disk frames beyond EOF. Stop on memory pressure and let
    // the outer loop resume from the last successfully copied byte.
    fn stage_growth(
        buf: &mut (impl Read + IoBuf),
        pn: u32,
        mut cursor: u64,
        end: &mut u64,
        pages: &mut Vec<(u32, OwnedPage)>,
    ) -> u64 {
        const BATCH_PAGES: u32 = 16;
        let count = ((*end - cursor) / PAGE_SIZE as u64)
            .min(u64::from((BATCH_PAGES - 1).min(u32::MAX - pn))) as u32;
        if pages.try_reserve_exact(count as usize).is_err() {
            return cursor;
        }
        for next in 1..=count {
            if buf.remaining() < PAGE_SIZE {
                break;
            }
            let Ok(mut page) = OwnedPage::zeroed() else {
                break;
            };
            let n = match buf.read(page.bytes_mut()) {
                Ok(0) | Err(_) => {
                    *end = cursor;
                    break;
                }
                Ok(n) => n,
            };
            page.bytes_mut()[n..].fill(0);
            pages.push((pn + next, page));
            cursor += n as u64;
            if n < PAGE_SIZE {
                break;
            }
        }
        cursor
    }

    fn prepare_overwrite(
        &self,
        pn: u32,
        read_backing: bool,
        update: &mut update::CacheUpdateGuard<'_>,
        prepare: impl FnOnce() -> VfsResult<()>,
    ) -> VfsResult<(Option<ResidentPin>, Option<PageCache>)> {
        if let Some(pin) = self.pin_resident_page_if_present(pn)? {
            update.without_io(prepare)?;
            return Ok((Some(pin), None));
        }
        let page = self.prepare_cache_page(&self.file, pn, read_backing)?;
        if !self.in_memory() && read_backing {
            // Keep concurrent mapped writes on the same frame across metadata I/O.
            let pin =
                self.install_page_locked(pn, page, |page, _| self.pin_resident_page(pn, page))?;
            update.without_io(prepare)?;
            return Ok((Some(pin), None));
        }
        update.without_io(prepare)?;
        Ok((None, Some(page)))
    }

    fn commit_or_install_write_chunk(
        &self,
        pn: u32,
        offset: usize,
        bytes: &[u8],
        prepared: Option<PageCache>,
    ) {
        if let Some(page) = prepared {
            self.install_page_locked(pn, page, |target, _| {
                target.data()[offset..offset + bytes.len()].copy_from_slice(bytes);
                if !self.in_memory() {
                    target.mark_dirty();
                }
            });
        } else {
            self.try_commit_write_chunk(pn, offset, bytes)
                .expect("pinned write target remains resident");
        }
    }

    fn install_write_locked(&self, pn: u32, mut page: OwnedPage) {
        if self
            .try_commit_write_chunk(pn, 0, page.bytes_mut())
            .is_some()
        {
            return;
        }
        let mut prepared = PageCache::from_page(page);
        if !self.in_memory() {
            prepared.mark_dirty();
        }
        self.install_page_locked(pn, prepared, |_, new| debug_assert!(new));
    }

    fn try_commit_write_chunk(&self, pn: u32, offset: usize, bytes: &[u8]) -> Option<()> {
        let mut cache = self.shared.page_cache.lock();
        let mut page = cache.get_mut(&pn)?;
        page.data()[offset..offset + bytes.len()].copy_from_slice(bytes);
        if !self.in_memory() {
            page.mark_dirty();
        }
        Some(())
    }

    /// Writes back all dirty pages and flushes the backing file.
    ///
    /// Returns the page numbers included in the writeback round. In-memory files
    /// perform no I/O and return an empty vector.
    pub fn writeback(&self) -> VfsResult<alloc::vec::Vec<u32>> {
        if self.in_memory() {
            return Ok(alloc::vec::Vec::new());
        }
        self.shared.writeback()
    }

    /// Writes back the dirty pages named by `pns` and flushes the backing file.
    ///
    /// In-memory files perform no I/O and return `Ok(())`.
    pub fn writeback_pages(&self, pns: &[u32]) -> VfsResult<()> {
        if self.in_memory() {
            return Ok(());
        }
        self.shared.writeback_pages(pns)
    }

    /// Returns the cached pages in `[start_pn, end_pn)` that are currently dirty.
    pub fn dirty_pages_in_range(
        &self,
        start_pn: u32,
        end_pn: u32,
    ) -> VfsResult<alloc::vec::Vec<u32>> {
        let _io = self.shared.io_lock.lock();
        let mut pages = self.cached_pages_in(u64::from(start_pn), u64::from(end_pn))?;
        let mut guard = self.shared.page_cache.lock();
        pages.retain(|pn| guard.get_mut(pn).is_some_and(|page| page.dirty));
        Ok(pages)
    }

    /// Marks the named pages clean and advances their dirty generations.
    pub fn clear_dirty_pages(&self, pns: &[u32]) {
        let _io = self.shared.io_lock.lock();
        let mut guard = self.shared.page_cache.lock();
        for pn in pns {
            if let Some(mut page) = guard.get_mut(pn) {
                page.dirty = false;
                page.dirty_generation = page.dirty_generation.wrapping_add(1);
            }
        }
    }

    /// Flushes all cached pages back to disk.
    pub fn sync(&self, data_only: bool) -> VfsResult<()> {
        if self.in_memory() {
            return Ok(());
        }
        self.shared.sync(data_only)
    }
}

fn publish_inode_cached_file(
    key: CachedFileKey,
    candidate: Arc<CachedFileShared>,
) -> (CachedFileOwner, bool) {
    let mut candidate = Some(candidate);
    let result = {
        let mut cache = CACHED_FILE_BY_INODE.lock();
        match cache.get(&key).and_then(Weak::upgrade) {
            Some(shared) => (CachedFileOwner::acquire(shared), false),
            None => {
                let inserted = candidate.take().unwrap();
                cache.insert(key, Arc::downgrade(&inserted));
                (CachedFileOwner::acquire(inserted), true)
            }
        }
    };
    // Drop any losing candidate strictly outside CACHED_FILE_BY_INODE so its
    // backing FileNode drop cannot invert Ext4State -> CACHED_FILE_BY_INODE.
    drop(candidate);
    result
}

/// Retires the reclaim ownership after the last mount and open file leave.
/// The filesystem serializes this operation against acquiring a new lease.
#[cfg(feature = "native-block")]
pub(crate) fn retire_filesystem_cache(id: FilesystemId) -> VfsResult<()> {
    let files: Vec<_> = CACHED_FILE_BY_INODE
        .lock()
        .range((id, InodeId::MIN)..=(id, InodeId::MAX))
        .filter_map(|(_, cached)| cached.upgrade())
        .collect();
    let mut first_error = None;
    for file in files {
        #[cfg(feature = "vfs")]
        let result = file.retire_from_writeback_registry();
        #[cfg(not(feature = "vfs"))]
        let result = file.writeback_dirty_for_global_sync();
        if let Err(error) = result {
            first_error.get_or_insert(error);
        }
    }
    first_error.map_or(Ok(()), Err)
}

#[cfg(feature = "native-block")]
pub(crate) fn mark_cached_file_unlinked(id: FilesystemId, inode: InodeId) {
    #[cfg(not(feature = "vfs"))]
    {
        let _ = (id, inode);
    }
    #[cfg(feature = "vfs")]
    {
        let cached = CACHED_FILE_BY_INODE
            .lock()
            .get(&(id, inode))
            .and_then(Weak::upgrade);
        if let Some(cached) = cached {
            cached.mark_zero_link();
            if cached.is_closed_zero_link() {
                reclaim::reclaim_closed_zero_link(&cached);
            }
        }
    }
}

#[cfg(feature = "native-block")]
pub(crate) fn forget_cached_file_key(id: FilesystemId, inode: InodeId) {
    let cached = CACHED_FILE_BY_INODE
        .lock()
        .remove(&(id, inode))
        .and_then(|cached| cached.upgrade());
    #[cfg(feature = "vfs")]
    if let Some(cached) = cached {
        cached.mark_unlinked();
        reclaim::release_cached_file(&cached);
    }
    #[cfg(not(feature = "vfs"))]
    let _ = cached;
}

#[cfg(test)]
mod tests;
#[cfg(all(test, feature = "vfs"))]
pub(crate) use tests::BusyDirtyCachedFile;

/// Supplies page-cache operations without exposing cache internals to a backend.
#[cfg(feature = "native-block")]
pub(crate) struct PageCacheHost;

#[cfg(feature = "native-block")]
impl CacheHost for PageCacheHost {
    fn writeback_filesystem(&self, id: FilesystemId, mode: CacheWriteback) -> VfsResult<()> {
        let writeback = match mode {
            CacheWriteback::Sync => CachedFileShared::writeback_dirty_for_global_sync,
            CacheWriteback::Periodic => CachedFileShared::writeback_dirty_for_periodic,
        };
        #[cfg(feature = "vfs")]
        {
            reclaim::writeback_cached_files(Some(id), writeback)
        }
        #[cfg(not(feature = "vfs"))]
        {
            let files: Vec<_> = CACHED_FILE_BY_INODE
                .lock()
                .range((id, InodeId::MIN)..=(id, InodeId::MAX))
                .filter_map(|(_, cached)| cached.upgrade())
                .collect();
            let mut first_error = None;
            for file in files {
                if let Err(error) = writeback(&file) {
                    first_error.get_or_insert(error);
                }
            }
            first_error.map_or(Ok(()), Err)
        }
    }

    fn retire_filesystem(&self, id: FilesystemId) -> VfsResult<()> {
        retire_filesystem_cache(id)
    }

    fn mark_inode_unlinked(&self, id: FilesystemId, inode: InodeId) {
        mark_cached_file_unlinked(id, inode);
    }

    fn forget_inode(&self, id: FilesystemId, inode: InodeId) {
        forget_cached_file_key(id, inode);
    }

    fn prune_unused(&self) {
        #[cfg(feature = "vfs")]
        reclaim::prune_cached_files();
    }
}
