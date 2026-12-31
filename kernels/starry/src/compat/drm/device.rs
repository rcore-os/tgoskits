// SPDX-License-Identifier: MIT
// Copyright 2026 The TGOSKits contributors.
//! Registered DRM device and its lifetime-owned RDIF adapter state.

use alloc::{sync::Arc, vec::Vec};
use core::{
    cell::UnsafeCell,
    ffi::c_void,
    ptr::{self, NonNull},
};

use ax_graphics::{
    DisplaySession, RenderSession,
    rdif_display::{OutputId, transaction},
};
use ax_lazyinit::LazyInit;
use linux_drm_uapi::uapi_drm_consts::{DRM_MODE_CONNECTOR_HDMIA, DRM_MODE_CONNECTOR_VIRTUAL};

use crate::compat::drm::{
    backend::{fence, gem, host_blob::BarSlots, kms, output::OutputObjects, virtgpu},
    display::{
        atomic_state_helper::{
            drm_atomic_helper_connector_destroy_state, drm_atomic_helper_connector_duplicate_state,
            drm_atomic_helper_connector_reset,
        },
        connector::{drm_connector_cleanup, drm_connector_init},
        connector_types::{DrmConnector, DrmConnectorFuncs},
        mode_config::drmm_mode_config_init,
        mode_config_types::DrmModeConfigFuncs,
        mode_object::{
            DRIVER_ATOMIC, DRIVER_CURSOR_HOTSPOT, DRIVER_GEM, DRIVER_MODESET, DRIVER_RENDER,
        },
        modeset_helper_vtables_types::{DrmConnectorHelperFuncs, DrmModeConfigHelperFuncs},
        vblank::drm_vblank_init,
    },
    runtime::{config::ENODEV, types::RtSpinLock},
    session::{
        device_types::DrmDevice,
        drv::{drm_dev_alloc, drm_dev_put, drm_dev_register, drm_dev_unregister},
        drv_types::DrmDriver,
        file::OpenFile,
        file_types::DrmFile,
    },
};

pub(super) const VERSION: super::DriverVersion = super::DriverVersion {
    numbers: [0, 1, 0],
    name: c"virtio_gpu",
    date: c"0",
    description: c"VirtIO GPU",
};

pub(super) const SOFTWARE_VERSION: super::DriverVersion = super::DriverVersion {
    numbers: [1, 0, 0],
    name: c"simpledrm",
    date: c"0",
    description: c"Firmware framebuffer",
};

/// # Safety
/// `dev` is live and was allocated by this driver's registration.
unsafe fn prime_dma_device(
    dev: *mut DrmDevice,
    key: *mut c_void,
) -> Result<dma_api::DeviceDma, i32> {
    // SAFETY: The device's private reference owns this registration.
    let private = unsafe { private_from_device(dev) }.ok_or(-ENODEV)?.gpu()?;
    // The core passes the registration's stable address as an opaque key.
    // Authenticate it against this device, not the global default renderer.
    if !ptr::eq(key.cast_const(), ptr::from_ref(&private.prime_dma).cast()) {
        return Err(-ENODEV);
    }
    Ok(private.prime_dma.clone())
}

/// Adapter state retained by the core DRM device until its final release.
pub(crate) struct DriverPrivate {
    gpu: Option<RenderPrivate>,
    kms: Option<KmsPrivate>,
}
pub(super) struct RenderPrivate {
    prime_dma: dma_api::DeviceDma,
    pub(super) render: RenderSession,
    pub(super) bar_slots: Arc<BarSlots>,
}

impl DriverPrivate {
    pub(super) fn gpu(&self) -> Result<&RenderPrivate, i32> {
        self.gpu.as_ref().ok_or(-ENODEV)
    }

    fn new(render: RenderSession) -> Result<(Arc<Self>, Vec<u32>), i32> {
        let (kms, formats) = match open_kms(&render) {
            Some((kms, formats)) => (Some(kms), formats),
            None => (None, Vec::new()),
        };
        let prime_dma = render.dma().map_err(gem::gpu_error_to_errno)?;
        Ok((
            Arc::new(Self {
                gpu: Some(RenderPrivate {
                    prime_dma,
                    render,
                    bar_slots: Arc::default(),
                }),
                kms,
            }),
            formats,
        ))
    }
}

/// KMS objects belong to the selected output, including display-only owners.
/// The core retains their stable addresses through its private reference.
pub(super) struct KmsPrivate {
    pub(crate) output: OutputId,
    connector_type: u32,
    /// Native display session of the same registration, opened once at
    /// initialization. All display queries, admission and retirement travel
    /// through it; there is no second display interface on this owner.
    pub(crate) session: DisplaySession,
    pub(crate) cursor: Option<kms::CursorPlane>,
    pub(crate) scanout: RtSpinLock<[kms::Binding; 2]>,
    pub(crate) pipe: UnsafeCell<OutputObjects>,
    pub(crate) connector: UnsafeCell<DrmConnector>,
}

// SAFETY: The output and connector are initialized before publication. DRM
// serializes modesets and every callback table has static storage.
unsafe impl Send for KmsPrivate {}
// SAFETY: See the `Send` proof; shared callbacks do not mutate the KMS objects
// or helper table outside DRM modeset serialization.
unsafe impl Sync for KmsPrivate {}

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
    debugfs_init: None,
    gem_prime_import: None,
    prime_dma_device: Some(prime_dma_device),
    gem_prime_import_mapping: Some(gem::prime_import_mapping),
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
        | super::DRIVER_SYNCOBJ
        | super::DRIVER_SYNCOBJ_TIMELINE,
});

#[cfg(feature = "panthor")]
static PANTHOR_DRIVER: SyncDriver = SyncDriver(DrmDriver {
    load: None,
    open: None,
    postclose: None,
    unload: None,
    release: Some(drm_release),
    debugfs_init: None,
    gem_prime_import: None,
    prime_dma_device: None,
    gem_prime_import_mapping: None,
    major: super::panthor::VERSION.numbers[0],
    minor: super::panthor::VERSION.numbers[1],
    patchlevel: super::panthor::VERSION.numbers[2],
    name: super::panthor::VERSION.name.as_ptr().cast_mut(),
    desc: super::panthor::VERSION.description.as_ptr().cast_mut(),
    driver_features: DRIVER_GEM
        | DRIVER_MODESET
        | DRIVER_ATOMIC
        | DRIVER_RENDER
        | super::DRIVER_SYNCOBJ
        | super::DRIVER_SYNCOBJ_TIMELINE,
});

#[cfg(feature = "panthor")]
pub(super) fn is_panthor(open: &OpenFile) -> bool {
    // SAFETY: The open file pins both immutable links and the device driver.
    let driver = unsafe { (*(*(*open.as_ptr()).minor).dev).driver };
    is_panthor_driver(driver)
}

#[cfg(feature = "panthor")]
pub(super) fn is_panthor_driver(driver: *const DrmDriver) -> bool {
    ptr::eq(driver, &PANTHOR_DRIVER.0)
}

static SOFTWARE_DRIVER: SyncDriver = SyncDriver(DrmDriver {
    load: None,
    open: None,
    postclose: None,
    unload: None,
    release: Some(drm_release),
    debugfs_init: None,
    gem_prime_import: None,
    prime_dma_device: None,
    gem_prime_import_mapping: None,
    major: SOFTWARE_VERSION.numbers[0],
    minor: SOFTWARE_VERSION.numbers[1],
    patchlevel: SOFTWARE_VERSION.numbers[2],
    name: SOFTWARE_VERSION.name.as_ptr().cast_mut(),
    desc: SOFTWARE_VERSION.description.as_ptr().cast_mut(),
    driver_features: DRIVER_GEM | DRIVER_MODESET | DRIVER_ATOMIC,
});

static MODE_FUNCS: DrmModeConfigFuncs = DrmModeConfigFuncs {
    fb_create: Some(kms::fb_create),
    mode_valid: Some(kms::mode_valid),
    atomic_check: Some(kms::atomic_check),
    atomic_commit: Some(kms::atomic_commit),
};

static MODE_HELPER_FUNCS: DrmModeConfigHelperFuncs = DrmModeConfigHelperFuncs {
    atomic_commit_tail: Some(kms::atomic_commit_tail),
};

static CONNECTOR_FUNCS: DrmConnectorFuncs = DrmConnectorFuncs {
    dpms: None,
    reset: Some(drm_atomic_helper_connector_reset),
    detect: Some(kms::connector_detect),
    force: None,
    fill_modes: Some(
        crate::compat::drm::display::probe_helper::drm_helper_probe_single_connector_modes,
    ),
    set_property: None,
    late_register: None,
    early_unregister: None,
    destroy: Some(kms::connector_destroy),
    atomic_duplicate_state: Some(drm_atomic_helper_connector_duplicate_state),
    atomic_destroy_state: Some(drm_atomic_helper_connector_destroy_state),
    atomic_set_property: None,
    atomic_get_property: None,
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
        let (driver, parent) = match &private.gpu {
            Some(gpu) => (
                &DRM_DRIVER.0,
                ptr::from_ref(&gpu.prime_dma).cast_mut().cast(),
            ),
            #[cfg(feature = "panthor")]
            None if ax_driver::mali::properties().is_some() => (&PANTHOR_DRIVER.0, ptr::null_mut()),
            None => (&SOFTWARE_DRIVER.0, ptr::null_mut()),
        };
        // SAFETY: The driver is static. The core retains the parent through
        // the private reference transferred below until its release callback.
        let drm = unsafe { drm_dev_alloc(driver, parent) };
        let device = Self(NonNull::new(drm).ok_or(-crate::compat::drm::runtime::config::ENOMEM)?);
        // SAFETY: Initialization is exclusive until the device is registered.
        unsafe {
            match &private.kms {
                None => {
                    (*drm).driver_features &=
                        !(DRIVER_MODESET | DRIVER_ATOMIC | DRIVER_CURSOR_HOTSPOT)
                }
                Some(kms) if kms.cursor.is_none() => {
                    (*drm).driver_features &= !DRIVER_CURSOR_HOTSPOT;
                }
                Some(_) => {}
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
/// The core device retains the selected RenderSession and any KMS state
/// through its private reference. Opens share that same binding.
pub struct DeviceOwner {
    drm: DeviceRef,
}

// SAFETY: The core device is internally synchronized by the DRM core; the private
// state follows the KMS serialization documented above. The GPU transport is
// not stored here and remains owned by ax-graphics.
unsafe impl Send for DeviceOwner {}
// SAFETY: Shared access only returns the stable core pointer or immutable
// metadata; mutation is performed through the DRM core callbacks.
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

/// Register the selected render device even when it has no KMS-compatible
/// output. An independently registered boot display remains a framebuffer.
pub(crate) fn init_device() -> Result<(), i32> {
    if DEVICE.is_inited() {
        return Ok(());
    }
    let (private, formats) = if let Some(id) = ax_graphics::default_render_id() {
        let render = RenderSession::open(id).map_err(gem::gpu_error_to_errno)?;
        if render
            .identity()
            .map_err(gem::gpu_error_to_errno)?
            .driver_name
            != "virtio_gpu"
        {
            return Ok(());
        }
        DriverPrivate::new(render)?
    } else {
        let Some(id) = ax_graphics::boot_display_id() else {
            return Ok(());
        };
        let session = DisplaySession::open(id).map_err(|_| -ENODEV)?;
        let (kms, formats) = display_kms(session).ok_or(-ENODEV)?;
        (
            Arc::new(DriverPrivate {
                gpu: None,
                kms: Some(kms),
            }),
            formats,
        )
    };
    super::runtime::init()?;

    let device = DeviceRef::allocate(&private)?;
    let drm = device.0.as_ptr();
    if let Some(kms) = &private.kms {
        // SAFETY: The device has not been published and both owners are live.
        let init_result = unsafe { init_kms(drm, kms, &formats) };
        if init_result != 0 {
            return Err(init_result);
        }
    }

    // Interruptless devices depend on this pump. Start it before userspace
    // can open the node and arm its first fence.
    fence::init()?;
    if let Some(gpu) = &private.gpu {
        gpu.render.set_completion_notifier(fence::on_gpu_completion);
    }

    // SAFETY: `drm` is fully initialized and ready to be registered with the system.
    let register_result = unsafe { drm_dev_register(drm, 0) };
    if register_result != 0 {
        return Err(register_result);
    }
    if let Some(kms) = &private.kms {
        // SAFETY: `drm` is registered and `init_kms` initialized the connector.
        unsafe { probe_initial_modes(drm, kms.connector.get()) };
    }

    DEVICE.init_once(Arc::new(DeviceOwner { drm: device }));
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
        crate::compat::drm::runtime::mutex::mutex_lock(ptr::addr_of_mut!((*config).mutex));
        fill_modes(connector, (*config).max_width, (*config).max_height);
        crate::compat::drm::runtime::mutex::mutex_unlock(ptr::addr_of_mut!((*config).mutex));
    }
}

/// The current backend can only make native views of same-owner resources.
fn open_kms(render: &RenderSession) -> Option<(KmsPrivate, Vec<u32>)> {
    if !render.capabilities().ok()?.supports_image_2d {
        return None;
    }
    let session = DisplaySession::open(render.device_id()).ok()?;
    display_kms(session)
}
fn display_kms(session: DisplaySession) -> Option<(KmsPrivate, Vec<u32>)> {
    let (topology, _) = session.snapshot().ok()?;
    let (output, kind, formats) = topology
        .outputs
        .iter()
        .filter(|output| output.connection == transaction::ConnectionState::Connected)
        .find_map(|output| {
            kms::scanout_formats(&topology, output.id)
                .ok()
                .map(|formats| (output.id, output.kind, formats))
        })?;
    let kms = KmsPrivate {
        output,
        connector_type: match kind {
            ax_graphics::rdif_display::OutputKind::Hdmi => DRM_MODE_CONNECTOR_HDMIA,
            _ => DRM_MODE_CONNECTOR_VIRTUAL,
        },
        cursor: kms::CursorPlane::discover(&session, output),
        session,
        scanout: RtSpinLock::new([kms::Binding::default(); 2]),
        pipe: UnsafeCell::new(OutputObjects::new()),
        // SAFETY: The connector follows the C zero-init contract before drm_connector_init.
        connector: UnsafeCell::new(unsafe { core::mem::zeroed() }),
    };
    Some((kms, formats))
}

/// # Safety
///
/// - `drm` must point to a live, allocated `DrmDevice` that has not yet been registered.
/// - `private` must have stable memory addresses for its embedded KMS objects.
unsafe fn init_kms(drm: *mut DrmDevice, private: &KmsPrivate, formats: &[u32]) -> i32 {
    // SAFETY: The caller supplies a newly allocated `DrmDevice`.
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
            private.connector_type as i32,
        );
        if ret != 0 {
            return ret;
        }
        (*connector).helper_private = ptr::addr_of!(CONNECTOR_HELPER_FUNCS) as *mut _;

        let ret = (*private.pipe.get()).register(drm, connector, formats);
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
        crate::compat::drm::display::mode_config::drm_mode_config_reset(drm);
        0
    }
}

/// # Safety
///
/// `drm` must be null or remain live for the returned borrow.
pub(super) unsafe fn private_from_device<'a>(drm: *mut DrmDevice) -> Option<&'a DriverPrivate> {
    if drm.is_null() {
        return None;
    }
    // SAFETY: The caller holds the live device. The immutable driver table
    // identifies the type of the private Arc installed before publication.
    unsafe {
        let driver = (*drm).driver;
        let known = ptr::eq(driver, &DRM_DRIVER.0) || ptr::eq(driver, &SOFTWARE_DRIVER.0);
        #[cfg(feature = "panthor")]
        let known = known || is_panthor_driver(driver);
        if !known {
            return None;
        }
        (*drm).dev_private.cast::<DriverPrivate>().as_ref()
    }
}

/// # Safety
/// The caller retains a live device of this driver for the returned borrow.
pub(super) unsafe fn kms_from_device<'a>(drm: *mut DrmDevice) -> Option<&'a KmsPrivate> {
    // SAFETY: The live DRM device retains its immutable private reference.
    unsafe { private_from_device(drm) }?.kms.as_ref()
}

pub(super) fn private_for_open(open: &OpenFile) -> Result<&DriverPrivate, i32> {
    // SAFETY: The open file pins the minor and its device.
    unsafe { private_from_file(open.as_ptr()) }.ok_or(-ENODEV)
}

/// # Safety
/// `file` is a live DRM file with an acquired minor and stays live for the borrow.
pub(super) unsafe fn private_from_file<'a>(file: *const DrmFile) -> Option<&'a DriverPrivate> {
    // SAFETY: The caller retains the file, minor and device references.
    unsafe { private_from_device((*(*file).minor).dev) }
}

/// # Safety
///
/// `drm` must be null or point to a live `DrmDevice` being released at final teardown by the DRM core.
unsafe extern "C" fn drm_release(drm: *mut DrmDevice) {
    if drm.is_null() {
        return;
    }
    // SAFETY: the DRM core invokes release once at final device teardown; the raw
    // pointer is the unique strong Arc reference transferred during init.
    unsafe {
        let raw = (*drm).dev_private.cast::<DriverPrivate>();
        (*drm).dev_private = ptr::null_mut();
        if !raw.is_null() {
            drop(Arc::from_raw(raw));
        }
    }
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use alloc::{boxed::Box, vec};
    use core::{
        num::NonZeroU64,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use ax_driver::{DriverGeneric, display::GraphicsOwner};
    use ax_graphics::{
        BootDisplay, GpuRegistration,
        rdif_display::OutputKind,
        rdif_image::FourCc,
        render::{
            BufferDescriptor, BufferHandle, BusIdentity, Completion, CompletionStatus,
            DriverVersion, GpuCapabilities, GpuError, GpuIdentity, ReclaimedResource, RenderDevice,
            ResourceTeardownRequest,
        },
    };
    use dma_api::{
        DeviceDma, DmaCoherency, DmaConstraints, DmaDeviceInfo, DmaDomainId, DmaMapping,
    };

    use super::*;

    struct TestOwner {
        name: &'static str,
        display: Option<transaction::DisplayTopology>,
        display_state: transaction::DisplayState,
        releases: Option<Arc<AtomicUsize>>,
    }

    impl DriverGeneric for TestOwner {
        fn name(&self) -> &str {
            self.name
        }
    }

    impl GraphicsOwner for TestOwner {
        fn gpu(&mut self) -> Option<&mut dyn RenderDevice> {
            if self.releases.is_some() {
                Some(self)
            } else {
                None
            }
        }

        fn select_native_display(&mut self) -> Result<(), transaction::DisplayError> {
            self.display
                .as_ref()
                .map(|_| ())
                .ok_or(transaction::DisplayError::Unsupported)
        }

        fn native_display(&mut self) -> Option<&mut dyn transaction::DisplayController> {
            if self.display.is_some() {
                Some(self)
            } else {
                None
            }
        }

        fn try_stop_dma(&mut self) -> bool {
            true
        }
    }

    impl transaction::DisplayController for TestOwner {
        fn topology(&self) -> &transaction::DisplayTopology {
            self.display.as_ref().unwrap()
        }

        fn state(&self) -> &transaction::DisplayState {
            &self.display_state
        }

        fn import_image(
            &mut self,
            request: transaction::ImageMapping,
        ) -> Result<
            transaction::Submission<transaction::DisplayImageId>,
            transaction::SubmitError<transaction::ImageMapping, transaction::DisplayError>,
        > {
            Err(transaction::SubmitError::Rejected {
                request,
                error: transaction::DisplayError::Unsupported,
            })
        }

        fn release_image(
            &mut self,
            _: transaction::DisplayImageId,
        ) -> Result<transaction::Submission<()>, transaction::DisplayError> {
            Err(transaction::DisplayError::Unsupported)
        }

        fn check(
            &self,
            _: &transaction::DisplayTransaction,
            _: &[transaction::ImageCandidate],
        ) -> Result<(), transaction::DisplayError> {
            Err(transaction::DisplayError::Unsupported)
        }

        fn submit(
            &mut self,
            request: transaction::DisplayTransaction,
        ) -> Result<
            transaction::Submission<transaction::CommitId>,
            transaction::SubmitError<transaction::DisplayTransaction, transaction::DisplayError>,
        > {
            Err(transaction::SubmitError::Rejected {
                request,
                error: transaction::DisplayError::Unsupported,
            })
        }

        fn service(
            &mut self,
            _: &mut dyn transaction::DisplayEventSink,
        ) -> Result<(), transaction::DisplayError> {
            Ok(())
        }
    }

    impl RenderDevice for TestOwner {
        fn identity(&self) -> GpuIdentity {
            GpuIdentity {
                driver_name: "virtio_gpu".into(),
                device_name: self.name.into(),
                driver_version: DriverVersion {
                    major: 0,
                    minor: 1,
                    patch: 0,
                },
                description: self.name.into(),
                bus: BusIdentity::Virtual,
                modalias: None,
            }
        }

        fn capabilities(&self) -> GpuCapabilities {
            GpuCapabilities {
                dma_domain: DmaDomainId::Direct,
                supports_image_2d: true,
                supports_3d: false,
                supports_blob: true,
                supports_context_init: false,
            }
        }

        fn create_buffer(
            &mut self,
            _: BufferDescriptor,
            _: DmaMapping,
        ) -> Result<BufferHandle, GpuError> {
            Err(GpuError::Unsupported)
        }

        fn buffer_backing(&self, _: BufferHandle) -> Result<Option<DmaMapping>, GpuError> {
            Ok(None)
        }

        unsafe fn release_buffer(
            &mut self,
            request: ResourceTeardownRequest,
        ) -> Result<(), (GpuError, ResourceTeardownRequest)> {
            assert_eq!(request.resource.id().get(), 1);
            self.releases
                .as_ref()
                .unwrap()
                .fetch_add(1, Ordering::Relaxed);
            Ok(())
        }

        fn service_retirements(&mut self) -> bool {
            false
        }

        fn take_reclaimed_resource(&mut self) -> Option<ReclaimedResource> {
            None
        }

        fn completion_status(&mut self, _: Completion) -> Result<CompletionStatus, GpuError> {
            Ok(CompletionStatus::Complete)
        }
    }

    fn registration(
        name: &'static str,
        display: Option<transaction::DisplayTopology>,
        releases: Option<Arc<AtomicUsize>>,
    ) -> (GpuRegistration, DeviceDma) {
        let dma = axklib::dma::device(DmaDeviceInfo::new(
            DmaDomainId::Direct,
            DmaCoherency::Coherent,
            DmaConstraints::new(u64::MAX),
        ));
        (
            GpuRegistration {
                device: Box::new(TestOwner {
                    name,
                    display,
                    display_state: transaction::DisplayState::default(),
                    releases,
                }),
                dma: dma.clone(),
                irq: None,
            },
            dma,
        )
    }

    #[test]
    fn render_only_drm_uses_its_own_dma_and_retires_only_its_local_resource() {
        use transaction as tx;

        let output = OutputId::new(1);
        let pipeline = tx::PipelineId::new(1);
        let mode = tx::Mode::Virtual(tx::VirtualMode {
            size: tx::Size {
                width: 64,
                height: 64,
            },
            refresh_millihertz: Some(60_000),
        });
        let topology = tx::DisplayTopology {
            outputs: vec![tx::OutputInfo {
                id: output,
                connection: tx::ConnectionState::Connected,
                kind: OutputKind::Virtual,
                modes: vec![tx::ModeInfo {
                    mode,
                    preferred: true,
                }],
                possible_pipelines: vec![pipeline],
            }],
            pipelines: vec![tx::PipelineInfo {
                id: pipeline,
                modes: vec![mode],
                presentation: tx::PresentationCapability::None,
            }],
            layers: vec![tx::LayerInfo {
                id: tx::LayerId::new(1),
                possible_pipelines: vec![pipeline],
                capabilities: tx::LayerCapabilities::Primary(tx::SurfaceCapabilities {
                    formats: vec![tx::ImageFormat::linear(FourCc::XRGB8888)],
                    source_width: 1..=64,
                    source_height: 1..=64,
                    destination_width: 1..=64,
                    destination_height: 1..=64,
                    scaling: false,
                    blending: vec![],
                }),
            }],
        };
        let default_releases = Arc::new(AtomicUsize::new(0));
        let owner_releases = Arc::new(AtomicUsize::new(0));
        let (display, display_dma) = registration("display", Some(topology.clone()), None);
        let (default, default_dma) =
            registration("render-a", Some(topology), Some(default_releases.clone()));
        let (target, target_dma) = registration("render-b", None, Some(owner_releases.clone()));
        ax_graphics::init_gpu([display, default, target], BootDisplay::NativeSession);
        ax_graphics::set_irq_work_notifier(|| {});

        let display = DisplaySession::open(ax_graphics::boot_display_id().unwrap()).unwrap();
        assert_eq!(display.snapshot().unwrap().0.outputs[0].id, output);
        let id = ax_graphics::registered_gpu_devices()
            .into_iter()
            .find(|(_, identity)| identity.device_name == "render-b")
            .unwrap()
            .0;
        let default_render =
            RenderSession::open(ax_graphics::default_render_id().unwrap()).unwrap();
        assert_ne!(id, default_render.device_id());
        let (kms, formats) = open_kms(&default_render).unwrap();
        assert_eq!(kms.session.device_id(), default_render.device_id());
        assert_ne!(kms.session.device_id(), display.device_id());
        assert_eq!(
            formats,
            [linux_drm_uapi::uapi_drm_consts::DRM_FORMAT_XRGB8888]
        );

        static DEFAULT_WAKES: AtomicUsize = AtomicUsize::new(0);
        static OWNER_WAKES: AtomicUsize = AtomicUsize::new(0);
        default_render.set_completion_notifier(|| {
            DEFAULT_WAKES.fetch_add(1, Ordering::Relaxed);
        });
        let render = RenderSession::open(id).unwrap();
        render.set_completion_notifier(|| {
            OWNER_WAKES.fetch_add(1, Ordering::Relaxed);
        });
        let (private, _) = DriverPrivate::new(render).unwrap();

        let owner = DeviceOwner {
            drm: DeviceRef::allocate(&private).unwrap(),
        };
        let dev = owner.raw();
        // SAFETY: The allocation is private and retained, and render-only
        // devices do not require initialized KMS objects at registration.
        assert_eq!(unsafe { drm_dev_register(dev, 0) }, 0);
        let open = OpenFile::open(owner.render_minor_index().unwrap()).unwrap();
        assert_eq!(
            open.driver_features() & (DRIVER_RENDER | DRIVER_GEM | DRIVER_MODESET),
            DRIVER_RENDER | DRIVER_GEM
        );
        let key = ptr::from_ref(&private.gpu().unwrap().prime_dma)
            .cast_mut()
            .cast();
        // SAFETY: The opened device pins the driver and its DMA key.
        let dma = unsafe { prime_dma_device(dev, key) }.unwrap();
        assert!(dma.same_scope(&target_dma));
        assert!(!dma.same_scope(&default_dma) && !dma.same_scope(&display_dma));

        // Both fake renderers can release local handle 1. Only the owner of
        // the GEM object should receive the request, after the last GEM pin.
        let resource = BufferHandle::new(NonZeroU64::new(1).unwrap());
        let initialization = fence::tests::withheld_completion();
        let (handle, pin) =
            gem::tests::publish_host_resource(&open, resource, initialization.clone());
        let wait = linux_drm_uapi::virtgpu::DrmVirtgpu3dWait {
            handle,
            flags: linux_drm_uapi::virtgpu::VIRTGPU_WAIT_NOWAIT,
        };
        assert_eq!(
            virtgpu::wait(&open, &wait),
            Err(-crate::compat::drm::runtime::config::EBUSY)
        );
        // SAFETY: The fixture owns the reference representing this exact
        // initialization response, independently of the published GEM.
        unsafe { crate::compat::drm::sync::dma_fence::dma_fence_signal(initialization.as_ptr()) };
        assert_eq!(virtgpu::wait(&open, &wait), Ok(()));
        drop(private);
        drop(owner);
        open.close_handle(handle).unwrap();
        assert_eq!(owner_releases.load(Ordering::Relaxed), 0);
        drop(pin);
        assert_eq!(owner_releases.load(Ordering::Relaxed), 1);
        assert_eq!(default_releases.load(Ordering::Relaxed), 0);
        ax_graphics::service_irq_work().unwrap();
        assert_eq!(OWNER_WAKES.load(Ordering::Relaxed), 1);
        assert_eq!(DEFAULT_WAKES.load(Ordering::Relaxed), 0);
    }
}
