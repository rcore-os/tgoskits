//! Open-file handles, positioned I/O, and page-cache integration.

mod access;
mod cache;
mod handle;
mod native_resident;
mod open;
mod page;

pub use access::{ExecutableFile, WriteAccess};
#[cfg(all(test, feature = "vfs"))]
pub(crate) use cache::BusyDirtyCachedFile;
#[cfg(feature = "native-block")]
pub(crate) use cache::PageCacheHost;
pub(crate) use cache::start_background_readahead;
#[cfg(feature = "vfs")]
pub(crate) use cache::start_background_writeback;
pub use cache::{
    CacheIo, CacheMappingEndpoint, CacheMappingEvent, CacheMappingResult, CachePageIdentity,
    CachePageoutDeferred, CachePageoutResult, CachedFile, CachedFileIdentity, CachedFrameIdentity,
    CachedPagePin, MAX_CACHED_FILE_LEN, MAX_CACHED_FILE_PAGES, PageIndex, ResidentPages,
};
#[cfg(feature = "vfs")]
pub use cache::{page_cache_reclaim, sync_all_cached_files, sync_filesystem_cached_files};
pub use handle::{
    File, FileBackend, FileCursor, FileDataBinding, FileDataHandle, MAX_PACKET_RECORD,
    OpenedFileIo, WriteAppendMode, WriteOptions, WriteSyncMode,
};
#[cfg(feature = "native-resident")]
pub use native_resident::resident_file;
pub use open::{FileFlags, OpenOptions, OpenResult};
pub use page::{CachedPageBacking, CachedPageBytes, PageCache};
