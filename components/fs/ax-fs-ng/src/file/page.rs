use alloc::sync::Arc;
#[cfg(test)]
use core::sync::atomic::{AtomicUsize, Ordering};
use core::{
    fmt,
    io::BorrowedCursor,
    ops::{Deref, DerefMut, Range},
};

use axfs_ng_vfs::{VfsError, VfsResult};

use crate::os::{
    memory::{FsPage, PAGE_SIZE},
    sync::{Mutex, MutexGuard},
};

/// One page-cache frame and its dirty/writeback bookkeeping.
///
/// The frame holds a single OS-allocated page shared with retained
/// [`CachedPageBacking`] handles, and kernel byte access is serialized through
/// [`data`](Self::data) or the backing lock.
pub struct PageCache {
    frame: Arc<CachedPageFrame>,
    #[cfg(test)]
    dirty_drop_observer: Option<Arc<AtomicUsize>>,
    /// Transient users that hold the frame identity outside the cache-index
    /// lock while publishing or validating a PTE.
    pub(super) pins: usize,
    pub(super) dirty: bool,
    pub(super) dirty_generation: u64,
    writeback: WritebackState,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WritebackState {
    Idle,
    Active,
    Redirtied,
}

/// One allocation, exclusively borrowed until moved into a shared frame.
/// Request-local I/O buffers never need a lock or a cache identity.
pub(super) struct OwnedPage {
    page: Option<FsPage>,
}

enum Exposure {
    Private,
    Mapped,
}

struct CachedPageFrame {
    storage: OwnedPage,
    // Once exposed, the frame can have writable PTEs outside Rust's
    // borrow model. Publication and kernel snapshots share this lock.
    bytes: Mutex<Exposure>,
}

/// Retains initialized physical storage independently of cache membership.
///
/// This capability does not prove current EOF, file epoch, or permission to
/// publish a PTE. Private writers must copy before granting writable access.
#[derive(Clone)]
pub struct CachedPageBacking {
    frame: Arc<CachedPageFrame>,
}

/// Serializes kernel byte access to one retained allocation.
///
/// Do not retain the guard across callbacks, mapping operations, I/O, or
/// faultable user access. Prepare new contents in private storage first.
pub struct CachedPageBytes<'a> {
    frame: &'a CachedPageFrame,
    guard: MutexGuard<'a, Exposure>,
}

impl OwnedPage {
    pub(super) fn zeroed() -> VfsResult<Self> {
        Self::from_bytes(&[0; PAGE_SIZE])
    }

    pub(super) fn from_bytes(source: &[u8; PAGE_SIZE]) -> VfsResult<Self> {
        let mut page = crate::os::alloc_page().map_err(|err| {
            warn!("Failed to allocate page cache: {:?}", err);
            VfsError::NoMemory
        })?;
        // SAFETY: the provider returned a fresh, exclusively owned writable
        // frame disjoint from the live source. Initialize the entire frame
        // before forming any byte slice, including on non-zeroing allocators.
        unsafe {
            page.as_mut_ptr()
                .copy_from_nonoverlapping(source.as_ptr(), PAGE_SIZE)
        };
        Ok(Self { page: Some(page) })
    }

    pub(super) fn bytes_mut(&mut self) -> &mut [u8] {
        self.page
            .as_mut()
            .expect("owned page is live")
            .as_mut_slice()
    }
}

impl Drop for OwnedPage {
    fn drop(&mut self) {
        if let Some(page) = self.page.take() {
            crate::os::memory::dealloc_page(page);
        }
    }
}

impl PageCache {
    pub(super) fn new() -> VfsResult<Self> {
        Ok(Self::from_page(OwnedPage::zeroed()?))
    }

    pub(super) fn from_page(storage: OwnedPage) -> Self {
        Self {
            frame: Arc::new(CachedPageFrame {
                storage,
                bytes: Mutex::new_initialized(Exposure::Private),
            }),
            #[cfg(test)]
            dirty_drop_observer: None,
            pins: 0,
            dirty: false,
            dirty_generation: 0,
            writeback: WritebackState::Idle,
        }
    }

    #[cfg(all(test, feature = "vfs"))]
    pub(super) fn detached_for_test() -> Self {
        Self::from_page(OwnedPage { page: None })
    }

    /// Returns the physical address of this page.
    pub fn paddr(&self) -> VfsResult<usize> {
        let page = self.frame.storage.page.as_ref().ok_or(VfsError::BadState)?;
        crate::os::virt_to_phys(page.addr()).ok_or(VfsError::BadState)
    }

    /// Marks this page as dirty so it will be flushed on eviction.
    pub fn mark_dirty(&mut self) {
        self.dirty = true;
        if self.writeback != WritebackState::Idle {
            self.writeback = WritebackState::Redirtied;
        }
        self.dirty_generation = self.dirty_generation.wrapping_add(1);
    }

    pub(super) fn begin_writeback(&mut self) -> VfsResult<()> {
        if self.writeback != WritebackState::Idle {
            return Err(VfsError::ResourceBusy);
        }
        self.writeback = WritebackState::Active;
        Ok(())
    }

    pub(super) fn complete_writeback(&mut self, generation: u64) {
        if self.writeback == WritebackState::Active && self.dirty_generation == generation {
            self.dirty = false;
        }
    }

    pub(super) fn finish_writeback(&mut self) {
        self.writeback = WritebackState::Idle;
    }

    /// Locks bytes against all retained physical backing readers.
    pub fn data(&mut self) -> CachedPageBytes<'_> {
        self.frame.lock_bytes()
    }

    pub(super) fn backing(&self) -> CachedPageBacking {
        CachedPageBacking {
            frame: self.frame.clone(),
        }
    }

    pub(super) fn matches_backing(&self, backing: &CachedPageBacking) -> bool {
        Arc::ptr_eq(&self.frame, &backing.frame)
    }

    /// Retires a page whose cached contents were invalidated by a file-layout
    /// change rather than persisted by writeback.
    ///
    /// The caller must first retire every mapping of this frame. Consuming the
    /// owner makes it impossible to accidentally restore invalidated dirty
    /// contents to the cache after this transition.
    pub(super) fn retire_invalidated(mut self) {
        self.dirty = false;
    }

    #[cfg(test)]
    pub(super) fn observe_dirty_drop(&mut self, observer: Arc<AtomicUsize>) {
        self.dirty_drop_observer = Some(observer);
    }
}

impl Drop for PageCache {
    fn drop(&mut self) {
        if self.dirty {
            #[cfg(test)]
            if let Some(observer) = &self.dirty_drop_observer {
                observer.fetch_add(1, Ordering::AcqRel);
            }
            warn!("dirty page dropped without flushing");
        }
    }
}

impl CachedPageBacking {
    /// Borrows a read-only view of retained storage. Cache membership and
    /// EOF must be validated after locking, before these bytes can be used.
    pub(super) fn read_bytes(&self) -> impl Deref<Target = [u8]> + '_ {
        self.frame.lock_bytes()
    }

    /// Copies one complete page to exclusively borrowed resident storage.
    pub fn copy_to(&self, mut destination: BorrowedCursor<'_, u8>) -> VfsResult<()> {
        if destination.capacity() != PAGE_SIZE {
            return Err(VfsError::InvalidInput);
        }
        self.frame
            .lock_bytes()
            .copy_mapped(0..PAGE_SIZE, |bytes| destination.append(bytes));
        Ok(())
    }

    pub(super) fn expose(&self) {
        *self.frame.bytes.lock() = Exposure::Mapped;
    }

    // Validate index membership and EOF under the byte lock. No source
    // reference may escape the page or span a concurrent mapping store.
    pub(super) fn copy_cached(
        &self,
        start: usize,
        end: impl FnOnce() -> Option<usize>,
        destination: &mut BorrowedCursor<'_, u8>,
    ) -> Option<usize> {
        let frame = self.frame.lock_bytes();
        let stop = end()?;
        if stop > start {
            frame.copy_range(start..stop, |bytes| destination.append(bytes));
        }
        Some(stop.saturating_sub(start))
    }

    pub(super) fn append_snapshot(&self, len: usize, bytes: &mut alloc::vec::Vec<u8>) {
        debug_assert!(bytes.capacity() - bytes.len() >= len);
        self.frame
            .lock_bytes()
            .copy_range(0..len, |chunk| bytes.extend_from_slice(chunk));
    }
}

impl CachedPageBytes<'_> {
    #[inline]
    pub(super) fn copy_range(&self, range: Range<usize>, mut append: impl FnMut(&[u8])) {
        match *self.guard {
            Exposure::Private => append(&self[range]),
            Exposure::Mapped => self.copy_mapped(range, append),
        }
    }

    #[cold]
    fn copy_mapped(&self, range: Range<usize>, mut append: impl FnMut(&[u8])) {
        assert!(range.start <= range.end && range.end <= PAGE_SIZE);
        let source = self.frame.address() as *const u64;
        let mut snapshot = [0u8; 64];
        let first = range.start / snapshot.len() * snapshot.len();
        for start in (first..range.end).step_by(snapshot.len()) {
            for (index, word) in snapshot
                .as_chunks_mut::<{ size_of::<u64>() }>()
                .0
                .iter_mut()
                .enumerate()
            {
                // SAFETY: the retained allocation contains one initialized,
                // page-aligned page. These aligned word reads remain within
                // it. The byte lock excludes kernel mutations; MAP_SHARED
                // writers may still change bytes, so no Rust source reference
                // is created. Volatile access follows the mapped-memory
                // contract and does not promise an atomic page snapshot.
                let value = unsafe { source.add(start / size_of::<u64>() + index).read_volatile() };
                word.copy_from_slice(&value.to_ne_bytes());
            }
            let from = range.start.saturating_sub(start);
            let end = (range.end - start).min(snapshot.len());
            append(&snapshot[from..end]);
        }
    }
}

impl fmt::Debug for CachedPageBacking {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CachedPageBacking")
            .field("address", &self.frame.address())
            .finish_non_exhaustive()
    }
}

impl CachedPageFrame {
    fn address(&self) -> usize {
        self.storage
            .page
            .as_ref()
            .expect("live cache backing owns its allocation")
            .addr()
    }

    fn lock_bytes(&self) -> CachedPageBytes<'_> {
        CachedPageBytes {
            frame: self,
            guard: self.bytes.lock(),
        }
    }
}

impl Deref for CachedPageBytes<'_> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        // SAFETY: the retained FsPage owns PAGE_SIZE initialized resident bytes.
        // This guard excludes other kernel byte borrowers. User mappings use
        // the OS raw mapped-memory contract, and private backing is read-only.
        unsafe { core::slice::from_raw_parts(self.frame.address() as *const u8, PAGE_SIZE) }
    }
}

impl DerefMut for CachedPageBytes<'_> {
    fn deref_mut(&mut self) -> &mut [u8] {
        // SAFETY: the unique byte guard excludes kernel aliases across the cache
        // entry and retained backings; the allocation remains live throughout.
        unsafe { core::slice::from_raw_parts_mut(self.frame.address() as *mut u8, PAGE_SIZE) }
    }
}

impl fmt::Debug for CachedPageBytes<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

#[cfg(test)]
mod tests {
    use core::io::BorrowedBuf;

    use super::*;
    use crate::os::memory::test_support::with_test_page_provider;

    #[test]
    fn retained_backing_survives_eviction_and_releases_exactly_once() {
        with_test_page_provider(true, |provider| {
            let mut page = PageCache::new().unwrap();
            page.data().fill(0x5a);
            let backing = page.backing();
            let second = backing.clone();
            drop(page);
            assert_eq!(provider.dealloc_count(), 0);
            let mut bytes = [0; PAGE_SIZE];
            backing
                .copy_to(BorrowedBuf::from(&mut bytes[..]).unfilled())
                .unwrap();
            assert_eq!(bytes, [0x5a; PAGE_SIZE]);
            drop(backing);
            assert_eq!(provider.dealloc_count(), 0);
            drop(second);
            assert_eq!(provider.alloc_count(), 1);
            assert_eq!(provider.dealloc_count(), 1);
        });
    }

    #[test]
    fn backing_copy_checks_bounds_and_serializes_cache_writes() {
        with_test_page_provider(true, |_| {
            let mut page = PageCache::new().unwrap();
            page.data().fill(1);
            let backing = page.backing();
            let mut short = [0x44; 8];
            assert_eq!(
                backing.copy_to(BorrowedBuf::from(&mut short[..]).unfilled()),
                Err(VfsError::InvalidInput)
            );
            assert_eq!(short, [0x44; 8]);
            page.data().fill(2);
            let mut bytes = [0; PAGE_SIZE];
            backing
                .copy_to(BorrowedBuf::from(&mut bytes[..]).unfilled())
                .unwrap();
            assert_eq!(bytes, [2; PAGE_SIZE]);
            let guard = page.data();
            assert!(backing.frame.bytes.try_lock().is_none());
            drop(guard);
            assert!(backing.frame.bytes.try_lock().is_some());
        });
    }
}
