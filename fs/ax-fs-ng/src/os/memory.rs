//! Page allocation and address-translation capabilities for the file cache.

#[cfg(any(test, feature = "host-test"))]
use ax_atomic::AtomicU64;
use ax_atomic::{AtomicBool, Ordering};
use ax_lazyinit::OnceLock;
use axfs_ng_vfs::{VfsError, VfsResult};

/// Size in bytes of each cached filesystem page.
pub const PAGE_SIZE: usize = 4096;

/// OS memory backend used to allocate and reclaim page-cache frames.
pub trait FsPageProvider: Send + Sync {
    /// Allocates one uniquely owned, page-aligned frame.
    ///
    /// Returns [`VfsError::NoMemory`] when no page is available.
    fn alloc_page(&self) -> VfsResult<FsPage>;
    /// Releases a frame previously returned by [`alloc_page`](Self::alloc_page).
    fn dealloc_page(&self, page: FsPage);
    /// Translates a page's kernel virtual address to a physical address.
    ///
    /// Returns `None` when the provider cannot translate the address.
    fn virt_to_phys(&self, vaddr: usize) -> Option<usize>;
}

/// Ownership token for one page-sized kernel frame used by the file cache.
///
/// The token is not reference counted and must be returned to
/// [`dealloc_page`] when it is no longer needed.
#[derive(Debug)]
pub struct FsPage {
    addr: usize,
    #[cfg_attr(not(any(test, feature = "host-test")), allow(dead_code))]
    generation: u64,
}

impl FsPage {
    /// # Safety
    ///
    /// `addr` must point to one writable, page-sized, page-aligned kernel
    /// mapping owned by the returned `FsPage`.
    pub const unsafe fn from_raw(addr: usize) -> Self {
        Self {
            addr,
            generation: 0,
        }
    }

    /// Returns the page-aligned kernel virtual address of this frame.
    pub const fn addr(&self) -> usize {
        self.addr
    }

    /// Returns a mutable pointer to the first byte of this frame.
    ///
    /// The pointer remains valid for `PAGE_SIZE` bytes while this uniquely
    /// owned token is alive.
    pub fn as_mut_ptr(&mut self) -> *mut u8 {
        self.addr as *mut u8
    }

    /// Borrows the uniquely owned page as writable bytes.
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: `from_raw` requires a writable page-sized allocation owned
        // by this non-Clone token. Requiring `&mut self` prevents safe callers
        // from creating overlapping mutable slices from shared references.
        unsafe { core::slice::from_raw_parts_mut(self.as_mut_ptr(), PAGE_SIZE) }
    }
}

static PAGE_PROVIDER: OnceLock<&'static dyn FsPageProvider> = OnceLock::new();
static PAGE_PROVIDER_READY: AtomicBool = AtomicBool::new(false);

/// Installs the OS page provider.
///
/// Only the first installed provider is retained; later calls are ignored.
pub fn install_page_provider(provider: &'static dyn FsPageProvider) {
    PAGE_PROVIDER.call_once(|| provider);
    PAGE_PROVIDER_READY.store(true, Ordering::Release);
}

/// Allocates one page from the installed provider.
///
/// # Errors
///
/// Returns [`VfsError::BadState`] before a provider is installed, or propagates
/// the provider's allocation error.
pub fn alloc_page() -> VfsResult<FsPage> {
    PAGE_PROVIDER.get().ok_or(VfsError::BadState)?.alloc_page()
}

/// Releases `page` through the installed provider.
///
/// If no provider is installed, the token is dropped without returning memory.
pub fn dealloc_page(page: FsPage) {
    if let Some(provider) = PAGE_PROVIDER.get() {
        provider.dealloc_page(page);
    }
}

/// Translates `vaddr` through the installed provider.
///
/// Returns `None` when no provider is installed or the address is not mapped.
pub fn virt_to_phys(vaddr: usize) -> Option<usize> {
    PAGE_PROVIDER
        .get()
        .and_then(|provider| provider.virt_to_phys(vaddr))
}

/// Returns whether a page provider has been installed.
pub fn has_page_provider() -> bool {
    PAGE_PROVIDER_READY.load(Ordering::Acquire)
}

#[cfg(any(test, feature = "host-test"))]
/// Instrumented page provider and scoped test helpers for page-cache tests.
pub mod test_support {
    use std::{
        alloc::{Layout, alloc_zeroed, dealloc},
        ptr::NonNull,
        sync::Mutex,
    };

    #[cfg(not(target_has_atomic = "64"))]
    use ax_atomic::AtomicExt;
    use ax_atomic::AtomicUsize;

    use super::*;

    /// Test provider that tracks allocations and can inject allocation failures.
    pub struct TestPageProvider {
        translate: AtomicBool,
        generation: AtomicU64,
        alloc_count: AtomicUsize,
        dealloc_count: AtomicUsize,
        remaining_allocations: AtomicUsize,
    }

    impl TestPageProvider {
        const fn new() -> Self {
            Self {
                translate: AtomicBool::new(true),
                generation: AtomicU64::new(0),
                alloc_count: AtomicUsize::new(0),
                dealloc_count: AtomicUsize::new(0),
                remaining_allocations: AtomicUsize::new(usize::MAX),
            }
        }

        /// Returns the number of allocations in the current test epoch.
        pub fn alloc_count(&self) -> usize {
            self.alloc_count.load(Ordering::Acquire)
        }

        /// Returns the number of deallocations matched to the current test epoch.
        pub fn dealloc_count(&self) -> usize {
            self.dealloc_count.load(Ordering::Acquire)
        }

        /// Allows `successful_allocations` more allocations before failing.
        pub fn fail_after(&self, successful_allocations: usize) {
            self.remaining_allocations
                .store(successful_allocations, Ordering::Release);
        }

        fn reset(&self, translate: bool) {
            self.generation.fetch_add(1, Ordering::AcqRel);
            self.translate.store(translate, Ordering::Release);
            self.alloc_count.store(0, Ordering::Release);
            self.dealloc_count.store(0, Ordering::Release);
            self.remaining_allocations
                .store(usize::MAX, Ordering::Release);
        }
    }

    impl FsPageProvider for TestPageProvider {
        fn alloc_page(&self) -> VfsResult<FsPage> {
            self.remaining_allocations
                .try_update(Ordering::AcqRel, Ordering::Acquire, |remaining| {
                    remaining.checked_sub(1)
                })
                .map_err(|_| VfsError::NoMemory)?;
            let layout = Layout::from_size_align(PAGE_SIZE, PAGE_SIZE).unwrap();
            // SAFETY: `layout` has non-zero size and page alignment. The
            // returned allocation is owned by `FsPage` and released with the
            // identical layout in `dealloc_page`.
            let page = NonNull::new(unsafe { alloc_zeroed(layout) }).ok_or(VfsError::NoMemory)?;
            self.alloc_count.fetch_add(1, Ordering::AcqRel);
            Ok(FsPage {
                addr: page.as_ptr() as usize,
                generation: self.generation.load(Ordering::Acquire),
            })
        }

        fn dealloc_page(&self, mut page: FsPage) {
            let layout = Layout::from_size_align(PAGE_SIZE, PAGE_SIZE).unwrap();
            let generation = page.generation;
            // SAFETY: `page` was allocated by `alloc_page` with this exact
            // layout and is transferred here exactly once by `dealloc_page`.
            unsafe { dealloc(page.as_mut_ptr(), layout) };
            if generation == self.generation.load(Ordering::Acquire) {
                self.dealloc_count.fetch_add(1, Ordering::AcqRel);
            }
        }

        fn virt_to_phys(&self, vaddr: usize) -> Option<usize> {
            self.translate
                .load(Ordering::Acquire)
                .then_some(vaddr + 0x1000_0000)
        }
    }

    static TEST_PAGE_PROVIDER: TestPageProvider = TestPageProvider::new();
    static TEST_PAGE_PROVIDER_LOCK: Mutex<()> = Mutex::new(());

    /// Isolates real page allocations from other tests' failure injection
    /// and allocation counters. Keep the guard until the fixture is dropped.
    #[must_use]
    pub fn lock_test_page_provider() -> impl Drop {
        acquire_provider(true)
    }

    fn acquire_provider(translate: bool) -> impl Drop {
        let guard = TEST_PAGE_PROVIDER_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        install_page_provider(&TEST_PAGE_PROVIDER);
        TEST_PAGE_PROVIDER.reset(translate);
        guard
    }

    /// Runs `f` with the shared test page provider serialized process-wide.
    ///
    /// The provider is installed on first use, counters and allocation failure
    /// state are reset before `f` runs, and address translation is enabled
    /// according to `translate`. Translation is restored to enabled afterward.
    pub fn with_test_page_provider<R>(
        translate: bool,
        f: impl FnOnce(&TestPageProvider) -> R,
    ) -> R {
        let _guard = acquire_provider(translate);
        let result = f(&TEST_PAGE_PROVIDER);
        TEST_PAGE_PROVIDER.translate.store(true, Ordering::Release);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::{test_support::with_test_page_provider, *};

    #[test]
    fn page_provider_allocates_and_deallocates_pages() {
        let previous_scope_page = with_test_page_provider(true, |_| {
            alloc_page().expect("allocate previous-scope page")
        });

        with_test_page_provider(true, |provider| {
            let page = alloc_page().unwrap();
            assert_ne!(page.addr(), 0);
            assert_eq!(page.addr() % PAGE_SIZE, 0);
            assert_eq!(virt_to_phys(page.addr()), Some(page.addr() + 0x1000_0000));
            dealloc_page(previous_scope_page);
            dealloc_page(page);
            assert_eq!(provider.alloc_count(), 1);
            assert_eq!(provider.dealloc_count(), 1);
        });
    }

    #[test]
    fn page_provider_reports_missing_physical_address() {
        with_test_page_provider(false, |_| {
            assert_eq!(virt_to_phys(0x1000), None);
        });
    }

    #[test]
    fn page_provider_counters_ignore_pages_from_previous_epoch() {
        let stale_page = with_test_page_provider(true, |_| alloc_page().unwrap());

        with_test_page_provider(true, |provider| {
            dealloc_page(stale_page);
            assert_eq!(provider.dealloc_count(), 0);
        });
    }
}
