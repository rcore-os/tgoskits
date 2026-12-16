mod access;
mod cache;
mod handle;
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
    CachedPagePin, ResidentPages,
};
#[cfg(feature = "vfs")]
pub use cache::{page_cache_reclaim, sync_all_cached_files, sync_filesystem_cached_files};
pub use handle::{
    File, FileBackend, FileCursor, MAX_PACKET_RECORD, OpenedFileIo, touch_location_atime,
};
pub use open::{FileFlags, OpenOptions, OpenResult};
pub use page::{CachedPageBacking, CachedPageBytes, PageCache};
