//! The `/dev/mqueue` pseudo filesystem (Linux `mqueuefs`).
//!
//! Each open POSIX message queue appears as a regular file whose name is the
//! queue name without the leading `/`. Reading the file yields the Linux
//! status line
//!
//! ```text
//! QSIZE:<bytes> NOTIFY:<n> SIGNO:<n> NOTIFY_PID:<pid>
//! ```
//!
//! The directory listing is built on demand from the live queue registry, so
//! it always reflects the current set of queues.

use alloc::{borrow::Cow, boxed::Box, sync::Arc};

use axfs_ng_vfs::{DirEntry, Filesystem, NamespaceAccess, NodePermission, VfsError, VfsResult};

use crate::{
    ipc::mqueue::{MQUEUE_MAGIC, MessageQueue, lookup_by_short_name, registry_names},
    pseudofs::{NodeOpsMux, SimpleDir, SimpleDirOps, SimpleFile, SimpleFs},
};

/// Root directory of `/dev/mqueue`: one file per registered queue.
struct MqueueDir {
    fs: Arc<SimpleFs>,
}

impl SimpleDirOps for MqueueDir {
    fn child_names<'a>(&'a self) -> Box<dyn Iterator<Item = Cow<'a, str>> + 'a> {
        Box::new(registry_names().into_iter().map(Cow::Owned))
    }

    fn lookup_child(&self, name: &str) -> VfsResult<NodeOpsMux> {
        let queue = lookup_by_short_name(name).ok_or(VfsError::NotFound)?;
        let file = {
            SimpleFile::new_regular_with_data(
                self.fs.clone(),
                {
                    let queue = queue.clone();
                    move || Ok(queue.status_line())
                },
                Arc::downgrade(&queue),
            )
        };
        // Report the mqueue inode's real metadata (Linux `mqueue_get_inode`
        // stamps `i_mode`/`i_uid`/`i_gid` and the inode times), so `stat` on
        // `/dev/mqueue/<name>` and a directory listing show the owning queue's
        // permission mode, creator uid/gid and maintained timestamps rather
        // than the pseudofs defaults.
        let (atime, ctime, mtime) = queue.times();
        file.set_attrs(
            NodePermission::from_bits_truncate(queue.mode()),
            queue.uid(),
            queue.gid(),
            atime,
            mtime,
            ctime,
        );
        // Linux `mqueue_get_inode` fixes the mqueuefs file's `i_size` at
        // `FILENT_SIZE` (80), the documented width of the `QSIZE:...NOTIFY_PID:...`
        // status line, not the live length of the rendered line. Report that so
        // `stat("/dev/mqueue/<name>")` matches Linux (st_size == 80).
        file.set_fixed_size(queue.inode_size());
        Ok(NodeOpsMux::File(file))
    }

    fn revalidate_child_in(
        &self,
        access: NamespaceAccess<'_>,
        name: &str,
        expected: &DirEntry,
    ) -> VfsResult<bool> {
        let Some(queue) = lookup_by_short_name(name) else {
            return Ok(false);
        };
        let owner = expected
            .user_data()
            .get::<alloc::sync::Weak<MessageQueue>>();
        let current = owner.is_some_and(|owner| owner.ptr_eq(&Arc::downgrade(&queue)));
        access.defer_drop(queue);
        Ok(current)
    }

    fn is_cacheable(&self) -> bool {
        // The queue set and each file's contents change at runtime, so the VFS
        // must re-resolve names and re-read content rather than cache them.
        false
    }
}

/// Build the mqueuefs filesystem for mounting at `/dev/mqueue`.
pub fn new_mqueuefs() -> Filesystem {
    SimpleFs::new_with(
        ax_fs_ng::filesystem_domain(),
        "mqueue".into(),
        MQUEUE_MAGIC,
        |fs| SimpleDir::new_maker(fs.clone(), Arc::new(MqueueDir { fs })),
    )
}
