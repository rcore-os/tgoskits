// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Port of Linux `drivers/gpu/drm/drm_prime.c`.
//!
//! PRIME buffer sharing between devices: handle <-> dma-buf / fd conversions,
//! per-file identity, import and export.

use core::{
    ffi::{c_char, c_int, c_ulong, c_void},
    ptr::NonNull,
};

use drm_kapi::{
    anon_file::File,
    config::{EINVAL, ENOMEM, err_ptr, is_err},
    kernel_services::reserve_fd,
    mutex::{mutex_lock, mutex_unlock},
    types::{ListHead, Spinlock},
};

use crate::{
    dma_resv_types::DmaResv,
    drm_device_types::DrmDevice,
    drm_dma_buf_upstream::{
        BufferRef, dma_buf_attach, dma_buf_detach, dma_buf_export, dma_buf_map_attachment_unlocked,
        dma_buf_put, dma_buf_unmap_attachment_unlocked, get_dma_buf,
    },
    drm_file_types::DrmFile,
    drm_file_upstream::OpenFile,
    drm_gem_types::DrmGemObject,
    gem_mapping::GemPin,
    iosys_map_types::IosysMap,
};

const ENOENT: i32 = 2;

/// Immutable bus addresses in the importing device's DMA domain. The exporter
/// retains the backing while the attachment owns the mapping.
pub type MappedSegments = alloc::sync::Arc<[dma_api::DmaSegment]>;

/// Resolve the live attachment for the requested DMA direction.
pub type MapAttachment = unsafe fn(*mut DmaBufAttachment, c_int) -> Result<MappedSegments, i32>;

#[repr(C)]
pub struct DmaBufOps {
    pub attach: Option<unsafe extern "C" fn(*mut DmaBuf, *mut DmaBufAttachment) -> c_int>,
    pub detach: Option<unsafe extern "C" fn(*mut DmaBuf, *mut DmaBufAttachment)>,
    pub pin: Option<unsafe extern "C" fn(*mut DmaBufAttachment) -> c_int>,
    pub unpin: Option<unsafe extern "C" fn(*mut DmaBufAttachment)>,
    pub map_dma_buf: Option<MapAttachment>,
    pub unmap_dma_buf: Option<unsafe fn(*mut DmaBufAttachment, MappedSegments, c_int)>,
    pub release: Option<unsafe extern "C" fn(*mut DmaBuf)>,
    pub begin_cpu_access: Option<unsafe extern "C" fn(*mut DmaBuf, c_int) -> c_int>,
    pub end_cpu_access: Option<unsafe extern "C" fn(*mut DmaBuf, c_int) -> c_int>,
    pub mmap: Option<unsafe extern "C" fn(*mut DmaBuf, *mut c_void) -> c_int>,
    pub vmap: Option<unsafe extern "C" fn(*mut DmaBuf, *mut c_void) -> c_int>,
    pub vunmap: Option<unsafe extern "C" fn(*mut DmaBuf, *mut c_void)>,
}

#[repr(C)]
pub struct DmaBuf {
    pub size: usize,
    pub file: *mut File,
    pub attachments: ListHead,
    pub ops: *const DmaBufOps,
    pub vmapping_counter: u32,
    pub _vmapping_pad: u32,
    pub vmap_ptr: IosysMap,
    pub exp_name: *const c_char,
    pub name: *const c_char,
    pub name_lock: Spinlock,
    pub _name_lock_pad: u32,
    pub owner: *mut c_void,
    pub list_node: ListHead,
    pub r#priv: *mut c_void,
    pub resv: *mut DmaResv,
}

#[repr(C)]
pub struct DmaBufAttachment {
    pub dmabuf: *mut DmaBuf,
    pub dev: *mut c_void,
    pub node: ListHead,
    pub(crate) mapping: Option<MappedSegments>,
    pub r#priv: *mut c_void,
}

#[repr(C)]
pub struct DmaBufExportInfo {
    pub exp_name: *const c_char,
    pub owner: *mut c_void,
    pub ops: *const DmaBufOps,
    pub size: usize,
    pub flags: c_int,
    pub resv: *mut DmaResv,
    pub r#priv: *mut c_void,
}

// Linux v7.2.3 x86_64 `struct dma_buf` / `dma_buf_ops` / `dma_buf_export_info`.
const _: () = {
    assert!(core::mem::size_of::<DmaBufOps>() == 96);
    assert!(core::mem::offset_of!(DmaBuf, ops) == 32);
    assert!(core::mem::offset_of!(DmaBuf, vmap_ptr) == 48);
    assert!(core::mem::offset_of!(DmaBuf, name_lock) == 80);
    assert!(core::mem::offset_of!(DmaBuf, owner) == 88);
    assert!(core::mem::offset_of!(DmaBuf, r#priv) == 112);
    assert!(core::mem::offset_of!(DmaBuf, resv) == 120);
    assert!(core::mem::size_of::<DmaBufExportInfo>() == 56);
};

pub static DRM_GEM_PRIME_DMABUF_OPS: DmaBufOps = DmaBufOps {
    attach: None,
    detach: None,
    pin: None,
    unpin: None,
    map_dma_buf: Some(drm_gem_map_dma_buf),
    unmap_dma_buf: Some(unmap_direct),
    release: Some(drm_gem_dmabuf_release),
    begin_cpu_access: None,
    end_cpu_access: None,
    mmap: Some(drm_gem_dmabuf_mmap),
    vmap: Some(drm_gem_dmabuf_vmap),
    vunmap: Some(drm_gem_dmabuf_vunmap),
};

// upstream: drivers/gpu/drm/drm_prime.c drm_gem_dmabuf_export()
#[unsafe(no_mangle)]
/// # Safety
/// `dev` must point to a live `DrmDevice`. `exp_info` must be non-null and point to an initialized
/// `DmaBufExportInfo` whose `r#priv` field points to a live `DrmGemObject` associated with `dev`.
/// On success, ownership of an extra device and GEM reference is transferred to the new DMA-BUF.
pub unsafe extern "C" fn drm_gem_dmabuf_export(
    dev: *mut DrmDevice,
    exp_info: *mut DmaBufExportInfo,
) -> *mut DmaBuf {
    let obj = unsafe {
        // SAFETY: The caller retains the device/file/DMA-BUF reference required by this PRIME operation until all imports, exports, and transfers finish.
        (*exp_info).r#priv
    }
    .cast::<DrmGemObject>();
    let dma_buf = unsafe {
        // SAFETY: The caller retains the device/file/DMA-BUF reference required by this PRIME operation until all imports, exports, and transfers finish.
        dma_buf_export(exp_info)
    };
    if (dma_buf as isize) < 0 && (dma_buf as isize) > -4096 {
        return dma_buf;
    }
    unsafe {
        // SAFETY: The caller retains the device/file/DMA-BUF reference required by this PRIME operation until all imports, exports, and transfers finish.
        crate::drm_drv_upstream::drm_dev_get(dev)
    };
    unsafe {
        // SAFETY: The caller retains the device/file/DMA-BUF reference required by this PRIME operation until all imports, exports, and transfers finish.
        crate::drm_gem_upstream::drm_gem_object_get(obj)
    };
    dma_buf
}

// upstream: drivers/gpu/drm/drm_prime.c drm_gem_dmabuf_release()
#[unsafe(no_mangle)]
/// # Safety
/// If `dma_buf` is non-null, it must be a `DmaBuf` created by `drm_gem_dmabuf_export` undergoing its
/// final release. Calling this consumes the device and GEM object references taken at export time.
pub unsafe extern "C" fn drm_gem_dmabuf_release(dma_buf: *mut DmaBuf) {
    if dma_buf.is_null() {
        return;
    }
    let obj = unsafe {
        // SAFETY: The caller retains the device/file/DMA-BUF reference required by this PRIME operation until all imports, exports, and transfers finish.
        (*dma_buf).r#priv
    }
    .cast::<DrmGemObject>();
    let dev = unsafe {
        // SAFETY: The caller retains the device/file/DMA-BUF reference required by this PRIME operation until all imports, exports, and transfers finish.
        (*obj).dev
    };
    unsafe {
        // SAFETY: The caller retains the device/file/DMA-BUF reference required by this PRIME operation until all imports, exports, and transfers finish.
        crate::drm_gem_upstream::drm_gem_object_put(obj)
    };
    unsafe {
        // SAFETY: The caller retains the device/file/DMA-BUF reference required by this PRIME operation until all imports, exports, and transfers finish.
        crate::drm_drv_upstream::drm_dev_put(dev)
    };
}

impl OpenFile {
    /// Return the per-file handle for a DMA-BUF descriptor.
    pub fn import_prime(&self, fd: i32) -> Result<u32, i32> {
        let owner = BufferRef::from_fd(fd)?;
        // SAFETY: The session pins the file and the descriptor lookup pins the buffer.
        unsafe { import_buffer(self.as_ptr(), &owner) }
    }

    /// Export one GEM handle to a fresh descriptor in the current process.
    pub fn export_prime(&self, handle: u32, flags: u32) -> Result<i32, i32> {
        // SAFETY: The session retains its device until descriptor publication.
        unsafe { export_fd(self.as_ptr(), handle, flags) }
    }
}

/// # Safety
/// The file must be open for the duration of the import.
unsafe fn import_buffer(file_priv: *mut DrmFile, owner: &BufferRef) -> Result<u32, i32> {
    let buffer = owner.buffer();
    // SAFETY: The caller pins the file and its device. The PRIME mutex
    // serializes imports of the same buffer until the new handle is visible.
    unsafe {
        let dev = (*(*file_priv).minor).dev;
        (*file_priv).prime.with_locked(|entries| {
            if let Some(id) = entries.handle(buffer) {
                return Ok(id);
            }
            entries.reserve()?;
            let dmabuf = buffer.as_ptr();
            let name_lock = &raw mut (*dev).object_name_lock;
            mutex_lock(name_lock);
            let obj = match (*dev)
                .driver
                .as_ref()
                .and_then(|driver| driver.gem_prime_import)
            {
                Some(import) => import(dev, dmabuf.cast()),
                None => drm_gem_prime_import(dev, dmabuf),
            };
            if obj.is_null() || is_err(obj) {
                mutex_unlock(name_lock);
                return Err(if obj.is_null() {
                    -ENOMEM
                } else {
                    obj as isize as i32
                });
            }
            if (*obj).dma_buf.is_null() {
                get_dma_buf(dmabuf);
                (*obj).dma_buf = dmabuf.cast();
            }
            let mut id = 0;
            // The tail consumes object_name_lock on success and failure.
            let ret = crate::drm_gem_upstream::drm_gem_handle_create_tail(file_priv, obj, &mut id);
            crate::drm_gem_upstream::drm_gem_object_put(obj);
            if ret != 0 {
                return Err(ret);
            }
            entries.insert(id, buffer);
            Ok(id)
        })
    }
}

/// # Safety
/// The file must be open through publication of the new descriptor.
unsafe fn export_fd(file: *mut DrmFile, handle: u32, flags: u32) -> Result<i32, i32> {
    use crate::uapi_drm_consts::{DRM_CLOEXEC, DRM_RDWR};
    if flags & !(DRM_CLOEXEC | DRM_RDWR) != 0 {
        return Err(-EINVAL);
    }
    let slot = reserve_fd(flags as i32)?;
    // SAFETY: The file retains its device and protects the identity cache.
    let buffer = unsafe { export_buffer(file, handle, flags) }?;
    let fd = slot.fd();
    // SAFETY: The reserved descriptor takes the owned file reference.
    unsafe { slot.install(buffer.into_file()) };
    Ok(fd)
}

/// # Safety
/// The caller pins the object and holds its device's object name lock.
unsafe fn share_object(obj: *mut DrmGemObject, flags: u32) -> Result<BufferRef, i32> {
    // SAFETY: The name lock serializes export with removal of the last
    // handle. Existing imports and exports already hold a buffer reference.
    unsafe {
        if (*obj).handle_count == 0 {
            return Err(-ENOENT);
        }
        let buffer =
            if let Some(attachment) = (*obj).import_attach.cast::<DmaBufAttachment>().as_ref() {
                attachment.dmabuf
            } else if !(*obj).dma_buf.is_null() {
                (*obj).dma_buf.cast()
            } else {
                let raw = match (*obj).funcs.as_ref().and_then(|ops| ops.export) {
                    Some(export) => export(obj, flags as i32).cast::<DmaBuf>(),
                    None => drm_gem_prime_export(obj, flags as i32),
                };
                if is_err(raw) {
                    return Err(drm_kapi::config::ptr_err(raw));
                }
                // The object keeps the export's initial file reference.
                (*obj).dma_buf = raw.cast();
                raw
            };
        Ok(BufferRef::retain(NonNull::new(buffer).ok_or(-ENOMEM)?))
    }
}

/// # Safety
/// The caller must keep the file and its parent device live.
unsafe fn export_buffer(file: *mut DrmFile, handle: u32, flags: u32) -> Result<BufferRef, i32> {
    // SAFETY: Lookup returns an owned reference. The cache lock serializes
    // handle deletion and keeps cache hits live while the file is retained.
    unsafe {
        (*file).prime.with_locked(|entries| {
            let obj = NonNull::new(crate::drm_gem_upstream::drm_gem_object_lookup(file, handle))
                .ok_or(-ENOENT)?;
            let pin = GemPin::from_owned(obj);
            if let Some(buffer) = entries.buffer(handle) {
                return Ok(BufferRef::retain(buffer));
            }
            entries.reserve()?;
            let lock = &raw mut (*(*pin.as_ptr()).dev).object_name_lock;
            mutex_lock(lock);
            let result = share_object(pin.as_ptr(), flags);
            mutex_unlock(lock);
            let owner = result?;
            entries.insert(handle, owner.buffer());
            Ok(owner)
        })
    }
}

/// # Safety
/// The live attachment retains the GEM exporter and its backing.
unsafe fn drm_gem_map_dma_buf(
    attach: *mut DmaBufAttachment,
    _direction: c_int,
) -> Result<MappedSegments, i32> {
    // SAFETY: Only the GEM exporter installs this callback. Its private
    // pointer retains the original GEM object until the last buffer put.
    let (object, device) = unsafe {
        (
            (*(*attach).dmabuf).r#priv.cast::<DrmGemObject>(),
            (*attach).dev,
        )
    };
    // SAFETY: The object's immutable driver table lives as long as the export.
    let map = unsafe { (*object).funcs.as_ref() }
        .and_then(|ops| ops.map_dma)
        .ok_or(-drm_kapi::config::EOPNOTSUPP)?;
    // SAFETY: The driver checks the importer key and translates the owned physical range.
    unsafe { map(object, device) }
}

/// Direct DMA has no page tables to retire. Dropping the segments releases
/// this mapping's reference before the attachment releases the exporter.
pub fn unmap_direct(_attach: *mut DmaBufAttachment, _segments: MappedSegments, _direction: c_int) {}

// upstream: drivers/gpu/drm/drm_prime.c drm_gem_dmabuf_vmap()
#[unsafe(no_mangle)]
/// # Safety
/// If `dma_buf` is non-null, it must be a referenced GEM export. `map` must point to writable
/// `IosysMap` storage, with reservation serialization required by `drm_gem_vmap`.
pub unsafe extern "C" fn drm_gem_dmabuf_vmap(dma_buf: *mut DmaBuf, map: *mut c_void) -> i32 {
    if dma_buf.is_null() {
        return -EINVAL;
    }
    let obj = unsafe {
        // SAFETY: The caller retains the device/file/DMA-BUF reference required by this PRIME operation until all imports, exports, and transfers finish.
        (*dma_buf).r#priv
    }
    .cast::<DrmGemObject>();
    unsafe {
        // SAFETY: The caller retains the device/file/DMA-BUF reference required by this PRIME operation until all imports, exports, and transfers finish.
        crate::drm_gem_upstream::drm_gem_vmap(obj, map)
    }
}

// upstream: drivers/gpu/drm/drm_prime.c drm_gem_dmabuf_vunmap()
#[unsafe(no_mangle)]
/// # Safety
/// If `dma_buf` is non-null, it must be a referenced GEM export. `map` must hold a successful
/// matching vmap; all users of that mapping must have stopped before this call.
pub unsafe extern "C" fn drm_gem_dmabuf_vunmap(dma_buf: *mut DmaBuf, map: *mut c_void) {
    if !dma_buf.is_null() {
        let obj = unsafe {
            // SAFETY: The caller retains the device/file/DMA-BUF reference required by this PRIME operation until all imports, exports, and transfers finish.
            (*dma_buf).r#priv
        }
        .cast::<DrmGemObject>();
        unsafe {
            // SAFETY: The caller retains the device/file/DMA-BUF reference required by this PRIME operation until all imports, exports, and transfers finish.
            crate::drm_gem_upstream::drm_gem_vunmap(obj, map)
        };
    }
}

// upstream: drivers/gpu/drm/drm_prime.c drm_gem_prime_mmap()
#[unsafe(no_mangle)]
/// # Safety
/// `obj` must be null or a live referenced GEM object. `vma` must satisfy the driver mmap
/// callback contract and remain exclusively accessible during setup.
pub unsafe extern "C" fn drm_gem_prime_mmap(obj: *mut DrmGemObject, vma: *mut c_void) -> i32 {
    if obj.is_null() {
        return -EINVAL;
    }
    unsafe {
        // SAFETY: The caller retains the device/file/DMA-BUF reference required by this PRIME operation until all imports, exports, and transfers finish.
        crate::drm_gem_upstream::drm_gem_mmap_obj(obj, (*obj).size as c_ulong, vma)
    }
}

// upstream: drivers/gpu/drm/drm_prime.c drm_gem_dmabuf_mmap()
#[unsafe(no_mangle)]
/// # Safety
/// If `dma_buf` is non-null, it must be a live GEM export. `vma` must satisfy the exported GEM driver
/// mmap callback contract and remain valid throughout setup.
pub unsafe extern "C" fn drm_gem_dmabuf_mmap(dma_buf: *mut DmaBuf, vma: *mut c_void) -> i32 {
    if dma_buf.is_null() {
        return -EINVAL;
    }
    let obj = unsafe {
        // SAFETY: The caller retains the device/file/DMA-BUF reference required by this PRIME operation until all imports, exports, and transfers finish.
        (*dma_buf).r#priv
    }
    .cast::<DrmGemObject>();
    unsafe {
        // SAFETY: The caller retains the device/file/DMA-BUF reference required by this PRIME operation until all imports, exports, and transfers finish.
        drm_gem_prime_mmap(obj, vma)
    }
}

// upstream: drivers/gpu/drm/drm_prime.c drm_gem_prime_export()
#[unsafe(no_mangle)]
/// # Safety
/// `obj` must be a live referenced GEM object with an initialized reservation and device. The
/// caller must serialize export metadata through the device object-name mutex.
pub unsafe extern "C" fn drm_gem_prime_export(obj: *mut DrmGemObject, flags: c_int) -> *mut DmaBuf {
    let dev = unsafe {
        // SAFETY: The caller retains the device/file/DMA-BUF reference required by this PRIME operation until all imports, exports, and transfers finish.
        (*obj).dev
    };
    let mut exp_info = DmaBufExportInfo {
        exp_name: c"drm_prime".as_ptr(),
        owner: core::ptr::null_mut(),
        ops: &DRM_GEM_PRIME_DMABUF_OPS,
        size: unsafe {
            // SAFETY: The caller retains the device/file/DMA-BUF reference required by this PRIME operation until all imports, exports, and transfers finish.
            (*obj).size
        },
        flags,
        resv: unsafe {
            // SAFETY: The caller retains the device/file/DMA-BUF reference required by this PRIME operation until all imports, exports, and transfers finish.
            (*obj).resv
        },
        r#priv: obj.cast(),
    };
    unsafe {
        // SAFETY: The caller retains the device/file/DMA-BUF reference required by this PRIME operation until all imports, exports, and transfers finish.
        drm_gem_dmabuf_export(dev, &mut exp_info)
    }
}

// upstream: drivers/gpu/drm/drm_prime.c drm_gem_is_prime_exported_dma_buf()
#[unsafe(no_mangle)]
/// # Safety
/// If `dev` or `dma_buf` is null, returns false. Otherwise both must be live objects.
/// If `dma_buf` was exported by this module, its `r#priv` must point to an initialized `DrmGemObject`.
pub unsafe extern "C" fn drm_gem_is_prime_exported_dma_buf(
    dev: *mut DrmDevice,
    dma_buf: *mut DmaBuf,
) -> bool {
    if dma_buf.is_null() {
        return false;
    }
    let obj = unsafe {
        // SAFETY: The caller retains the device/file/DMA-BUF reference required by this PRIME operation until all imports, exports, and transfers finish.
        (*dma_buf).r#priv
    }
    .cast::<DrmGemObject>();
    (unsafe {
        // SAFETY: The caller retains the device/file/DMA-BUF reference required by this PRIME operation until all imports, exports, and transfers finish.
        (*dma_buf).ops
    }) == &DRM_GEM_PRIME_DMABUF_OPS
        && unsafe {
            // SAFETY: Ops match `DRM_GEM_PRIME_DMABUF_OPS`, so `obj` is a valid `DrmGemObject`; reading `(*obj).dev`.
            (*obj).dev
        } == dev
}

// upstream: drivers/gpu/drm/drm_prime.c drm_gem_prime_import_dev()
#[unsafe(no_mangle)]
/// # Safety
/// `dev` and `dma_buf` must be live referenced objects. `attach_dev` must identify a valid
/// DMA device accepted by the exporter. Call from blockable task context; the returned GEM
/// owns any successful attachment.
pub unsafe extern "C" fn drm_gem_prime_import_dev(
    dev: *mut DrmDevice,
    dma_buf: *mut DmaBuf,
    attach_dev: *mut c_void,
) -> *mut DrmGemObject {
    // SAFETY: The caller retains the buffer and device. A self-export owns
    // the original GEM object, so acquire it directly without a new mapping.
    unsafe {
        if drm_gem_is_prime_exported_dma_buf(dev, dma_buf) {
            let obj = (*dma_buf).r#priv.cast::<DrmGemObject>();
            crate::drm_gem_upstream::drm_gem_object_get(obj);
            return obj;
        }
    }
    // SAFETY: The device retains its immutable driver table.
    let Some(import) =
        (unsafe { (*dev).driver.as_ref() }).and_then(|driver| driver.gem_prime_import_segments)
    else {
        return err_ptr(-EINVAL);
    };
    // SAFETY: The caller retains both devices and the buffer during import.
    let attach = unsafe { dma_buf_attach(dma_buf, attach_dev) };
    if is_err(attach) {
        return attach.cast();
    }
    // SAFETY: The new attachment is exclusive until published below. The
    // caller's DMA-BUF reference keeps the exporter alive during rollback.
    unsafe {
        let segments = match dma_buf_map_attachment_unlocked(attach, 0) {
            Ok(segments) => segments,
            Err(error) => {
                dma_buf_detach(dma_buf, attach);
                return err_ptr(error);
            }
        };
        let obj = import(dev, attach, segments.clone());
        if obj.is_null() || is_err(obj) {
            dma_buf_unmap_attachment_unlocked(attach, segments, 0);
            dma_buf_detach(dma_buf, attach);
            return if obj.is_null() { err_ptr(-ENOMEM) } else { obj };
        }
        get_dma_buf(dma_buf);
        (*attach).mapping = Some(segments);
        (*obj).import_attach = attach.cast();
        (*obj).resv = (*dma_buf).resv;
        obj
    }
}

// upstream: drivers/gpu/drm/drm_prime.c drm_gem_prime_import()
#[unsafe(no_mangle)]
/// # Safety
/// `dev` and `dma_buf` must be live referenced objects. The device DMA owner must remain
/// available during import; the returned GEM owns a successful attachment.
pub unsafe extern "C" fn drm_gem_prime_import(
    dev: *mut DrmDevice,
    dma_buf: *mut DmaBuf,
) -> *mut DrmGemObject {
    unsafe {
        // SAFETY: The caller owns a live DMA-BUF reference for the import; its attachment and mapped SG table remain valid until unmap and detach complete.
        drm_gem_prime_import_dev(dev, dma_buf, (*dev).dma_dev)
    }
}

/// # Safety
/// The object is exclusively owned by the final release path, with no
/// remaining device access to its imported mapping.
pub unsafe fn drm_prime_gem_destroy(obj: *mut DrmGemObject) {
    if obj.is_null() {
        return;
    }
    // SAFETY: `obj` is non-null; reading `(*obj).import_attach` to locate import attachment.
    let attach = unsafe { (*obj).import_attach.cast::<DmaBufAttachment>() };
    if attach.is_null() {
        return;
    }
    // SAFETY: `attach` is non-null; reading `(*attach).dmabuf` before detaching.
    let dmabuf = unsafe { (*attach).dmabuf };
    // SAFETY: The last reference owns the mapping installed at import.
    if let Some(mapping) = unsafe { (*attach).mapping.take() } {
        // SAFETY: The attachment and direction match the original map.
        unsafe { dma_buf_unmap_attachment_unlocked(attach, mapping, 0) };
    }
    // SAFETY: Clearing `import_attach`, detaching attachment from DMA-BUF, and putting DMA-BUF reference.
    unsafe {
        (*obj).import_attach = core::ptr::null_mut();
        dma_buf_detach(dmabuf, attach);
        dma_buf_put(dmabuf);
    }
}

#[cfg(test)]
mod tests {
    use drm_kapi::config::GFP_KERNEL;

    use super::*;
    use crate::{
        drm_drv_types::DrmDriver,
        drm_drv_upstream::{drm_dev_alloc, drm_dev_put},
        drm_file_upstream::{drm_file_alloc, drm_file_free},
        drm_gem_upstream::{
            drm_gem_handle_create, drm_gem_handle_delete, drm_gem_object_lookup,
            drm_gem_object_put, drm_gem_private_object_init,
        },
        test_file_ops,
    };

    #[test]
    fn test_prime_cache_and_roundtrip() {
        let _serial = test_file_ops::serial();
        test_file_ops::install();
        crate::test_support::init_runtime();
        // SAFETY: Test harness setup initializes mock file operations and allocates test DRM
        // device, file, and GEM objects. All allocated resources are properly torn down and freed.
        unsafe {
            // Real exported objects exercise the cache and reference lifecycle;
            // detached fake DMA-BUF records cannot supply the required file pin.
            let driver: DrmDriver = core::mem::zeroed();
            let dev = drm_dev_alloc(&driver, core::ptr::null_mut());
            let file_priv = drm_file_alloc((*dev).primary);

            // Create a real GEM object and handle
            let obj = drm_kapi::memory::kzalloc(core::mem::size_of::<DrmGemObject>(), GFP_KERNEL)
                .cast::<DrmGemObject>();
            assert!(!obj.is_null());
            drm_gem_private_object_init(dev, obj, 4096);
            let mut orig_handle: u32 = 0;
            assert_eq!(drm_gem_handle_create(file_priv, obj, &mut orig_handle), 0);
            assert_ne!(orig_handle, 0);

            let fd = export_fd(file_priv, orig_handle, 0).unwrap();
            let cached = export_fd(file_priv, orig_handle, 0).unwrap();
            assert!(fd >= 0 && cached >= 0);
            assert_ne!(fd, cached);
            let file_priv2 = drm_file_alloc((*dev).primary);
            let imported = import_buffer(file_priv2, &BufferRef::from_fd(fd).unwrap()).unwrap();
            assert_ne!(imported, 0);
            assert_eq!(
                import_buffer(file_priv2, &BufferRef::from_fd(cached).unwrap()),
                Ok(imported)
            );
            // Closing the original handle must leave the importer and both fds live.
            assert_eq!(drm_gem_handle_delete(file_priv, orig_handle), 0);
            assert!(!crate::drm_gem_upstream::has_gem_handle(file_priv, obj));
            assert_eq!(export_fd(file_priv, orig_handle, 0), Err(-ENOENT));

            let imported_obj = drm_gem_object_lookup(file_priv2, imported);
            assert_eq!(imported_obj, obj);
            drm_gem_object_put(imported_obj);

            drm_file_free(file_priv2);
            drm_file_free(file_priv);
            // The two exported fd references retain the GEM object after all
            // handles are gone. Close both, then consume the original object pin.
            assert_eq!(drm_kapi::memory::kref_read(&(*obj).refcount), 2);
            test_file_ops::close_fd(fd);
            assert_eq!(drm_kapi::memory::kref_read(&(*obj).refcount), 2);
            test_file_ops::close_fd(cached);
            assert_eq!(drm_kapi::memory::kref_read(&(*obj).refcount), 1);
            drm_gem_object_put(obj);
            drm_dev_put(dev);
        }
    }
}
