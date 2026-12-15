// SPDX-License-Identifier: MIT
// Copyright 2026 The TGOSKits contributors.
//! Registered DRM device and its lifetime-owned RDIF adapter state.

use alloc::sync::Arc;
use core::{
    cell::UnsafeCell,
    ffi::c_void,
    ptr::{self, NonNull},
};

use ax_graphics::{
    DisplaySession,
    rdif_display::{OutputId, transaction},
};
use ax_lazyinit::LazyInit;
use kdrm_core::{
    drm_atomic_state_helper_upstream::{
        drm_atomic_helper_connector_destroy_state, drm_atomic_helper_connector_duplicate_state,
        drm_atomic_helper_connector_reset,
    },
    drm_connector_types::{DrmConnector, DrmConnectorFuncs},
    drm_connector_upstream::{drm_connector_cleanup, drm_connector_init},
    drm_device_types::DrmDevice,
    drm_drv_types::DrmDriver,
    drm_drv_upstream::{drm_dev_alloc, drm_dev_put, drm_dev_register, drm_dev_unregister},
    drm_mode_config_types::DrmModeConfigFuncs,
    drm_mode_config_upstream::drmm_mode_config_init,
    drm_mode_object_upstream::{
        DRIVER_ATOMIC, DRIVER_CURSOR_HOTSPOT, DRIVER_GEM, DRIVER_MODESET, DRIVER_RENDER,
    },
    drm_modeset_helper_vtables_types::{DrmConnectorHelperFuncs, DrmModeConfigHelperFuncs},
    drm_vblank_upstream::drm_vblank_init,
};
use linux_drm_uapi::uapi_drm_consts::DRM_MODE_CONNECTOR_VIRTUAL;

use crate::compat::drm::backend::{fence, gem, kms, output::OutputObjects, virtgpu};

pub(super) const VERSION: super::DriverVersion = super::DriverVersion {
    numbers: [0, 1, 0],
    name: c"virtio_gpu",
    date: c"0",
    description: c"VirtIO GPU",
};

// The core passes this registration's stable address back as an opaque
// device key. Do not dereference a pointer provided by the importer.
struct PrimeDevice {
    dma: dma_api::DeviceDma,
}

fn prime_device(dev: *mut c_void) -> Result<&'static PrimeDevice, i32> {
    let owner = DEVICE.get().ok_or(-drm_kapi::config::ENODEV)?;
    let prime = &owner.private.prime;
    if !ptr::eq(dev.cast_const(), ptr::from_ref(prime).cast()) {
        return Err(-drm_kapi::config::ENODEV);
    }
    Ok(prime)
}

/// Translate an exporter-owned physical range through the importing GPU.
pub(crate) fn prime_dma_segments(
    dev: *mut c_void,
    physical: u64,
    size: usize,
) -> Result<kdrm_core::drm_prime_upstream::MappedSegments, i32> {
    let prime = prime_device(dev)?;
    let len = core::num::NonZeroUsize::new(size).ok_or(-drm_kapi::config::EINVAL)?;
    let bytes = core::num::NonZeroU64::new(len.get() as u64).ok_or(-drm_kapi::config::EINVAL)?;
    let address = prime
        .dma
        .translate_direct_range(dma_api::DmaPhysAddr::new(physical), bytes)
        .map_err(|_| -drm_kapi::config::EOPNOTSUPP)?;
    Ok(Arc::from([dma_api::DmaSegment::new(
        dma_api::DmaAddr::from(address.as_u64()),
        len,
    )]))
}

/// The DRM-side KMS objects are initialized before registration and remain at
/// stable addresses until the final DRM device reference is released.
pub(crate) struct DriverPrivate {
    prime: PrimeDevice,
    pub(crate) output: OutputId,
    /// Native display session of the same registration, opened once at
    /// initialization. All display queries, admission and retirement travel
    /// through it; there is no second display interface on this owner.
    pub(crate) session: DisplaySession,
    pub(crate) cursor: Option<kms::CursorPlane>,
    pub(crate) scanout: spin::Mutex<[kms::Binding; 2]>,
    pub(crate) pipe: UnsafeCell<OutputObjects>,
    pub(crate) connector: UnsafeCell<DrmConnector>,
}

// SAFETY: The output and connector are initialized before publication. DRM
// serializes modesets and every callback table has static storage.
unsafe impl Send for DriverPrivate {}
// SAFETY: See the `Send` proof; shared callbacks do not mutate the KMS objects
// or helper table outside DRM modeset serialization.
unsafe impl Sync for DriverPrivate {}

struct SyncDriver(DrmDriver);

// SAFETY: The driver table contains immutable function pointers and static
// strings/tables. The DRM core reads it concurrently but never mutates it.
unsafe impl Sync for SyncDriver {}

static DRM_DRIVER: SyncDriver = SyncDriver(DrmDriver {
    load: None,
    open: Some(virtgpu::open),
    postclose: Some(virtgpu::postclose),
    unload: None,
    release: Some(drm_release),
    master_set: None,
    master_drop: None,
    debugfs_init: None,
    prime_handle_to_fd: None,
    prime_fd_to_handle: None,
    gem_prime_import: None,
    gem_prime_import_segments: Some(gem::prime_import_segments),
    dumb_create: Some(gem::dumb_create),
    dumb_map_offset: Some(gem::dumb_map_offset),
    show_fdinfo: None,
    major: VERSION.numbers[0],
    minor: VERSION.numbers[1],
    patchlevel: VERSION.numbers[2],
    name: VERSION.name.as_ptr().cast_mut(),
    desc: VERSION.description.as_ptr().cast_mut(),
    driver_features: DRIVER_GEM
        | DRIVER_MODESET
        | DRIVER_RENDER
        | DRIVER_ATOMIC
        | DRIVER_CURSOR_HOTSPOT
        | kdrm_core::drm_ioctl_upstream::DRIVER_SYNCOBJ
        | kdrm_core::drm_ioctl_upstream::DRIVER_SYNCOBJ_TIMELINE,
});

static MODE_FUNCS: DrmModeConfigFuncs = DrmModeConfigFuncs {
    fb_create: Some(kms::fb_create),
    get_format_info: None,
    mode_valid: Some(kms::mode_valid),
    atomic_check: Some(kms::atomic_check),
    atomic_commit: Some(kms::atomic_commit),
    atomic_state_alloc: Some(crate::compat::drm::backend::atomic::allocate),
    atomic_state_clear: Some(crate::compat::drm::backend::atomic::clear),
    atomic_state_free: Some(crate::compat::drm::backend::atomic::free),
};

static MODE_HELPER_FUNCS: DrmModeConfigHelperFuncs = DrmModeConfigHelperFuncs {
    atomic_commit_tail: Some(kms::atomic_commit_tail),
};

static CONNECTOR_FUNCS: DrmConnectorFuncs = DrmConnectorFuncs {
    dpms: None,
    reset: Some(drm_atomic_helper_connector_reset),
    detect: Some(kms::connector_detect),
    force: None,
    fill_modes: Some(kdrm_core::drm_probe_helper_upstream::drm_helper_probe_single_connector_modes),
    set_property: None,
    late_register: None,
    early_unregister: None,
    destroy: Some(kms::connector_destroy),
    atomic_duplicate_state: Some(drm_atomic_helper_connector_duplicate_state),
    atomic_destroy_state: Some(drm_atomic_helper_connector_destroy_state),
    atomic_set_property: None,
    atomic_get_property: None,
    atomic_print_state: None,
    debugfs_init: None,
};

static CONNECTOR_HELPER_FUNCS: DrmConnectorHelperFuncs = DrmConnectorHelperFuncs {
    get_modes: Some(kms::connector_get_modes),
    detect_ctx: None,
    mode_valid: Some(kms::mode_valid),
    mode_valid_ctx: None,
    best_encoder: Some(kms::best_encoder),
    atomic_best_encoder: None,
    atomic_check: None,
    atomic_commit: None,
    prepare_writeback_job: None,
    cleanup_writeback_job: None,
    enable_hpd: None,
    disable_hpd: None,
};

/// The allocation reference exists even if probing or registration fails.
struct DeviceRef(NonNull<DrmDevice>);

impl DeviceRef {
    fn allocate(private: &Arc<DriverPrivate>) -> Result<Self, i32> {
        let parent = ptr::from_ref(&private.prime).cast_mut().cast();
        // SAFETY: The driver is static. The core retains the parent through
        // the private reference transferred below until its release callback.
        let drm = unsafe { drm_dev_alloc(&DRM_DRIVER.0, parent) };
        let device = Self(NonNull::new(drm).ok_or(-drm_kapi::config::ENOMEM)?);
        // SAFETY: Initialization is exclusive until the device is registered.
        unsafe {
            if private.cursor.is_none() {
                (*drm).driver_features &= !DRIVER_CURSOR_HOTSPOT;
            }
            (*drm).dev_private = Arc::into_raw(private.clone()).cast_mut().cast();
        }
        Ok(device)
    }
}

impl Drop for DeviceRef {
    fn drop(&mut self) {
        // SAFETY: This is the unique allocation reference from drm_dev_alloc.
        unsafe { drm_dev_put(self.0.as_ptr()) };
    }
}

/// Retained owner of the common DRM device registered for the active RDIF GPU.
///
/// The DRM core keeps an additional owner reference in `dev_private`; this
/// wrapper keeps the public device handle and RDIF adapter state alive for
/// Starry file and mapping objects.
pub struct DeviceOwner {
    drm: DeviceRef,
    private: Arc<DriverPrivate>,
}

// SAFETY: The core device is internally synchronized by kdrm-core; the private
// state follows the KMS serialization documented above. The GPU transport is
// not stored here and remains owned by ax-graphics.
unsafe impl Send for DeviceOwner {}
// SAFETY: Shared access only returns the stable core pointer or immutable
// metadata; mutation is performed through kdrm-core callbacks.
unsafe impl Sync for DeviceOwner {}

impl DeviceOwner {
    /// Raw core device pointer. It remains valid while this owner is retained.
    pub fn raw(&self) -> *mut DrmDevice {
        self.drm.0.as_ptr()
    }

    /// DRM minor selected by the core for the primary node.
    pub fn primary_minor_index(&self) -> Option<u32> {
        // SAFETY: `self.drm` is kept alive by this owner and core release is
        // prevented until this owner drops.
        let minor = unsafe { (*self.raw()).primary };
        // SAFETY: A registered primary node, when present, points to a core-
        // owned DrmMinor that lives at least as long as the device reference.
        unsafe { minor.as_ref() }.map(|minor| minor.index as u32)
    }

    /// DRM minor selected by the core for the render node.
    pub fn render_minor_index(&self) -> Option<u32> {
        // SAFETY: `self.drm` is kept alive by this owner and core release is
        // prevented until this owner drops.
        let minor = unsafe { (*self.raw()).render };
        // SAFETY: A registered render node, when present, points to a core-
        // owned DrmMinor that lives at least as long as the device reference.
        unsafe { minor.as_ref() }.map(|minor| minor.index as u32)
    }
}

impl Drop for DeviceOwner {
    fn drop(&mut self) {
        // SAFETY: Only a registered device is published. Unregister it
        // before DeviceRef drops the allocation reference.
        unsafe { drm_dev_unregister(self.raw()) };
    }
}

static DEVICE: LazyInit<Arc<DeviceOwner>> = LazyInit::new();

/// Return a retained handle to the registered DRM device, if any.
pub fn device() -> Option<Arc<DeviceOwner>> {
    DEVICE.get().cloned()
}

/// Register the DRM device only when the selected renderer owns a usable
/// display. A firmware framebuffer may belong to a different registration.
pub(crate) fn init_device() -> Result<(), i32> {
    if DEVICE.is_inited() || ax_graphics::identity().is_none_or(|id| id.driver_name != "virtio_gpu")
    {
        return Ok(());
    }
    let Some(id) = ax_graphics::default_render_id() else {
        return Ok(());
    };
    let Ok(session) = DisplaySession::open(id) else {
        return Ok(());
    };
    let Some(output) = first_connected_output(&session) else {
        return Ok(());
    };
    super::runtime::init()?;
    let private = Arc::new(DriverPrivate {
        prime: PrimeDevice {
            dma: session.dma().map_err(|_| -drm_kapi::config::ENODEV)?,
        },
        output,
        cursor: kms::CursorPlane::discover(&session, output),
        session,
        scanout: spin::Mutex::new([kms::Binding::default(); 2]),
        pipe: UnsafeCell::new(OutputObjects::new()),
        // SAFETY: The connector record follows the same C zero-init contract before `drm_connector_init`.
        connector: UnsafeCell::new(unsafe { core::mem::zeroed() }),
    });

    let device = DeviceRef::allocate(&private)?;
    let drm = device.0.as_ptr();
    // SAFETY: The device has not been published and both owners are live.
    let init_result = unsafe { init_drm_device(drm, &private) };
    if init_result != 0 {
        return Err(init_result);
    }

    // Interruptless devices depend on this pump. Start it before userspace
    // can open the node and arm its first fence.
    fence::init()?;
    ax_graphics::set_completion_notifier(fence::on_gpu_completion);

    // SAFETY: `drm` is fully initialized and ready to be registered with the system.
    let register_result = unsafe { drm_dev_register(drm, 0) };
    if register_result != 0 {
        return Err(register_result);
    }
    // SAFETY: `drm` is registered and `init_drm_device` initialized the connector.
    unsafe { probe_initial_modes(drm, private.connector.get()) };

    DEVICE.init_once(Arc::new(DeviceOwner {
        drm: device,
        private,
    }));
    Ok(())
}

/// Linux fills each connector's mode list once at load, from the in-kernel
/// fbdev client's initial configuration, so a first `GETCONNECTOR` that passes
/// a nonzero `count_modes` already sees the modes. There is no in-kernel
/// client here, so run that probe directly.
///
/// # Safety
///
/// `drm` must be a registered device and `connector` an initialized connector
/// of it whose `funcs` table outlives the call.
unsafe fn probe_initial_modes(drm: *mut DrmDevice, connector: *mut DrmConnector) {
    // SAFETY: the caller guarantees both objects are live; `mode_config.mutex`
    // serializes the probe with GETCONNECTOR, as `fill_modes` requires.
    unsafe {
        let config = ptr::addr_of_mut!((*drm).mode_config);
        let Some(fill_modes) = (*(*connector).funcs).fill_modes else {
            return;
        };
        drm_kapi::mutex::mutex_lock(ptr::addr_of_mut!((*config).mutex));
        fill_modes(connector, (*config).max_width, (*config).max_height);
        drm_kapi::mutex::mutex_unlock(ptr::addr_of_mut!((*config).mutex));
    }
}

/// First connected output of the native topology this KMS device drives.
fn first_connected_output(session: &DisplaySession) -> Option<OutputId> {
    let (topology, _) = session.snapshot().ok()?;
    topology
        .outputs
        .iter()
        .find(|output| output.connection == transaction::ConnectionState::Connected)
        .map(|output| output.id)
}

/// # Safety
///
/// - `drm` must point to a live, allocated `DrmDevice` that has not yet been registered.
/// - `private` must have stable memory addresses for its embedded KMS objects.
unsafe fn init_drm_device(drm: *mut DrmDevice, private: &DriverPrivate) -> i32 {
    if drm.is_null() {
        return -drm_kapi::config::EINVAL;
    }
    let formats = match kms::scanout_formats(private) {
        Ok(formats) => formats,
        Err(error) => return error,
    };
    // SAFETY: `drm` is verified non-null and points to a newly allocated `DrmDevice`.
    // KMS records inside `private` have stable addresses for the device's lifetime.
    unsafe {
        let ret = drmm_mode_config_init(drm);
        if ret != 0 {
            return ret;
        }
        (*drm).mode_config.min_width = kms::MIN_MODE;
        (*drm).mode_config.min_height = kms::MIN_MODE;
        (*drm).mode_config.max_width = kms::MAX_MODE;
        (*drm).mode_config.max_height = kms::MAX_MODE;
        (*drm).mode_config.preferred_depth = 24;
        (*drm).mode_config.fb_modifiers_not_supported = true;
        (*drm).mode_config.funcs = ptr::addr_of!(MODE_FUNCS) as *mut _;
        (*drm).mode_config.helper_private = ptr::addr_of!(MODE_HELPER_FUNCS) as *mut _;

        let ret = drm_vblank_init(drm, 1);
        if ret != 0 {
            return ret;
        }
        let connector = private.connector.get();
        let ret = drm_connector_init(
            drm,
            connector,
            ptr::addr_of!(CONNECTOR_FUNCS),
            DRM_MODE_CONNECTOR_VIRTUAL as i32,
        );
        if ret != 0 {
            return ret;
        }
        (*connector).helper_private = ptr::addr_of!(CONNECTOR_HELPER_FUNCS) as *mut _;

        let ret = (*private.pipe.get()).register(drm, connector, &formats);
        if ret != 0 {
            drm_connector_cleanup(connector);
            return ret;
        }
        let pipe = private.pipe.get();
        if let Some(cursor) = &private.cursor {
            let status = cursor.register(drm, ptr::addr_of_mut!((*pipe).crtc));
            if status != 0 {
                return status;
            }
        }
        kdrm_core::drm_mode_config_upstream::drm_mode_config_reset(drm);
        0
    }
}

/// # Safety
///
/// `drm` must be null or point to a live `DrmDevice` whose `dev_private` contains a valid `DriverPrivate` pointer.
pub(crate) unsafe fn private_from_device<'a>(drm: *mut DrmDevice) -> Option<&'a DriverPrivate> {
    if drm.is_null() {
        return None;
    }
    // SAFETY: Every callback receives the live device allocated above. Its
    // dev_private pointer owns a strong Arc until `drm_release` runs.
    unsafe { (*drm).dev_private.cast::<DriverPrivate>().as_ref() }
}

/// # Safety
///
/// `drm` must be null or point to a live `DrmDevice` being released at final teardown by kdrm-core.
unsafe extern "C" fn drm_release(drm: *mut DrmDevice) {
    if drm.is_null() {
        return;
    }
    // SAFETY: kdrm-core invokes release once at final device teardown; the raw
    // pointer is the unique strong Arc reference transferred during init.
    unsafe {
        let raw = (*drm).dev_private.cast::<DriverPrivate>();
        (*drm).dev_private = ptr::null_mut();
        if !raw.is_null() {
            drop(Arc::from_raw(raw));
        }
    }
}
