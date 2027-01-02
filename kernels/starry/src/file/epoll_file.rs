//! File and poll boundary adapters for epoll instances.

use alloc::borrow::Cow;

use axpoll::{IoEvents, Query, Readiness};

use super::{FileLike, StatfsIdentity, epoll::Epoll};

impl FileLike for Epoll {
    fn epoll_links(&self) -> Option<&super::EpollLinks> {
        Some(&self.links)
    }

    fn open_flags(&self) -> u32 {
        linux_raw_sys::general::O_RDWR
    }

    fn statfs_identity(&self) -> Option<StatfsIdentity<'_>> {
        Some(StatfsIdentity::Pseudo(
            linux_raw_sys::general::ANON_INODE_FS_MAGIC,
        ))
    }

    fn validate_write_access(&self) -> crate::StarryResult {
        Err(crate::StarryError::InvalidInput)
    }

    fn path(&self) -> Cow<'_, str> {
        "anon_inode:[eventpoll]".into()
    }
}

impl Readiness for Epoll {
    fn poll_ready(&self, q: &mut Query<'_>) -> IoEvents {
        self.probe(q)
    }
}
