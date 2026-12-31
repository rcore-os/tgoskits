//! Per-open GPU address spaces. A mapping retains its BO independently of
//! the GEM handle. Changes are made between synchronous submissions only.
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU32, Ordering};

use ax_alloc::Placement;
use ax_driver::mali::{Access, ClientRegion, TilerHeap};
use ax_memory_addr::{PAGE_SIZE_4K, PhysAddr, PhysAddrRange};
use bytemuck::{Pod, Zeroable};
use dma_api::{CpuMemoryType, DeviceDma, DmaAddr, DmaDirection, DmaMapping};

use super::{
    Array, Client, Syncs,
    group::{Group, Heap},
};
use crate::{
    compat::drm::{
        backend::gem::{self, CpuMapping},
        runtime::config::{EBUSY, EINVAL, ENODEV, ENOMEM, ENOSPC, EPERM},
    },
    file::dmabuf::{DmaBufAccess, DmaBufFile},
    sync::Mutex,
    task::UserTaskRef,
};

const USER_END: u64 = 1 << 47;
const PAGE: u64 = PAGE_SIZE_4K as u64;
const BO_NO_MMAP: u32 = 1;
const MAP_READONLY: u32 = 1;
const MAP_NOEXEC: u32 = 2;
const MAP_UNCACHED: u32 = 4;
const UNMAP: u32 = 1 << 28;
const SYNC_ONLY: u32 = 2 << 28;
const ASYNC: u32 = 1;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct CreateVm {
    flags: u32,
    id: u32,
    user_va_range: u64,
}
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct VmId {
    id: u32,
    value: u32,
}
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct CreateBo {
    size: u64,
    flags: u32,
    exclusive_vm_id: u32,
    handle: u32,
    pad: u32,
}
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct Offset {
    handle: u32,
    pad: u32,
    offset: u64,
}
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct Bind {
    vm_id: u32,
    flags: u32,
    ops: Array,
}
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Operation {
    flags: u32,
    handle: u32,
    offset: u64,
    va: u64,
    size: u64,
    syncs: Array,
}

pub(in crate::compat::drm) struct Buffer {
    file: DmaBufFile,
    storage: Storage,
    mappable: bool,
}

// A VM-exclusive BO cannot be exported. Reserve its sole GPU attachment
// once, independent of how many jobs or VA aliases refer to the object.
enum Storage {
    Private {
        vm: u32,
        bus: DmaAddr,
        _pin: Box<Mutex<DmaBufAccess>>,
    },
    Shared {
        display: DmaMapping,
    },
}

impl Buffer {
    pub(in crate::compat::drm) fn size(&self) -> usize {
        self.file.size()
    }

    pub(in crate::compat::drm) fn mapping(&self) -> Option<CpuMapping> {
        self.mappable.then_some(CpuMapping {
            physical: PhysAddrRange::from_start_size(
                self.file.segment().physical_start,
                self.size(),
            ),
            cached: false,
        })
    }

    pub(in crate::compat::drm) fn exclusive(&self) -> bool {
        matches!(self.storage, Storage::Private { .. })
    }

    pub(in crate::compat::drm) fn attach(
        &self,
        dma: &DeviceDma,
        direction: DmaDirection,
    ) -> Result<DmaMapping, i32> {
        self.file.attach_gpu_buffer(dma, direction)
    }

    fn allocate(size: usize, mappable: bool, exclusive: u32) -> Result<Arc<Self>, i32> {
        let placement = Placement::Within(PhysAddrRange::new(
            PhysAddr::from(0usize),
            PhysAddr::from(1usize << 32),
        ));
        let file = DmaBufFile::alloc(
            size,
            placement,
            CpuMemoryType::NonCacheable,
            linux_raw_sys::general::O_RDWR,
        )
        .map_err(|_| -ENOMEM)?;
        // A shareable GBM object can also be the KMS primary. Attaching
        // here does not reserve it; display and rendering own disjoint epochs.
        let dma = ax_driver::mali::dma().ok_or(-ENODEV)?;
        let storage = if exclusive == 0 {
            Storage::Shared {
                display: file.attach_gpu_buffer(dma, DmaDirection::ToDevice)?,
            }
        } else {
            let mut pin = DmaBufAccess::new(dma, 1).map_err(|_| -ENOMEM)?;
            let bus = DmaAddr::from(pin.attach(&file).map_err(|_| -ENOMEM)?);
            if !bus.as_u64().is_multiple_of(PAGE)
                || bus
                    .checked_add(size as u64)
                    .is_none_or(|end| end > 1u64 << 32)
            {
                return Err(-EINVAL);
            }
            Storage::Private {
                vm: exclusive,
                bus,
                _pin: Box::try_new(Mutex::new(pin)).map_err(|_| -ENOMEM)?,
            }
        };
        Arc::try_new(Self {
            file,
            storage,
            mappable,
        })
        .map_err(|_| -ENOMEM)
    }
}

// Xorg's GBM front buffer is a GPU BO, unlike the dumb software front
// buffer. Share it only as a retained CPU-readable linear KMS image. It
// never becomes a VOP DMA target or a writable mapping of the display.
impl ax_graphics::rdif_display::transaction::CpuImage for Buffer {
    fn byte_len(&self) -> usize {
        self.size()
    }

    fn dma_read_view(&self) -> Option<&DmaMapping> {
        match &self.storage {
            Storage::Private { .. } => None,
            Storage::Shared { display } => Some(display),
        }
    }

    fn read_pixel(&self, index: usize) -> u32 {
        if index >= self.size() / size_of::<u32>() {
            return 0;
        }
        let data = self.file.segment().virtual_start.as_usize() as *const u32;
        // SAFETY: the page-aligned NC run is retained by the buffer. The
        // bound above keeps this raw, aligned load within initialized
        // storage. Do not borrow data shared with user and GPU writers.
        unsafe { data.add(index).read_volatile() }
    }
}

#[derive(Clone)]
pub(super) struct Binding {
    pub va: u64,
    pub end: u64,
    pub offset: u64,
    pub flags: u32,
    pub buffer: Arc<Buffer>,
}

/// Private allocations stay exclusive to this VM. Keep their pins and
/// the shared indices only until the next successful binding change.
pub(super) struct Resident {
    pub private: Arc<Vec<ClientRegion>>,
    shared: Vec<usize>,
}

impl Resident {
    pub(super) fn prepare(dma: &DeviceDma, bindings: &[Binding]) -> Result<Self, i32> {
        if bindings.is_empty() {
            return Err(-EINVAL);
        }
        let mut private = Vec::new();
        let mut shared = Vec::new();
        private
            .try_reserve_exact(bindings.len())
            .map_err(|_| -ENOMEM)?;
        for (i, b) in bindings.iter().enumerate() {
            match &b.buffer.storage {
                Storage::Private { bus, .. } => {
                    private.push(b.region(dma, *bus, b.buffer.clone())?)
                }
                Storage::Shared { .. } => {
                    shared.try_reserve(1).map_err(|_| -ENOMEM)?;
                    shared.push(i);
                }
            }
        }
        Ok(Self {
            private: Arc::try_new(private).map_err(|_| -ENOMEM)?,
            shared,
        })
    }

    pub(super) fn acquire(
        &self,
        dma: &DeviceDma,
        bindings: &[Binding],
    ) -> Result<Vec<ClientRegion>, i32> {
        let mut regions = Vec::new();
        if self.shared.is_empty() {
            return Ok(regions);
        }
        regions
            .try_reserve_exact(self.shared.len())
            .map_err(|_| -ENOMEM)?;
        let batch = DmaBufAccess::new(dma, self.shared.len()).map_err(|_| -ENOMEM)?;
        let owner = Arc::try_new(Mutex::new(batch)).map_err(|_| -ENOMEM)?;
        let mut pins = owner.lock();
        for &i in &self.shared {
            let binding = &bindings[i];
            let base = pins.attach(&binding.buffer.file).map_err(|e| match e {
                crate::StarryError::NoMemory => -ENOMEM,
                crate::StarryError::ResourceBusy => -EBUSY,
                _ => -EINVAL,
            })?;
            regions.push(binding.region(dma, DmaAddr::from(base), owner.clone())?);
        }
        Ok(regions)
    }
}

impl Binding {
    fn region(
        &self,
        dma: &DeviceDma,
        base: DmaAddr,
        pin: Arc<dyn Send + Sync>,
    ) -> Result<ClientRegion, i32> {
        let bus = base.checked_add(self.offset).ok_or(-EINVAL)?;
        let access = Access {
            read_only: self.flags & MAP_READONLY != 0,
            no_execute: self.flags & MAP_NOEXEC != 0,
            uncached: self.flags & MAP_UNCACHED != 0,
        };
        // SAFETY: private BOs hold a lifetime DMA reservation. Shared BOs
        // retain their batch reservation for this job. Both use the same
        // GPU and contiguous initialized NC storage. Change::prepare checked
        // the subrange, cuts only shrink it, and no data references escape.
        unsafe { ClientRegion::from_dma(dma, pin, self.va..self.end, bus, access) }
            .map_err(|_| -EINVAL)
    }

    fn cut(&self, va: u64, end: u64) -> Self {
        Self {
            va,
            end,
            offset: self.offset + (va - self.va),
            flags: self.flags,
            buffer: self.buffer.clone(),
        }
    }
}

pub(super) struct Vm {
    pub id: u32,
    end: u64,
    pub mappings: Vec<Binding>,
    pub resident: Option<Resident>,
    pub failed: bool,
    pub groups: Vec<Group>,
    pub heaps: [Option<Heap>; TilerHeap::SLOTS],
    pub next_heap: u32,
    pub next_group: u32,
}

pub(in crate::compat::drm) struct Session(pub(super) Mutex<Option<Vm>>);

impl Session {
    pub(in crate::compat::drm) fn new() -> Self {
        Self(Mutex::new(None))
    }

    pub(super) fn create(&self, args: &mut CreateVm) -> Result<(), i32> {
        static NEXT: AtomicU32 = AtomicU32::new(1);
        if args.flags != 0 || args.user_va_range > USER_END {
            return Err(-EINVAL);
        }
        let mut state = self.0.lock();
        if state.is_some() {
            return Err(-EBUSY);
        }
        let id = NEXT
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n <= u32::from(u16::MAX)).then_some(n + 1)
            })
            .map_err(|_| -ENOSPC)?;
        let end = if args.user_va_range == 0 {
            USER_END
        } else {
            args.user_va_range
        };
        *state = Some(Vm {
            id,
            end,
            mappings: Vec::new(),
            resident: None,
            failed: false,
            groups: Vec::new(),
            heaps: core::array::from_fn(|_| None),
            next_heap: 1,
            next_group: 1,
        });
        args.id = id;
        log::info!("Panthor VM created id={id} end={end:#x}");
        Ok(())
    }

    pub(super) fn destroy(&self, args: &VmId) -> Result<(), i32> {
        if args.value != 0 {
            return Err(-EINVAL);
        }
        let mut state = self.0.lock();
        if !state.as_ref().is_some_and(|vm| vm.id == args.id) {
            return Err(-EINVAL);
        }
        let old = state.take();
        drop(state);
        drop(old);
        Ok(())
    }

    pub(super) fn state(&self, args: &mut VmId) -> Result<(), i32> {
        let state = self.0.lock();
        let vm = state
            .as_ref()
            .filter(|vm| vm.id == args.id)
            .ok_or(-EINVAL)?;
        args.value = u32::from(vm.failed);
        Ok(())
    }
}

pub(super) fn create_bo(open: &Client, args: &mut CreateBo) -> Result<(), i32> {
    if args.pad != 0 || args.size == 0 || args.flags & !BO_NO_MMAP != 0 {
        return Err(-EINVAL);
    }
    if args.exclusive_vm_id != 0
        && !open
            .panthor
            .0
            .lock()
            .as_ref()
            .is_some_and(|vm| vm.id == args.exclusive_vm_id)
    {
        return Err(-EINVAL);
    }
    let size = usize::try_from(args.size)
        .ok()
        .and_then(|n| n.checked_next_multiple_of(PAGE_SIZE_4K))
        .ok_or(-ENOMEM)?;
    let buffer = Buffer::allocate(size, args.flags & BO_NO_MMAP == 0, args.exclusive_vm_id)?;
    args.handle = gem::create_mali(&open.core, buffer)?;
    args.size = size as u64;
    Ok(())
}

pub(super) fn offset(open: &Client, args: &mut Offset) -> Result<(), i32> {
    if args.pad != 0 {
        return Err(-EINVAL);
    }
    args.offset = gem::map_offset(&open.core, args.handle, -EPERM)?;
    Ok(())
}

struct Change {
    op: Operation,
    buffer: Option<Arc<Buffer>>,
    syncs: Syncs,
}

impl Change {
    fn prepare(
        task: &UserTaskRef,
        open: &Client,
        request: &Bind,
        op: Operation,
    ) -> Result<Self, i32> {
        if request.flags == 0 && op.syncs.count != 0 {
            return Err(-EINVAL);
        }
        let buffer = match op.flags {
            SYNC_ONLY
                if request.flags == ASYNC
                    && op.handle == 0
                    && op.offset == 0
                    && op.va == 0
                    && op.size == 0 =>
            {
                None
            }
            UNMAP if op.handle == 0 && op.offset == 0 => None,
            flags if flags & !(MAP_READONLY | MAP_NOEXEC | MAP_UNCACHED) == 0 => {
                let bo = gem::mali_buffer(&open.core, op.handle)?;
                if matches!(bo.storage, Storage::Private { vm, .. } if vm != request.vm_id)
                    || op
                        .offset
                        .checked_add(op.size)
                        .is_none_or(|n| n > bo.size() as u64)
                    || !op.offset.is_multiple_of(PAGE)
                {
                    return Err(-EINVAL);
                }
                Some(bo)
            }
            _ => return Err(-EINVAL),
        };
        let syncs = Syncs::read(task, open, &op.syncs)?;
        Ok(Self { op, buffer, syncs })
    }

    fn apply(&self, bindings: &mut Vec<Binding>, limit: u64) -> Result<(), i32> {
        let op = self.op;
        if op.flags == SYNC_ONLY {
            return Ok(());
        }
        let end = op.va.checked_add(op.size).ok_or(-EINVAL)?;
        if end > limit || op.size == 0 || !(op.va | op.size).is_multiple_of(PAGE) {
            return Err(-EINVAL);
        }
        // Replacing an interval can add up to two fragments of existing
        // mappings. Keep the old table intact on every allocation failure.
        let mut next = Vec::new();
        next.try_reserve(bindings.len() + 3).map_err(|_| -ENOMEM)?;
        for old in bindings.iter() {
            if old.end <= op.va || old.va >= end {
                next.push(old.clone());
                continue;
            }
            if old.va < op.va {
                next.push(old.cut(old.va, op.va))
            }
            if old.end > end {
                next.push(old.cut(end, old.end))
            }
        }
        if let Some(buffer) = &self.buffer {
            next.push(Binding {
                va: op.va,
                end,
                offset: op.offset,
                flags: op.flags,
                buffer: buffer.clone(),
            });
        }
        next.sort_unstable_by_key(|b| b.va);
        *bindings = next;
        Ok(())
    }
}

pub(super) fn bind(task: &UserTaskRef, open: &Client, req: &Bind) -> Result<(), i32> {
    if req.flags & !ASYNC != 0 {
        return Err(-EINVAL);
    }
    let ops = req.ops.read::<Operation>(task)?;
    let mut changes = Vec::new();
    changes.try_reserve_exact(ops.len()).map_err(|_| -ENOMEM)?;
    for op in ops {
        changes.push(Change::prepare(task, open, req, op)?);
    }
    for change in &changes {
        change.syncs.wait()?
    }
    {
        let mut state = open.panthor.0.lock();
        let vm = state
            .as_mut()
            .filter(|vm| vm.id == req.vm_id && !vm.failed)
            .ok_or(-EINVAL)?;
        let mut mappings = Vec::new();
        mappings
            .try_reserve(vm.mappings.len())
            .map_err(|_| -ENOMEM)?;
        mappings.extend_from_slice(&vm.mappings);
        for change in &changes {
            change.apply(&mut mappings, vm.end)?
        }
        vm.resident = None;
        vm.mappings = mappings;
    }
    for change in changes {
        change.syncs.signal()?
    }
    Ok(())
}
