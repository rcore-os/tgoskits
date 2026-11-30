use alloc::{
    borrow::Cow,
    collections::btree_map::BTreeMap,
    string::String,
    sync::{Arc, Weak},
};
use core::sync::atomic::{AtomicU64, Ordering};

use ax_fs_ng::vfs::{FileBackend, FileFlags};
use ax_lazyinit::OnceLock;
use axfs_ng_vfs::{
    Location, MountNamespace, NamespaceId, NodeFlags, PinnedLocation, VfsError, VfsResult,
};
use axpoll::{IoEvents, Pollable};
use axpoll_set::PollSet;

use super::{File, FileLike, InodeKey, IoDst, IoSrc, Kstat};
use crate::{
    StarryError, StarryResult,
    pseudofs::proc_mountinfo,
    sync::RawSpinLock,
    task::{UserTaskRef, WeakUserTaskRef},
};

const MOUNT_CHANGE_EVENTS: IoEvents = IoEvents::PRI.union(IoEvents::ERR);

static MOUNT_NAMESPACE_EVENTS: OnceLock<
    RawSpinLock<BTreeMap<NamespaceId, Weak<MountNamespaceEvent>>>,
> = OnceLock::new();

fn event_registry() -> &'static RawSpinLock<BTreeMap<NamespaceId, Weak<MountNamespaceEvent>>> {
    MOUNT_NAMESPACE_EVENTS.call_once(|| RawSpinLock::new(BTreeMap::new()))
}

fn event_for_open(namespace: &MountNamespace) -> Arc<MountNamespaceEvent> {
    let mut registry = event_registry().lock_irqsave();
    registry.retain(|_, event| event.strong_count() != 0);
    if let Some(event) = registry.get(&namespace.id()).and_then(Weak::upgrade) {
        return event;
    }

    let event = Arc::new(MountNamespaceEvent::new());
    registry.insert(namespace.id(), Arc::downgrade(&event));
    event
}

/// Reports a mount table change to files opened in `namespace`.
pub(crate) fn notify_mount_namespace_changed(namespace: &MountNamespace) {
    let event = event_registry()
        .lock_irqsave()
        .get(&namespace.id())
        .and_then(Weak::upgrade);
    if let Some(event) = event {
        event.notify();
    }
}

struct MountNamespaceEvent {
    generation: AtomicU64,
    waiters: PollSet,
}

impl MountNamespaceEvent {
    const fn new() -> Self {
        Self {
            generation: AtomicU64::new(0),
            waiters: PollSet::new(),
        }
    }

    fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    fn notify(&self) {
        self.generation.fetch_add(1, Ordering::Release);
        // SAFETY: mount syscalls run in task context after releasing filesystem
        // and namespace locks. The generation is published before waking.
        unsafe {
            self.waiters.wake(MOUNT_CHANGE_EVENTS);
        }
    }

    unsafe fn register_shared(
        &self,
        sink: &mut dyn axpoll::SharedRegistrationSink,
        events: IoEvents,
    ) {
        let interests = events & MOUNT_CHANGE_EVENTS;
        if interests.is_empty() {
            return;
        }
        unsafe { sink.register_shared(&self.waiters, interests) };
    }
}

/// The process and format selected by a proc inode, independent of its pathname.
pub(crate) struct MountTableSource {
    pub(crate) task: Option<WeakUserTaskRef>,
    pub(crate) format: MountTableFormat,
}

#[derive(Clone, Copy)]
pub(crate) enum MountTableFormat {
    Mounts,
    MountInfo,
}

impl MountTableFormat {
    fn render(self, namespace: &MountNamespace, root: &Location) -> String {
        match self {
            Self::Mounts => proc_mountinfo::render_mounts(namespace, root),
            Self::MountInfo => proc_mountinfo::render_mountinfo(namespace, root),
        }
    }
}

struct OpenedMountTable {
    format: MountTableFormat,
    namespace: Arc<MountNamespace>,
    root: PinnedLocation,
}

impl OpenedMountTable {
    fn render(&self) -> String {
        self.format.render(&self.namespace, &self.root)
    }
}

impl ax_fs_ng::vfs::OpenedFileIo for OpenedMountTable {
    fn len(&self) -> VfsResult<u64> {
        Ok(self.render().len() as u64)
    }

    fn flags(&self) -> NodeFlags {
        NodeFlags::NON_CACHEABLE
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        let content = self.render();
        let data = usize::try_from(offset)
            .ok()
            .and_then(|offset| content.as_bytes().get(offset..))
            .unwrap_or_default();
        let read = data.len().min(buf.len());
        buf[..read].copy_from_slice(&data[..read]);
        Ok(read)
    }

    fn write_at(&self, _buf: &[u8], _offset: u64) -> VfsResult<usize> {
        Err(VfsError::BadFileDescriptor)
    }

    fn sync(&self, _data_only: bool) -> VfsResult<()> {
        Ok(())
    }
}

/// One open file description for `/proc/.../{mountinfo,mounts}`.
pub(crate) struct MountTableFile {
    file: Arc<File>,
    event: Arc<MountNamespaceEvent>,
    observed_generation: AtomicU64,
}

impl MountTableFile {
    pub(crate) fn open(
        current: &UserTaskRef,
        source: &MountTableSource,
        file: ax_fs_ng::File,
        flags: u32,
    ) -> StarryResult<Arc<Self>> {
        let scope = match source.task {
            Some(task) => task
                .upgrade()
                .map_err(|_| StarryError::BadState)?
                .and_then(|task| task.as_thread().fs_context()),
            None => current.as_thread().fs_context(),
        }
        .ok_or(StarryError::NotFound)?;
        let opened = {
            let context = scope.lock();
            Arc::new(OpenedMountTable {
                format: source.format,
                namespace: context.mount_namespace().clone(),
                root: PinnedLocation::new(context.root_dir().clone())?,
            })
        };
        let namespace = opened.namespace.clone();
        let file = Arc::new(File::new(file.bind_opened_io(opened), flags)?);
        Ok(Self::new(file, &namespace))
    }

    fn new(file: Arc<File>, namespace: &MountNamespace) -> Arc<Self> {
        let event = event_for_open(namespace);
        let observed_generation = AtomicU64::new(event.generation());
        Arc::new(Self {
            file,
            event,
            observed_generation,
        })
    }

    pub(crate) fn inner(&self) -> &Arc<File> {
        &self.file
    }
}

impl FileLike for MountTableFile {
    fn validate_write_access(&self) -> StarryResult {
        self.file.validate_write_access()
    }

    fn read(&self, dst: &mut IoDst) -> StarryResult<usize> {
        self.file.read(dst)
    }

    fn write(&self, src: &mut IoSrc) -> StarryResult<usize> {
        self.file.write(src)
    }

    fn stat(&self) -> StarryResult<Kstat> {
        self.file.stat()
    }

    fn inode_key(&self) -> Option<InodeKey> {
        self.file.inode_key()
    }

    fn file_mmap(&self) -> StarryResult<(FileBackend, FileFlags)> {
        self.file.file_mmap()
    }

    fn ioctl(
        &self,
        current: &crate::task::UserTaskRef,
        cmd: u32,
        arg: usize,
    ) -> crate::StarryResult<usize> {
        self.file.ioctl(current, cmd, arg)
    }

    fn open_flags(&self) -> u32 {
        self.file.open_flags()
    }

    fn nonblocking(&self) -> bool {
        self.file.nonblocking()
    }

    fn set_nonblocking(&self, nonblocking: bool) -> StarryResult {
        self.file.set_nonblocking(nonblocking)
    }

    fn append(&self) -> bool {
        self.file.append()
    }

    fn set_append(&self, append: bool) -> StarryResult {
        self.file.set_append(append)
    }

    fn path(&self) -> Cow<'_, str> {
        self.file.path()
    }
}

impl Pollable for MountTableFile {
    fn poll(&self) -> IoEvents {
        let generation = self.event.generation();
        let observed = self.observed_generation.swap(generation, Ordering::AcqRel);
        let changed = if generation != observed {
            MOUNT_CHANGE_EVENTS
        } else {
            IoEvents::empty()
        };
        self.file.poll() | changed
    }

    unsafe fn register_shared(
        &self,
        sink: &mut dyn axpoll::SharedRegistrationSink,
        events: IoEvents,
    ) {
        unsafe {
            self.event.register_shared(sink, events);
            self.file.register_shared(sink, events);
        }
    }

    unsafe fn register_exclusive(
        &self,
        sink: &mut dyn axpoll::ExclusiveRegistrationSink,
        events: IoEvents,
    ) {
        unsafe {
            self.event.register_shared(sink.as_shared(), events);
            self.file.register_exclusive(sink, events);
        }
    }
}
