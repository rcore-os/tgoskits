//! Registry ownership, writeback snapshots, and best-effort clean-cache reclaim.
//!
//! Pruning and pressure reclaim bound each scan by its initial registry length.
//! Concurrent removal can move an unvisited entry behind the cursor, so one
//! pass may retain a clean, closed file. Later registration, ext4 directory
//! operations, or writeback can retry pruning; allocator retries revisit clean
//! pages. Neither scan promises to collect every eligible entry in one pass.
//! Dirty or externally owned files remain registered. Explicit writeback takes
//! an owned snapshot, and final mount retirement uses the inode index, so those
//! durability paths do not rely on a best-effort scan reaching every entry.

use alloc::{sync::Arc, vec::Vec as AllocVec};
use core::sync::atomic::{AtomicBool, Ordering};

use axfs_ng_vfs::{FilesystemId, VfsResult};
use heapless::Vec as InlineVec;

use super::{CachedFileShared, InodeCacheIndex, PageCache};
use crate::os::sync::Mutex;

const MAX_RECLAIM_BATCH: usize = 256;

struct ReclaimGuard;

impl Drop for ReclaimGuard {
    fn drop(&mut self) {
        RECLAIM_IN_PROGRESS.store(false, Ordering::Release);
    }
}

struct CachedFileRegistry {
    files: ax_sync::RawSpinRwLock<AllocVec<Arc<CachedFileShared>>>,
}

impl CachedFileRegistry {
    const fn new() -> Self {
        Self {
            files: ax_sync::RawSpinRwLock::new(AllocVec::new()),
        }
    }

    #[cfg(feature = "native-block")]
    fn release(&self, file: &Arc<CachedFileShared>) {
        let removed = {
            let mut registry = self.files.write();
            registry
                .iter()
                .position(|cached| Arc::ptr_eq(cached, file))
                .map(|index| registry.remove(index))
        };
        drop(removed);
    }

    fn prune(&self, inode_index: &Mutex<InodeCacheIndex>) {
        self.prune_with(inode_index, || {});
    }

    fn prune_with(&self, inode_index: &Mutex<InodeCacheIndex>, after_scan: impl FnOnce()) {
        self.prune_with_candidate_observer(inode_index, after_scan, |_| {});
    }

    fn prune_with_candidate_observer(
        &self,
        inode_index: &Mutex<InodeCacheIndex>,
        after_scan: impl FnOnce(),
        mut before_claim: impl FnMut(&Arc<CachedFileShared>),
    ) {
        // Keep live entries visible to sync and writeback throughout pruning.
        // Examine only the entries present at the start, even if new files
        // register concurrently.
        let mut remaining = self.files.read().len();
        let mut position = 0;
        while remaining != 0 {
            let removed = {
                let mut registry = self.files.write();
                let mut removed = None;
                while remaining != 0 {
                    let Some(cached) = registry.get(position) else {
                        break;
                    };
                    remaining -= 1;
                    let reclaimable = |cached: &Arc<CachedFileShared>| {
                        Arc::strong_count(cached) == 1
                            && !cached.mapping_update_in_progress.load(Ordering::Acquire)
                            && (cached.is_closed_zero_link()
                                || cached
                                    .page_cache
                                    .try_lock()
                                    .is_some_and(|pages| !pages.iter().any(|(_, page)| page.dirty)))
                    };
                    if reclaimable(cached) {
                        before_claim(cached);
                        // Freeze production Weak upgrades only for a possible
                        // victim. Never block on the index under the registry.
                        let Some(mut index) = inode_index.try_lock() else {
                            position += 1;
                            continue;
                        };
                        // An opener may have written and closed between the
                        // first check and index acquisition. Count alone cannot
                        // detect that completed lifetime; recheck dirty/unlinked state.
                        if reclaimable(cached) {
                            let discard_dirty = cached.is_closed_zero_link();
                            cached.retired.store(true, Ordering::Release);
                            if discard_dirty
                                && let Some(key) = cached.inode_key
                                && index
                                    .get(&key)
                                    .is_some_and(|weak| weak.as_ptr() == Arc::as_ptr(cached))
                            {
                                index.remove(&key);
                            }
                            removed = Some((registry.swap_remove(position), discard_dirty));
                            break;
                        }
                    }
                    position += 1;
                }
                removed
            };
            // The backing FileNode can reap an ext4 inode in Drop.
            let Some((removed, discard_dirty)) = removed else {
                break;
            };
            if discard_dirty {
                removed.mark_unlinked();
            }
            drop(removed);
        }
        after_scan();
    }
}

static GLOBAL_CACHED_FILES: CachedFileRegistry = CachedFileRegistry::new();
static RECLAIM_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

fn visit_registered_cached_file<R>(
    index: usize,
    visit: impl FnOnce(&Arc<CachedFileShared>) -> R,
) -> Option<R> {
    // Retain registry read ownership instead of cloning an Arc that could
    // become the last file owner during concurrent pruning. The visitor only
    // uses try-lock clean eviction and never allocates or invokes callbacks.
    let registry = GLOBAL_CACHED_FILES.files.try_read()?;
    registry.get(index).map(visit)
}

/// Reclaims clean disk-backed cache pages without holding listener callbacks
/// under the page-cache lock.
pub fn page_cache_reclaim(num_pages: usize) -> usize {
    if RECLAIM_IN_PROGRESS.swap(true, Ordering::AcqRel) {
        return 0;
    }
    let _guard = ReclaimGuard;

    let mut reclaimed = 0;
    let target = num_pages.max(16).saturating_mul(2);
    let mut visited_files = 0;
    let scan_len = {
        let Some(registry) = GLOBAL_CACHED_FILES.files.try_read() else {
            return 0;
        };
        registry.len()
    };

    // Borrow each registry owner while trying the file locks; pressure reclaim
    // cannot become a cached file's final owner or allocate a snapshot Vec.
    // Concurrent pruning may move an entry between indices; reclaim is a
    // best-effort scan, so a later allocator retry can revisit a skipped entry.
    for index in 0..scan_len {
        let Some(freed) = visit_registered_cached_file(index, |file| {
            file.try_evict_clean_pages(target - reclaimed)
        }) else {
            continue;
        };

        reclaimed += freed;
        visited_files += 1;
        if reclaimed >= target {
            break;
        }
    }
    // The remaining quota goes to the block-layer cache trees; like the
    // page cache above, only clean folios are reclaimable here.
    #[cfg(feature = "native-block")]
    if reclaimed < target {
        let freed = crate::block::cache::reclaim_clean_folios(target - reclaimed);
        if freed > 0 {
            debug!("page_cache_reclaim: evicted {freed} clean block-cache folios");
        }
        reclaimed += freed;
    }

    if reclaimed > 0 {
        debug!(
            "page_cache_reclaim: evicted {} clean pages across {} files",
            reclaimed, visited_files
        );
    }
    reclaimed
}

pub(super) fn register_cached_file(file: &Arc<CachedFileShared>) {
    prune_cached_files();
    let mut registry = GLOBAL_CACHED_FILES.files.write();
    if !registry.iter().any(|cached| Arc::ptr_eq(cached, file)) {
        registry.push(file.clone());
    }
}

pub(super) fn take_background_writeback_files() -> AllocVec<Arc<CachedFileShared>> {
    GLOBAL_CACHED_FILES
        .files
        .read()
        .iter()
        .filter(|file| file.take_background_writeback_request())
        .cloned()
        .collect()
}

pub(super) fn snapshot_cached_files() -> AllocVec<Arc<CachedFileShared>> {
    GLOBAL_CACHED_FILES.files.read().clone()
}

/// Drops reclaim ownership after inode reaping or final mount-cache writeback.
///
/// The removed `Arc` is dropped only after releasing the registry spin lock:
/// destroying a cached file can take its sleepable page-cache lock.
#[cfg(feature = "native-block")]
pub(super) fn release_cached_file(file: &Arc<CachedFileShared>) {
    GLOBAL_CACHED_FILES.release(file);
}

/// Immediately retires a closed zero-link cached file outside registry and index
/// locks so dirty pages are discarded rather than flushed to disk.
pub(super) fn reclaim_closed_zero_link(file: &Arc<CachedFileShared>) {
    let (should_unlink, removed) = {
        let mut index = super::CACHED_FILE_BY_INODE.lock();
        let mut registry = GLOBAL_CACHED_FILES.files.write();
        if file.is_closed_zero_link() {
            file.retired.store(true, Ordering::Release);
            if let Some(key) = file.inode_key
                && index
                    .get(&key)
                    .is_some_and(|weak| weak.as_ptr() == Arc::as_ptr(file))
            {
                index.remove(&key);
            }
            let removed = registry
                .iter()
                .position(|cached| Arc::ptr_eq(cached, file))
                .map(|idx| registry.swap_remove(idx));
            (true, removed)
        } else {
            (false, None)
        }
    };
    if should_unlink {
        // Always mark unlinked outside locks even if concurrent retirement
        // already removed `file` from GLOBAL_CACHED_FILES.
        file.mark_unlinked();
    }
    drop(removed);
}

pub fn sync_all_cached_files(_data_only: bool) -> VfsResult<()> {
    writeback_cached_files(None, CachedFileShared::writeback_dirty_for_global_sync)
}

pub(super) fn writeback_cached_files(
    filesystem: Option<FilesystemId>,
    writeback: fn(&CachedFileShared) -> VfsResult<()>,
) -> VfsResult<()> {
    let files = GLOBAL_CACHED_FILES.files.read().clone();
    let mut first_error = None;
    for file in files {
        if filesystem.is_some_and(|id| file.filesystem_id != Some(id)) {
            continue;
        }
        if let Err(error) = writeback(&file)
            && first_error.is_none()
        {
            first_error = Some(error);
        }
    }
    prune_cached_files();
    first_error.map_or(Ok(()), Err)
}

/// Writes back cached files belonging to one filesystem before its unmount.
pub fn sync_filesystem_cached_files(filesystem: FilesystemId) -> VfsResult<()> {
    writeback_cached_files(
        Some(filesystem),
        CachedFileShared::writeback_dirty_for_global_sync,
    )
}

pub(crate) fn prune_cached_files() {
    GLOBAL_CACHED_FILES.prune(&super::CACHED_FILE_BY_INODE);
}

impl CachedFileShared {
    /// Scans the LRU and evicts up to `max` clean pages.
    ///
    /// This allocator-pressure path is allocation-free and only detaches pages
    /// from files without a live mapping endpoint.
    fn try_evict_clean_pages(&self, max: usize) -> usize {
        self.try_evict_clean_pages_with(max, || {})
    }

    fn try_evict_clean_pages_with(&self, max: usize, before_detach: impl FnOnce()) -> usize {
        if self.mapping_update_in_progress.load(Ordering::Acquire) {
            return 0;
        }
        // Hold endpoint exclusion until every victim has left the cache.
        // A Weak with zero strong refs cannot be resurrected; inspecting it
        // avoids acquiring an Arc whose last Drop might run arbitrary code in
        // allocator-pressure context. Leave tombstone cleanup to normal I/O.
        let Some(installed) = self.mapping_endpoint.try_lock() else {
            return 0;
        };
        if installed
            .as_ref()
            .is_some_and(|endpoint| endpoint.strong_count() != 0)
        {
            return 0;
        }
        before_detach();

        let limit = max.min(MAX_RECLAIM_BATCH);
        let mut pending: InlineVec<PageCache, MAX_RECLAIM_BATCH> = InlineVec::new();
        let Some(mut cache) = self.page_cache.try_lock() else {
            return 0;
        };
        // A resize may have installed the barrier and dropped its transient
        // boundary pin between the optimistic check and index acquisition.
        if self.mapping_update_in_progress.load(Ordering::Acquire) {
            return 0;
        }
        let mut to_pop = [0u32; MAX_RECLAIM_BATCH];
        let mut count = 0;
        for (&pn, page) in cache.iter().rev() {
            if !page.dirty && page.pins == 0 && count < limit {
                to_pop[count] = pn;
                count += 1;
            }
        }
        for &pn in &to_pop[..count] {
            if let Some(page) = cache.pop(&pn) {
                // There is one push per selected key and count <= capacity.
                if pending.push(page).is_err() {
                    unreachable!("reclaim batch exceeds its selected victim count");
                }
            }
        }

        let evicted = pending.len();
        drop(cache);
        drop(installed);
        drop(pending);
        evicted
    }
}

#[cfg(test)]
struct ReclaimTestEndpoint {
    invoked: Arc<AtomicBool>,
}

#[cfg(test)]
impl super::CacheMappingEndpoint for ReclaimTestEndpoint {
    fn publish(&self, _event: super::CacheMappingEvent) -> super::CacheMappingResult {
        self.invoked.store(true, Ordering::Release);
        super::CacheMappingResult::Retired
    }
}

#[cfg(test)]
fn pressure_reclaim_is_allocation_free_and_skips_live_mappings_for_test() -> bool {
    const RECLAIM_PAGES: usize = 32;

    let file = Arc::new(CachedFileShared::new_unbounded(
        (RECLAIM_PAGES * crate::os::memory::PAGE_SIZE) as u64,
    ));
    for page_number in 0..RECLAIM_PAGES as u32 {
        file.page_cache
            .lock()
            .put(page_number, PageCache::detached_for_test());
    }

    let invoked = Arc::new(AtomicBool::new(false));
    let endpoint: Arc<dyn super::CacheMappingEndpoint> = Arc::new(ReclaimTestEndpoint {
        invoked: Arc::clone(&invoked),
    });
    *file.mapping_endpoint.lock() = Some(Arc::downgrade(&endpoint));

    let protected = file.try_evict_clean_pages(RECLAIM_PAGES);
    let protected_pages = file.page_cache.lock().len();
    drop(endpoint);
    let reclaimed = file.try_evict_clean_pages(RECLAIM_PAGES);
    protected == 0
        && protected_pages == RECLAIM_PAGES
        && reclaimed == RECLAIM_PAGES
        && !invoked.load(Ordering::Acquire)
}

#[cfg(test)]
mod tests {
    use std::{
        alloc::{GlobalAlloc, Layout, System},
        cell::Cell,
    };

    use super::*;

    std::thread_local! {
        static ALLOCATIONS: Cell<Option<usize>> = const { Cell::new(None) };
    }

    struct ObservedAllocator;

    // SAFETY: all allocation semantics are delegated unchanged to System.
    // The const thread-local Cell cannot allocate or observe another thread.
    unsafe impl GlobalAlloc for ObservedAllocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let _ = ALLOCATIONS.try_with(|count| {
                if let Some(value) = count.get() {
                    count.set(Some(value + 1));
                }
            });
            // SAFETY: preserve the caller's GlobalAlloc layout contract.
            unsafe { System.alloc(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            // SAFETY: this allocation came from System with the same layout.
            unsafe { System.dealloc(ptr, layout) }
        }
    }

    #[global_allocator]
    static ALLOCATOR: ObservedAllocator = ObservedAllocator;

    #[test]
    fn pressure_reclaim_endpoint_race_never_reallocates_cache_nodes() {
        let file = CachedFileShared::new_unbounded(4096);
        file.page_cache
            .lock()
            .put(0, PageCache::detached_for_test());
        let endpoint: Arc<dyn super::super::CacheMappingEndpoint> = Arc::new(ReclaimTestEndpoint {
            invoked: Arc::new(AtomicBool::new(false)),
        });
        let mut installed_during_reclaim = false;
        ALLOCATIONS.with(|count| count.set(Some(0)));
        let reclaimed = file.try_evict_clean_pages_with(1, || {
            if let Some(mut installed) = file.mapping_endpoint.try_lock() {
                *installed = Some(Arc::downgrade(&endpoint));
                installed_during_reclaim = true;
            }
        });
        let allocations = ALLOCATIONS.with(|count| count.replace(None).unwrap());
        assert_eq!(
            allocations, 0,
            "allocator-pressure rollback must not allocate new LRU nodes"
        );
        assert!(
            !installed_during_reclaim,
            "endpoint publication must be excluded until detachment is complete"
        );
        assert_eq!(reclaimed, 1);
        assert!(file.page_cache.lock().is_empty());
    }

    #[test]
    fn allocator_pressure_reclaim_skips_mapped_pages_without_callbacks() {
        assert!(pressure_reclaim_is_allocation_free_and_skips_live_mappings_for_test());
    }

    #[test]
    fn pruning_keeps_a_cache_reopened_during_ownership_claim() {
        // Unrelated inode publication must not affect this registry's lifetime checks.
        let _unrelated_index = super::super::CACHED_FILE_BY_INODE.lock();
        let inode_index = Mutex::new_initialized(InodeCacheIndex::new());
        let registry = CachedFileRegistry::new();
        let cached = Arc::new(CachedFileShared::new_unbounded(0));
        let weak = Arc::downgrade(&cached);
        registry.files.write().push(cached);
        let mut reopened = None;
        registry.prune_with_candidate_observer(&inode_index, || {}, |_| reopened = weak.upgrade());
        let reopened = reopened.expect("the reopen wins before ownership is claimed");
        assert!(
            registry
                .files
                .read()
                .iter()
                .any(|registered| Arc::ptr_eq(registered, &reopened)),
            "a reopened cache must remain visible to writeback"
        );
        drop(reopened);
        {
            let _busy_index = inode_index.lock();
            registry.prune(&inode_index);
            assert!(
                weak.upgrade()
                    .is_some_and(|cached| !cached.retired.load(Ordering::Acquire)),
                "a busy inode index must defer ownership retirement"
            );
        }
        registry.prune(&inode_index);
        assert!(
            weak.upgrade().is_none(),
            "a closed clean cache is reclaimable"
        );
    }

    #[test]
    fn pruning_keeps_dirty_pages_after_a_racing_open_and_close() {
        let inode_index = Mutex::new_initialized(InodeCacheIndex::new());
        let registry = CachedFileRegistry::new();
        let cached = Arc::new(CachedFileShared::new_unbounded(4096));
        let weak = Arc::downgrade(&cached);
        registry.files.write().push(cached);
        registry.prune_with_candidate_observer(
            &inode_index,
            || {},
            |_| {
                let reopened = weak.upgrade().expect("cache remains registered");
                let mut page = PageCache::detached_for_test();
                page.dirty = true;
                reopened.page_cache.lock().put(0, page);
                // The transient owner is gone before pruning claims ownership.
                drop(reopened);
            },
        );
        let cached = weak.upgrade().expect("dirty cache must survive pruning");
        assert!(
            registry
                .files
                .read()
                .iter()
                .any(|file| Arc::ptr_eq(file, &cached))
        );
        assert!(cached.page_cache.lock().get(&0).unwrap().dirty);
        cached.page_cache.lock().peek_mut(&0).unwrap().dirty = false;
        drop(cached);
        registry.prune(&inode_index);
        assert!(
            weak.upgrade().is_none(),
            "clean closed cache is reclaimable"
        );
    }

    #[cfg(feature = "native-block")]
    #[test]
    fn registry_does_not_restore_retired_cache_owners_after_pruning() {
        // Retire cached owners after a scan while checking registry visibility.
        for unlinked in [true, false] {
            let inode_index = Mutex::new_initialized(InodeCacheIndex::new());
            let registry = CachedFileRegistry::new();
            let cached = Arc::new(CachedFileShared::new_unbounded(0));
            let lifetime = Arc::downgrade(&cached);
            registry.files.write().push(cached.clone());
            registry.prune_with(&inode_index, || {
                assert!(
                    registry
                        .files
                        .read()
                        .iter()
                        .any(|registered| Arc::ptr_eq(registered, &cached)),
                    "a live cache must remain visible to writeback while pruning"
                );
                if unlinked {
                    cached.mark_unlinked();
                } else {
                    cached.retired.store(true, Ordering::Release);
                }
                registry.release(&cached);
            });
            drop(cached);
            assert!(
                lifetime.upgrade().is_none(),
                "pruning restored retired cache ownership: unlinked={unlinked}"
            );
        }
    }

    #[cfg(feature = "vfs")]
    #[test]
    fn prune_discards_closed_zero_link_dirty_file_and_clears_inode_index() {
        use core::sync::atomic::AtomicUsize;

        use axfs_ng_vfs::InodeId;

        let inode_index = Mutex::new_initialized(InodeCacheIndex::new());
        let registry = CachedFileRegistry::new();
        let key = (
            FilesystemId::allocate(crate::filesystem_domain()),
            InodeId::new(42),
        );
        let mut shared = CachedFileShared::new_unbounded(4096);
        shared.inode_key = Some(key);
        let cached = Arc::new(shared);

        let dirty_drops = Arc::new(AtomicUsize::new(0));
        let mut page = PageCache::detached_for_test();
        page.dirty = true;
        page.observe_dirty_drop(Arc::clone(&dirty_drops));
        cached.page_cache.lock().put(0, page);

        let weak = Arc::downgrade(&cached);
        inode_index.lock().insert(key, weak.clone());
        cached.mark_zero_link();
        registry.files.write().push(cached);

        registry.prune(&inode_index);

        assert!(
            weak.upgrade().is_none(),
            "closed zero-link dirty cache must be reclaimed by prune"
        );
        assert!(
            !inode_index.lock().contains_key(&key),
            "prune must remove discarded closed zero-link entry from inode index"
        );
        assert_eq!(
            dirty_drops.load(Ordering::Acquire),
            0,
            "prune must mark discarded dirty pages unlinked before dropping"
        );
    }
}
