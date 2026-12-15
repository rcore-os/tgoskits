// SPDX-License-Identifier: MIT
// Copyright 2026 The TGOSKits contributors.
//! One-output DRM KMS adapter over the registered native display session.
//!
//! Every commit is planned as a native display transaction: topology, modes,
//! scanout resources and admission come from the same [`DisplaySession`], and
//! the atomic pre-swap hook submits only after the transaction was accepted.
//! The scanout image view belongs to the framebuffer, so `atomic_check` can run
//! the driver's own planner on the same handle a commit would use. A rejection
//! surfaces as the same synchronous errno it always did; a terminal failure
//! after acceptance travels through the display fence and closes admission on
//! this owner. Presentation stays a compat vblank event: the device advertises
//! no scan-edge capability, so nothing here claims physical scan timing.

mod cursor;
use alloc::{vec, vec::Vec};
use core::ptr;

use ax_graphics::{
    self, DisplayOperation, DisplaySession,
    rdif_display::{OutputId, transaction as tx},
    rdif_image::{FourCc, PlaneLayout},
    render::{BufferHandle, PixelFormat},
};
pub(crate) use cursor::CursorPlane;
use drm_kapi::config::err_ptr;
use kdrm_core::{
    drm_atomic_helper_upstream::{
        drm_atomic_helper_cleanup_planes, drm_atomic_helper_commit_error,
        drm_atomic_helper_commit_hw_done, drm_atomic_helper_commit_modeset_disables,
        drm_atomic_helper_commit_modeset_enables, drm_atomic_helper_commit_planes,
        drm_atomic_helper_commit_tail, drm_atomic_helper_fake_vblank,
        drm_atomic_helper_wait_for_vblanks,
    },
    drm_atomic_types::DrmAtomicCommit,
    drm_atomic_upstream::{
        drm_atomic_add_affected_planes, drm_atomic_get_new_crtc_state,
        drm_atomic_get_new_plane_state,
    },
    drm_connector_types::{
        CONNECTOR_STATUS_CONNECTED, CONNECTOR_STATUS_DISCONNECTED, DrmConnector,
    },
    drm_crtc_types::{DrmCrtc, DrmCrtcState},
    drm_device_types::DrmDevice,
    drm_framebuffer_types::DrmFramebuffer,
    drm_gem_types::DrmGemObject,
    drm_gem_upstream::{drm_gem_object_get, drm_gem_object_put},
    drm_modes_types::{DrmDisplayMode, DrmModeStatus, MODE_OK, MODE_VIRTUAL_X, MODE_VIRTUAL_Y},
    drm_modes_upstream::{drm_cvt_mode, drm_mode_probed_add},
    drm_plane_types::DrmPlaneState,
    drm_simple_kms_helper_types_upstream::DrmSimpleDisplayPipe,
    drm_vblank_helper_upstream::{
        drm_crtc_vblank_helper_disable_vblank_timer, drm_crtc_vblank_helper_enable_vblank_timer,
    },
    drm_vblank_types::DrmPendingVblankEvent,
};
use linux_drm_uapi::uapi_drm_consts::*;

use crate::compat::drm::{
    backend::{
        atomic,
        fence::{self, NativeReservation},
        gem,
    },
    device::{DriverPrivate, private_from_device},
};

const NEG_EINVAL: i32 = -drm_kapi::config::EINVAL;
const NEG_EBUSY: i32 = -drm_kapi::config::EBUSY;
const NEG_ENODEV: i32 = -drm_kapi::config::ENODEV;
const NEG_EIO: i32 = -drm_kapi::config::EIO;
const NEG_ENOMEM: i32 = -drm_kapi::config::ENOMEM;
const NEG_EOPNOTSUPP: i32 = -drm_kapi::config::EOPNOTSUPP;
const MIN_MODE: u32 = 32;
const MAX_MODE: u32 = 8192;
/// Placeholder image identity used by the pure planner path; the driver
/// substitutes the unpublished candidate before validating the layer.
const CHECK_IMAGE: tx::DisplayImageId = tx::DisplayImageId::new(0);

/// Bounded admission backpressure. The native engine serializes one primary
/// upload per scanout, so a flip that arrives while the previous transaction is
/// still in flight is explicitly *not accepted* and may be retried.
const ADMISSION_BUSY_RETRIES: usize = 50;

pub(crate) struct PrecommittedDisplay {
    atomic: *mut DrmAtomicCommit,
    accepted: Option<AcceptedDisplay>,
}

impl PrecommittedDisplay {
    fn reserved(atomic: *mut DrmAtomicCommit) -> Self {
        Self {
            atomic,
            accepted: None,
        }
    }
}

/// Open the boot display owner this KMS device describes. The runtime selected
/// the display generation at registration; this never switches it.
pub(crate) fn open_session() -> Option<DisplaySession> {
    let id = ax_graphics::boot_display_id()?;
    match DisplaySession::open(id) {
        Ok(session) => Some(session),
        Err(error) => {
            log::warn!("virtio-gpu: native display session unavailable: {error}");
            None
        }
    }
}

/// # Safety
///
/// `connector` may be null (in which case this function does nothing). If non-null,
/// it must point to an initialized `DrmConnector` belonging to this driver entering cleanup.
pub(crate) unsafe extern "C" fn connector_destroy(connector: *mut DrmConnector) {
    if connector.is_null() {
        return;
    }
    // SAFETY: connector was checked non-null above; cleaning up connector resources via drm_connector_cleanup.
    unsafe { kdrm_core::drm_connector_upstream::drm_connector_cleanup(connector) };
}

/// Adapt kdrm-core's const framebuffer-create helper to the mutable callback
/// signature used by this revision of `DrmModeConfigFuncs`.
///
/// # Safety
///
/// `dev`, `file`, and `cmd` must point to live, allocated DRM objects for the duration of the call.
/// `format` may be null (returns `-EINVAL`). If non-null, it must point to an initialized `DrmFormatInfo`.
pub(crate) unsafe extern "C" fn fb_create(
    dev: *mut DrmDevice,
    file: *mut kdrm_core::drm_file_types::DrmFile,
    format: *mut kdrm_core::drm_fourcc_types::DrmFormatInfo,
    cmd: *mut linux_drm_uapi::uapi_drm_mode_types::DrmModeFbCmd2,
) -> *mut DrmFramebuffer {
    // SAFETY: The DRM core passes live pointers for the duration of the
    // callback; drm_gem_fb_create only reads both argument structures.
    let Some(format_info) = (unsafe { format.as_ref() }) else {
        return err_ptr::<DrmFramebuffer>(NEG_EINVAL);
    };
    let pixel_format = match pixel_format_from_fourcc(format_info.format) {
        Some(format) => format,
        None => {
            // SAFETY: unsupported pixel format fallback; delegating to drm_gem_fb_create with caller-supplied dev, file, format info, and mode command.
            return unsafe {
                kdrm_core::drm_gem_framebuffer_helper_upstream::drm_gem_fb_create(
                    dev,
                    file,
                    format.cast_const(),
                    cmd.cast_const(),
                )
            };
        }
    };
    // SAFETY: format matched a supported PixelFormat; delegating to gem::create_framebuffer with caller-supplied device and mode command pointers.
    unsafe {
        gem::create_framebuffer(
            dev,
            file,
            format.cast_const(),
            cmd.cast_const(),
            pixel_format,
        )
    }
}

const DRM_PIXEL_FORMATS: [(u32, PixelFormat); 6] = [
    (DRM_FORMAT_XRGB8888, PixelFormat::Xrgb8888),
    (DRM_FORMAT_ARGB8888, PixelFormat::Argb8888),
    (DRM_FORMAT_XBGR8888, PixelFormat::Xbgr8888),
    (DRM_FORMAT_RGB565, PixelFormat::Rgb565),
    (DRM_FORMAT_RGB888, PixelFormat::Rgb888),
    (DRM_FORMAT_BGR888, PixelFormat::Bgr888),
];

fn pixel_format_from_fourcc(format: u32) -> Option<PixelFormat> {
    DRM_PIXEL_FORMATS
        .iter()
        .find_map(|(fourcc, pixel)| (*fourcc == format).then_some(*pixel))
}

/// FourCC of a pixel format this adapter can expose as a native primary image.
fn fourcc_of(pixel: PixelFormat) -> FourCc {
    match pixel {
        PixelFormat::Argb8888 => FourCc::ARGB8888,
        _ => FourCc::XRGB8888,
    }
}

fn pixel_format_of(fourcc: FourCc) -> Option<PixelFormat> {
    match fourcc {
        FourCc::XRGB8888 => Some(PixelFormat::Xrgb8888),
        FourCc::ARGB8888 => Some(PixelFormat::Argb8888),
        _ => None,
    }
}

/// Advertise only formats understood by both the output and this DRM adapter.
pub(crate) fn scanout_formats(private: &DriverPrivate) -> Result<Vec<u32>, i32> {
    let (topology, _) = private.session.snapshot().map_err(session_errno)?;
    let formats = primary_capabilities(&topology, private.output)?
        .formats
        .as_slice();
    let fourcc: Vec<u32> = DRM_PIXEL_FORMATS
        .iter()
        .filter_map(|(code, pixel)| {
            formats
                .iter()
                .any(|format| pixel_format_of(format.fourcc) == Some(*pixel))
                .then_some(*code)
        })
        .collect();
    if fourcc.is_empty() {
        return Err(NEG_EOPNOTSUPP);
    }
    Ok(fourcc)
}

/// Native topology of the one output this adapter drives.
fn primary_capabilities(
    topology: &tx::DisplayTopology,
    output: OutputId,
) -> Result<&tx::SurfaceCapabilities, i32> {
    let output = topology
        .outputs
        .iter()
        .find(|entry| entry.id == output)
        .ok_or(NEG_EOPNOTSUPP)?;
    let pipeline = *output.possible_pipelines.first().ok_or(NEG_EOPNOTSUPP)?;
    topology
        .layers
        .iter()
        .find_map(|entry| match entry.capabilities {
            tx::LayerCapabilities::Primary(ref capabilities)
                if entry.possible_pipelines.contains(&pipeline) =>
            {
                Some(capabilities)
            }
            _ => None,
        })
        .ok_or(NEG_EOPNOTSUPP)
}

fn output_modes(private: &DriverPrivate) -> Option<(bool, Vec<tx::ModeInfo>)> {
    let (topology, _) = private.session.snapshot().ok()?;
    let output = topology
        .outputs
        .iter()
        .find(|entry| entry.id == private.output)?;
    Some((
        output.connection == tx::ConnectionState::Connected,
        output.modes.clone(),
    ))
}

fn mode_dimensions(mode: tx::Mode) -> Option<(u32, u32)> {
    match mode {
        tx::Mode::Virtual(mode) => Some((mode.size.width, mode.size.height)),
        tx::Mode::Timed(mode) => Some((mode.horizontal.active, mode.vertical.active)),
    }
}

fn mode_refresh_millihz(mode: tx::Mode) -> Option<u32> {
    match mode {
        tx::Mode::Virtual(mode) => mode.refresh_millihertz,
        tx::Mode::Timed(mode) => {
            let axis = |axis: tx::AxisTiming| {
                u64::from(axis.active)
                    .saturating_add(u64::from(axis.front_porch))
                    .saturating_add(u64::from(axis.sync_width))
                    .saturating_add(u64::from(axis.back_porch))
            };
            let denominator = axis(mode.horizontal).checked_mul(axis(mode.vertical))?;
            if denominator == 0 || mode.pixel_clock_hz == 0 {
                return None;
            }
            let millihertz = mode.pixel_clock_hz.saturating_mul(1000) / denominator;
            Some(millihertz.min(u64::from(u32::MAX)) as u32)
        }
    }
}

/// # Safety
///
/// `connector` may be null (returns `CONNECTOR_STATUS_DISCONNECTED`). If non-null,
/// it must point to an initialized `DrmConnector` whose `dev` field points to a live `DrmDevice`.
pub(crate) unsafe extern "C" fn connector_detect(
    connector: *mut DrmConnector,
    _force: bool,
) -> u32 {
    if connector.is_null() {
        return CONNECTOR_STATUS_DISCONNECTED;
    }
    // SAFETY: connector was checked non-null above; reading its owning dev field.
    let dev = unsafe { (*connector).dev };
    // SAFETY: `dev_private` remains retained by the DRM core release callback.
    let Some(private) = (unsafe { private_from_device(dev) }) else {
        return CONNECTOR_STATUS_DISCONNECTED;
    };
    let connected = output_modes(private).is_some_and(|(connected, _)| connected);
    private
        .connected
        .store(connected, core::sync::atomic::Ordering::Release);
    if connected {
        CONNECTOR_STATUS_CONNECTED
    } else {
        CONNECTOR_STATUS_DISCONNECTED
    }
}

/// # Safety
///
/// `connector` may be null (returns 0). If non-null, it must point to an initialized
/// `DrmConnector` whose `dev` field points to this driver's `DrmDevice`. Probed modes
/// are added directly to `connector`.
pub(crate) unsafe extern "C" fn connector_get_modes(connector: *mut DrmConnector) -> i32 {
    if connector.is_null() {
        return 0;
    }
    // SAFETY: connector was checked non-null above; reading (*connector).dev to look up device private state.
    let dev = unsafe { (*connector).dev };
    // SAFETY: the core-owned device pointer remains valid during callbacks.
    let Some(private) = (unsafe { private_from_device(dev) }) else {
        return 0;
    };
    let Some((_, modes)) = output_modes(private).filter(|(connected, _)| *connected) else {
        private
            .connected
            .store(false, core::sync::atomic::Ordering::Release);
        return 0;
    };
    private
        .connected
        .store(true, core::sync::atomic::Ordering::Release);
    let mut count = 0;
    for info in modes {
        let Some((width, height)) = mode_dimensions(info.mode) else {
            continue;
        };
        if !valid_dimensions(width, height) {
            continue;
        }
        let refresh_hz = mode_refresh_millihz(info.mode)
            .map(|millihz| millihz.saturating_add(500) / 1000)
            .unwrap_or(60);
        // SAFETY: dev is the live core device and dimensions are bounded above.
        let display_mode = unsafe {
            drm_cvt_mode(
                dev,
                width as i32,
                height as i32,
                refresh_hz.clamp(1, 240) as i32,
                false,
                false,
                false,
            )
        };
        if display_mode.is_null() {
            continue;
        }
        if info.preferred {
            // SAFETY: `display_mode` is newly allocated and owned by DRM.
            unsafe {
                (*display_mode).r#type |=
                    linux_drm_uapi::uapi_drm_consts::DRM_MODE_TYPE_PREFERRED as u8;
            }
        }
        // SAFETY: the probe helper takes ownership and links the fresh mode.
        unsafe { drm_mode_probed_add(connector, display_mode) };
        count += 1;
    }
    count
}

/// # Safety
///
/// `mode` may be null (returns `MODE_VIRTUAL_X`). If non-null, it must point to
/// a readable `DrmDisplayMode`. `_connector` is unused and may be null.
pub(crate) unsafe extern "C" fn connector_mode_valid(
    _connector: *mut DrmConnector,
    mode: *mut DrmDisplayMode,
) -> DrmModeStatus {
    // SAFETY: the same validation handles null and uses only bounded mode fields.
    unsafe { pipe_mode_valid(ptr::null_mut(), mode) }
}

/// # Safety
///
/// `connector` may be null (returns null). If non-null, it must point to an initialized
/// `DrmConnector` whose `dev` points to this driver's `DrmDevice`. Returns a pointer
/// to the encoder embedded in the device's simple display pipe.
pub(crate) unsafe extern "C" fn best_encoder(
    connector: *mut DrmConnector,
) -> *mut kdrm_core::drm_encoder_types::DrmEncoder {
    if connector.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: connector is live for the callback duration.
    let dev = unsafe { (*connector).dev };
    // SAFETY: the device-private owner keeps the embedded pipe stable.
    let Some(private) = (unsafe { private_from_device(dev) }) else {
        return ptr::null_mut();
    };
    // SAFETY: pipe is initialized before registration and remains pinned in Arc.
    unsafe { ptr::addr_of_mut!((*private.pipe.get()).encoder) }
}

/// # Safety
///
/// `mode` may be null (returns `MODE_VIRTUAL_X`). If non-null, it must point to
/// a readable `DrmDisplayMode`. `_dev` is unused and may be null.
pub(crate) unsafe extern "C" fn mode_valid(
    _dev: *mut DrmDevice,
    mode: *mut DrmDisplayMode,
) -> DrmModeStatus {
    // SAFETY: mode validation is shared with the pipe callback.
    unsafe { pipe_mode_valid(ptr::null_mut(), mode) }
}

/// # Safety
///
/// `mode` may be null (returns `MODE_VIRTUAL_X`). If non-null, it must point to
/// an aligned, readable `DrmDisplayMode`. `_pipe` is unused and may be null.
pub(crate) unsafe extern "C" fn pipe_mode_valid(
    _pipe: *mut DrmSimpleDisplayPipe,
    mode: *const DrmDisplayMode,
) -> DrmModeStatus {
    if mode.is_null() {
        return MODE_VIRTUAL_X;
    }
    // SAFETY: mode is a valid core-owned mode record.
    let (width, height) = unsafe { ((*mode).hdisplay as u32, (*mode).vdisplay as u32) };
    if !(MIN_MODE..=MAX_MODE).contains(&width) {
        MODE_VIRTUAL_X
    } else if !(MIN_MODE..=MAX_MODE).contains(&height) {
        MODE_VIRTUAL_Y
    } else {
        MODE_OK
    }
}

/// # Safety
///
/// `pipe` may be null (in which case this function does nothing). If non-null, it must point
/// to an initialized `DrmSimpleDisplayPipe` whose `crtc.dev` points to this driver's `DrmDevice`.
pub(crate) unsafe extern "C" fn pipe_enable(
    pipe: *mut DrmSimpleDisplayPipe,
    _crtc_state: *mut DrmCrtcState,
    _plane_state: *mut DrmPlaneState,
) {
    if pipe.is_null() {
        return;
    }
    // SAFETY: pipe was checked non-null above; reading (*pipe).crtc.dev to resolve device private state.
    let dev = unsafe { (*pipe).crtc.dev };
    // SAFETY: DRM retains the associated device private state.
    if let Some(private) = unsafe { private_from_device(dev) } {
        private
            .connected
            .store(true, core::sync::atomic::Ordering::Release);
    }
}

/// One retained view and its matching DRM references. The two planes
/// advance independently, even when a transaction changes both at once.
#[derive(Clone, Copy, Default)]
pub(crate) struct Binding {
    object: *mut DrmGemObject,
    framebuffer: *mut DrmFramebuffer,
    image: Option<tx::DisplayImageId>,
}

/// Whether this commit ends a display read of a different object. Re-binding
/// the same object continues that read, so it publishes no new boundary.
fn requires_read_fence(displaced: *mut DrmGemObject, incoming: *mut DrmGemObject) -> bool {
    !displaced.is_null() && displaced != incoming
}

/// # Safety
///
/// `pipe` may be null (returns `-EINVAL`). If non-null, it must point to an initialized
/// `DrmSimpleDisplayPipe` containing an initialized `crtc`.
pub(crate) unsafe extern "C" fn pipe_enable_vblank(pipe: *mut DrmSimpleDisplayPipe) -> i32 {
    if pipe.is_null() {
        return NEG_EINVAL;
    }
    // SAFETY: pipe was checked non-null above; enabling vblank timer on (*pipe).crtc.
    unsafe { drm_crtc_vblank_helper_enable_vblank_timer(ptr::addr_of_mut!((*pipe).crtc)) }
}

/// # Safety
///
/// `pipe` may be null (in which case this function does nothing). If non-null, it must point
/// to an initialized `DrmSimpleDisplayPipe` containing an initialized `crtc`.
pub(crate) unsafe extern "C" fn pipe_disable_vblank(pipe: *mut DrmSimpleDisplayPipe) {
    if pipe.is_null() {
        return;
    }
    // SAFETY: pipe was checked non-null above; disabling vblank timer on (*pipe).crtc.
    unsafe { drm_crtc_vblank_helper_disable_vblank_timer(ptr::addr_of_mut!((*pipe).crtc)) };
}

/// Scanout state this commit resolves to, expressed in native display terms.
struct Resolved {
    output: OutputId,
    pipeline: tx::PipelineId,
    layer: tx::LayerId,
    connected: bool,
    /// Whether the CRTC is enabled and active with a bound primary plane.
    active: bool,
    mode: Option<tx::Mode>,
    mode_size: tx::Size,
    /// Plane source crop in 16.16 image pixels.
    source: tx::Crop,
    primary_update: bool,
    surface: Option<Surface>,
    cursor: Option<(tx::LayerId, cursor::Update)>,
}

struct Surface {
    object: *mut DrmGemObject,
    framebuffer: *mut DrmFramebuffer,
    buffer: BufferHandle,
    layout: tx::ImageLayout,
}

impl Surface {
    /// Unpublished candidate describing exactly this scanout resource and
    /// layout, for pure validation of the same state a commit would bind.
    fn candidate(&self, layer: tx::LayerId) -> tx::ImageCandidate {
        tx::ImageCandidate {
            layer,
            resource: self.buffer.id().get(),
            layout: self.layout.clone(),
        }
    }
}

fn valid_dimensions(width: u32, height: u32) -> bool {
    (MIN_MODE..=MAX_MODE).contains(&width) && (MIN_MODE..=MAX_MODE).contains(&height)
}

/// Resolve the atomic CRTC/plane state against the native topology.
///
/// The work is pure: it validates the framebuffer against the framebuffer-owned
/// display view and the advertised primary capabilities, issues no device
/// command and reserves nothing. `atomic_check` and the pre-swap hook therefore
/// make the same decision on the same handles.
///
/// # Safety
///
/// `private` must belong to the device that owns `pipe` and `atomic`; the core
/// retains the transaction's new state for the duration of the callback.
unsafe fn resolve(
    private: &DriverPrivate,
    pipe: *mut DrmSimpleDisplayPipe,
    atomic: *mut DrmAtomicCommit,
) -> Result<Resolved, i32> {
    if pipe.is_null() || atomic.is_null() {
        return Err(NEG_EINVAL);
    }
    let (topology, _) = private.session.snapshot().map_err(session_errno)?;
    let output = topology
        .outputs
        .iter()
        .find(|entry| entry.id == private.output)
        .ok_or(NEG_EINVAL)?;
    let pipeline = *output.possible_pipelines.first().ok_or(NEG_EINVAL)?;
    let (layer, capabilities) = topology
        .layers
        .iter()
        .find_map(|entry| match entry.capabilities {
            tx::LayerCapabilities::Primary(ref capabilities)
                if entry.possible_pipelines.contains(&pipeline) =>
            {
                Some((entry.id, capabilities))
            }
            _ => None,
        })
        .ok_or(NEG_EINVAL)?;
    let modes = topology
        .pipelines
        .iter()
        .find(|entry| entry.id == pipeline)
        .map(|entry| entry.modes.as_slice())
        .ok_or(NEG_EINVAL)?;
    // Plane-only transactions may not carry a new CRTC state. Use the atomic
    // state's replacement where present, otherwise the live committed state.
    // SAFETY: `atomic` and `pipe` are live structures, and the CRTC/plane
    // pointers within `pipe` are valid.
    let (crtc, plane) = unsafe {
        let crtc = drm_atomic_get_new_crtc_state(atomic, ptr::addr_of_mut!((*pipe).crtc));
        let plane = drm_atomic_get_new_plane_state(atomic, ptr::addr_of_mut!((*pipe).plane));
        (
            crtc.as_ref().or_else(|| (*pipe).crtc.state.as_ref()),
            plane.as_ref().or_else(|| (*pipe).plane.state.as_ref()),
        )
    };
    let (Some(crtc), Some(plane)) = (crtc, plane) else {
        return Err(NEG_ENODEV);
    };
    let mode_size = tx::Size {
        width: u32::from(crtc.adjusted_mode.hdisplay),
        height: u32::from(crtc.adjusted_mode.vdisplay),
    };
    // A logical framebuffer binding survives power saving. Only an enabled,
    // active CRTC with a bound primary plane contributes to the applied scanout.
    let active = crtc.enable && crtc.active && !plane.crtc.is_null();
    // SAFETY: Both intent queries use this transaction's retained plane states.
    let primary_update = unsafe { primary_requested(atomic, pipe) };
    let cursor = match &private.cursor {
        // SAFETY: The cursor belongs to this CRTC and is pinned with the pipe.
        Some(cursor) => {
            unsafe { cursor::resolve(cursor, atomic, crtc)? }.map(|update| (cursor.layer, update))
        }
        None => None,
    };
    let mut resolved = Resolved {
        primary_update,
        cursor,
        output: private.output,
        pipeline,
        layer,
        connected: output.connection == tx::ConnectionState::Connected,
        active,
        mode: None,
        mode_size,
        source: tx::Crop {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        },
        surface: None,
    };
    if !primary_update {
        return Ok(resolved);
    }
    let framebuffer = if active { plane.fb } else { ptr::null_mut() };
    if framebuffer.is_null() {
        // Nothing is scanned out. A disabled CRTC carries no usable timing, so
        // the mode is only validated for a commit that actually binds an image.
        return Ok(resolved);
    }
    if !valid_dimensions(mode_size.width, mode_size.height) {
        return Err(NEG_EINVAL);
    }
    if !resolved.connected {
        return Err(NEG_EINVAL);
    }
    let mode = modes
        .iter()
        .copied()
        .find(|mode| mode_dimensions(*mode) == Some((mode_size.width, mode_size.height)))
        .ok_or(NEG_EINVAL)?;
    resolved.mode = Some(mode);
    // SAFETY: plane and CRTC state are part of a live DRM atomic transaction.
    let fb = unsafe { framebuffer.as_ref() }.ok_or(NEG_EINVAL)?;
    let fb_width = fb.width;
    let fb_height = fb.height;
    let stride = fb.pitches[0];
    let offset = u64::from(fb.offsets[0]);
    if fb.format.is_null() {
        return Err(NEG_EINVAL);
    }
    // SAFETY: `fb.format` was checked non-null above and describes this framebuffer.
    let pixel = pixel_format_from_fourcc(unsafe { (*fb.format).format }).ok_or(NEG_EOPNOTSUPP)?;
    // The plane's source rect is a 16.16 crop covering exactly the mode; the
    // native primary lane has no scaling, so anything else is rejected here.
    let src_x = plane.src_x >> 16;
    let src_y = plane.src_y >> 16;
    let src_width = if plane.src_w == 0 {
        fb_width
    } else {
        plane.src_w >> 16
    };
    let src_height = if plane.src_h == 0 {
        fb_height
    } else {
        plane.src_h >> 16
    };
    let x_end = src_x.checked_add(src_width).ok_or(NEG_EINVAL)?;
    let y_end = src_y.checked_add(src_height).ok_or(NEG_EINVAL)?;
    if !valid_dimensions(fb_width, fb_height)
        || x_end > fb_width
        || y_end > fb_height
        || src_width != mode_size.width
        || src_height != mode_size.height
    {
        return Err(NEG_EINVAL);
    }
    if !capabilities
        .formats
        .iter()
        .any(|format| pixel_format_of(format.fourcc) == Some(pixel))
        || !capabilities.blending.contains(&tx::BlendMode::Opaque)
        || !capabilities.source_width.contains(&mode_size.width)
        || !capabilities.source_height.contains(&mode_size.height)
        || !capabilities.destination_width.contains(&mode_size.width)
        || !capabilities.destination_height.contains(&mode_size.height)
    {
        return Err(NEG_EOPNOTSUPP);
    }
    let object = fb.obj[0];
    // The legacy scanout accepted only device resources owned by this driver.
    // Imported DMA-BUFs and backing-only dumb buffers stay rejected.
    let buffer = match gem::framebuffer_handle(fb) {
        Some(buffer) if !gem::is_imported(object) => buffer,
        _ => return Err(NEG_EOPNOTSUPP),
    };
    // The GEM backing is fixed-size and is retained by the object through the
    // core framebuffer reference. Reject geometry exceeding that allocation.
    let Some(required) = (fb_height as usize - 1)
        .checked_mul(stride as usize)
        .and_then(|bytes| bytes.checked_add(mode_size.width as usize * pixel.bytes_per_pixel()))
        .and_then(|bytes| {
            usize::try_from(offset)
                .ok()
                .and_then(|o| bytes.checked_add(o))
        })
    else {
        return Err(NEG_EINVAL);
    };
    if !gem::framebuffer_storage_valid(object, required, fb_width, fb_height) {
        return Err(NEG_EINVAL);
    }
    resolved.surface = Some(Surface {
        object,
        framebuffer,
        buffer,
        layout: tx::ImageLayout {
            size: tx::Size {
                width: fb_width,
                height: fb_height,
            },
            format: tx::ImageFormat::linear(fourcc_of(pixel)),
            planes: vec![PlaneLayout {
                memory_index: 0,
                offset,
                stride,
            }],
        },
    });
    resolved.source = tx::Crop {
        x: src_x << 16,
        y: src_y << 16,
        width: src_width << 16,
        height: src_height << 16,
    };
    Ok(resolved)
}

/// Lower one resolved commit into display intent. `image` is the view a commit
/// binds; a pure check passes a placeholder because the driver substitutes the
/// unpublished candidate while planning.
fn primary_transaction(
    resolved: &Resolved,
    image: Option<tx::DisplayImageId>,
) -> tx::DisplayTransaction {
    let policy = tx::CommitPolicy::Ordered;
    if !resolved.active {
        return tx::DisplayTransaction {
            outputs: vec![tx::OutputChange::Unbind(resolved.output)],
            pipelines: vec![tx::PipelineChange::Disable(resolved.pipeline)],
            layers: vec![tx::LayerChange::Disable(resolved.layer)],
            policy,
        };
    }
    let (Some(_), Some(mode), Some(image)) = (&resolved.surface, resolved.mode, image) else {
        // An active pipeline with a detached primary keeps the mode and only
        // stops the scanout, as the compatibility path did.
        return tx::DisplayTransaction {
            outputs: Vec::new(),
            pipelines: Vec::new(),
            layers: vec![tx::LayerChange::Disable(resolved.layer)],
            policy,
        };
    };
    tx::DisplayTransaction {
        outputs: vec![tx::OutputChange::Bind {
            output: resolved.output,
            pipeline: resolved.pipeline,
        }],
        pipelines: vec![tx::PipelineChange::SetMode {
            pipeline: resolved.pipeline,
            mode,
        }],
        layers: vec![tx::LayerChange::Surface {
            layer: resolved.layer,
            change: tx::SurfaceChange::Set {
                state: tx::SurfaceState {
                    pipeline: resolved.pipeline,
                    image,
                    geometry: tx::SurfaceGeometry {
                        source: resolved.source,
                        destination: tx::Rect {
                            origin: tx::Point { x: 0, y: 0 },
                            size: resolved.mode_size,
                        },
                    },
                    composition: tx::Composition {
                        z_order: 0,
                        alpha: u16::MAX,
                        blend: tx::BlendMode::Opaque,
                    },
                },
                damage: tx::Damage::Full,
            },
        }],
        policy,
    }
}

impl Resolved {
    fn transaction(&self, images: [Option<tx::DisplayImageId>; 2]) -> tx::DisplayTransaction {
        let mut request = if self.primary_update {
            primary_transaction(self, images[0])
        } else {
            tx::DisplayTransaction {
                outputs: Vec::new(),
                pipelines: Vec::new(),
                layers: Vec::new(),
                policy: tx::CommitPolicy::Ordered,
            }
        };
        if let Some((layer, update)) = &self.cursor {
            request.layers.push(tx::LayerChange::Cursor {
                layer: *layer,
                change: update.change(self.pipeline, images[1]),
            });
        }
        request
    }

    fn surfaces(&self) -> [Option<&Surface>; 2] {
        let cursor = match &self.cursor {
            Some((_, cursor::Update::Set(surface, ..))) => Some(surface),
            _ => None,
        };
        [self.surface.as_ref(), cursor]
    }

    fn replacements(&self) -> [bool; 2] {
        [
            self.primary_update,
            matches!(
                &self.cursor,
                Some((_, cursor::Update::Set(..) | cursor::Update::Hide))
            ),
        ]
    }

    fn check(&self, session: &DisplaySession) -> Result<(), tx::DisplayError> {
        if !self.primary_update && self.cursor.is_none() {
            return Ok(());
        }
        let mut candidates = Vec::new();
        if let Some(surface) = &self.surface {
            candidates.push(surface.candidate(self.layer));
        }
        if let Some((layer, cursor::Update::Set(surface, ..))) = &self.cursor {
            candidates.push(surface.candidate(*layer));
        }
        let request = self.transaction(self.surfaces().map(|surface| surface.map(|_| CHECK_IMAGE)));
        session.check(&request, &candidates)
    }
}

/// # Safety
///
/// `dev` must point to an initialized `DrmDevice` associated with this driver.
/// `state` must point to an active `DrmAtomicCommit` undergoing validation before commit.
pub(crate) unsafe extern "C" fn atomic_check(
    dev: *mut DrmDevice,
    state: *mut DrmAtomicCommit,
) -> i32 {
    // SAFETY: The core retains this device and its pinned private pipe.
    let Some(private) = (unsafe { private_from_device(dev) }) else {
        return NEG_ENODEV;
    };
    // SAFETY: Capture/check occurs under the core's modeset locks before
    // helper expansion can add an unchanged primary plane to the transaction.
    let ret = unsafe {
        atomic::check(
            dev,
            state,
            ptr::addr_of_mut!((*private.pipe.get()).plane),
            (*private.pipe.get()).crtc.cursor,
        )
    };
    if ret != 0 {
        return ret;
    }
    // The driver plans this exact transaction, so a state that TEST_ONLY
    // accepts is the same state the pre-swap hook can admit.
    // SAFETY: the core passed a live atomic state whose new CRTC/plane records
    // remain valid until this check returns.
    let resolved = match unsafe { resolve(private, private.pipe.get(), state) } {
        Ok(resolved) => resolved,
        Err(errno) => return errno,
    };
    // Validate exactly what a commit would bind. A bound framebuffer is checked
    // as an unpublished candidate, so TEST_ONLY reaches the same planner verdict
    // as the pre-swap hook while no view is created or retained.
    match resolved.check(&private.session) {
        Ok(()) => 0,
        Err(error) => session_errno(error),
    }
}

/// simple-KMS's default CRTC check additionally requires the primary plane to
/// be present whenever the CRTC is enabled. VirtGPU supports an active CRTC
/// with a detached/blank primary plane, so retain the helper's affected-plane
/// expansion without imposing that driver-specific restriction.
///
/// # Safety
///
/// `crtc` and `state` may be null (returns `-EINVAL`). If non-null, `crtc` must point
/// to an initialized `DrmCrtc` and `state` must point to the enclosing `DrmAtomicCommit`.
pub(crate) unsafe extern "C" fn crtc_atomic_check(
    crtc: *mut DrmCrtc,
    state: *mut DrmAtomicCommit,
) -> i32 {
    if crtc.is_null() || state.is_null() {
        return NEG_EINVAL;
    }
    // SAFETY: kdrm-core invokes this while checking the live atomic state; the
    // generic plane helper has already validated every updated plane.
    unsafe { drm_atomic_add_affected_planes(state, crtc) }
}

/// Stage the fallible native display operation. Blocking commits call this from
/// the pre-swap hook so a rejection leaves the old atomic state published; the
/// NONBLOCK worker calls the same operation after publication and reports a
/// rejection through kdrm-core's asynchronous commit-error helper. Only the
/// atomic tail consumes a stage after submission succeeds.
///
/// # Safety
///
/// `atomic` may be null (returns `-EINVAL`). If non-null, it must point to an initialized
/// `DrmAtomicCommit` prior to state swap.
pub(crate) unsafe extern "C" fn atomic_commit_pre_swap(atomic: *mut DrmAtomicCommit) -> i32 {
    // The synchronous path calls this before publishing state, preserving
    // Linux's failure-before-swap behavior. NONBLOCK calls the same operation
    // from `atomic_commit_tail` after its worker has waited input fences; that
    // path reports rejections through the core's asynchronous commit-error
    // helper, while a terminal failure after acceptance travels through the
    // display fence.
    // SAFETY: `atomic` is a live commit state passed to this pre-swap callback.
    match unsafe { stage_display_commit(atomic) } {
        Ok(()) => 0,
        Err(errno) => errno,
    }
}

fn reserve_stage(private: &DriverPrivate, atomic: *mut DrmAtomicCommit) -> bool {
    let mut staged = private.precommitted.lock();
    if staged.is_some() {
        return false;
    }
    *staged = Some(PrecommittedDisplay::reserved(atomic));
    true
}

fn clear_stage(private: &DriverPrivate, atomic: *mut DrmAtomicCommit) {
    let mut staged = private.precommitted.lock();
    if staged.as_ref().is_some_and(|entry| entry.atomic == atomic) {
        *staged = None;
    }
}

struct PlaneCommit {
    reservation: NativeReservation,
    replacement: Option<Binding>,
}

struct AcceptedDisplay {
    operation: DisplayOperation<tx::CommitId>,
    planes: [Option<PlaneCommit>; 2],
    crtc: *mut DrmCrtc,
    event: *mut DrmPendingVblankEvent,
}

fn complete_stage(private: &DriverPrivate, atomic: *mut DrmAtomicCommit, fill: AcceptedDisplay) {
    let mut staged = private.precommitted.lock();
    // This slot was reserved before submission, and kdrm-core serializes
    // pre-swap callbacks on this device. Once the device accepts the request
    // there must be no recoverable error path that leaves hardware changed but
    // aborts the software swap.
    let staged = staged
        .as_mut()
        .expect("pre-swap completion slot remains reserved");
    assert_eq!(
        staged.atomic, atomic,
        "pre-swap completion identity changed"
    );
    staged.accepted = Some(fill);
}

/// Detach the flip event this transaction owns, if it committed to one.
///
/// # Safety
///
/// `pipe` and `atomic` must be live for this commit.
unsafe fn take_event(
    pipe: *mut DrmSimpleDisplayPipe,
    atomic: *mut DrmAtomicCommit,
) -> (*mut DrmCrtc, *mut DrmPendingVblankEvent) {
    // SAFETY: the commit retains the pipe's CRTC and its atomic state.
    unsafe {
        let crtc = ptr::addr_of_mut!((*pipe).crtc);
        let state = drm_atomic_get_new_crtc_state(atomic, crtc);
        let event = if state.is_null() {
            ptr::null_mut()
        } else {
            let event = (*state).event;
            (*state).event = ptr::null_mut();
            event
        };
        (crtc, event)
    }
}

/// # Safety
///
/// `atomic` may be null (returns `Err(-EINVAL)`). If non-null, it must point to an active
/// `DrmAtomicCommit` whose new CRTC and plane states are staged for display.
unsafe fn stage_display_commit(atomic: *mut DrmAtomicCommit) -> Result<(), i32> {
    if atomic.is_null() {
        return Err(NEG_EINVAL);
    }
    // SAFETY: The atomic helper retains the live device and state throughout
    // its pre-swap callback, under the modeset commit serialization.
    let dev = unsafe { (*atomic).dev };
    // SAFETY: `dev` is retained by the atomic helper; device private data remains pinned.
    let Some(private) = (unsafe { private_from_device(dev) }) else {
        return Err(NEG_ENODEV);
    };
    // SAFETY: `dev` is a live DRM device pointer retained for this commit transaction.
    if unsafe { (*dev).unplugged.load(core::sync::atomic::Ordering::Acquire) } {
        return Err(NEG_ENODEV);
    }
    let pipe = private.pipe.get();
    if !atomic_affects_pipe(atomic, private) {
        return Ok(());
    }
    // SAFETY: `pipe` and `atomic` are live structures for the duration of this commit.
    let resolved = unsafe { resolve(private, pipe, atomic)? };
    if !resolved.primary_update && resolved.cursor.is_none() {
        return Ok(());
    }
    if !reserve_stage(private, atomic) {
        return Err(NEG_EBUSY);
    }
    let mut planes = [None, None];
    let operation = match prepare_planes(private, &resolved, &mut planes) {
        Ok(operation) => operation,
        Err(errno) => {
            clear_stage(private, atomic);
            for plane in planes.into_iter().flatten() {
                plane.reservation.reject(
                    &private.session,
                    plane.replacement.and_then(|binding| binding.image),
                );
            }
            return Err(errno);
        }
    };
    // SAFETY: the accepted commit owns the event of this state.
    let (crtc, event) = unsafe { take_event(pipe, atomic) };
    complete_stage(
        private,
        atomic,
        AcceptedDisplay {
            operation,
            planes,
            crtc,
            event,
        },
    );
    Ok(())
}

/// Reserve rollback storage before creating each view. A move has no
/// replacement, but still needs one completion node for the transaction.
fn prepare_planes(
    private: &DriverPrivate,
    resolved: &Resolved,
    planes: &mut [Option<PlaneCommit>; 2],
) -> Result<DisplayOperation<tx::CommitId>, i32> {
    let previous = *private.scanout.lock();
    let replacements = resolved.replacements();
    let mut images = [None; 2];
    for (index, surface) in resolved.surfaces().into_iter().enumerate() {
        if !replacements[index] {
            if index == 1 && planes[0].is_none() {
                planes[index] = Some(PlaneCommit {
                    reservation: fence::reserve_native_completion(
                        ptr::null_mut(),
                        ptr::null_mut(),
                        false,
                    )?,
                    replacement: None,
                });
            }
            continue;
        }
        let old = previous[index];
        let object = surface.map_or(ptr::null_mut(), |s| s.object);
        let reservation = fence::reserve_native_completion(
            old.object,
            old.framebuffer,
            requires_read_fence(old.object, object),
        )?;
        let entry = planes[index].insert(PlaneCommit {
            reservation,
            replacement: None,
        });
        if let Some(surface) = surface {
            images[index] = Some(
                private
                    .session
                    .render_image_view(surface.buffer, &surface.layout)
                    .map_err(session_errno)?,
            );
        }
        entry.replacement = Some(Binding {
            object,
            framebuffer: surface.map_or(ptr::null_mut(), |s| s.framebuffer),
            image: images[index],
        });
    }
    submit_display(&private.session, resolved.transaction(images))
}

/// Retry only a request returned intact by the device. The stage and all
/// rollback storage remain reserved across backpressure.
fn submit_display(
    session: &DisplaySession,
    mut request: tx::DisplayTransaction,
) -> Result<DisplayOperation<tx::CommitId>, i32> {
    let mut retries = ADMISSION_BUSY_RETRIES;
    loop {
        match session.submit(request) {
            Ok(operation) => return Ok(operation),
            Err(tx::SubmitError::Busy(back)) if retries > 0 => {
                retries -= 1;
                request = back;
                drm_kapi::wait::msleep(1);
            }
            Err(tx::SubmitError::Busy(_)) => return Err(NEG_EBUSY),
            Err(tx::SubmitError::Rejected { error, .. }) => return Err(session_errno(error)),
        }
    }
}

/// The generic atomic worker waits fences before entering this callback. A
/// blocking commit already reserved and filled its stage before state swap;
/// NONBLOCK reaches here with no stage, so it performs the fallible native
/// operation only after userspace has returned and input fences have signaled.
///
/// # Safety
///
/// `atomic` may be null (in which case this function does nothing). If non-null,
/// it must point to an active `DrmAtomicCommit` undergoing commit tail processing
/// after fences have signaled.
pub(crate) unsafe extern "C" fn atomic_commit_tail(atomic: *mut DrmAtomicCommit) {
    if atomic.is_null() {
        return;
    }
    // SAFETY: The core commit worker retains the live state and DRM device for
    // this callback's entire duration.
    let dev = unsafe { (*atomic).dev };
    // SAFETY: the device private structure remains pinned for the duration of this commit worker.
    let Some(private) = (unsafe { private_from_device(dev) }) else {
        // SAFETY: This is an already-published async commit; the core helper
        // cancels events, reports the error, completes dependencies and
        // unplugs the live device without claiming successful presentation.
        unsafe { drm_atomic_helper_commit_error(atomic, NEG_ENODEV) };
        return;
    };

    // SAFETY: The live worker retains the swapped commit and has waited its
    // input fences and previous commit dependencies.
    match unsafe { display_stage_for_tail(atomic, private) } {
        // SAFETY: The stage belongs to this live, already swapped commit.
        Ok(Some(staged)) => unsafe { finish_display_tail(atomic, private, staged) },
        // SAFETY: No display command was needed; run the standard core tail.
        Ok(None) => unsafe { drm_atomic_helper_commit_tail(atomic) },
        Err(errno) => fail_async_commit(atomic, errno),
    }
}

/// # Safety
/// `atomic` must be the live, swapped commit for `private` with input fences
/// and previous commit dependencies already processed by the core worker.
unsafe fn display_stage_for_tail(
    atomic: *mut DrmAtomicCommit,
    private: &DriverPrivate,
) -> Result<Option<AcceptedDisplay>, i32> {
    // A blocking commit already owns an accepted operation, even if the
    // device was subsequently unplugged. Never submit it again.
    if let Some(staged) = take_precommitted(private, atomic) {
        return Ok(Some(staged));
    }

    // A previous asynchronous commit may have unplugged the device while this
    // commit was queued. Do not issue further display commands in that state.
    // SAFETY: The active worker retains the commit and its DRM device.
    if unsafe {
        (*(*atomic).dev)
            .unplugged
            .load(core::sync::atomic::Ordering::Acquire)
    } {
        return Err(NEG_ENODEV);
    }
    if !atomic_affects_pipe(atomic, private) {
        return Ok(None);
    }

    // SAFETY: The core worker retains the live, checked commit state. The
    // staging hook owns the bounded backpressure retry for unaccepted requests.
    unsafe { stage_display_commit(atomic) }?;
    Ok(take_precommitted(private, atomic))
}

/// # Safety
/// `atomic` must be a live swapped commit whose input fences and dependencies
/// have completed. `staged` must be its uniquely owned accepted submission.
unsafe fn finish_display_tail(
    atomic: *mut DrmAtomicCommit,
    private: &DriverPrivate,
    staged: AcceptedDisplay,
) {
    // SAFETY: The commit worker retains the device, atomic state and helper
    // tables throughout the usual atomic helper phases.
    let dev = unsafe {
        let dev = (*atomic).dev;
        drm_atomic_helper_commit_modeset_disables(dev, atomic);
        drm_atomic_helper_commit_planes(dev, atomic, 0);
        dev
    };

    // Any old CRTC has been turned off, but a modeset has not yet re-enabled
    // vblank. Transfer the event and old scanout owners before hw_done admits
    // the next commit, including mode-only commits that don't have a pipe
    // callback.
    apply_precommitted(private, staged);

    // SAFETY: The live state and helper tables remain pinned. The detached
    // scanout event now belongs to the existing completion/presentation path.
    unsafe {
        drm_atomic_helper_commit_modeset_enables(dev, atomic);
        drm_atomic_helper_fake_vblank(atomic);
        drm_atomic_helper_commit_hw_done(atomic);
        drm_atomic_helper_wait_for_vblanks(dev, atomic);
        drm_atomic_helper_cleanup_planes(dev, atomic);
    }
}

/// # Safety
/// Both records belong to the same live checked transaction.
unsafe fn primary_requested(atomic: *mut DrmAtomicCommit, pipe: *mut DrmSimpleDisplayPipe) -> bool {
    // SAFETY: Core retains this transaction and the pinned pipe through staging.
    unsafe {
        atomic::needs_primary_commit(
            atomic,
            ptr::addr_of_mut!((*pipe).crtc),
            ptr::addr_of_mut!((*pipe).plane),
        )
    }
}

fn atomic_affects_pipe(atomic: *mut DrmAtomicCommit, private: &DriverPrivate) -> bool {
    // SAFETY: The commit worker retains the checked state and the registered pipe.
    unsafe { primary_requested(atomic, private.pipe.get()) || atomic::cursor_requested(atomic) }
}

fn fail_async_commit(atomic: *mut DrmAtomicCommit, errno: i32) {
    // SAFETY: The core worker owns `atomic`; this helper transfers the
    // asynchronous error to events/out-fences, cleans old planes, completes
    // dependencies, and prevents subsequent userspace commits.
    unsafe { drm_atomic_helper_commit_error(atomic, errno) };
}

fn take_precommitted(
    private: &DriverPrivate,
    atomic: *mut DrmAtomicCommit,
) -> Option<AcceptedDisplay> {
    take_ready_precommitted(&mut private.precommitted.lock(), atomic)
}

fn take_ready_precommitted(
    staged: &mut Option<PrecommittedDisplay>,
    atomic: *mut DrmAtomicCommit,
) -> Option<AcceptedDisplay> {
    let ready = staged
        .as_ref()
        .is_some_and(|entry| entry.accepted.is_some() && entry.atomic == atomic);
    if ready { staged.take()?.accepted } else { None }
}

fn apply_precommitted(private: &DriverPrivate, staged: AcceptedDisplay) {
    let mut event = staged.event;
    for (index, plane) in staged.planes.into_iter().enumerate() {
        let Some(plane) = plane else { continue };
        let previous = if let Some(binding) = plane.replacement {
            // SAFETY: New plane state pins the incoming pair until cleanup.
            unsafe {
                drm_gem_object_get(binding.object);
                kdrm_core::drm_framebuffer_upstream::drm_framebuffer_get(binding.framebuffer);
            }
            let old = core::mem::replace(&mut private.scanout.lock()[index], binding);
            debug_assert!(plane.reservation.replaces(old.object, old.framebuffer));
            // SAFETY: The reservation retains equivalent references until
            // the old view is retired. Release only our bookkeeping pair.
            unsafe {
                drm_gem_object_put(old.object);
                kdrm_core::drm_framebuffer_upstream::drm_framebuffer_put(old.framebuffer);
            }
            old.image
        } else {
            None
        };
        // SAFETY: Every node observes the same accepted operation. Only the
        // first node consumes the single CRTC event, even on a two-plane flip.
        unsafe {
            plane.reservation.publish(
                private.session.clone(),
                Some(staged.operation.clone()),
                previous,
                staged.crtc,
                core::mem::take(&mut event),
            );
        }
    }
}

fn session_errno(error: tx::DisplayError) -> i32 {
    match error {
        tx::DisplayError::Unsupported => NEG_EOPNOTSUPP,
        tx::DisplayError::InvalidObject
        | tx::DisplayError::InvalidImage
        | tx::DisplayError::InvalidState => NEG_EINVAL,
        tx::DisplayError::Busy => NEG_EBUSY,
        tx::DisplayError::OutOfMemory => NEG_ENOMEM,
        tx::DisplayError::DeviceLost => NEG_ENODEV,
        tx::DisplayError::Io => NEG_EIO,
    }
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use super::*;

    #[test]
    fn plane_only_atomic_state_uses_committed_crtc_and_plane_fallback() {
        // The helper's `get_new_*` lookups return null for untouched objects.
        // Zeroed C-layout records are sufficient here: the fallback path sees
        // an inactive CRTC and resolves to a disabled scanout without
        // dereferencing any uninitialized object or invoking the device.
        // SAFETY: All-zero is valid for these C-layout DRM storage records;
        // the test only reads their null pointers and zero-valued bool fields.
        let mut pipe = unsafe { core::mem::zeroed::<DrmSimpleDisplayPipe>() };
        // SAFETY: Zeroing DrmCrtcState creates an inactive CRTC with null pointer fields.
        let mut committed_crtc = unsafe { core::mem::zeroed::<DrmCrtcState>() };
        // SAFETY: Zeroing DrmPlaneState creates an inactive plane with null buffer pointers.
        let mut committed_plane = unsafe { core::mem::zeroed::<DrmPlaneState>() };
        // SAFETY: Zeroing DrmAtomicCommit provides null array pointers to simulate untouched state.
        let mut atomic = unsafe { core::mem::zeroed::<DrmAtomicCommit>() };
        pipe.crtc.state = &mut committed_crtc;
        pipe.plane.state = &mut committed_plane;

        // SAFETY: `pipe` and `atomic` are zeroed mock structs safe for reading in this test.
        let (crtc, plane) = unsafe {
            let crtc = drm_atomic_get_new_crtc_state(&mut atomic, ptr::addr_of_mut!(pipe.crtc));
            let plane = drm_atomic_get_new_plane_state(&mut atomic, ptr::addr_of_mut!(pipe.plane));
            (
                crtc.as_ref().or_else(|| pipe.crtc.state.as_ref()),
                plane.as_ref().or_else(|| pipe.plane.state.as_ref()),
            )
        };
        let (Some(crtc), Some(plane)) = (crtc, plane) else {
            panic!("plane-only transactions must use the committed states");
        };
        assert!(!crtc.enable && !crtc.active);
        assert!(plane.fb.is_null());
    }

    #[test]
    fn read_boundary_exists_only_when_a_different_object_is_replaced() {
        // Distinct identities only; nothing is dereferenced.
        let first = ptr::without_provenance_mut::<DrmGemObject>(0x1000);
        let second = ptr::without_provenance_mut::<DrmGemObject>(0x2000);
        // Nothing was scanned out yet: no read of another object ends here.
        assert!(!requires_read_fence(ptr::null_mut(), first));
        assert!(!requires_read_fence(ptr::null_mut(), ptr::null_mut()));
        // Re-binding the same object continues its read.
        assert!(!requires_read_fence(first, first));
        // A different object, or turning the scanout off, ends the old read.
        assert!(requires_read_fence(first, second));
        assert!(requires_read_fence(first, ptr::null_mut()));
    }

    #[test]
    fn reserved_stage_is_not_consumed_before_acceptance() {
        let atomic = ptr::dangling_mut::<DrmAtomicCommit>();
        let mut slot = Some(PrecommittedDisplay::reserved(atomic));
        assert!(take_ready_precommitted(&mut slot, atomic).is_none());
        assert!(
            slot.is_some(),
            "a reserved slot stays owned by the staging hook"
        );
    }
}
