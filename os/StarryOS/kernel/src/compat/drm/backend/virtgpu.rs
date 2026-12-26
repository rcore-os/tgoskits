// SPDX-License-Identifier: MIT
// Copyright 2026 The TGOSKits contributors.
//! VirtIO GPU private DRM ioctls translated to the file's owning RDIF device.

use alloc::{boxed::Box, format, sync::Arc, vec::Vec};
use core::{
    mem::size_of,
    num::NonZeroUsize,
    ptr::{self, NonNull},
    sync::atomic::{AtomicU64, Ordering},
};

use ax_graphics::{
    RenderSession,
    render::{
        BlobDescriptor, BufferHandle, Completion, ContextHandle, GpuError, Resource3d, Transfer3d,
        TransferBox, VirtGpuRender,
    },
};
use linux_drm_uapi::virtgpu::*;

use super::{
    super::{Client, ioctl::record, syncobj::DrmSyncobj, user_memory},
    fence, gem,
};
use crate::{
    compat::drm::{
        buffer::{
            dma_resv::{DmaResv, ReservedFence},
            gem_atomic_helper::DMA_RESV_USAGE_WRITE,
            gem_mapping::GemPin,
            gem_types::DrmGemObject,
        },
        device::{private_for_open, private_from_device, private_from_file},
        runtime::{
            config::{
                CONFIG_HZ, EBUSY, EFAULT, EINVAL, ENOENT, ENOMEM, EOPNOTSUPP, ETIME, PAGE_SIZE,
            },
            types::PiMutex,
        },
        session::{
            descriptor::reserve_fd, device_types::DrmDevice, file::OpenFile, file_types::DrmFile,
        },
        sync::fence::FenceRef,
    },
    task::UserTaskRef,
};

const MAX_COMMAND: usize = 16 * 1024 * 1024;
const MAX_HANDLES: usize = 4096;
const MAX_RESOURCE_SIZE: usize = 256 * 1024 * 1024;
const MAX_CAPSET_ENUM: u32 = 64;
const NEG_EFAULT: i32 = -EFAULT;
const NEG_EINVAL: i32 = -EINVAL;
const NEG_EBUSY: i32 = -EBUSY;
const NEG_ENOENT: i32 = -ENOENT;
const NEG_ENOMEM: i32 = -ENOMEM;
const NEG_EOPNOTSUPP: i32 = -EOPNOTSUPP;
const NEG_ETIME: i32 = -ETIME;
const DMA_RESV_USAGE_READ: u32 = 2;
static NEXT_CONTEXT: AtomicU64 = AtomicU64::new(1);

struct FilePrivate {
    state: PiMutex<FileState>,
}

struct FileState {
    context: Option<ContextHandle>,
    context_init: u32,
    num_rings: u32,
    creating_context: bool,
    attached: Vec<AttachedResource>,
}

struct AttachedResource {
    object: GemPin,
    handles: usize,
    handle: Option<BufferHandle>,
    in_flight: bool,
}

// SAFETY: The owned GEM reference can be put on any thread. The file lock
// serializes metadata and the GPU owner serializes device operations.
unsafe impl Send for AttachedResource {}

impl FileState {
    fn attachment(&mut self, object: *mut DrmGemObject) -> Option<&mut AttachedResource> {
        self.attached
            .iter_mut()
            .find(|entry| entry.object.as_ptr() == object)
    }

    fn take_unused(&mut self, object: *mut DrmGemObject) -> Option<AttachedResource> {
        let index = self.attached.iter().position(|entry| {
            entry.object.as_ptr() == object
                && entry.handles == 0
                && entry.handle.is_none()
                && !entry.in_flight
        })?;
        Some(self.attached.swap_remove(index))
    }
}

struct ExecOutputSyncobj {
    object: Arc<DrmSyncobj>,
    point: u64,
}

/// # Safety
///
/// If non-null, `file` must point to an active, valid `DrmFile` whose memory is
/// accessible and whose `driver_priv` field is managed exclusively by this driver.
pub(crate) unsafe extern "C" fn open(_dev: *mut DrmDevice, file: *mut DrmFile) -> i32 {
    if file.is_null() {
        return NEG_EINVAL;
    }
    let Ok(private) = Box::try_new(FilePrivate {
        state: PiMutex::new(FileState {
            context: None,
            context_init: 0,
            num_rings: 1,
            creating_context: false,
            attached: Vec::new(),
        }),
    }) else {
        return NEG_ENOMEM;
    };
    // SAFETY: Open has exclusive access until publication. Final postclose
    // takes exactly this allocation back.
    unsafe { (*file).driver_priv = Box::into_raw(private).cast() };
    0
}

/// # Safety
/// Final close has exclusive access after all ioctls and GEM callbacks ended.
pub(crate) unsafe extern "C" fn postclose(dev: *mut DrmDevice, file: *mut DrmFile) {
    if file.is_null() {
        return;
    }
    // SAFETY: Open transferred the only Box into this slot.
    let raw = unsafe { ptr::replace(&raw mut (*file).driver_priv, ptr::null_mut()) };
    if raw.is_null() {
        return;
    }
    // SAFETY: The slot has been cleared and all session borrows have ended.
    let mut private = unsafe { Box::from_raw(raw.cast::<FilePrivate>()) };
    if let Some(context) = private.state.get_mut().context.take() {
        // SAFETY: The closing file pins its device, including this driver's private owner.
        let owner = unsafe { private_from_device(dev) }
            .and_then(|p| p.gpu().ok())
            .expect("open context has a DRM owner");
        destroy_context_before_drop(&owner.render, context);
    }
    // Dropping the table now releases even attachments retained on detach errors.
}

/// # Safety
/// The handle table keeps the file and object live through this call.
pub(crate) unsafe extern "C" fn gem_open(obj: *mut DrmGemObject, file: *mut DrmFile) -> i32 {
    let Some(object) = NonNull::new(obj) else {
        return NEG_EINVAL;
    };
    // SAFETY: The file remains live through the handle callback.
    let Ok(private) = (unsafe { file_private(file) }) else {
        return NEG_EINVAL;
    };
    let mut spare = Vec::new();
    loop {
        let mut state = private.state.lock();
        if let Some(entry) = state.attachment(obj) {
            let Some(count) = entry.handles.checked_add(1) else {
                return NEG_ENOMEM;
            };
            entry.handles = count;
            return 0;
        }
        let entries = &mut state.attached;
        if entries.len() == entries.capacity() {
            if spare.capacity() <= entries.len() {
                let capacity = entries.len().saturating_mul(2).max(4);
                drop(state);
                // Allocation may reclaim memory. Recheck the table after
                // reacquiring the lock, including concurrent opens of this GEM.
                if spare.try_reserve_exact(capacity).is_err() {
                    return NEG_ENOMEM;
                }
                continue;
            }
            spare.append(entries);
            core::mem::swap(entries, &mut spare);
        }
        entries.push(AttachedResource {
            // SAFETY: The handle retains the GEM through insertion.
            object: unsafe { GemPin::acquire(object) },
            handles: 1,
            handle: None,
            in_flight: false,
        });
        return 0;
    }
}

/// Return true if last close needs the GPU lock to retire a device attachment.
fn close_handle(private: &FilePrivate, obj: *mut DrmGemObject) -> bool {
    let mut state = private.state.lock();
    let Some(entry) = state.attachment(obj) else {
        return false;
    };
    let Some(remaining) = entry.handles.checked_sub(1) else {
        return false;
    };
    entry.handles = remaining;
    if remaining != 0 {
        return false;
    }
    let retired = state.take_unused(obj);
    drop(state);
    retired.is_none()
}

/// # Safety
/// The GEM handle and file stay live until this callback returns.
pub(crate) unsafe extern "C" fn gem_close(obj: *mut DrmGemObject, file: *mut DrmFile) {
    // SAFETY: The caller retains the session through this callback.
    let Ok(private) = (unsafe { file_private(file) }) else {
        return;
    };
    if !close_handle(private, obj) {
        return;
    }
    // SAFETY: A file with an attached resource pins the acquired DRM minor.
    let owner = unsafe { private_from_file(file) }
        .and_then(|p| p.gpu().ok())
        .expect("attached GEM has a DRM owner");
    let retired = owner
        .render
        .with_device(|gpu| {
            let (resource, context) = {
                let mut state = private.state.lock();
                let Some(entry) = state.attachment(obj) else {
                    return Ok(None);
                };
                if entry.handles != 0 {
                    return Ok(None);
                }
                entry.in_flight = true;
                (entry.handle, state.context)
            };
            let result = match resource {
                Some(resource) => detach_resource(gpu, context, resource),
                None => Ok(()),
            };
            let mut state = private.state.lock();
            let entry = state.attachment(obj).ok_or(GpuError::InvalidHandle)?;
            entry.in_flight = false;
            result?;
            entry.handle = None;
            Ok(state.take_unused(obj))
        })
        .and_then(|result| result);
    // The returned owner drops outside both locks, even on the last GEM put.
    if let Err(error) = retired {
        log::warn!("retaining VirtGPU attachment after detach failure: {error}");
    }
}

fn detach_resource(
    gpu: &mut dyn ax_graphics::render::RenderDevice,
    context: Option<ContextHandle>,
    resource: BufferHandle,
) -> Result<(), GpuError> {
    let virgl = gpu.render().ok_or(GpuError::Unsupported)?;
    let result = virgl.detach_resource(context.ok_or(GpuError::InvalidHandle)?, resource);
    virgl.ctrl_notify();
    result
}

/// # Safety
/// `file` remains live throughout the returned borrow; its driver-private
/// pointer is immutable between open and final postclose. Other core fields
/// may change concurrently, so do not borrow the whole `DrmFile`.
unsafe fn file_private<'a>(file: *const DrmFile) -> Result<&'a FilePrivate, i32> {
    if file.is_null() {
        return Err(NEG_EINVAL);
    }
    // SAFETY: The caller retains the file through every private-state access.
    let private = unsafe { (*file).driver_priv.cast::<FilePrivate>() };
    // SAFETY: Open installed this allocation before publishing the file;
    // postclose cannot run while the caller retains the file.
    unsafe { private.as_ref() }.ok_or(NEG_EINVAL)
}

pub(super) fn with_virgl<T>(
    render: &RenderSession,
    operation: impl FnOnce(&mut dyn VirtGpuRender) -> Result<T, GpuError>,
) -> Result<T, i32> {
    render
        .with_device(|device| {
            device
                .render()
                .ok_or(GpuError::Unsupported)
                .and_then(operation)
        })
        .map_err(gem::gpu_error_to_errno)?
        .map_err(gem::gpu_error_to_errno)
}

enum RenderDependencies<'a> {
    Transfer(&'a GemPin, u32),
    Context(&'a FilePrivate, &'a [(GemPin, BufferHandle)]),
}

/// Install a single completion on every GEM the command may use. The GPU
/// owner lock stabilizes the actual attachment set until command admission;
/// WAIT may see the unsignaled fence before admission but cannot miss it
/// after the command has been accepted.
fn submit_reserved<T>(
    render: &RenderSession,
    dependencies: RenderDependencies<'_>,
    submit: impl FnOnce(&mut dyn VirtGpuRender, &mut Option<Completion>) -> Result<T, GpuError>,
) -> Result<(T, FenceRef), i32> {
    let prepared = fence::PreparedRenderFence::new()?;
    let mut completion = None;
    let mut replaced = Vec::<ReservedFence>::new();
    let result = render
        .with_device(|device| {
            let virgl = device.render().ok_or(NEG_EOPNOTSUPP)?;
            match dependencies {
                RenderDependencies::Transfer(pin, usage) => {
                    replaced.try_reserve_exact(1).map_err(|_| NEG_ENOMEM)?;
                    // SAFETY: The lookup pin retains the object's reservation.
                    let reservation = unsafe { (*pin.as_ptr()).resv.as_ref() }.ok_or(NEG_EINVAL)?;
                    // SAFETY: The prepared fence retains its creation reference.
                    if let Some(old) =
                        unsafe { reservation.replace_or_add(prepared.fence().as_ptr(), usage) }?
                    {
                        replaced.push(old);
                    }
                }
                RenderDependencies::Context(private, explicit) => {
                    let mut targets = Vec::new();
                    // Only a control-lock owner can publish or remove a device
                    // attachment. A GEM open can grow the file vector but cannot
                    // change this count. Allocate outside the file's spinlock.
                    let count = private
                        .state
                        .lock()
                        .attached
                        .iter()
                        .filter(|entry| entry.handle.is_some())
                        .count();
                    targets
                        .try_reserve_exact(count.checked_add(explicit.len()).ok_or(NEG_ENOMEM)?)
                        .map_err(|_| NEG_ENOMEM)?;
                    targets.extend(
                        private
                            .state
                            .lock()
                            .attached
                            .iter()
                            .filter(|entry| entry.handle.is_some())
                            .map(|entry| entry.object.as_ptr()),
                    );
                    targets.extend(explicit.iter().map(|(pin, _)| pin.as_ptr()));
                    targets.sort_unstable();
                    targets.dedup();
                    replaced
                        .try_reserve_exact(targets.len())
                        .map_err(|_| NEG_ENOMEM)?;
                    for object in targets {
                        // SAFETY: File attachments are pinned under the device
                        // lock and explicit objects have their own lookup pins.
                        let reservation = unsafe { (*object).resv.as_ref() }.ok_or(NEG_EINVAL)?;
                        // SAFETY: The prepared fence retains its creation reference.
                        if let Some(old) = unsafe {
                            reservation.replace_or_add(
                                prepared.fence().as_ptr(),
                                DMA_RESV_USAGE_WRITE as u32,
                            )
                        }? {
                            replaced.push(old);
                        }
                    }
                }
            }
            let result = submit(virgl, &mut completion);
            // Even an error can leave an accepted blob initialization command.
            virgl.ctrl_notify();
            result.map_err(gem::gpu_error_to_errno)
        })
        .map_err(gem::gpu_error_to_errno)
        .and_then(|result| result);
    // Resolving a rejected fence or releasing an old one may call into DRM;
    // neither operation may run inside the GPU or GEM reservation lock.
    let fence = completion.map(|completion| prepared.finish(render, completion));
    drop(replaced);
    result.map(|value| {
        (
            value,
            fence.expect("accepted render operation supplies a completion"),
        )
    })
}

fn context(file: *mut DrmFile) -> Result<Option<ContextHandle>, i32> {
    // SAFETY: If non-null, `file` points to an active `DrmFile` structure provided by DRM core.
    let context = unsafe { file_private(file) }?.state.lock().context;
    Ok(context)
}

#[derive(Clone, Copy)]
struct ContextConfig {
    capset_id: u32,
    num_rings: u32,
}

impl Default for ContextConfig {
    fn default() -> Self {
        Self {
            capset_id: 0,
            num_rings: 1,
        }
    }
}

impl ContextConfig {
    fn parse(params: &[DrmVirtgpuContextSetParam]) -> Result<Self, i32> {
        let mut config = Self::default();
        let mut poll_mask = 0u64;
        let mut seen = 0u32;
        for param in params {
            if !(1..=3).contains(&param.param) || seen & (1 << param.param) != 0 {
                return Err(NEG_EINVAL);
            }
            seen |= 1 << param.param;
            match param.param {
                VIRTGPU_CONTEXT_PARAM_CAPSET_ID => {
                    config.capset_id = u32::try_from(param.value).map_err(|_| NEG_EINVAL)?;
                }
                VIRTGPU_CONTEXT_PARAM_NUM_RINGS if (1..=64).contains(&param.value) => {
                    config.num_rings = param.value as u32;
                }
                VIRTGPU_CONTEXT_PARAM_POLL_RINGS_MASK => poll_mask = param.value,
                _ => return Err(NEG_EINVAL),
            }
        }
        if config.capset_id == 0 || (config.num_rings < 64 && poll_mask >> config.num_rings != 0) {
            return Err(NEG_EINVAL);
        }
        // The adapter already tracks completions for every submitted ring;
        // a poll mask changes notification preference, not fence ownership.
        Ok(config)
    }
}

fn create_context(
    file: *mut DrmFile,
    render: &RenderSession,
    config: ContextConfig,
    explicit: bool,
) -> Result<ContextHandle, i32> {
    // SAFETY: If non-null, `file` points to an active `DrmFile` structure provided by DRM core.
    let private = unsafe { file_private(file) }?;
    if !render
        .capabilities()
        .map_err(gem::gpu_error_to_errno)?
        .supports_3d
    {
        return Err(NEG_EOPNOTSUPP);
    }
    {
        let mut state = private.state.lock();
        if let Some(context) = state.context {
            return if explicit {
                Err(-crate::compat::drm::runtime::config::EEXIST)
            } else {
                Ok(context)
            };
        }
        if state.creating_context {
            return Err(NEG_EBUSY);
        }
        state.creating_context = true;
    }
    let name = format!(
        "starry-ctx-{}",
        NEXT_CONTEXT.fetch_add(1, Ordering::Relaxed)
    );
    let created = with_virgl(render, |virgl| {
        let result = virgl.create_context(&name, config.capset_id);
        virgl.ctrl_notify();
        result
    });
    let mut state = private.state.lock();
    state.creating_context = false;
    match created {
        Ok(context) => {
            state.context = Some(context);
            state.context_init = config.capset_id;
            state.num_rings = config.num_rings;
            Ok(context)
        }
        Err(error) => Err(error),
    }
}

fn ensure_context(file: *mut DrmFile, render: &RenderSession) -> Result<ContextHandle, i32> {
    if let Some(context) = context(file)? {
        Ok(context)
    } else {
        create_context(file, render, ContextConfig::default(), false)
    }
}

fn attach_resource(
    file: *mut DrmFile,
    render: &RenderSession,
    context: ContextHandle,
    resource: BufferHandle,
    object: *mut DrmGemObject,
) -> Result<(), i32> {
    // SAFETY: The ioctl owns the live file and an independent GEM lookup ref.
    let private = unsafe { file_private(file) }?;
    with_virgl(render, |virgl| {
        {
            let mut state = private.state.lock();
            let entry = state.attachment(object).ok_or(GpuError::InvalidHandle)?;
            if entry.handles == 0 {
                return Err(GpuError::InvalidHandle);
            }
            if entry.handle.is_some() {
                return Ok(());
            }
            entry.in_flight = true;
        }
        let result = virgl.attach_resource(context, resource);
        virgl.ctrl_notify();
        // The GPU lock excludes detach. A concurrent open may move the
        // vector, so resolve the retained entry again by its GEM identity.
        let mut state = private.state.lock();
        let entry = state.attachment(object).ok_or(GpuError::InvalidHandle)?;
        entry.in_flight = false;
        if result.is_ok() {
            entry.handle = Some(resource);
        }
        result
    })
}

/// Destroy a closing file's context before dropping the GEM references that
/// keep its attached resources/backing alive. VirtIO RDIF removes only
/// confirmed detaches from its table before returning Busy, so retry is safe.
fn destroy_context_before_drop(render: &RenderSession, context: ContextHandle) {
    let mut logged = None;
    loop {
        let result = render.with_device(|device| {
            let virgl = device.render().ok_or(GpuError::Unsupported)?;
            let result = virgl.destroy_context(context);
            virgl.ctrl_notify();
            result
        });
        match result {
            Ok(Ok(())) => return,
            Ok(Err(GpuError::Busy)) => {
                if crate::compat::drm::runtime::worker::sleep_ns(1_000_000).is_err() {
                    crate::compat::drm::runtime::worker::yield_now();
                }
            }
            // RDIF guarantees DeviceLost means the device has stopped all DMA.
            Ok(Err(GpuError::DeviceLost)) | Err(GpuError::DeviceLost) => return,
            // The context was created by this adapter and cannot normally
            // disappear except after successful destruction or device loss.
            // Preserve bounded diagnostics without spinning on an invariant
            // violation; the driver must not release the attached GEM refs.
            Ok(Err(error)) => {
                if logged != Some(error) {
                    log::error!("VirtGPU context cleanup stalled: {error}");
                    logged = Some(error);
                }
                if crate::compat::drm::runtime::worker::sleep_ns(1_000_000).is_err() {
                    crate::compat::drm::runtime::worker::yield_now();
                }
            }
            Err(error) => {
                if error != GpuError::NotAvailable && logged != Some(GpuError::NotAvailable) {
                    log::error!("VirtGPU context cleanup unavailable: errno {error}");
                    logged = Some(GpuError::NotAvailable);
                }
                if crate::compat::drm::runtime::worker::sleep_ns(1_000_000).is_err() {
                    crate::compat::drm::runtime::worker::yield_now();
                }
            }
        }
    }
}

pub(in crate::compat::drm) fn handle(
    current: &UserTaskRef,
    open: &Client,
    cmd: u32,
    payload: &mut [u8],
) -> Result<(), i32> {
    match cmd {
        DRM_IOCTL_VIRTGPU_GETPARAM => getparam(
            current,
            &private_for_open(&open.core)?.gpu()?.render,
            record(payload)?,
        ),
        DRM_IOCTL_VIRTGPU_GET_CAPS => get_caps(
            current,
            &private_for_open(&open.core)?.gpu()?.render,
            record(payload)?,
        ),
        DRM_IOCTL_VIRTGPU_CONTEXT_INIT => context_init(current, open, record(payload)?),
        DRM_IOCTL_VIRTGPU_RESOURCE_CREATE => resource_create(open, record(payload)?),
        DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB => blob_create(current, open, record(payload)?),
        DRM_IOCTL_VIRTGPU_RESOURCE_INFO => resource_info(open, record(payload)?),
        DRM_IOCTL_VIRTGPU_MAP => map(open, record(payload)?),
        DRM_IOCTL_VIRTGPU_TRANSFER_TO_HOST => transfer(open, record(payload)?, true),
        DRM_IOCTL_VIRTGPU_TRANSFER_FROM_HOST => transfer(open, record(payload)?, false),
        DRM_IOCTL_VIRTGPU_WAIT => wait(&open.core, record(payload)?),
        DRM_IOCTL_VIRTGPU_EXECBUFFER => execbuffer(current, open, record(payload)?),
        _ => Err(NEG_EINVAL),
    }
}

// Copy only the known prefix of each extended record. The MM guard never
// crosses a wait, GPU submission or device lock.
fn read_array<T: bytemuck::Pod + Default>(
    current: &UserTaskRef,
    address: u64,
    count: u32,
    limit: usize,
    stride: usize,
) -> Result<Vec<T>, i32> {
    let count = count as usize;
    if count == 0 {
        return Ok(Vec::new());
    }
    if count > limit || stride < size_of::<T>() {
        return Err(NEG_EINVAL);
    }
    if address == 0 {
        return Err(NEG_EFAULT);
    }
    let mut values = Vec::new();
    values.try_reserve_exact(count).map_err(|_| NEG_ENOMEM)?;
    values.resize(count, T::default());
    let mm = current
        .as_thread()
        .proc_data
        .pin_aspace()
        .map_err(|_| NEG_EFAULT)?;
    if stride == size_of::<T>() {
        if !user_memory::read(&mm, address as usize, bytemuck::cast_slice_mut(&mut values)) {
            return Err(NEG_EFAULT);
        }
    } else {
        for (index, value) in values.iter_mut().enumerate() {
            let offset = index
                .checked_mul(stride)
                .and_then(|n| address.checked_add(n as u64))
                .ok_or(NEG_EINVAL)?;
            if !user_memory::read(&mm, offset as usize, bytemuck::bytes_of_mut(value)) {
                return Err(NEG_EFAULT);
            }
        }
    }
    Ok(values)
}

fn write_output(current: &UserTaskRef, address: u64, bytes: &[u8]) -> Result<(), i32> {
    if address == 0 || bytes.is_empty() {
        return Err(NEG_EFAULT);
    }
    let mm = current
        .as_thread()
        .proc_data
        .pin_aspace()
        .map_err(|_| NEG_EFAULT)?;
    user_memory::write(&mm, address as usize, bytes)
        .then_some(())
        .ok_or(NEG_EFAULT)
}

fn supported_capset(
    render: &RenderSession,
    id: u32,
    version: u32,
) -> Result<ax_graphics::render::CapsetInfo, i32> {
    if !render
        .capabilities()
        .map_err(gem::gpu_error_to_errno)?
        .supports_3d
    {
        return Err(NEG_EOPNOTSUPP);
    }
    for index in 0..MAX_CAPSET_ENUM {
        match with_virgl(render, |virgl| virgl.capset_info(index)) {
            Ok(info) if info.id == id && info.max_version >= version => return Ok(info),
            Ok(_) => {}
            Err(_) => break,
        }
    }
    Err(NEG_EINVAL)
}

fn getparam(
    current: &UserTaskRef,
    render: &RenderSession,
    request: &DrmVirtgpuGetparam,
) -> Result<(), i32> {
    let caps = render.capabilities().map_err(gem::gpu_error_to_errno)?;
    // Linux `virtgpu_getparam_ioctl()` writes an `int` through this user
    // pointer, even though the pointer itself is carried in a `u64` field.
    // Writing eight bytes here corrupts the adjacent userspace object for
    // callers that provide the upstream `int *` buffer.
    let value: u32 = match request.param {
        VIRTGPU_PARAM_3D_FEATURES => u32::from(caps.supports_3d),
        VIRTGPU_PARAM_CAPSET_QUERY_FIX => 1,
        VIRTGPU_PARAM_RESOURCE_BLOB => u32::from(caps.supports_blob),
        VIRTGPU_PARAM_HOST_VISIBLE => u32::from(
            caps.supports_blob
                && caps.supports_context_init
                && with_virgl(render, |virgl| Ok(virgl.host_memory_region().is_some()))
                    .unwrap_or(false),
        ),
        VIRTGPU_PARAM_CROSS_DEVICE => 0,
        VIRTGPU_PARAM_CONTEXT_INIT => u32::from(caps.supports_context_init),
        VIRTGPU_PARAM_SUPPORTED_CAPSET_IDS => {
            if !caps.supports_3d {
                0
            } else {
                let mut mask = 0u64;
                for index in 0..MAX_CAPSET_ENUM {
                    let Ok(info) = with_virgl(render, |virgl| virgl.capset_info(index)) else {
                        break;
                    };
                    if info.id < u64::BITS {
                        mask |= 1u64 << info.id;
                    }
                }
                // Match the upstream `int value` temporary/copy size.
                mask as u32
            }
        }
        _ => return Err(NEG_EINVAL),
    };

    write_output(current, request.value, bytemuck::bytes_of(&value))
}

fn get_caps(
    current: &UserTaskRef,
    render: &RenderSession,
    request: &DrmVirtgpuGetCaps,
) -> Result<(), i32> {
    if request.size == 0 {
        return Err(NEG_EINVAL);
    }
    if request.addr == 0 {
        return Err(NEG_EFAULT);
    }

    let info = supported_capset(render, request.cap_set_id, request.cap_set_ver)?;
    let contents = with_virgl(render, |virgl| {
        virgl.capset(request.cap_set_id, request.cap_set_ver, info.max_size)
    })?;
    let copy_len = (request.size as usize).min(contents.len());
    write_output(current, request.addr, &contents[..copy_len])
}

fn context_init(
    current: &UserTaskRef,
    open: &Client,
    request: &DrmVirtgpuContextInit,
) -> Result<(), i32> {
    let render = &private_for_open(&open.core)?.gpu()?.render;
    let caps = render.capabilities().map_err(gem::gpu_error_to_errno)?;
    if !caps.supports_context_init || !caps.supports_3d {
        return Err(NEG_EINVAL);
    }
    let params = read_array(
        current,
        request.ctx_set_params,
        request.num_params,
        3,
        size_of::<DrmVirtgpuContextSetParam>(),
    )?;
    let config = ContextConfig::parse(&params)?;
    // Venus advertises capset version 0; max_version is not a requirement to
    // support version 1. Probe the version-independent capset ID here.
    if supported_capset(render, config.capset_id, 0).is_err() {
        return Err(NEG_EINVAL);
    }

    create_context(open.core.as_ptr(), render, config, true).map(|_| ())
}

fn publish_resource(
    open: &Client,
    render: &RenderSession,
    info: gem::VirglObjectInfo,
) -> Result<u32, i32> {
    let file = open.core.as_ptr();
    let context = info.context;
    let resource = info.resource;
    let pin = gem::create_virgl_object(&open.core, render, info)?;
    open.core.publish_handle(&pin, || {
        if let Some(context) = context {
            attach_resource(file, render, context, resource, pin.as_ptr())?;
        }
        Ok(())
    })
}

fn resource_create(open: &Client, request: &mut DrmVirtgpuResourceCreate) -> Result<(), i32> {
    let render = &private_for_open(&open.core)?.gpu()?.render;
    if !render.capabilities().is_ok_and(|caps| caps.supports_3d) {
        return Err(NEG_EOPNOTSUPP);
    }

    let context = ensure_context(open.core.as_ptr(), render)?;
    let size = blob_gem_size(
        VIRTGPU_BLOB_MEM_GUEST,
        u64::from(request.size).max(PAGE_SIZE as u64),
    )?;
    let mapping = render
        .allocate_mappable_backing(NonZeroUsize::new(size).ok_or(NEG_EINVAL)?)
        .map_err(gem::gpu_error_to_errno)?;
    let backing = mapping.dma_mapping();
    let desc = Resource3d {
        target: request.target,
        format: request.format,
        bind: request.bind,
        width: request.width,
        height: request.height,
        depth: request.depth,
        array_size: request.array_size,
        last_level: request.last_level,
        samples: request.nr_samples,
        flags: request.flags,
    };
    let (resource, id) = with_virgl(render, |virgl| {
        let resource = virgl.create_resource_3d(desc, Some(backing.clone()))?;
        virgl.ctrl_notify();
        Ok((resource, virgl.command_resource_id(resource)))
    })?;
    let id = id.map_err(|error| {
        gem::retire(render, resource, None);
        gem::gpu_error_to_errno(error)
    })?;
    let handle = publish_resource(
        open,
        render,
        gem::VirglObjectInfo {
            size,
            mapping: Some(mapping),
            host_mapping: None,
            backing: Some(backing),
            resource,
            resource_3d: Some(desc),
            context: Some(context),
            resource_id: id,
            blob_mem: 0,
            blob_flags: 0,
            is_blob: false,
            initialization: None,
        },
    )?;
    request.bo_handle = handle;
    request.res_handle = id;
    request.size = size.min(u32::MAX as usize) as u32;

    Ok(())
}

fn resource_info(open: &Client, request: &mut DrmVirtgpuResourceInfo) -> Result<(), i32> {
    let pin = GemPin::lookup(&open.core, request.bo_handle).ok_or(NEG_ENOENT)?;
    let (_, _, resource_id, size, blob_mem, _) =
        gem::virgl_resource_info(pin.as_ptr()).ok_or(NEG_EINVAL)?;
    request.res_handle = resource_id;
    request.size = size.min(u32::MAX as usize) as u32;
    request.blob_mem = blob_mem;

    Ok(())
}

fn map(open: &Client, request: &mut DrmVirtgpuMap) -> Result<(), i32> {
    request.offset = gem::map_offset(&open.core, request.handle, NEG_EOPNOTSUPP)?;
    Ok(())
}

fn transfer(open: &Client, request: &DrmVirtgpu3dTransferToHost, to_host: bool) -> Result<(), i32> {
    let render = &private_for_open(&open.core)?.gpu()?.render;
    let file = open.core.as_ptr();
    let pin = GemPin::lookup(&open.core, request.bo_handle).ok_or(NEG_ENOENT)?;
    let obj = pin.as_ptr();
    let (resource, ..) = gem::virgl_resource_info(obj).ok_or(NEG_EINVAL)?;
    let context = ensure_context(file, render)?;
    attach_resource(file, render, context, resource, obj)?;
    let transfer = Transfer3d {
        resource,
        context,
        box_: TransferBox {
            x: request.box_.x,
            y: request.box_.y,
            z: request.box_.z,
            width: request.box_.w,
            height: request.box_.h,
            depth: request.box_.d,
        },
        offset: request.offset as u64,
        level: request.level,
        stride: request.stride,
        layer_stride: request.layer_stride,
    };
    let usage = if to_host {
        DMA_RESV_USAGE_READ
    } else {
        DMA_RESV_USAGE_WRITE as u32
    };
    submit_reserved(
        render,
        RenderDependencies::Transfer(&pin, usage),
        |virgl, completion| {
            *completion = Some(if to_host {
                virgl.transfer_to_host(transfer)?
            } else {
                virgl.transfer_from_host(transfer)?
            });
            Ok(())
        },
    )
    .map(|_| ())
}

pub(in crate::compat::drm) fn wait(open: &OpenFile, request: &DrmVirtgpu3dWait) -> Result<(), i32> {
    private_for_open(open)?.gpu()?;
    if request.flags & !VIRTGPU_WAIT_NOWAIT != 0 {
        return Err(NEG_EINVAL);
    }

    let pin = GemPin::lookup(open, request.handle).ok_or(NEG_ENOENT)?;
    // SAFETY: The lookup pin owns the object and its reservation.
    let resv = unsafe { (*pin.as_ptr()).resv.as_ref() }.ok_or(NEG_EINVAL)?;
    wait_reservation(resv, request.flags & VIRTGPU_WAIT_NOWAIT != 0)
}

fn wait_reservation(resv: &DmaResv, nowait: bool) -> Result<(), i32> {
    let ticks = if nowait {
        0
    } else {
        ax_graphics::GPU_WAIT_TIMEOUT.as_secs() as i64 * i64::from(CONFIG_HZ)
    };
    if resv.wait_timeout(DMA_RESV_USAGE_READ, ticks)? {
        Ok(())
    } else {
        Err(if nowait { NEG_EBUSY } else { NEG_ETIME })
    }
}

// Guest-backed blobs consume kernel DMA memory. Host-only blobs consume no
// guest backing; mappable ones are separately bounded by the negotiated BAR.
fn blob_gem_size(memory: u32, size: u64) -> Result<usize, i32> {
    usize::try_from(size)
        .ok()
        .and_then(|size| size.checked_add(PAGE_SIZE - 1))
        .map(|size| size & !(PAGE_SIZE - 1))
        .filter(|size| {
            *size != 0 && (memory == VIRTGPU_BLOB_MEM_HOST3D || *size <= MAX_RESOURCE_SIZE)
        })
        .ok_or(NEG_EINVAL)
}

fn blob_create(
    current: &UserTaskRef,
    open: &Client,
    request: &mut DrmVirtgpuResourceCreateBlob,
) -> Result<(), i32> {
    let owner = private_for_open(&open.core)?.gpu()?;
    let render = &owner.render;
    let file = open.core.as_ptr();
    if !render.capabilities().is_ok_and(|caps| caps.supports_blob) {
        return Err(NEG_EOPNOTSUPP);
    }

    let size = blob_gem_size(request.blob_mem, request.size)?;
    let known_flags = VIRTGPU_BLOB_FLAG_USE_MAPPABLE
        | VIRTGPU_BLOB_FLAG_USE_SHAREABLE
        | VIRTGPU_BLOB_FLAG_USE_CROSS_DEVICE;
    if request.blob_flags & !known_flags != 0
        || request.blob_flags & VIRTGPU_BLOB_FLAG_USE_CROSS_DEVICE != 0
        || request.blob_hints & !DRM_VIRTGPU_BLOB_FLAG_HINT_DEFER_MAPPING != 0
    {
        return Err(NEG_EINVAL);
    }
    if request.cmd_size as usize > MAX_COMMAND || (request.cmd_size != 0 && request.cmd == 0) {
        return Err(NEG_EINVAL);
    }

    let commands = read_array::<u8>(current, request.cmd, request.cmd_size, MAX_COMMAND, 1)?;
    let needs_context = matches!(
        request.blob_mem,
        VIRTGPU_BLOB_MEM_HOST3D | VIRTGPU_BLOB_MEM_HOST3D_GUEST
    );
    if !matches!(
        request.blob_mem,
        VIRTGPU_BLOB_MEM_GUEST | VIRTGPU_BLOB_MEM_HOST3D | VIRTGPU_BLOB_MEM_HOST3D_GUEST
    ) {
        return Err(NEG_EINVAL);
    }
    let context = if needs_context {
        Some(ensure_context(file, render)?)
    } else {
        context(file).ok().flatten()
    };
    let host_layout = if request.blob_mem == VIRTGPU_BLOB_MEM_HOST3D
        && request.blob_flags & VIRTGPU_BLOB_FLAG_USE_MAPPABLE != 0
    {
        Some(super::host_blob::Layout::new(
            render,
            &owner.bar_slots,
            request.size,
        )?)
    } else {
        None
    };
    let (mapping, backing) = if request.blob_mem == VIRTGPU_BLOB_MEM_GUEST
        || request.blob_mem == VIRTGPU_BLOB_MEM_HOST3D_GUEST
    {
        let Some(nonzero) = NonZeroUsize::new(size) else {
            return Err(NEG_EINVAL);
        };

        let mapping = render
            .allocate_mappable_backing(nonzero)
            .map_err(gem::gpu_error_to_errno)?;
        let backing = mapping.dma_mapping();
        (Some(mapping), Some(backing))
    } else {
        (None, None)
    };
    let descriptor = BlobDescriptor {
        memory: request.blob_mem,
        flags: request.blob_flags,
        // The BAR offset may require coarser alignment than the exported
        // host allocation. Only the guest mapping length belongs on the wire.
        size: if host_layout.is_some() {
            size as u64
        } else {
            request.size
        },
        id: request.blob_id,
    };
    let create = |virgl: &mut dyn VirtGpuRender, completion: &mut Option<Completion>| {
        let resource =
            virgl.create_blob(context, descriptor, backing.clone(), &commands, completion)?;
        Ok((resource, virgl.command_resource_id(resource)))
    };
    let ((resource, resource_id), initialization) = if commands.is_empty() {
        let created = with_virgl(render, |virgl| {
            let result = create(virgl, &mut None);
            virgl.ctrl_notify();
            result
        })?;
        (created, None)
    } else {
        // SAFETY: The active ioctl retains the file and its private owner.
        let private = unsafe { file_private(file) }?;
        let (created, fence) =
            submit_reserved(render, RenderDependencies::Context(private, &[]), create)?;
        (created, Some(fence))
    };
    let resource_id = resource_id.map_err(|error| {
        gem::retire(render, resource, None);
        gem::gpu_error_to_errno(error)
    })?;
    // Mapping failure consumes the newly created device resource.
    let host_mapping = host_layout
        .as_ref()
        .map(|layout| layout.map(resource))
        .transpose()?;
    let handle = publish_resource(
        open,
        render,
        gem::VirglObjectInfo {
            size,
            mapping,
            host_mapping,
            backing,
            resource,
            resource_3d: None,
            context,
            resource_id,
            blob_mem: request.blob_mem,
            blob_flags: request.blob_flags,
            is_blob: true,
            initialization,
        },
    )?;
    request.bo_handle = handle;
    request.res_handle = resource_id;
    Ok(())
}

fn execbuffer(
    current: &UserTaskRef,
    open: &Client,
    request: &mut DrmVirtgpuExecbuffer,
) -> Result<(), i32> {
    let render = &private_for_open(&open.core)?.gpu()?.render;
    let file = open.core.as_ptr();
    if request.flags & !VIRTGPU_EXECBUF_FLAGS != 0
        || request.size as usize > MAX_COMMAND
        || request.num_bo_handles as usize > MAX_HANDLES
        || (request.size != 0 && request.command == 0)
        || (request.num_bo_handles != 0 && request.bo_handles == 0)
        || (request.flags & VIRTGPU_EXECBUF_FENCE_FD_IN != 0 && request.fence_fd < 0)
    {
        return Err(NEG_EINVAL);
    }
    if !render.capabilities().is_ok_and(|caps| caps.supports_3d) {
        return Err(NEG_EOPNOTSUPP);
    }
    if (request.num_in_syncobjs != 0 || request.num_out_syncobjs != 0)
        && (request.syncobj_stride as usize) < size_of::<DrmVirtgpuExecbufferSyncobj>()
    {
        return Err(NEG_EINVAL);
    }
    let context = ensure_context(file, render)?;
    let (capset_id, num_rings) = {
        // SAFETY: The ioctl retains the live file and private allocation.
        let private = unsafe { file_private(file) }?;
        let state = private.state.lock();
        (state.context_init, state.num_rings)
    };
    let ring = if request.flags & VIRTGPU_EXECBUF_RING_IDX != 0 {
        if request.ring_idx >= num_rings {
            return Err(NEG_EINVAL);
        }
        Some(request.ring_idx as u8)
    } else if capset_id == 4 {
        Some(0) // Venus can kick commands resident in its shared ring.
    } else {
        None
    };
    if request.size == 0 && capset_id != 4 {
        return Err(NEG_EINVAL);
    }
    if request.flags & VIRTGPU_EXECBUF_FENCE_FD_IN != 0 {
        FenceRef::from_sync_file(request.fence_fd)?.wait()?;
    }

    let command = read_array::<u8>(current, request.command, request.size, MAX_COMMAND, 1)?;
    let handles = read_array::<u32>(
        current,
        request.bo_handles,
        request.num_bo_handles,
        MAX_HANDLES,
        size_of::<u32>(),
    )?;
    wait_input_syncobjs(current, open, request)?;
    let outputs = collect_output_syncobjs(current, open, request)?;
    let mut resources = Vec::new();
    resources
        .try_reserve_exact(handles.len())
        .map_err(|_| NEG_ENOMEM)?;
    for handle in handles {
        let pin = GemPin::lookup(&open.core, handle).ok_or(NEG_ENOENT)?;
        let (resource, ..) = gem::virgl_resource_info(pin.as_ptr()).ok_or(NEG_EINVAL)?;
        resources.push((pin, resource));
    }
    // Validate all input objects and reserve the output before touching the GPU.
    let slot = (request.flags & VIRTGPU_EXECBUF_FENCE_FD_OUT != 0)
        .then(|| reserve_fd(linux_raw_sys::general::O_CLOEXEC as i32))
        .transpose()?;
    for (object, resource) in &resources {
        attach_resource(file, render, context, *resource, object.as_ptr())?;
    }
    // SAFETY: The active ioctl retains the file and its private owner.
    let private = unsafe { file_private(file) }?;
    let (_, fence) = submit_reserved(
        render,
        RenderDependencies::Context(private, &resources),
        |virgl, completion| {
            *completion = Some(if let Some(ring) = ring {
                virgl.submit_ring(context, &command, ring)?
            } else {
                virgl.submit(context, &command)?
            });
            Ok(())
        },
    )?;

    let mut publication = Ok(());
    for output in outputs {
        publication = publication.and(output.object.submit(fence.clone(), output.point));
    }
    publication?;
    if let Some(slot) = slot {
        request.fence_fd = fence.install(slot).ok_or(NEG_ENOMEM)?;
    }
    Ok(())
}

fn wait_input_syncobjs(
    current: &UserTaskRef,
    open: &Client,
    request: &DrmVirtgpuExecbuffer,
) -> Result<(), i32> {
    let descriptors = read_array::<DrmVirtgpuExecbufferSyncobj>(
        current,
        request.in_syncobjs,
        request.num_in_syncobjs,
        MAX_HANDLES,
        request.syncobj_stride as usize,
    )?;
    for descriptor in descriptors {
        if descriptor.flags & !VIRTGPU_EXECBUF_SYNCOBJ_FLAGS != 0 {
            return Err(NEG_EINVAL);
        }
        let object = open.syncobjs.lookup(descriptor.handle)?;
        object.wait_input(
            descriptor.point,
            descriptor.flags & VIRTGPU_EXECBUF_SYNCOBJ_RESET != 0,
        )?;
    }
    Ok(())
}

fn collect_output_syncobjs(
    current: &UserTaskRef,
    open: &Client,
    request: &DrmVirtgpuExecbuffer,
) -> Result<Vec<ExecOutputSyncobj>, i32> {
    let descriptors = read_array::<DrmVirtgpuExecbufferSyncobj>(
        current,
        request.out_syncobjs,
        request.num_out_syncobjs,
        MAX_HANDLES,
        request.syncobj_stride as usize,
    )?;
    let mut output = Vec::new();
    output
        .try_reserve_exact(descriptors.len())
        .map_err(|_| NEG_ENOMEM)?;
    for descriptor in descriptors {
        if descriptor.flags != 0 {
            return Err(NEG_EINVAL);
        }
        let object = open.syncobjs.lookup(descriptor.handle)?;
        output.push(ExecOutputSyncobj {
            object,
            point: descriptor.point,
        });
    }
    Ok(output)
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use super::*;

    #[test]
    fn wait_requires_earlier_unsignaled_gem_dependencies() {
        use core::{ffi::c_long, sync::atomic::AtomicUsize};

        use crate::compat::drm::{
            runtime::types::{DmaFence, DmaFenceOps},
            sync::dma_fence::{dma_fence_context_alloc, dma_fence_init, dma_fence_signal},
        };

        static WAITED: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "C" fn wait_for_a(_: *mut DmaFence, _: bool, _: c_long) -> c_long {
            WAITED.fetch_add(1, Ordering::Relaxed);
            0 // First dependency is still in flight at the deadline.
        }
        static OPS: DmaFenceOps = DmaFenceOps {
            get_driver_name: None,
            get_timeline_name: None,
            enable_signaling: None,
            signaled: None,
            wait: Some(wait_for_a),
            release: None,
            set_deadline: None,
        };

        // SAFETY: Both fences remain live on the stack until the reservation
        // and all snapshots have relinquished their references.
        unsafe {
            let mut a: DmaFence = core::mem::zeroed();
            let mut b: DmaFence = core::mem::zeroed();
            let resv = DmaResv::default();
            dma_fence_init(&mut a, &OPS, ptr::null_mut(), dma_fence_context_alloc(1), 1);
            dma_fence_init(&mut b, &OPS, ptr::null_mut(), dma_fence_context_alloc(1), 1);
            resv.add(&mut a, DMA_RESV_USAGE_WRITE as u32).unwrap();
            resv.add(&mut b, DMA_RESV_USAGE_WRITE as u32).unwrap();
            dma_fence_signal(&mut b);
            assert_eq!(wait_reservation(&resv, true), Err(NEG_EBUSY));
            assert_eq!(WAITED.load(Ordering::Relaxed), 0);
            assert_eq!(wait_reservation(&resv, false), Err(NEG_ETIME));
            assert_eq!(WAITED.load(Ordering::Relaxed), 1);
            dma_fence_signal(&mut a);
            assert_eq!(wait_reservation(&resv, true), Ok(()));
            assert_eq!(wait_reservation(&resv, false), Ok(()));
            assert_eq!(WAITED.load(Ordering::Relaxed), 1);
        }
    }

    #[test]
    fn host_only_blobs_do_not_consume_the_guest_backing_budget() {
        let large_host_allocation = MAX_RESOURCE_SIZE as u64 + PAGE_SIZE as u64;
        assert_eq!(
            blob_gem_size(VIRTGPU_BLOB_MEM_HOST3D, large_host_allocation),
            Ok(large_host_allocation as usize)
        );
        for memory in [VIRTGPU_BLOB_MEM_GUEST, VIRTGPU_BLOB_MEM_HOST3D_GUEST] {
            assert_eq!(
                blob_gem_size(memory, large_host_allocation),
                Err(NEG_EINVAL)
            );
            assert_eq!(blob_gem_size(memory, PAGE_SIZE as u64 - 1), Ok(PAGE_SIZE));
        }
        assert_eq!(blob_gem_size(VIRTGPU_BLOB_MEM_HOST3D, 0), Err(NEG_EINVAL));
        assert_eq!(
            blob_gem_size(VIRTGPU_BLOB_MEM_HOST3D, u64::MAX),
            Err(NEG_EINVAL)
        );
    }

    #[test]
    fn file_local_handle_counts_release_keepalives_independently() {
        // SAFETY: These C-shaped records start zeroed; all refcount and
        // per-file private state is initialized before the hooks use it.
        unsafe {
            let mut object = DrmGemObject::default();
            crate::compat::drm::runtime::memory::kref_init(ptr::addr_of_mut!(object.refcount));
            let mut first = DrmFile::default();
            let mut second = DrmFile::default();
            assert_eq!(open(ptr::null_mut(), &mut first), 0);
            assert_eq!(open(ptr::null_mut(), &mut second), 0);
            for _ in 0..32 {
                assert_eq!(gem_open(&mut object, &mut first), 0);
                assert_eq!(gem_open(&mut object, &mut first), 0);
                assert_eq!(gem_open(&mut object, &mut second), 0);
                assert_eq!(
                    crate::compat::drm::runtime::memory::kref_read(&object.refcount),
                    3
                );
                assert!(!close_handle(file_private(&first).unwrap(), &mut object));
                assert_eq!(
                    crate::compat::drm::runtime::memory::kref_read(&object.refcount),
                    3
                );
                assert!(!close_handle(file_private(&second).unwrap(), &mut object));
                assert_eq!(
                    crate::compat::drm::runtime::memory::kref_read(&object.refcount),
                    2
                );
                assert!(!close_handle(file_private(&first).unwrap(), &mut object));
                assert_eq!(
                    crate::compat::drm::runtime::memory::kref_read(&object.refcount),
                    1
                );
            }
            // All local keepalives are gone; no context/device was created in
            // this hosted ownership test. Native detach is exercised by the
            // repeated-resource QEMU application, not by a fake GPU runtime.
            for file in [&mut first, &mut second] {
                let private = file.driver_priv.cast::<FilePrivate>();
                assert!((*private).state.lock().attached.is_empty());
                postclose(ptr::null_mut(), file);
                assert!(file.driver_priv.is_null());
            }
        }
    }

    #[test]
    fn context_rings_validate_the_declared_ring_namespace() {
        let mut params = [
            DrmVirtgpuContextSetParam {
                param: VIRTGPU_CONTEXT_PARAM_CAPSET_ID,
                value: 4,
            },
            DrmVirtgpuContextSetParam {
                param: VIRTGPU_CONTEXT_PARAM_NUM_RINGS,
                value: 64,
            },
            DrmVirtgpuContextSetParam {
                param: VIRTGPU_CONTEXT_PARAM_POLL_RINGS_MASK,
                value: 1 << 63,
            },
        ];
        let config = ContextConfig::parse(&params).unwrap();
        assert_eq!((config.capset_id, config.num_rings), (4, 64));
        params[1].value = 63;
        assert!(ContextConfig::parse(&params).is_err());
        params[2].value = 1;
        assert!(ContextConfig::parse(&params).is_ok());
        params[1].value = 0;
        assert!(ContextConfig::parse(&params).is_err());
        params[1] = params[0];
        assert!(ContextConfig::parse(&params).is_err());
    }
}
