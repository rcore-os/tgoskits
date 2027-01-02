//! BPF map file-like wrapper and mmap glue. Ported from
//! `Starry-OS/StarryOS:ebpf-kmod` (`kernel/src/bpf/map.rs`); imports adapted
//! to tgoskits' current HAL, synchronization, and allocator package names per
//! `crate-fork-audit.md §6`.

use alloc::{borrow::Cow, sync::Arc, vec::Vec};

use ax_memory_addr::{PAGE_SIZE_4K, PhysAddr};
use axpoll::{IoEvents, Readiness, Source};
use kbpf_basic::{
    BpfError, PollWaker,
    linux_bpf::BpfMapType,
    map::{BpfMapMeta, UnifiedMap, bpf_map_create},
};

use crate::{
    StarryError, StarryResult,
    compat::probe_locks::BpfMapLock,
    ebpf::transform::{EbpfKernelAuxiliary, PerCpuImpl},
    file::{FileLike, Kstat, StatfsIdentity},
    mm::SharedMapping,
    sync::{Mutex, RawSpinLock},
    task::future::IrqNotify,
};

/// File-like handle for a BPF map. Holds the `UnifiedMap` (the kbpf-basic
/// abstraction over array / hash / lru / queue / perf-array maps) and a
/// `Source` so `poll(2)`-based maps (e.g. ringbuf) can wake waiters.
pub struct BpfMap {
    epoll_links: crate::file::EpollLinks,
    unified_map: Arc<UnifiedMap<BpfMapLock>>,
    poll_ready: Arc<MapReady>,
}

impl core::fmt::Debug for BpfMap {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("BpfMap").finish()
    }
}

impl BpfMap {
    /// Lock and access the underlying `UnifiedMap`.
    pub fn unified_map(&self) -> &UnifiedMap<BpfMapLock> {
        self.unified_map.as_ref()
    }
}

impl Readiness for BpfMap {
    fn poll_ready(&self, q: &mut axpoll::Query<'_>) -> axpoll::IoEvents {
        q.watch(&self.poll_ready.source, IoEvents::IN | IoEvents::OUT);
        let map = self.unified_map();
        let mut events = axpoll::IoEvents::empty();
        if map.map().readable() {
            events |= axpoll::IoEvents::IN;
        }
        if map.map().writable() {
            events |= axpoll::IoEvents::OUT;
        }
        events
    }
}

impl FileLike for BpfMap {
    fn epoll_links(&self) -> Option<&crate::file::EpollLinks> {
        Some(&self.epoll_links)
    }

    fn statfs_identity(&self) -> Option<StatfsIdentity<'_>> {
        Some(StatfsIdentity::Pseudo(
            linux_raw_sys::general::ANON_INODE_FS_MAGIC,
        ))
    }

    fn validate_write_access(&self) -> StarryResult {
        Err(StarryError::Unsupported)
    }

    fn read(&self, _dst: &mut crate::file::IoDst) -> StarryResult<usize> {
        Err(StarryError::Unsupported)
    }

    fn write(&self, _src: &mut crate::file::IoSrc) -> StarryResult<usize> {
        Err(StarryError::Unsupported)
    }

    fn stat(&self) -> StarryResult<Kstat> {
        Ok(Kstat::default())
    }

    fn path(&self) -> Cow<'_, str> {
        "anon_inode:[bpf_map]".into()
    }

    fn shared_mapping(&self, offset: u64, length: u64) -> StarryResult<Option<SharedMapping>> {
        // for ringbuf maps, userland calls mmap on the map fd to get a pointer to the ringbuf;
        // the kernel must support this. For other map types, mmap is not meaningful and Linux rejects it with EINVAL.
        if !offset.is_multiple_of(PAGE_SIZE_4K as u64)
            || !length.is_multiple_of(PAGE_SIZE_4K as u64)
        {
            return Err(StarryError::InvalidInput);
        }

        let unified_map = self.unified_map();
        let map = unified_map.map();
        let phy_addrs = map
            .map_mmap(offset as usize, length as usize)
            .map_err(|_| StarryError::InvalidInput)?
            .iter()
            .map(|&phys_addr| PhysAddr::from_usize(phys_addr))
            .collect::<Vec<_>>();

        let retain: Arc<dyn core::any::Any + Send + Sync> = self.unified_map.clone();
        Ok(Some(SharedMapping::pages(phy_addrs, Some(retain))))
    }
}

/// One preallocated link per map. A detached batch keeps its links marked
/// queued until the worker is about to dispatch each individual notification.
struct MapReady {
    source: Source,
    link: RawSpinLock<MapLink>,
}

enum MapLink {
    Idle,
    Queued(Option<Arc<MapReady>>),
}

struct MapWake(Arc<MapReady>);

static PENDING: RawSpinLock<Option<Arc<MapReady>>> = RawSpinLock::new(None);
static MAP_NOTIFY: IrqNotify = IrqNotify::new();

/// Create a new BPF map from a metadata descriptor.
pub fn create_map(meta: BpfMapMeta) -> kbpf_basic::BpfResult<BpfMap> {
    let poll_ready = Arc::new(MapReady {
        source: Source::new(),
        link: RawSpinLock::new(MapLink::Idle),
    });
    // kbpf-basic only retains a PollWaker for ring buffers.
    let waker = if matches!(meta.map_type, BpfMapType::BPF_MAP_TYPE_RINGBUF) {
        ensure_map_worker()?;
        Some(Arc::new(MapWake(Arc::clone(&poll_ready))) as Arc<dyn PollWaker>)
    } else {
        None
    };
    let map = bpf_map_create::<EbpfKernelAuxiliary, PerCpuImpl>(meta, waker)?;
    Ok(BpfMap {
        epoll_links: crate::file::EpollLinks::new(),
        unified_map: Arc::new(map),
        poll_ready,
    })
}

fn ensure_map_worker() -> kbpf_basic::BpfResult<()> {
    static STARTED: Mutex<bool> = Mutex::new(false);
    let mut started = STARTED.lock();
    if !*started {
        crate::task::kernel_thread_builder("bpf-map-notify".into())
            .spawn(dispatch_map_events)
            .map_err(|_| BpfError::EAGAIN)?;
        *started = true;
    }
    Ok(())
}

fn dispatch_map_events() {
    loop {
        MAP_NOTIFY.wait();
        let mut batch = PENDING.lock_irqsave().take();
        while let Some(map) = batch {
            let link = core::mem::replace(&mut *map.link.lock_irqsave(), MapLink::Idle);
            let MapLink::Queued(next) = link else {
                unreachable!("pending map has no queue link");
            };
            batch = next;
            map.source.notify(IoEvents::IN);
        }
    }
}

impl PollWaker for MapWake {
    fn wake_up(&self) {
        // Ring submission can run in probe/IRQ context. Transfer a strong
        // reference to the owner without allocating or dropping a previous one.
        {
            let mut link = self.0.link.lock_irqsave();
            if matches!(*link, MapLink::Queued(_)) {
                return;
            }
            let mut head = PENDING.lock_irqsave();
            *link = MapLink::Queued(head.take());
            *head = Some(Arc::clone(&self.0));
        }
        MAP_NOTIFY.notify_irq();
    }
}
