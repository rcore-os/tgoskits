//! Synchronous CSF groups and VM-local tiler heaps. Never keep a VM
//! or renderer lock over a user copy or input fence.

use alloc::sync::Arc;
use core::time::Duration;

use ax_driver::mali::{self, BootError, ClientJob, ClientQueue, TilerHeap};
use bytemuck::{Pod, Zeroable};

use super::{
    Array, Client, Syncs,
    memory::{Resident, Vm},
};
use crate::{
    compat::drm::runtime::config::{EBUSY, EINVAL, EIO, ENODEV, ENOMEM, ENOSPC, EOPNOTSUPP},
    task::UserTaskRef,
};

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Queue {
    priority: u8,
    pad: [u8; 3],
    ring_bytes: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct Create {
    queues: Array,
    max_compute: u8,
    max_fragment: u8,
    max_tiler: u8,
    priority: u8,
    pad: u32,
    compute_mask: u64,
    fragment_mask: u64,
    tiler_mask: u64,
    vm_id: u32,
    handle: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct Destroy {
    handle: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct State {
    handle: u32,
    state: u32,
    fatal_queues: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct CreateHeap {
    vm_id: u32,
    count: u32,
    chunk_size: u32,
    max_chunks: u32,
    target_in_flight: u32,
    handle: u32,
    context: u64,
    first: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct Submit {
    handle: u32,
    pad: u32,
    queues: Array,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Stream {
    index: u32,
    size: u32,
    address: u64,
    latest_flush: u32,
    pad: u32,
    syncs: Array,
}

pub(super) struct Group {
    handle: u32,
    queue: ClientQueue,
    completed: u64,
}

pub(super) struct Heap {
    handle: u32,
    storage: Arc<TilerHeap>,
}

fn error(reason: BootError) -> i32 {
    match reason {
        BootError::InvalidJob => -EINVAL,
        BootError::Dma(dma_api::DmaError::NoMemory) => -ENOMEM,
        BootError::Busy => -EBUSY,
        other => {
            log::error!("Panthor device error {other:?}");
            -EIO
        }
    }
}

fn delay() -> impl FnMut() {
    let mut attempts = 0;
    move || {
        attempts += 1;
        ax_time::busy_wait(Duration::from_micros(if attempts <= 20 {
            10
        } else {
            1000
        }));
    }
}

pub(super) fn create(task: &UserTaskRef, open: &Client, args: &mut Create) -> Result<(), i32> {
    if args.pad != 0 || args.queues.count == 0 || args.priority > 3 {
        return Err(-EINVAL);
    }
    let queues = args.queues.read::<Queue>(task)?;
    let [q] = queues.as_slice() else {
        return Err(-EOPNOTSUPP);
    };
    let caps = mali::properties().ok_or(-ENODEV)?;
    let cores = caps.shader_present;
    if q.pad != [0; 3]
        || q.priority > 15
        || !q.ring_bytes.is_power_of_two()
        || !(4096..=65536).contains(&q.ring_bytes)
        || (args.compute_mask | args.fragment_mask) & !cores != 0
        || args.tiler_mask & !caps.tiler_present != 0
        || args.compute_mask.count_ones() < u32::from(args.max_compute)
        || args.fragment_mask.count_ones() < u32::from(args.max_fragment)
        || args.tiler_mask.count_ones() < u32::from(args.max_tiler)
    {
        return Err(-EINVAL);
    }
    // The probed channel is configured for these specific endpoints.
    if q.priority != 1
        || q.ring_bytes != 65536
        || args.priority != 1
        || args.compute_mask != cores
        || args.fragment_mask != cores
        || args.tiler_mask != 1
        || (args.max_compute, args.max_fragment, args.max_tiler) != (4, 4, 1)
    {
        return Err(-EOPNOTSUPP);
    }
    let mut state = open.panthor.0.lock();
    let vm = state
        .as_mut()
        .filter(|v| v.id == args.vm_id && !v.failed)
        .ok_or(-EINVAL)?;
    vm.groups.try_reserve(1).map_err(|_| -ENOMEM)?;
    if vm.next_group > u32::from(u16::MAX) {
        return Err(-ENOSPC);
    }
    let queue = mali::with_renderer(|r| r.acquire_client(delay()))
        .ok_or(-ENODEV)?
        .map_err(error)?;
    args.handle = (vm.id << 16) | vm.next_group;
    vm.next_group += 1;
    vm.groups.push(Group {
        handle: args.handle,
        queue,
        completed: 0,
    });
    log::info!("Panthor group ready, VM {} handle={}", vm.id, args.handle);
    Ok(())
}

pub(super) fn destroy(open: &Client, args: &Destroy) -> Result<(), i32> {
    let mut state = open.panthor.0.lock();
    let vm = state.as_mut().ok_or(-EINVAL)?;
    if args.pad != 0 {
        return Err(-EINVAL);
    }
    let index = vm
        .groups
        .iter()
        .position(|g| g.handle == args.handle)
        .ok_or(-EINVAL)?;
    vm.groups.swap_remove(index);
    Ok(())
}

pub(super) fn state(open: &Client, args: &mut State) -> Result<(), i32> {
    let state = open.panthor.0.lock();
    let vm = state.as_ref().ok_or(-EINVAL)?;
    if args.pad != 0 || !vm.groups.iter().any(|g| g.handle == args.handle) {
        return Err(-EINVAL);
    }
    args.state = u32::from(vm.failed) << 1;
    args.fatal_queues = u32::from(vm.failed);
    Ok(())
}

pub(super) fn create_heap(open: &Client, args: &mut CreateHeap) -> Result<(), i32> {
    if args.count == 0 || args.count > args.max_chunks {
        return Err(-EINVAL);
    }
    let mut state = open.panthor.0.lock();
    let vm = state
        .as_mut()
        .filter(|v| v.id == args.vm_id && !v.failed)
        .ok_or(-EINVAL)?;
    if vm.next_heap > u32::from(u16::MAX) {
        return Err(-ENOSPC);
    }
    let index = vm.heaps.iter().position(Option::is_none).ok_or(-EBUSY)?;
    let dma = mali::dma().ok_or(-ENODEV)?;
    let heap =
        TilerHeap::new(dma, index, args.chunk_size as usize, args.count as usize).map_err(error)?;
    let storage = Arc::try_new(heap).map_err(|_| -ENOMEM)?;
    (args.context, args.first) = storage.addresses();
    args.handle = (vm.id << 16) | vm.next_heap;
    vm.next_heap += 1;
    vm.heaps[index] = Some(Heap {
        handle: args.handle,
        storage,
    });
    log::info!(
        "Panthor tiler heap chunks={} bytes={}",
        args.count,
        args.chunk_size
    );
    Ok(())
}

pub(super) fn destroy_heap(open: &Client, args: &Destroy) -> Result<(), i32> {
    let mut state = open.panthor.0.lock();
    let vm = state.as_mut().ok_or(-EINVAL)?;
    if args.pad != 0 {
        return Err(-EINVAL);
    }
    let slot = vm
        .heaps
        .iter_mut()
        .find(|h| h.as_ref().is_some_and(|h| h.handle == args.handle))
        .ok_or(-EINVAL)?;
    let old = slot.take();
    drop(state);
    drop(old);
    Ok(())
}

fn execute(vm: &mut Vm, handle: u32, stream: &Stream) -> Result<(), i32> {
    let group = vm
        .groups
        .iter_mut()
        .find(|g| g.handle == handle)
        .ok_or(-EINVAL)?;
    if vm.failed {
        return Err(-EIO);
    }
    if stream.size == 0 {
        return Ok(());
    }
    let start = ax_time::monotonic_time_nanos();
    let dma = mali::dma().ok_or(-ENODEV)?;
    let resident = match &mut vm.resident {
        Some(r) => r,
        slot @ None => slot.insert(Resident::prepare(dma, &vm.mappings)?),
    };
    let shared = resident.acquire(dma, &vm.mappings)?;
    let shared_count = shared.len();
    let pinned = ax_time::monotonic_time_nanos();
    let job = ClientJob {
        address: stream.address,
        size: stream.size,
        latest_flush: stream.latest_flush,
        private: resident.private.clone(),
        shared,
        heaps: core::array::from_fn(|i| vm.heaps[i].as_ref().map(|h| h.storage.clone())),
    };
    let result = mali::with_renderer(|r| r.submit_client(&mut group.queue, dma, job, delay()))
        .ok_or(-ENODEV)?;
    if let Err(reason) = result {
        let errno = error(reason);
        vm.failed = errno == -EIO;
        return Err(errno);
    }
    group.completed += 1;
    if group.completed.is_power_of_two() {
        log::info!(
            "Panthor completed={} size={} mappings={} shared={} pin_us={} submit_us={}",
            group.completed,
            stream.size,
            vm.mappings.len(),
            shared_count,
            pinned.saturating_sub(start) / 1000,
            ax_time::monotonic_time_nanos().saturating_sub(pinned) / 1000
        );
    }
    Ok(())
}

pub(super) fn submit(task: &UserTaskRef, open: &Client, args: &Submit) -> Result<(), i32> {
    if args.pad != 0 {
        return Err(-EINVAL);
    }
    let queues = args.queues.read::<Stream>(task)?;
    let [stream] = queues.as_slice() else {
        return Err(-EOPNOTSUPP);
    };
    if stream.pad != 0
        || stream.index != 0
        || (stream.size == 0) != (stream.address == 0)
        || !stream.size.is_multiple_of(8)
        || !stream.address.is_multiple_of(64)
    {
        return Err(-EINVAL);
    }
    let syncs = Syncs::read(task, open, &stream.syncs)?;
    syncs.wait()?;
    {
        let mut state = open.panthor.0.lock();
        execute(state.as_mut().ok_or(-EINVAL)?, args.handle, stream)?;
    }
    syncs.signal()
}
