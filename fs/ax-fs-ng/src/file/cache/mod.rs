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
#[cfg(feature = "native-block")]
use axfs_ng_vfs::{CacheHost, CacheWriteback};
use axfs_ng_vfs::{
    FileNode, FileRangeOperation, FilesystemCapabilities, FilesystemId, InodeId, Location,
    VfsError, VfsResult,
};
use pages::CachedPages;
pub(crate) use prefetch::start_background_readahead;
use readahead::ReadAheadState;
#[cfg(feature = "vfs")]
pub use reclaim::{page_cache_reclaim, sync_all_cached_files, sync_filesystem_cached_files};
#[cfg(feature = "vfs")]
pub(crate) use writeback_worker::start_background_writeback;

use super::page::{CachedPageBacking, PageCache};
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
    ax_lazyinit::LazyLock::new(|| Mutex::new(BTreeMap::new()));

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

    pub const fn file(self) -> CachedFileIdentity {
        self.file
    }

    pub const fn file_epoch(self) -> u64 {
        self.file_epoch
    }

    pub const fn page_number(self) -> u32 {
        self.page_number
    }

    pub const fn frame(self) -> CachedFrameIdentity {
        self.frame
    }
}

/// Mapping operation published after releasing page-cache and cached-I/O locks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheMappingEvent {
    Evict(CachePageIdentity),
    WritebackProtect(CachePageIdentity),
}

impl CacheMappingEvent {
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
    Retired,
    Protected,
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
    Writeback(VfsError),
    Eviction(VfsError),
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

    pub const fn reclaimed(self) -> usize {
        self.reclaimed
    }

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
    fn publish(&self, event: CacheMappingEvent) -> CacheMappingResult;
}

/// A transient, typed pin on one page-cache frame.
///
/// Prevents reclaim or truncate from detaching the indexed page during PTE
/// publication. Its independently retained backing can outlive this transient
/// pin without blocking subsequent mapping invalidation or cache eviction.
pub struct CachedPagePin {
    shared: Arc<CachedFileShared>,
    page_number: u32,
    paddr: usize,
    backing: CachedPageBacking,
}

impl CachedPagePin {
    fn new(
        shared: Arc<CachedFileShared>,
        page_number: u32,
        paddr: usize,
        backing: CachedPageBacking,
    ) -> Self {
        #[cfg(feature = "vfs")]
        shared.active_pins.fetch_add(1, Ordering::SeqCst);
        Self {
            shared,
            page_number,
            paddr,
            backing,
        }
    }

    pub const fn paddr(&self) -> usize {
        self.paddr
    }

    pub fn backing(&self) -> CachedPageBacking {
        self.backing.clone()
    }
}

impl Drop for CachedPagePin {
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

/// Exclusive window of one Direct write: the per-inode Direct/buffered gate
/// plus the mapping-update barrier (see `CacheIo::begin_direct_write`).
pub(crate) struct DirectWriteGuard<'a> {
    mapping: MappingUpdateGuard<'a>,
    _direct: MutexGuard<'a, ()>,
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
    /// Serializes direct I/O against concurrent buffered writes and layout
    /// changes (`CachedWriteGuard -> direct_io_lock -> mapping_layout_lock
    /// -> writeback_lock -> io_lock -> page_cache`).
    direct_io_lock: Mutex<()>,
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
    /// Number of live `CachedPagePin` guards so immediate zero-link retirement
    /// never turns `CachedPagePin::drop` into the final backing-inode drop.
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
            page_cache: Mutex::new(CachedPages::new(Self::disk_reclaim_target(len))),
            pending_fills: fill::PendingFills::new(),
            updating: AtomicBool::new(false),
            direct_io_lock: Mutex::new(()),
            mapping_layout_lock: Mutex::new(()),
            io_lock: Mutex::new(()),
            writeback_lock: Mutex::new(()),
            mapping_endpoint: Mutex::new(None),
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
            retirement_observer: Mutex::new(None),
        }
    }

    pub fn new_unbounded(len: u64) -> Self {
        Self {
            identity: CachedFileIdentity::allocate(),
            page_cache: Mutex::new(CachedPages::unbounded()),
            pending_fills: fill::PendingFills::new(),
            updating: AtomicBool::new(false),
            direct_io_lock: Mutex::new(()),
            mapping_layout_lock: Mutex::new(()),
            io_lock: Mutex::new(()),
            writeback_lock: Mutex::new(()),
            mapping_endpoint: Mutex::new(None),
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
            retirement_observer: Mutex::new(None),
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

    fn detach_clean_capacity_victim(&self, cache: &mut CachedPages) -> Option<PageCache> {
        // Endpoint publication and page pinning remain excluded until the
        // unmapped clean owner has been detached from the cache index.
        let installed = self.mapping_endpoint.lock();
        let can_evict = cache.len() >= cache.cap().get()
            && !installed
                .as_ref()
                .is_some_and(|endpoint| endpoint.strong_count() != 0)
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

    #[cfg(test)]
    pub(crate) fn direct_io_lock_is_free_for_test(&self) -> bool {
        self.direct_io_lock.try_lock().is_some()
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

    /// Binds resident I/O to the inode being accessed.
    pub fn bind(&self, file: FileNode) -> CacheIo {
        CacheIo {
            file,
            shared: CachedFileOwner::acquire(self.shared.clone()),
            readahead: Arc::new(Mutex::new(ReadAheadState::new())),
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
                readahead: Arc::new(Mutex::new(ReadAheadState::new())),
                resident_resize: None,
            },
        }
    }

    /// Returns an existing cached file for `location` without creating or
    /// re-registering a cache owner.
    pub(crate) fn lookup_existing(location: &Location) -> Option<Self> {
        let file = location.entry().as_file().ok()?.clone();
        if let Some(pages) = location.user_data().get::<ResidentPages>() {
            let io = pages.bind(file);
            return Some(Self {
                location: location.clone(),
                io,
            });
        }
        let existing = {
            let guard = location.user_data();
            guard
                .get::<FileUserData>()
                .as_deref()
                .map(FileUserData::get)
        };
        if let Some(shared) = existing {
            return Some(Self::disk(location.clone(), file, shared));
        }
        if location
            .filesystem()
            .capabilities()
            .contains(FilesystemCapabilities::SHARED_INODE_CACHE)
        {
            let key = (
                location.mountpoint().filesystem_id(),
                InodeId::new(location.inode()),
            );
            let shared = CACHED_FILE_BY_INODE
                .lock()
                .get(&key)
                .and_then(Weak::upgrade)
                .map(CachedFileOwner::acquire);
            if let Some(shared) = shared {
                return Some(Self::disk(location.clone(), file, shared));
            }
        }
        None
    }

    /// Returns the cache owner that serializes Direct I/O on `location`.
    ///
    /// Cacheable regular files get their owner created on demand: a plain
    /// lookup could miss, and a concurrent buffered open could then publish an
    /// owner (and dirty pages) while the Direct operation is still running
    /// without ever sharing a gate with it.
    pub(crate) fn for_direct_io(location: &Location) -> VfsResult<Option<Self>> {
        if location.node_type() == axfs_ng_vfs::NodeType::RegularFile
            && !location
                .flags()
                .contains(axfs_ng_vfs::NodeFlags::NON_CACHEABLE)
        {
            return Self::get_or_create(location.clone()).map(Some);
        }
        Ok(Self::lookup_existing(location))
    }

    /// Returns whether this cached file wraps non-reclaimable resident pages.
    pub(crate) fn is_resident(&self) -> bool {
        self.io.resident_resize.is_some()
    }

    /// Returns the mounted location of this inode.
    pub fn location(&self) -> &Location {
        &self.location
    }
}

fn byte_range_to_pages(offset: u64, end: u64) -> (u32, u32) {
    if end <= offset {
        return (0, 0);
    }
    let start_pn = u32::try_from(offset / PAGE_SIZE as u64).unwrap_or(u32::MAX);
    let end_pn = u32::try_from(end.div_ceil(PAGE_SIZE as u64)).unwrap_or(u32::MAX);
    (start_pn, end_pn)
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
        let Some(pin) = self.pin_cached_page_if_present(pn)? else {
            return Ok(true);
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
        if start_pn == end_pn || self.in_memory() {
            return Ok(InvalidateCleanOutcome {
                invalidated: 0,
                busy: false,
            });
        }
        let mapping_update = self.begin_mapping_update()?;
        self.invalidate_clean_pages_locked(&mapping_update, start_pn, end_pn)
    }

    /// Same as `invalidate_clean_pages_inner` for a caller that already holds
    /// the mapping-update barrier (for example a whole Direct write).
    fn invalidate_clean_pages_locked(
        &self,
        _mapping_update: &MappingUpdateGuard<'_>,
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
        let mut page = PageCache::new()?;
        if self.in_memory() || !read_backing {
            page.data().fill(0);
        } else {
            // `PageCache::new()` does not zero the freshly allocated frame, and
            // `RegularFileOps::read_at` short-reads at EOF (rsext4/fat return only the
            // bytes actually read, leaving the rest of the buffer untouched). Zero the
            // tail beyond the read length so a partial last page never exposes stale
            // physical memory past EOF — POSIX/Linux require those bytes to read as 0
            // (e.g. an mmap of a 100-byte file must see `[100, PAGE_SIZE)` as zero).
            let read = file.read_at(&mut page.data(), pn as u64 * PAGE_SIZE as u64)?;
            page.data()[read..].fill(0);
        }
        Ok(page)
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
        let mut update = Some(update);
        {
            let mut cache = self.shared.page_cache.lock();
            if cache.contains(&pn) {
                let mut page = cache.get_mut(&pn).ok_or(VfsError::BadState)?;
                return Ok(update.take().ok_or(VfsError::BadState)?(&mut page, false));
            }
        }

        let mut prepared = self.prepare_cache_page(file, pn, read_backing)?;
        let (result, retired) = {
            let mut cache = self.shared.page_cache.lock();
            if let Some(mut page) = cache.get_mut(&pn) {
                let result = update.take().ok_or(VfsError::BadState)?(&mut page, false);
                (result, Some(prepared))
            } else {
                let retired = self.shared.detach_clean_capacity_victim(&mut cache);
                let result = update.take().ok_or(VfsError::BadState)?(&mut prepared, true);
                let replaced = cache.put(pn, prepared);
                debug_assert!(replaced.is_none(), "cache insertion holds index exclusion");
                (result, retired)
            }
        };
        drop(retired);
        Ok(result)
    }

    fn ensure_page_locked(&self, file: &FileNode, pn: u32, read_backing: bool) -> VfsResult<()> {
        self.with_page_or_insert(file, pn, read_backing, |_, _| {})
    }

    fn insert_prepared_page_locked(
        &self,
        _file: &FileNode,
        pn: u32,
        prepared: PageCache,
    ) -> VfsResult<()> {
        let retired = {
            let mut cache = self.shared.page_cache.lock();
            if cache.contains(&pn) {
                Some(prepared)
            } else {
                let retired = self.shared.detach_clean_capacity_victim(&mut cache);
                let replaced = cache.put(pn, prepared);
                debug_assert!(replaced.is_none(), "cache insertion holds index exclusion");
                retired
            }
        };
        drop(retired);
        Ok(())
    }

    /// Marks one cached mmap page dirty through the shared cached-I/O protocol.
    pub fn mark_mmap_dirty_page(&self, pn: u32) -> VfsResult<()> {
        let _write = axfs_ng_vfs::CachedWriteGuard::acquire(self.file.filesystem())?;
        if self.in_memory() {
            return Ok(());
        }
        if self
            .shared
            .mapping_update_in_progress
            .load(Ordering::Acquire)
        {
            return Err(VfsError::ResourceBusy);
        }
        let _io = self.shared.io_lock.lock();
        self.shared.ensure_writeback_owner_active()?;
        if self
            .shared
            .mapping_update_in_progress
            .load(Ordering::Acquire)
        {
            return Err(VfsError::ResourceBusy);
        }
        let mut guard = self.shared.page_cache.lock();
        guard.get_mut(&pn).ok_or(VfsError::BadState)?.mark_dirty();
        Ok(())
    }

    /// Loads and transiently pins one cache page for PTE publication.
    ///
    /// Backing I/O happens without the page-cache index lock.  The returned pin
    /// carries only frame identity, so callers cannot invoke unknown code while
    /// borrowing mutable cache state.
    pub fn pin_page_or_insert(&self, pn: u32) -> VfsResult<CachedPagePin> {
        if self
            .shared
            .mapping_update_in_progress
            .load(Ordering::Acquire)
        {
            return Err(VfsError::ResourceBusy);
        }
        self.populate_page_window(&self.file, pn, 1)?;
        if self
            .shared
            .mapping_update_in_progress
            .load(Ordering::Acquire)
        {
            return Err(VfsError::ResourceBusy);
        }
        self.pin_cached_page(pn)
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
        let paddr = page.paddr()?;
        page.pins = page.pins.checked_add(1).ok_or(VfsError::ValueOverflow)?;
        Ok(CachedPagePin::new(
            Arc::clone(&self.shared),
            pn,
            paddr,
            page.backing(),
        ))
    }

    fn pin_cached_page_if_present(&self, pn: u32) -> VfsResult<Option<CachedPagePin>> {
        let mut cache = self.shared.page_cache.lock();
        let Some(mut page) = cache.get_mut(&pn) else {
            return Ok(None);
        };
        let paddr = page.paddr()?;
        page.pins = page.pins.checked_add(1).ok_or(VfsError::ValueOverflow)?;
        Ok(Some(CachedPagePin::new(
            Arc::clone(&self.shared),
            pn,
            paddr,
            page.backing(),
        )))
    }

    fn write_at_locked(
        &self,
        mut buf: impl Read + IoBuf,
        offset: u64,
        update: &mut update::CacheUpdateGuard<'_>,
    ) -> VfsResult<usize> {
        self.shared.ensure_writeback_owner_active()?;
        // An empty request cannot extend the file.
        if buf.is_empty() {
            return Ok(0);
        }
        let file = &self.file;
        let end = offset.saturating_add(buf.remaining() as u64);
        let old_len = self.shared.len();
        if end > old_len {
            update.without_io(|| -> VfsResult<()> {
                let _writeback = self.shared.writeback_lock.lock();
                let _update = self.shared.lock_for_update();
                let next_epoch = self.shared.prepare_mapping_epoch()?;
                if !old_len.is_multiple_of(PAGE_SIZE as u64) {
                    let page_number = (old_len / PAGE_SIZE as u64) as u32;
                    let page_start = u64::from(page_number) * PAGE_SIZE as u64;
                    self.zero_partial_page_locked(
                        file,
                        page_number,
                        (old_len - page_start) as usize,
                        (end - page_start).min(PAGE_SIZE as u64) as usize,
                    )?;
                }
                self.resize_backing(end)?;
                self.shared.update_len_max(end);
                self.shared.publish_mapping_epoch(next_epoch);
                Ok(())
            })?;
        }

        let mut scratch = PageCache::new()?;
        let mut written = 0;
        let mut current = offset;
        while current < end && buf.remaining() > 0 {
            let pn = (current / PAGE_SIZE as u64) as u32;
            let page_start = pn as u64 * PAGE_SIZE as u64;
            let page_offset = (current - page_start) as usize;
            let chunk_len =
                ((PAGE_SIZE - page_offset).min(buf.remaining())).min((end - current) as usize);
            let n = buf
                .read(&mut scratch.data()[..chunk_len])
                .map_err(crate::io_error_to_vfs_error)?;
            if n == 0 {
                break;
            }
            self.shared.update_len_max(current + n as u64);

            let read_backing = page_start < old_len && !(page_offset == 0 && n == PAGE_SIZE);
            self.with_page_or_insert(file, pn, read_backing, |page, _| {
                page.data()[page_offset..page_offset + n].copy_from_slice(&scratch.data()[..n]);
                if !self.in_memory() {
                    page.mark_dirty();
                }
            })?;
            if !self.in_memory() {
                update.without_io(|| self.shared.balance_dirty_pages(end > old_len))?;
            }

            written += n;
            current += n as u64;
        }

        Ok(written)
    }

    /// Writes `buf` to the file at `offset`.
    pub fn write_at(&self, buf: impl Read + IoBuf, offset: u64) -> VfsResult<usize> {
        self.write_at_with_completion(buf, offset, |_| Ok(()))
    }

    /// Runs completion after releasing cache locks while retaining write admission.
    pub(crate) fn write_at_with_completion(
        &self,
        buf: impl Read + IoBuf,
        offset: u64,
        complete: impl FnOnce(usize) -> VfsResult<()>,
    ) -> VfsResult<usize> {
        let _write = axfs_ng_vfs::CachedWriteGuard::acquire(self.file.filesystem())?;
        let written = {
            let _direct = self.shared.direct_io_lock.lock();
            let _layout = self.shared.mapping_layout_lock.lock();
            let mut update = self.shared.lock_for_update();
            self.write_at_locked(buf, offset, &mut update)
        }?;
        complete(written)?;
        Ok(written)
    }

    /// Appends `buf` to the end of the file. Returns `(bytes_written, new_end)`.
    pub fn append(&self, buf: impl Read + IoBuf) -> VfsResult<(usize, u64)> {
        self.append_with_completion(buf, |_| Ok(()))
    }

    /// Runs completion after releasing cache locks while retaining write admission.
    pub(crate) fn append_with_completion(
        &self,
        buf: impl Read + IoBuf,
        complete: impl FnOnce(usize) -> VfsResult<()>,
    ) -> VfsResult<(usize, u64)> {
        let _write = axfs_ng_vfs::CachedWriteGuard::acquire(self.file.filesystem())?;
        let (written, end) = {
            let _direct = self.shared.direct_io_lock.lock();
            let _layout = self.shared.mapping_layout_lock.lock();
            let mut update = self.shared.lock_for_update();
            let len = self.shared.len();
            self.write_at_locked(buf, len, &mut update)
                .map(|written| (written, len + written as u64))
        }?;
        complete(written)?;
        Ok((written, end))
    }

    pub fn writeback(&self) -> VfsResult<alloc::vec::Vec<u32>> {
        if self.in_memory() {
            return Ok(alloc::vec::Vec::new());
        }
        self.shared.writeback()
    }

    pub fn writeback_pages(&self, pns: &[u32]) -> VfsResult<()> {
        if self.in_memory() {
            return Ok(());
        }
        self.shared.writeback_pages(pns)
    }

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

    /// Serializes one Direct read against buffered writes and layout changes.
    pub(crate) fn lock_direct_io(&self) -> MutexGuard<'_, ()> {
        self.shared.direct_io_lock.lock()
    }

    /// Opens the exclusive window of one Direct write.
    ///
    /// Besides the per-inode Direct/buffered gate this raises the mapping
    /// barrier, so `MAP_SHARED` faults cannot publish (or dirty) a page from
    /// stale backing between the pre-write invalidation and the end of the
    /// post-write reconciliation. Faults observe the barrier and retry.
    pub(crate) fn begin_direct_write(&self) -> VfsResult<DirectWriteGuard<'_>> {
        let direct = self.shared.direct_io_lock.lock();
        let mapping = self.begin_mapping_update()?;
        Ok(DirectWriteGuard {
            mapping,
            _direct: direct,
        })
    }

    pub(crate) fn flush_dirty_byte_range(&self, offset: u64, len: usize) -> VfsResult<()> {
        if self.in_memory() || len == 0 || self.shared.dirty_page_count() == 0 {
            return Ok(());
        }
        let end = offset.saturating_add(len as u64).min(self.shared.len());
        let (start_pn, end_pn) = byte_range_to_pages(offset, end);
        if start_pn >= end_pn {
            return Ok(());
        }
        let dirty = self.dirty_pages_in_range(start_pn, end_pn)?;
        if !dirty.is_empty() {
            self.shared.writeback_pages_without_sync(&dirty)?;
        }
        Ok(())
    }

    fn update_len_after_direct_write(&self, candidate_len: u64) {
        let _io = self.shared.io_lock.lock();
        self.shared.pending_fills.invalidate();
        if candidate_len > self.shared.len() {
            match self.shared.prepare_mapping_epoch() {
                Ok(next_epoch) => {
                    self.shared.update_len_max(candidate_len);
                    self.shared.publish_mapping_epoch(next_epoch);
                }
                Err(error) => {
                    warn!("direct write mapping epoch update failed: {error:?}");
                    self.shared.update_len_max(candidate_len);
                }
            }
        }
    }

    /// Strictly invalidates clean pages before a Direct write; a pinned,
    /// mapped or otherwise busy page is reported as `ResourceBusy` so the
    /// caller can fall back to a cached write instead of bypassing it.
    fn invalidate_clean_pages_strict(
        &self,
        mapping: &MappingUpdateGuard<'_>,
        start_pn: u32,
        end_pn: u32,
    ) -> VfsResult<()> {
        if self.in_memory() || start_pn >= end_pn {
            return Ok(());
        }
        let outcome = self.invalidate_clean_pages_locked(mapping, start_pn, end_pn)?;
        if outcome.busy {
            Err(VfsError::ResourceBusy)
        } else {
            Ok(())
        }
    }

    /// Invalidates cached clean pages after a committed direct write; if any
    /// page remains cached because it is pinned, mapped, or failed eviction,
    /// refreshes clean survivors in place from backing storage so subsequent
    /// buffered or mapped reads never observe stale pre-write bytes.
    fn reconcile_cache_after_direct_write(
        &self,
        mapping: &MappingUpdateGuard<'_>,
        start_pn: u32,
        end_pn: u32,
    ) {
        if self.in_memory() || start_pn >= end_pn || self.shared.page_cache.lock().is_empty() {
            return;
        }
        match self.invalidate_clean_pages_locked(mapping, start_pn, end_pn) {
            Ok(outcome) if !outcome.busy => return,
            Ok(_) => {
                warn!(
                    "post-direct-write invalidation left busy pages in [{start_pn}, {end_pn}); \
                     refreshing in place"
                );
            }
            Err(error) => {
                warn!(
                    "post-direct-write invalidation failed ({error:?}) in [{start_pn}, {end_pn}); \
                     refreshing surviving pages in place"
                );
            }
        }

        let Ok(survivors) = self.cached_pages_in(u64::from(start_pn), u64::from(end_pn)) else {
            return;
        };
        if survivors.is_empty() {
            return;
        }
        let Ok(mut scratch) = PageCache::new() else {
            return;
        };
        for pn in survivors {
            let Ok(read) = self
                .file
                .read_at(&mut scratch.data(), u64::from(pn) * PAGE_SIZE as u64)
            else {
                continue;
            };
            scratch.data()[read..].fill(0);
            let _io = self.shared.io_lock.lock();
            let mut cache = self.shared.page_cache.lock();
            if let Some(mut page) = cache.peek_mut(&pn)
                && !page.dirty
            {
                page.data().copy_from_slice(&scratch.data());
            }
        }
    }

    pub(crate) fn prepare_direct_write(
        &self,
        guard: &DirectWriteGuard<'_>,
        offset: u64,
        len: usize,
    ) -> VfsResult<()> {
        if self.in_memory() || len == 0 {
            return Ok(());
        }
        self.flush_dirty_byte_range(offset, len)?;
        let (start_pn, end_pn) = byte_range_to_pages(offset, offset.saturating_add(len as u64));
        self.invalidate_clean_pages_strict(&guard.mapping, start_pn, end_pn)
    }

    pub(crate) fn finish_direct_write(
        &self,
        guard: &DirectWriteGuard<'_>,
        offset: u64,
        written: usize,
    ) {
        if self.in_memory() || written == 0 {
            return;
        }
        let new_end = offset.saturating_add(written as u64);
        self.update_len_after_direct_write(new_end);
        let (start_pn, end_pn) = byte_range_to_pages(offset, new_end);
        self.reconcile_cache_after_direct_write(&guard.mapping, start_pn, end_pn);
    }

    pub(crate) fn prepare_direct_append(
        &self,
        guard: &DirectWriteGuard<'_>,
        current_end: u64,
    ) -> VfsResult<()> {
        if self.in_memory() {
            return Ok(());
        }
        let tail_pn = u32::try_from(current_end / PAGE_SIZE as u64).unwrap_or(u32::MAX);
        if tail_pn < u32::MAX && self.shared.dirty_page_count() > 0 {
            let dirty = self.dirty_pages_in_range(tail_pn, u32::MAX)?;
            if !dirty.is_empty() {
                self.shared.writeback_pages_without_sync(&dirty)?;
            }
        }
        self.invalidate_clean_pages_strict(&guard.mapping, tail_pn, u32::MAX)
    }

    pub(crate) fn sync_after_direct_write_error(
        &self,
        guard: &DirectWriteGuard<'_>,
        location: &Location,
        offset: u64,
    ) {
        if self.in_memory() {
            return;
        }
        let backing_len = location
            .entry()
            .as_file()
            .and_then(|file| file.len())
            .unwrap_or(0);
        let end = backing_len.max(self.shared.len());
        self.update_len_after_direct_write(backing_len);
        let (start_pn, end_pn) = byte_range_to_pages(offset, end);
        self.reconcile_cache_after_direct_write(&guard.mapping, start_pn, end_pn);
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
