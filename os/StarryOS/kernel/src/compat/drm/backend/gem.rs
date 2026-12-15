// SPDX-License-Identifier: MIT
// Copyright 2026 The TGOSKits contributors.
//! GEM objects whose actual storage is owned by the registered RDIF GPU.

use alloc::{boxed::Box, sync::Arc};
use core::{ffi::c_void, mem::size_of, num::NonZeroUsize, ptr};

use ax_graphics::{
    MappableBacking,
    render::{
        Backing, BufferDescriptor, BufferHandle, Completion, DmaDomainId, DmaSegment, GpuError,
        PixelFormat, Resource3d,
    },
};
use drm_kapi::{
    config::{GFP_KERNEL, PAGE_SIZE, err_ptr},
    memory::{kfree, kzalloc},
};
use kdrm_core::{
    drm_device_types::DrmDevice,
    drm_file_types::DrmFile,
    drm_fourcc_types::DrmFormatInfo,
    drm_fourcc_upstream::drm_format_info_min_pitch,
    drm_framebuffer_types::{DrmFramebuffer, DrmFramebufferFuncs},
    drm_framebuffer_upstream::{drm_framebuffer_init, drm_framebuffer_put},
    drm_gem_framebuffer_helper_upstream::{
        drm_gem_fb_create_handle, drm_gem_fb_destroy, drm_helper_mode_fill_fb_struct,
    },
    drm_gem_types::{DrmGemObject, DrmGemObjectFuncs},
    drm_gem_upstream::{
        drm_gem_dumb_map_offset, drm_gem_handle_create, drm_gem_object_init, drm_gem_object_lookup,
        drm_gem_object_put, drm_gem_object_release,
    },
    drm_plane_upstream::drm_any_plane_has_format,
    drm_prime_upstream::{
        DmaBuf, DmaBufAttachment, MappedSegments, drm_gem_prime_export, drm_prime_gem_destroy,
    },
};
use linux_drm_uapi::uapi_drm_mode_types::{DrmModeCreateDumb, DrmModeFbCmd2};

const NEG_EINVAL: i32 = -drm_kapi::config::EINVAL;
const NEG_ENOENT: i32 = -drm_kapi::config::ENOENT;
const NEG_ENODEV: i32 = -drm_kapi::config::ENODEV;
const NEG_ENOMEM: i32 = -drm_kapi::config::ENOMEM;
const NEG_EIO: i32 = -drm_kapi::config::EIO;
const NEG_EOPNOTSUPP: i32 = -drm_kapi::config::EOPNOTSUPP;
const MAX_DIMENSION: u32 = 8192;
const MAX_BUFFER_SIZE: usize = 256 * 1024 * 1024;

struct SyncGemFuncs(DrmGemObjectFuncs);

// SAFETY: The callback table and its function pointers are immutable static
// data. DRM invokes callbacks according to each object's refcount/lifecycle.
unsafe impl Sync for SyncGemFuncs {}

static GEM_FUNCS: SyncGemFuncs = SyncGemFuncs(DrmGemObjectFuncs {
    free: Some(gem_free),
    open: Some(crate::compat::drm::backend::virtgpu::gem_open),
    close: Some(crate::compat::drm::backend::virtgpu::gem_close),
    print_info: None,
    export: Some(gem_export),
    pin: None,
    unpin: None,
    map_dma: Some(gem_map_dma),
    vmap: None,
    vunmap: None,
    mmap: None,
    evict: None,
    status: None,
    rss: None,
    vm_ops: ptr::null_mut(),
});

#[repr(C)]
struct AxFramebuffer {
    base: DrmFramebuffer,
    scanout_resource: Option<BufferHandle>,
}

const _: () = assert!(core::mem::offset_of!(AxFramebuffer, base) == 0);

struct SyncFramebufferFuncs(DrmFramebufferFuncs);

// SAFETY: The framebuffer callbacks and their function pointers are immutable
// static data. DRM invokes them according to each framebuffer's refcount.
unsafe impl Sync for SyncFramebufferFuncs {}

static AX_FRAMEBUFFER_FUNCS: SyncFramebufferFuncs = SyncFramebufferFuncs(DrmFramebufferFuncs {
    destroy: Some(ax_framebuffer_destroy),
    create_handle: Some(drm_gem_fb_create_handle),
    dirty: Some(ax_framebuffer_dirtyfb),
});

/// The core owns the reference count. Only GEM_FUNCS objects have this layout.
#[repr(C)]
struct GemAllocation {
    base: DrmGemObject,
    private: ObjectPrivate,
}

struct ObjectPrivate {
    state: spin::Mutex<ObjectState>,
}

struct ObjectState {
    size: usize,
    width: u32,
    height: u32,
    stride: u32,
    format: Option<PixelFormat>,
    mapping: Option<Arc<MappableBacking>>,
    host_mapping: Option<super::host_blob::HostMapping>,
    backing: Option<Arc<dyn Backing>>,
    resource: Option<BufferHandle>,
    resource_3d: Option<Resource3d>,
    context: Option<ax_graphics::render::ContextHandle>,
    last_completion: Option<Completion>,
    resource_id: u32,
    blob_mem: u32,
    blob_flags: u32,
    is_blob: bool,
}

impl ObjectState {
    fn new(size: usize) -> Self {
        Self {
            size,
            width: 0,
            height: 0,
            stride: 0,
            format: None,
            mapping: None,
            host_mapping: None,
            backing: None,
            resource: None,
            resource_3d: None,
            context: None,
            last_completion: None,
            resource_id: 0,
            blob_mem: 0,
            blob_flags: 0,
            is_blob: false,
        }
    }
}

impl Drop for ObjectState {
    fn drop(&mut self) {
        if let Some(resource) = self.resource.take() {
            let guard = self
                .host_mapping
                .take()
                .map(|mapping| mapping.into_reservation());
            retire(resource, guard);
        }
    }
}

/// # Safety
/// The caller pins the object throughout the borrow.
unsafe fn private_from_object<'a>(obj: *mut DrmGemObject) -> Option<&'a ObjectPrivate> {
    // SAFETY: Only allocate_gem_object installs this table. The private
    // field is initialized before publication and lives until the last put.
    unsafe {
        if obj.is_null() || !ptr::eq((*obj).funcs, ptr::addr_of!(GEM_FUNCS.0)) {
            return None;
        }
        Some(&(*obj.cast::<GemAllocation>()).private)
    }
}

/// # Safety
/// The device must be live. A successful import takes ownership of the
/// attachment mapping. On failure the PRIME caller still owns that mapping.
unsafe fn allocate_gem_object(
    dev: *mut DrmDevice,
    size: usize,
    state: ObjectState,
) -> Result<*mut DrmGemObject, i32> {
    let allocation = kzalloc(size_of::<GemAllocation>(), GFP_KERNEL).cast::<GemAllocation>();
    if allocation.is_null() {
        return Err(NEG_ENOMEM);
    }
    let obj = allocation.cast::<DrmGemObject>();
    // SAFETY: The zeroed base is the first field. Initialize private Rust
    // state in place only after the GEM initialization has succeeded.
    unsafe {
        let ret = drm_gem_object_init(dev, obj, size);
        if ret != 0 {
            kfree(allocation.cast::<c_void>());
            return Err(ret);
        }
        ptr::addr_of_mut!((*allocation).private).write(ObjectPrivate {
            state: spin::Mutex::new(state),
        });
        (*obj).funcs = ptr::addr_of!(GEM_FUNCS.0).cast_mut();
    }
    Ok(obj)
}

/// # Safety
///
/// - `file` and `dev` must be live DRM core objects.
/// - `args` must point to a live, writable `DrmModeCreateDumb` struct provided by DRM ioctl handler.
pub(crate) unsafe extern "C" fn dumb_create(
    file: *mut DrmFile,
    dev: *mut DrmDevice,
    args: *mut DrmModeCreateDumb,
) -> i32 {
    if file.is_null() || dev.is_null() || args.is_null() {
        return NEG_EINVAL;
    }
    // SAFETY: The DRM ioctl core passes a kernel copy of the request struct.
    let request = unsafe { &mut *args };
    if request.flags != 0
        || request.width == 0
        || request.height == 0
        || request.width > MAX_DIMENSION
        || request.height > MAX_DIMENSION
    {
        return NEG_EINVAL;
    }
    // Match virtio_gpu_mode_dumb_create: the virtio DRM dumb-buffer ABI only
    // accepts 32 bpp, even though this backend supports other scanout formats
    // through ADDFB2 and PRIME.
    if request.bpp != 32 {
        return NEG_EINVAL;
    }
    let format = PixelFormat::Xrgb8888;
    let bytes_per_pixel = format.bytes_per_pixel() as u32;
    let Some(stride) = request.width.checked_mul(bytes_per_pixel) else {
        return NEG_EINVAL;
    };
    let Some(raw_size) = (stride as usize).checked_mul(request.height as usize) else {
        return NEG_EINVAL;
    };
    let Some(size) = raw_size
        .checked_add(PAGE_SIZE - 1)
        .map(|size| size & !(PAGE_SIZE - 1))
        .filter(|size| *size != 0 && *size <= MAX_BUFFER_SIZE)
    else {
        return NEG_EINVAL;
    };
    let Some(nonzero_size) = NonZeroUsize::new(size) else {
        return NEG_EINVAL;
    };
    let mapping = match ax_graphics::allocate_mappable_backing(nonzero_size) {
        Ok(mapping) => mapping,
        Err(error) => return gpu_error_to_errno(error),
    };
    let backing = mapping.backing();
    let resource = match ax_graphics::capabilities() {
        Some(capabilities) if capabilities.supports_image_2d => {
            match ax_graphics::with_gpu(|device| {
                device.create_buffer(
                    BufferDescriptor::Image2d {
                        width: request.width,
                        height: request.height,
                        stride,
                        format,
                    },
                    backing.clone(),
                )
            }) {
                Ok(Ok(handle)) => Some(handle),
                Ok(Err(GpuError::Unsupported)) => None,
                Ok(Err(error)) | Err(error) => return gpu_error_to_errno(error),
            }
        }
        _ => None,
    };
    let mut state = ObjectState::new(size);
    state.width = request.width;
    state.height = request.height;
    state.stride = stride;
    state.format = Some(format);
    state.mapping = Some(mapping);
    state.backing = Some(backing);
    state.resource = resource;
    // SAFETY: `dev` is a live `DrmDevice`; `state` contains initialized fields and Arc references.
    let obj = match unsafe { allocate_gem_object(dev, size, state) } {
        Ok(obj) => obj,
        Err(error) => return error,
    };
    let mut handle = 0;
    // SAFETY: `file` and `obj` are live DRM objects; `handle` is a valid stack pointer.
    let ret = unsafe { drm_gem_handle_create(file, obj, &mut handle) };
    if ret != 0 {
        // SAFETY: Drop the reference created during allocation on handle creation failure.
        unsafe { drm_gem_object_put(obj) };
        return ret;
    }
    // SAFETY: Drop our reference; the newly created handle holds the remaining active reference.
    unsafe { drm_gem_object_put(obj) };
    request.handle = handle;
    request.pitch = stride;
    request.size = size as u64;
    0
}

/// Build the GEM shell for a RDIF-backed VirtGPU resource. Device ownership
/// remains in ax-graphics; this object retains only its RDIF handle and backing.
/// Only RDIF-owned mappable allocations have a corresponding Starry VMA.
/// Imported DMA-BUFs and host-only blobs must not receive a synthetic dumb
/// offset that the mmap adapter cannot back.
///
/// # Safety
///
/// - `file` and `dev` must be live DRM core objects.
/// - `offset` must point to a writable `u64` storage.
pub(crate) unsafe extern "C" fn dumb_map_offset(
    file: *mut DrmFile,
    dev: *mut DrmDevice,
    handle: u32,
    offset: *mut u64,
) -> i32 {
    if file.is_null() || dev.is_null() || offset.is_null() {
        return NEG_EINVAL;
    }
    // SAFETY: `file` is valid; looking up `handle` returns a new reference to `DrmGemObject` if found.
    let object = unsafe { drm_gem_object_lookup(file, handle) };
    if object.is_null() {
        return NEG_ENOENT;
    }
    let mappable = !is_imported(object) && cpu_mapping(object).is_some();
    // SAFETY: Drops the reference obtained from `drm_gem_object_lookup`.
    unsafe { drm_gem_object_put(object) };
    if !mappable {
        return NEG_EINVAL;
    }
    // SAFETY: `file`, `dev`, and `offset` are valid per preconditions; forwards to DRM core helper.
    unsafe { drm_gem_dumb_map_offset(file, dev, handle, offset) }
}

/// Create a framebuffer whose allocation is embedded with its RDIF scanout
/// resource. Imported DMA-BUFs have no resource id until their framebuffer
/// supplies the image dimensions and format required by RESOURCE_CREATE_2D.
///
/// # Safety
///
/// `dev`, `file`, `format`, and `command` must point to live, initialized DRM core structures.
pub(crate) unsafe fn create_framebuffer(
    dev: *mut DrmDevice,
    file: *mut DrmFile,
    format: *const DrmFormatInfo,
    command: *const DrmModeFbCmd2,
    pixel_format: PixelFormat,
) -> *mut DrmFramebuffer {
    if dev.is_null() || file.is_null() || format.is_null() || command.is_null() {
        return err_ptr::<DrmFramebuffer>(NEG_EINVAL);
    }
    let framebuffer = kzalloc(size_of::<AxFramebuffer>(), GFP_KERNEL).cast::<AxFramebuffer>();
    if framebuffer.is_null() {
        return err_ptr::<DrmFramebuffer>(NEG_ENOMEM);
    }
    // SAFETY: `framebuffer` points to newly allocated zeroed memory of size `AxFramebuffer`.
    unsafe { ptr::addr_of_mut!((*framebuffer).scanout_resource).write(None) };
    // SAFETY: `framebuffer` is non-null and valid for writes.
    let base = unsafe { ptr::addr_of_mut!((*framebuffer).base) };
    // SAFETY: Initializes embedded DRM framebuffer struct with validated parameters.
    let ret = unsafe { ax_gem_fb_init(dev, base, file, format, command) };
    if ret != 0 {
        // SAFETY: Free the allocated AxFramebuffer on initialization failure.
        unsafe { kfree(framebuffer.cast::<c_void>()) };
        return err_ptr::<DrmFramebuffer>(ret);
    }

    // The GEM allocation and each framebuffer are separate views. A dumb
    // buffer can back both XRGB and ARGB framebuffers without changing the
    // original resource used by another live framebuffer. Foreign PRIME
    // imports also need a framebuffer-scoped 2D resource.
    // SAFETY: `base` is initialized and `obj[0]` holds the primary plane GEM object.
    let obj = unsafe { (*base).obj[0] };
    let needs_resource = if is_imported(obj) {
        true
    } else {
        // SAFETY: successful ax_gem_fb_init pins this driver's GEM object.
        let Some(private) = (unsafe { private_from_object(obj) }) else {
            // SAFETY: this initialized framebuffer owns all GEM references.
            unsafe { drm_framebuffer_put(base) };
            return err_ptr::<DrmFramebuffer>(NEG_EINVAL);
        };
        let state = private.state.lock();
        // SAFETY: base is fully initialized above and retained in this call.
        let fb = unsafe { &*base };
        state.resource.is_some()
            && state.resource_3d.is_none()
            && !state.is_blob
            && (state.width != fb.width
                || state.height != fb.height
                || state.stride != fb.pitches[0]
                || state.format != Some(pixel_format))
    };
    if needs_resource {
        let resource = match create_framebuffer_scanout_resource(base, pixel_format) {
            Ok(resource) => resource,
            Err(error) => {
                // SAFETY: Release framebuffer references on error.
                unsafe { drm_framebuffer_put(base) };
                return err_ptr::<DrmFramebuffer>(error);
            }
        };
        // SAFETY: `framebuffer` is exclusively owned during initialization.
        unsafe { (*framebuffer).scanout_resource = Some(resource) };
    }
    base
}

/// Device resource a framebuffer scans out: the per-framebuffer 2D resource
/// when one was created, otherwise the GEM object's own resource.
pub(crate) fn framebuffer_handle(framebuffer: *const DrmFramebuffer) -> Option<BufferHandle> {
    if let Some(resource) = framebuffer_scanout_resource(framebuffer) {
        return Some(resource);
    }
    if framebuffer.is_null() {
        return None;
    }
    // SAFETY: `framebuffer` is non-null and points to an `AxFramebuffer`.
    let object = unsafe { (*framebuffer.cast::<AxFramebuffer>()).base.obj[0] };
    // SAFETY: the framebuffer retains the GEM object through this lookup.
    let private = unsafe { private_from_object(object) }?;
    private.state.lock().resource
}

/// Validate host 3D images against resource geometry because their shadow
/// allocations may be smaller. Guest and imported buffers require byte bounds.
///
/// # Safety
///
/// `dev`, `framebuffer`, `file`, `format`, and `command` must point to live, allocated DRM structures.
unsafe fn ax_gem_fb_init(
    dev: *mut DrmDevice,
    framebuffer: *mut DrmFramebuffer,
    file: *mut DrmFile,
    format: *const DrmFormatInfo,
    command: *const DrmModeFbCmd2,
) -> i32 {
    if dev.is_null()
        || framebuffer.is_null()
        || file.is_null()
        || format.is_null()
        || command.is_null()
    {
        return NEG_EINVAL;
    }
    // SAFETY: `format` is non-null and points to a valid `DrmFormatInfo` per caller preconditions.
    let info = unsafe { &*format };
    // SAFETY: `command` is non-null and points to a valid `DrmModeFbCmd2` per caller preconditions.
    let request = unsafe { &*command };
    // SAFETY: `dev` is valid; checks if any plane on the device supports this format.
    if info.num_planes == 0
        || info.num_planes as usize > kdrm_core::drm_framebuffer_types::DRM_FORMAT_MAX_PLANES
        || !unsafe { drm_any_plane_has_format(dev, request.pixel_format, request.modifier[0]) }
    {
        return NEG_EINVAL;
    }
    let num_planes = info.num_planes as usize;
    let mut objects = [ptr::null_mut::<DrmGemObject>(); 4];
    let mut acquired = 0usize;
    let mut error = 0;
    for (plane, object_slot) in objects.iter_mut().enumerate().take(num_planes) {
        let (width, height) = info.plane_size(request.width, request.height, plane);
        // SAFETY: `file` is valid; looks up GEM object handle, returning a new reference if found.
        let object = unsafe { drm_gem_object_lookup(file, request.handles[plane]) };
        if object.is_null() {
            error = -drm_kapi::config::ENOENT;
            break;
        }
        *object_slot = object;
        acquired += 1;
        // SAFETY: `format` is valid and plane index is in bounds.
        let Ok(min_pitch) =
            usize::try_from(unsafe { drm_format_info_min_pitch(format, plane as i32, width) })
        else {
            error = -drm_kapi::config::EOVERFLOW;
            break;
        };
        let Some(required) = (height.saturating_sub(1) as usize)
            .checked_mul(request.pitches[plane] as usize)
            .and_then(|bytes| bytes.checked_add(min_pitch))
            .and_then(|bytes| bytes.checked_add(request.offsets[plane] as usize))
        else {
            error = -drm_kapi::config::EOVERFLOW;
            break;
        };
        if !framebuffer_storage_valid(object, required, width, height) {
            error = NEG_EINVAL;
            break;
        }
    }
    if error != 0 {
        for object in objects.into_iter().take(acquired) {
            // SAFETY: Drops the GEM references acquired during the loop on error.
            unsafe { drm_gem_object_put(object) };
        }
        return error;
    }
    // SAFETY: Fills `framebuffer` struct from format and request parameters.
    unsafe { drm_helper_mode_fill_fb_struct(dev, framebuffer, format, command) };
    for (plane, object) in objects.iter().enumerate().take(num_planes) {
        // SAFETY: `framebuffer` is exclusively owned during initialization; assigns acquired GEM object pointers.
        unsafe { (*framebuffer).obj[plane] = *object };
    }
    // SAFETY: Initializes `framebuffer` with the static vtable `AX_FRAMEBUFFER_FUNCS`.
    let ret =
        unsafe { drm_framebuffer_init(dev, framebuffer, ptr::addr_of!(AX_FRAMEBUFFER_FUNCS.0)) };
    if ret != 0 {
        for object in objects.into_iter().take(num_planes) {
            // SAFETY: Drops the GEM references on init failure.
            unsafe { drm_gem_object_put(object) };
        }
    }
    ret
}

fn create_framebuffer_scanout_resource(
    framebuffer: *mut DrmFramebuffer,
    pixel_format: PixelFormat,
) -> Result<BufferHandle, i32> {
    if framebuffer.is_null()
        || !matches!(pixel_format, PixelFormat::Xrgb8888 | PixelFormat::Argb8888)
        || !ax_graphics::capabilities().is_some_and(|caps| caps.supports_image_2d)
    {
        return Err(NEG_EOPNOTSUPP);
    }
    // SAFETY: `framebuffer` is verified non-null above and points to a live `DrmFramebuffer`.
    let fb = unsafe { &*framebuffer };
    if fb.offsets[0] != 0 {
        return Err(NEG_EOPNOTSUPP);
    }
    let object = fb.obj[0];
    // SAFETY: `object` is the GEM object of plane 0 held by the live framebuffer.
    let private = unsafe { private_from_object(object) }.ok_or(NEG_EINVAL)?;
    let backing = private.state.lock().backing.clone().ok_or(NEG_EOPNOTSUPP)?;
    if backing.domain_id() != DmaDomainId::Direct {
        return Err(NEG_EOPNOTSUPP);
    }
    let descriptor = BufferDescriptor::Image2d {
        width: fb.width,
        height: fb.height,
        stride: fb.pitches[0],
        format: pixel_format,
    };
    let required = descriptor.required_len().ok_or(NEG_EINVAL)?;
    if required > private.state.lock().size {
        return Err(NEG_EINVAL);
    }
    match ax_graphics::with_gpu(|gpu| gpu.create_buffer(descriptor, backing)) {
        Ok(Ok(resource)) => Ok(resource),
        Ok(Err(error)) | Err(error) => Err(gpu_error_to_errno(error)),
    }
}

pub(crate) fn framebuffer_scanout_resource(
    framebuffer: *const DrmFramebuffer,
) -> Option<BufferHandle> {
    if framebuffer.is_null() {
        return None;
    }
    // SAFETY: `framebuffer` is non-null and points to an `AxFramebuffer` created by `create_framebuffer`.
    unsafe { (*framebuffer.cast::<AxFramebuffer>()).scanout_resource }
}

/// # Safety
///
/// `framebuffer` must be null or point to a live `AxFramebuffer` reaching final destruction.
unsafe extern "C" fn ax_framebuffer_destroy(framebuffer: *mut DrmFramebuffer) {
    if framebuffer.is_null() {
        return;
    }
    let extended = framebuffer.cast::<AxFramebuffer>();
    // SAFETY: `extended` is verified non-null and uniquely owned during destruction.
    let resource = unsafe { (*extended).scanout_resource.take() };
    if let Some(resource) = resource {
        release_resource(resource);
    }
    // SAFETY: Destroys the base GEM framebuffer via kdrm-core helper.
    unsafe { drm_gem_fb_destroy(framebuffer) };
}

/// # Safety
///
/// Pointers passed must be valid for the duration of the dirtyfb atomic helper call.
unsafe extern "C" fn ax_framebuffer_dirtyfb(
    framebuffer: *mut DrmFramebuffer,
    file_priv: *mut DrmFile,
    flags: u32,
    color: u32,
    clips: *mut linux_drm_uapi::uapi_drm_types::DrmClipRect,
    num_clips: u32,
) -> i32 {
    // SAFETY: DIRTYFB supplies a live framebuffer/file and copied clip array;
    // the shared atomic helper owns conversion and damage-state lifetime.
    unsafe {
        kdrm_core::drm_damage_helper_upstream::drm_atomic_helper_dirtyfb(
            framebuffer,
            file_priv,
            flags,
            color,
            clips,
            num_clips,
        )
    }
}

pub(crate) struct VirglObjectInfo {
    pub(crate) size: usize,
    pub(crate) mapping: Option<Arc<MappableBacking>>,
    pub(super) host_mapping: Option<super::host_blob::HostMapping>,
    pub(crate) backing: Option<Arc<dyn Backing>>,
    pub(crate) resource: BufferHandle,
    pub(crate) resource_3d: Option<Resource3d>,
    pub(crate) context: Option<ax_graphics::render::ContextHandle>,
    pub(crate) resource_id: u32,
    pub(crate) blob_mem: u32,
    pub(crate) blob_flags: u32,
    pub(crate) is_blob: bool,
}

pub(crate) fn create_virgl_object(
    dev: *mut DrmDevice,
    info: VirglObjectInfo,
) -> Result<*mut DrmGemObject, i32> {
    let mut state = ObjectState::new(info.size);
    state.mapping = info.mapping;
    state.host_mapping = info.host_mapping;
    state.backing = info.backing;
    state.resource = Some(info.resource);
    state.resource_3d = info.resource_3d;
    state.context = info.context;
    state.resource_id = info.resource_id;
    state.blob_mem = info.blob_mem;
    state.blob_flags = info.blob_flags;
    state.is_blob = info.is_blob;
    if info.size == 0 {
        return Err(NEG_EINVAL);
    }
    // SAFETY: `dev` is a live `DrmDevice` pointer.
    unsafe { allocate_gem_object(dev, info.size, state) }
}

/// Metadata needed by the VirtGPU ioctl adapter while the caller owns a GEM
/// reference obtained from the DRM handle table.
pub(crate) fn virgl_resource_info(
    obj: *mut DrmGemObject,
) -> Option<(
    BufferHandle,
    Option<ax_graphics::render::ContextHandle>,
    u32,
    usize,
    u32,
    u32,
)> {
    // SAFETY: Caller holds an active reference to `obj` from handle lookup.
    let private = unsafe { private_from_object(obj) }?;
    let state = private.state.lock();
    Some((
        state.resource?,
        state.context,
        state.resource_id,
        state.size,
        state.blob_mem,
        state.blob_flags,
    ))
}

pub(crate) fn record_completion(obj: *mut DrmGemObject, completion: Completion) {
    // SAFETY: Callers retain the GEM reference returned by drm_gem_object_lookup.
    if let Some(private) = unsafe { private_from_object(obj) } {
        private.state.lock().last_completion = Some(completion);
    }
}

pub(crate) fn last_completion(obj: *mut DrmGemObject) -> Option<Completion> {
    // SAFETY: Callers retain the GEM reference returned by drm_gem_object_lookup.
    let private = unsafe { private_from_object(obj) }?;
    private.state.lock().last_completion
}

/// # Safety
///
/// The core retains the attachment and its DMA-BUF through this callback.
pub(crate) unsafe fn prime_import_segments(
    dev: *mut DrmDevice,
    attach: *mut DmaBufAttachment,
    segments: MappedSegments,
) -> *mut DrmGemObject {
    // SAFETY: The caller retains the exporter throughout this import.
    let dmabuf = unsafe { (*attach).dmabuf };
    let Some(capabilities) = ax_graphics::capabilities() else {
        return err_ptr::<DrmGemObject>(NEG_ENODEV);
    };
    if capabilities.dma_domain != DmaDomainId::Direct {
        return err_ptr::<DrmGemObject>(NEG_EOPNOTSUPP);
    }
    // SAFETY: `dmabuf` is verified non-null and not error; reads `size` field.
    let backing = match imported_backing(segments, unsafe { (*dmabuf).size }, dmabuf) {
        Ok(backing) => Arc::new(backing),
        Err(error) => return err_ptr::<DrmGemObject>(error),
    };
    let Some(size) = backing.len().checked_add(PAGE_SIZE - 1) else {
        return err_ptr(-drm_kapi::config::EOVERFLOW);
    };
    let mut state = ObjectState::new(backing.len());
    state.backing = Some(backing);
    // SAFETY: PRIME retains the validated attachment and its mapping through
    // this callback and installs import_attach on the returned object.
    unsafe { allocate_gem_object(dev, size & !(PAGE_SIZE - 1), state).unwrap_or_else(err_ptr) }
}

fn imported_backing(
    segments: MappedSegments,
    size: usize,
    dmabuf: *mut DmaBuf,
) -> Result<ImportedBacking, i32> {
    if size == 0 {
        return Err(NEG_EINVAL);
    }
    let total_len = segments.iter().try_fold(0usize, |total, segment| {
        total.checked_add(segment.len.get()).ok_or(NEG_EINVAL)
    })?;
    if total_len < size {
        return Err(NEG_EINVAL);
    }
    // RDIF resources may outlive the GEM attachment, so keep the source
    // DMA-BUF allocation alive for as long as the immutable Direct backing.
    // SAFETY: `dmabuf` is non-null and valid; increments reference count.
    unsafe { kdrm_core::drm_dma_buf_upstream::get_dma_buf(dmabuf) };
    Ok(ImportedBacking {
        size,
        segments,
        dmabuf,
    })
}

struct ImportedBacking {
    size: usize,
    segments: MappedSegments,
    dmabuf: *mut DmaBuf,
}

impl Drop for ImportedBacking {
    fn drop(&mut self) {
        // SAFETY: `self.dmabuf` is a valid `DmaBuf` pointer whose reference was acquired via `get_dma_buf`.
        unsafe { kdrm_core::drm_dma_buf_upstream::dma_buf_put(self.dmabuf) };
    }
}

// SAFETY: `ImportedBacking` contains immutable DMA segments and an owned raw DmaBuf pointer.
unsafe impl Send for ImportedBacking {}
// SAFETY: Thread safety is guaranteed because the DMA segments and underlying buffer are read-only during usage.
unsafe impl Sync for ImportedBacking {}
// SAFETY: Implementation upholds the `Backing` contract for direct-mapped memory regions.
unsafe impl Backing for ImportedBacking {
    fn len(&self) -> usize {
        self.size
    }

    fn domain_id(&self) -> DmaDomainId {
        DmaDomainId::Direct
    }

    fn segments(&self) -> &[DmaSegment] {
        &self.segments
    }

    fn sync_for_device(&self, range: core::ops::Range<usize>) -> Result<(), GpuError> {
        if range.start <= range.end && range.end <= self.size {
            Ok(())
        } else {
            Err(GpuError::InvalidArgument)
        }
    }

    fn sync_for_cpu(&self, range: core::ops::Range<usize>) -> Result<(), GpuError> {
        self.sync_for_device(range)
    }
}

/// # Safety
///
/// `obj` must be null or point to a live `DrmGemObject` with an active reference.
unsafe extern "C" fn gem_export(obj: *mut DrmGemObject, flags: i32) -> *mut c_void {
    if obj.is_null() {
        return err_ptr::<c_void>(NEG_EINVAL);
    }
    // SAFETY: Called by the DRM core with a live GEM reference.
    unsafe { drm_gem_prime_export(obj, flags).cast() }
}

/// # Safety
///
/// `obj` must point to a live `DrmGemObject` with an active reference.
unsafe fn gem_map_dma(obj: *mut DrmGemObject, device: *mut c_void) -> Result<MappedSegments, i32> {
    // SAFETY: The attachment retains the exported object and its backing.
    let private = unsafe { private_from_object(obj) }.ok_or(NEG_EINVAL)?;
    let mapping = private.state.lock().mapping.clone().ok_or(NEG_EOPNOTSUPP)?;
    // Use the CPU mapping's physical range. Bus addresses from the exporting
    // device may include a different offset from the importing device.
    let physical = mapping.physical();
    let start = physical.start.as_usize();
    if !start.is_multiple_of(PAGE_SIZE) || !physical.size().is_multiple_of(PAGE_SIZE) {
        return Err(NEG_EINVAL);
    }
    crate::compat::drm::prime_dma_segments(device, start as u64, physical.size())
}

/// # Safety
///
/// `obj` must be null or point to a live `DrmGemObject` whose refcount has dropped to 0 and is being freed.
unsafe extern "C" fn gem_free(obj: *mut DrmGemObject) {
    if obj.is_null() {
        return;
    }
    let allocation = obj.cast::<GemAllocation>();
    // SAFETY: Only GemAllocation installs this callback. The final put
    // exclusively owns its private state. Retire the device resource before
    // unmapping the imported attachment, then release the common GEM base.
    unsafe {
        let private = ptr::addr_of_mut!((*allocation).private);
        ptr::drop_in_place(private);
        drm_prime_gem_destroy(obj);
        drm_gem_object_release(obj);
        kfree(allocation.cast::<c_void>());
    }
}

pub(crate) fn release_resource(resource: BufferHandle) {
    retire(resource, None);
}

pub(super) fn retire(resource: BufferHandle, bar_reservation: Option<Box<dyn Send>>) {
    // SAFETY: The final GEM/framebuffer reference or creation rollback owns
    // this handle exclusively. A mapped blob transfers its original BAR slot.
    unsafe {
        ax_graphics::retire_buffer(ax_graphics::render::ResourceTeardownRequest {
            resource,
            bar_reservation,
        });
    }
}

/// Validate the storage contract for one DRM framebuffer plane. Ordinary GEM,
/// guest-backed blobs and imported DMA-BUFs must cover every referenced byte.
/// Virgl 3D resources are host-rendered and may intentionally have only a
/// page-sized shadow GEM allocation; their accepted image geometry comes
/// from the exact RESOURCE_CREATE_3D metadata instead.
pub(crate) fn framebuffer_storage_valid(
    obj: *mut DrmGemObject,
    required: usize,
    width: u32,
    height: u32,
) -> bool {
    // SAFETY: Caller holds a live GEM reference.
    let Some(private) = (unsafe { private_from_object(obj) }) else {
        return false;
    };
    let state = private.state.lock();
    framebuffer_storage_valid_for(state.size, state.resource_3d, required, width, height)
}

fn framebuffer_storage_valid_for(
    size: usize,
    resource_3d: Option<Resource3d>,
    required: usize,
    width: u32,
    height: u32,
) -> bool {
    if let Some(resource) = resource_3d {
        resource.width == width
            && resource.height == height
            && resource.target == 2 // PIPE_TEXTURE_2D / VIRTGPU_TEXTURE_2D
            && resource.depth <= 1
            && resource.array_size <= 1
            && resource.last_level == 0
            && resource.samples <= 1
    } else {
        required <= size
    }
}

pub(crate) fn is_imported(obj: *mut DrmGemObject) -> bool {
    if obj.is_null() {
        return true;
    }
    // SAFETY: Called under an active GEM reference from the DRM mmap helper.
    unsafe { !(*obj).import_attach.is_null() }
}

pub(crate) fn gpu_error_to_errno(error: GpuError) -> i32 {
    match error {
        GpuError::Unsupported => NEG_EOPNOTSUPP,
        GpuError::NotAvailable | GpuError::DeviceLost => NEG_ENODEV,
        GpuError::InvalidArgument | GpuError::InvalidHandle => NEG_EINVAL,
        GpuError::OutOfMemory => NEG_ENOMEM,
        GpuError::Busy | GpuError::NotReady => -drm_kapi::config::EBUSY,
        _ => NEG_EIO,
    }
}

/// CPU-visible storage retained by the object's GEM reference. Host-visible
/// BAR pages are not DMA backing and must never be exported as normal SG RAM.
pub(crate) struct CpuMapping {
    pub(crate) physical: ax_memory_addr::PhysAddrRange,
    pub(crate) cached: bool,
}

pub(crate) fn cpu_mapping(obj: *mut DrmGemObject) -> Option<CpuMapping> {
    // SAFETY: The caller holds a live GEM reference throughout mapping lookup.
    let private = unsafe { private_from_object(obj) }?;
    let state = private.state.lock();
    if let Some(host) = &state.host_mapping {
        Some(CpuMapping {
            physical: host.physical,
            cached: host.cached,
        })
    } else {
        state.mapping.as_ref().map(|mapping| CpuMapping {
            physical: mapping.physical(),
            cached: false,
        })
    }
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use super::*;

    #[test]
    fn host3d_framebuffer_uses_resource_geometry_not_shadow_gem_size() {
        let host3d = Resource3d {
            target: 2,
            format: 2,
            bind: 0,
            width: 1920,
            height: 1080,
            depth: 1,
            array_size: 1,
            last_level: 0,
            samples: 1,
            flags: 0,
        };
        let framebuffer_bytes = 1920usize * 4 * 1080;
        assert!(framebuffer_storage_valid_for(
            PAGE_SIZE,
            Some(host3d),
            framebuffer_bytes,
            1920,
            1080,
        ));
        assert!(!framebuffer_storage_valid_for(
            PAGE_SIZE,
            Some(host3d),
            framebuffer_bytes,
            1280,
            720,
        ));
        assert!(!framebuffer_storage_valid_for(
            PAGE_SIZE,
            None,
            framebuffer_bytes,
            1920,
            1080,
        ));
    }
}
