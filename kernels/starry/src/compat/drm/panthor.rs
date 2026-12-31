//! Panthor render-node ABI for the verified second Mali command group.
//! Keep core DRM sessions, handles, synchronization and VMA owners intact.

mod group;
mod memory;
use alloc::{sync::Arc, vec::Vec};

use ax_memory_addr::{PAGE_SIZE_4K, PhysAddr, PhysAddrRange};
use bytemuck::{Pod, Zeroable};
pub(super) use memory::{Buffer, Session};

use super::{
    Client, DriverVersion, device,
    ioctl::record,
    runtime::config::{EFAULT, EINVAL, ENODEV, ENOMEM},
    sync::fence::signaled_stub,
    syncobj::DrmSyncobj,
};
use crate::{
    StarryError, StarryResult,
    mm::{SharedMapping, UserConstPtr, vm_write_slice},
    task::{UserTaskRef, current_user_task},
};

pub(super) const VERSION: DriverVersion = DriverVersion {
    numbers: [1, 0, 0],
    name: c"panthor",
    date: c"0",
    description: c"Panthor",
};

/// Describe only the actual registered render node, never a software KMS
/// fallback on a system whose CSF initialization failed.
pub(crate) fn identity() -> Option<ax_graphics::render::GpuIdentity> {
    use ax_driver::mali::{COMPATIBLE, NODE_PATH};
    use ax_graphics::render::{BusIdentity, DriverVersion, GpuIdentity};

    let owner = device::device()?;
    // SAFETY: The owner pins the registered core device and its driver
    // pointer is immutable for the entire device lifetime.
    if !device::is_panthor_driver(unsafe { (*owner.raw()).driver }) {
        return None;
    }
    owner.render_minor_index()?;
    let [major, minor, patch] = VERSION.numbers.map(|v| v as u32);
    Some(GpuIdentity {
        driver_name: VERSION.name.to_str().ok()?.into(),
        device_name: "fb000000.gpu".into(),
        driver_version: DriverVersion {
            major,
            minor,
            patch,
        },
        description: VERSION.description.to_str().ok()?.into(),
        bus: BusIdentity::Platform {
            name: NODE_PATH.into(),
            compatible: Some(COMPATIBLE.into()),
        },
        modalias: Some(alloc::format!("of:NgpuT(null)C{COMPATIBLE}")),
    })
}

const FLUSH_OFFSET: u64 = 1 << 56;

// Linux v6.16 include/uapi/drm/panthor_drm.h. The common ioctl envelope
// negotiates the supplied size and direction against this canonical layout.
const fn iowr<T>(number: u32) -> u32 {
    0xc000_6440 + number + ((size_of::<T>() as u32) << 16)
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Query {
    kind: u32,
    size: u32,
    pointer: u64,
}

const DEV_QUERY: u32 = iowr::<Query>(0);

const VM_CREATE: u32 = iowr::<memory::CreateVm>(1);
const VM_DESTROY: u32 = iowr::<memory::VmId>(2);
const VM_BIND: u32 = iowr::<memory::Bind>(3);
const VM_STATE: u32 = iowr::<memory::VmId>(4);
const BO_CREATE: u32 = iowr::<memory::CreateBo>(5);
const BO_OFFSET: u32 = iowr::<memory::Offset>(6);

const GROUP_CREATE: u32 = iowr::<group::Create>(7);
const GROUP_DESTROY: u32 = iowr::<group::Destroy>(8);
const GROUP_SUBMIT: u32 = iowr::<group::Submit>(9);
const GROUP_STATE: u32 = iowr::<group::State>(10);
const HEAP_CREATE: u32 = iowr::<group::CreateHeap>(11);
const HEAP_DESTROY: u32 = iowr::<group::Destroy>(12);

pub(super) fn request(nr: u8) -> Option<u32> {
    [
        DEV_QUERY,
        VM_CREATE,
        VM_DESTROY,
        VM_BIND,
        VM_STATE,
        BO_CREATE,
        BO_OFFSET,
        GROUP_CREATE,
        GROUP_DESTROY,
        GROUP_SUBMIT,
        GROUP_STATE,
        HEAP_CREATE,
        HEAP_DESTROY,
    ]
    .get(usize::from(nr.checked_sub(0x40)?))
    .copied()
}

pub(super) fn handle(
    current: &UserTaskRef,
    open: &Client,
    cmd: u32,
    payload: &mut [u8],
) -> Result<(), i32> {
    let result = match cmd {
        DEV_QUERY => query(current, record(payload)?),
        VM_CREATE => open.panthor.create(record(payload)?),
        VM_DESTROY => open.panthor.destroy(record(payload)?),
        VM_BIND => memory::bind(current, open, record(payload)?),
        VM_STATE => open.panthor.state(record(payload)?),
        BO_CREATE => memory::create_bo(open, record(payload)?),
        BO_OFFSET => memory::offset(open, record(payload)?),
        GROUP_CREATE => group::create(current, open, record(payload)?),
        GROUP_DESTROY => group::destroy(open, record(payload)?),
        GROUP_SUBMIT => group::submit(current, open, record(payload)?),
        GROUP_STATE => group::state(open, record(payload)?),
        HEAP_CREATE => group::create_heap(open, record(payload)?),
        HEAP_DESTROY => group::destroy_heap(open, record(payload)?),
        _ => Err(-EINVAL),
    };
    if let Err(error) = result {
        log::warn!("Panthor ioctl {cmd:#x} error={error}");
    }
    result
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Array {
    stride: u32,
    count: u32,
    ptr: u64,
}

impl Array {
    // No nested user access under a VM, GEM or hardware lock.
    fn read<T: Pod>(&self, task: &UserTaskRef) -> Result<Vec<T>, i32> {
        if self.count == 0 {
            return Ok(Vec::new());
        }
        if self.stride as usize != size_of::<T>() || self.count > 4096 {
            return Err(-EINVAL);
        }
        UserConstPtr::from(self.ptr as usize)
            .read_slice(task, self.count as usize)
            .map_err(|_| -EFAULT)
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct SyncOp {
    flags: u32,
    handle: u32,
    point: u64,
}

struct Syncs(Vec<(Arc<DrmSyncobj>, u64, bool)>);

impl Syncs {
    fn read(task: &UserTaskRef, open: &Client, items: &Array) -> Result<Self, i32> {
        const SIGNAL: u32 = 1 << 31;
        let ops = items.read::<SyncOp>(task)?;
        let mut list = Vec::new();
        list.try_reserve_exact(ops.len()).map_err(|_| -ENOMEM)?;
        for op in ops {
            if op.flags & !(SIGNAL | 1) != 0 || op.flags & 1 == 0 && op.point != 0 {
                return Err(-EINVAL);
            }
            let obj = open.syncobjs.lookup(op.handle)?;
            list.push((obj, op.point, op.flags & SIGNAL != 0));
        }
        Ok(Self(list))
    }

    fn wait(&self) -> Result<(), i32> {
        for (obj, point, signal) in &self.0 {
            if !signal {
                obj.wait_input(*point, false)?
            }
        }
        Ok(())
    }

    fn signal(self) -> Result<(), i32> {
        for (obj, point, signal) in self.0 {
            if signal {
                obj.submit(signaled_stub()?, point)?
            }
        }
        Ok(())
    }
}

fn query(current: &UserTaskRef, q: &mut Query) -> Result<(), i32> {
    let p = ax_driver::mali::properties().ok_or(-ENODEV)?;
    let gpu = [
        p.gpu_id,
        p.gpu_rev,
        p.csf_id,
        p.l2_features,
        p.tiler_features,
        p.mem_features,
        p.mmu_features,
        p.thread_features,
        p.max_threads,
        p.thread_max_workgroup_size,
        p.thread_max_barrier_size,
        p.coherency_features,
        p.texture_features[0],
        p.texture_features[1],
        p.texture_features[2],
        p.texture_features[3],
        p.as_present,
        0,
        p.shader_present as u32,
        (p.shader_present >> 32) as u32,
        p.l2_present as u32,
        (p.l2_present >> 32) as u32,
        p.tiler_present as u32,
        (p.tiler_present >> 32) as u32,
        p.core_features,
        0,
    ];
    // Four command registers are scratch at the kernel/user boundary.
    let csif = [p.groups, p.streams, p.registers, p.scoreboards, 4, 0];
    let (bytes, min) = match q.kind {
        0 => (bytemuck::cast_slice::<_, u8>(&gpu), 96),
        1 => (bytemuck::cast_slice::<_, u8>(&csif), 24),
        _ => return Err(-EINVAL),
    };
    if q.pointer == 0 {
        q.size = bytes.len() as u32;
        return Ok(());
    }
    let size = q.size as usize;
    if size < min {
        return Err(-EINVAL);
    }
    let base = q.pointer as usize;
    let mut pos = size.min(bytes.len());
    vm_write_slice(current, base as *mut u8, &bytes[..pos]).map_err(|_| -EFAULT)?;
    let zero = [0u8; 256];
    while pos < size {
        let n = (size - pos).min(zero.len());
        let ptr = base.checked_add(pos).ok_or(-EFAULT)?;
        vm_write_slice(current, ptr as *mut u8, &zero[..n]).map_err(|_| -EFAULT)?;
        pos += n;
    }
    log::info!("Panthor query type={} bytes={}", q.kind, size);
    Ok(())
}

/// Only the architected LATEST_FLUSH_ID page is mappable. The access
/// ceiling also applies after fork and mprotect. The GPU stays powered.
pub(crate) fn registers(
    open: &Client,
    offset: u64,
    length: u64,
) -> StarryResult<Option<SharedMapping>> {
    if offset < FLUSH_OFFSET || !device::is_panthor(&open.core) {
        return Ok(None);
    }
    if offset != FLUSH_OFFSET || length != PAGE_SIZE_4K as u64 {
        return Err(StarryError::InvalidInput);
    }
    if !current_user_task()
        .as_thread()
        .cred()
        .has_cap(linux_raw_sys::general::CAP_SYS_ADMIN)
    {
        return Err(StarryError::PermissionDenied);
    }
    let owner = device::device().ok_or(StarryError::NoSuchDevice)?;
    let page = ax_driver::mali::flush_page().ok_or(StarryError::NoSuchDevice)?;
    let range = PhysAddrRange::from_start_size(PhysAddr::from(page), PAGE_SIZE_4K);
    Ok(Some(SharedMapping::readonly_registers(
        range,
        owner as Arc<_>,
    )))
}
