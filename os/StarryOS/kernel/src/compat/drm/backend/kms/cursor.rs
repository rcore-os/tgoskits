//! Translate one universal cursor plane into native Set, Move and Hide changes.

use core::cell::UnsafeCell;

use kdrm_core::{
    drm_atomic_helper_upstream::{drm_atomic_helper_disable_plane, drm_atomic_helper_update_plane},
    drm_atomic_state_helper_upstream::{
        drm_atomic_helper_plane_destroy_state, drm_atomic_helper_plane_duplicate_state,
        drm_atomic_helper_plane_reset,
    },
    drm_atomic_upstream::{drm_atomic_crtc_needs_modeset, drm_atomic_get_old_plane_state},
    drm_gem_atomic_helper_upstream::drm_gem_plane_helper_prepare_fb,
    drm_modeset_helper_vtables_types::DrmPlaneHelperFuncs,
    drm_plane_types::{DRM_PLANE_TYPE_CURSOR, DrmPlane, DrmPlaneFuncs},
    drm_plane_upstream::{drm_plane_cleanup, drm_universal_plane_init},
};

use super::*;

static FUNCTIONS: DrmPlaneFuncs = DrmPlaneFuncs {
    update_plane: Some(drm_atomic_helper_update_plane),
    disable_plane: Some(drm_atomic_helper_disable_plane),
    destroy: Some(drm_plane_cleanup),
    reset: Some(drm_atomic_helper_plane_reset),
    atomic_duplicate_state: Some(drm_atomic_helper_plane_duplicate_state),
    atomic_destroy_state: Some(drm_atomic_helper_plane_destroy_state),
    set_property: None,
    atomic_set_property: None,
    atomic_get_property: None,
    late_register: None,
    early_unregister: None,
    atomic_print_state: None,
    format_mod_supported: None,
    format_mod_supported_async: None,
};

// Plane updates are submitted together at the transaction boundary. Only
// acquire the GEM dependency here, before the core waits for input fences.
static HELPERS: DrmPlaneHelperFuncs = DrmPlaneHelperFuncs {
    prepare_fb: Some(drm_gem_plane_helper_prepare_fb),
    cleanup_fb: None,
    begin_fb_access: None,
    end_fb_access: None,
    atomic_check: None,
    atomic_update: None,
    atomic_enable: None,
    atomic_disable: None,
    atomic_async_check: None,
    atomic_async_update: None,
    get_scanout_buffer: None,
    panic_flush: None,
};

pub(crate) struct CursorPlane {
    pub(super) plane: UnsafeCell<DrmPlane>,
    pub(super) layer: tx::LayerId,
    size: tx::Size,
}

impl CursorPlane {
    pub(crate) fn discover(session: &DisplaySession, output: OutputId) -> Option<Self> {
        let (topology, _) = session.snapshot().ok()?;
        let pipeline = topology
            .outputs
            .iter()
            .find(|o| o.id == output)?
            .possible_pipelines
            .first()?;
        topology.layers.iter().find_map(|layer| {
            let tx::LayerCapabilities::Cursor(caps) = &layer.capabilities else {
                return None;
            };
            if !layer.possible_pipelines.contains(pipeline)
                || !caps.independent_updates
                || caps.placement != tx::CursorPlacement::OutputRelative
                || !caps
                    .formats
                    .contains(&tx::ImageFormat::linear(FourCc::ARGB8888))
                || caps.width.is_empty()
                || caps.height.is_empty()
            {
                return None;
            }
            Some(Self {
                // SAFETY: Zero-initialized C plane storage is valid until DRM
                // constructs the plane in its final, pinned location.
                plane: UnsafeCell::new(unsafe { core::mem::zeroed() }),
                layer: layer.id,
                size: tx::Size {
                    width: *caps.width.end(),
                    height: *caps.height.end(),
                },
            })
        })
    }

    /// # Safety
    /// The device and CRTC are private to registration. The plane storage
    /// must remain pinned through mode-config cleanup.
    pub(crate) unsafe fn register(&self, dev: *mut DrmDevice, crtc: *mut DrmCrtc) -> i32 {
        let plane = self.plane.get();
        // SAFETY: Registration owns all three records. DRM copies the format
        // array and keeps only pointers to the static function tables.
        unsafe {
            let ret = drm_universal_plane_init(
                dev,
                plane,
                1 << (*crtc).index,
                &FUNCTIONS,
                &DRM_FORMAT_ARGB8888,
                1,
                ptr::null(),
                DRM_PLANE_TYPE_CURSOR,
                ptr::null(),
            );
            if ret != 0 {
                return ret;
            }
            (*plane).helper_private = ptr::addr_of!(HELPERS).cast_mut();
            (*crtc).cursor = plane;
            (*dev).mode_config.cursor_width = self.size.width;
            (*dev).mode_config.cursor_height = self.size.height;
        }
        0
    }
}

pub(super) enum Update {
    Set(Surface, tx::Point, tx::Point),
    Move(tx::Point),
    Hide,
}

impl Update {
    pub(super) fn change(
        &self,
        pipeline: tx::PipelineId,
        image: Option<tx::DisplayImageId>,
    ) -> tx::CursorChange {
        match self {
            Self::Set(_, position, hotspot) => tx::CursorChange::Set(tx::CursorState {
                pipeline,
                image: image.unwrap_or(CHECK_IMAGE),
                position: *position,
                hotspot: *hotspot,
            }),
            Self::Move(position) => tx::CursorChange::Move(*position),
            Self::Hide => tx::CursorChange::Hide,
        }
    }
}

/// # Safety
/// The same checked transaction owns both plane states and the CRTC state.
/// The driver holds the modeset locks or the corresponding commit references.
pub(super) unsafe fn resolve(
    cursor: &CursorPlane,
    atomic: *mut DrmAtomicCommit,
    crtc: &DrmCrtcState,
) -> Result<Option<Update>, i32> {
    let plane = cursor.plane.get();
    // SAFETY: The caller retains the atomic arrays and the registered plane.
    let (new, old, modeset, requested) = unsafe {
        (
            drm_atomic_get_new_plane_state(atomic, plane).as_ref(),
            drm_atomic_get_old_plane_state(atomic, plane).as_ref(),
            drm_atomic_crtc_needs_modeset(crtc),
            atomic::cursor_requested(atomic),
        )
    };
    if !requested && !modeset {
        return Ok(None);
    }
    let Some(new) = new else { return Ok(None) };
    if !crtc.active || !crtc.enable || new.crtc.is_null() || new.fb.is_null() {
        return Ok(Some(Update::Hide));
    }
    // SAFETY: The plane state pins the framebuffer and its format.
    let fb = unsafe { &*new.fb };
    if !matches!(unsafe { fb.format.as_ref() }, Some(format) if format.format == DRM_FORMAT_ARGB8888)
        || fb.width != cursor.size.width
        || fb.height != cursor.size.height
        || new.src_x != 0
        || new.src_y != 0
        || new.src_w != fb.width << 16
        || new.src_h != fb.height << 16
        || new.crtc_w != fb.width
        || new.crtc_h != fb.height
        || fb.offsets[0] != 0
    {
        return Err(NEG_EINVAL);
    }
    let position = tx::Point {
        x: new.crtc_x,
        y: new.crtc_y,
    };
    if !modeset
        && old.is_some_and(|old| {
            old.fb == new.fb
                && old.crtc == new.crtc
                && old.hotspot_x == new.hotspot_x
                && old.hotspot_y == new.hotspot_y
                && (old.crtc_x != new.crtc_x || old.crtc_y != new.crtc_y)
                && new.fb_damage_clips.is_null()
        })
    {
        return Ok(Some(Update::Move(position)));
    }
    let surface = Surface {
        object: fb.obj[0],
        framebuffer: new.fb,
        buffer: gem::framebuffer_handle(fb).ok_or(NEG_EOPNOTSUPP)?,
        layout: tx::ImageLayout {
            size: cursor.size,
            format: tx::ImageFormat::linear(FourCc::ARGB8888),
            planes: vec![PlaneLayout {
                memory_index: 0,
                offset: 0,
                stride: fb.pitches[0],
            }],
        },
    };
    Ok(Some(Update::Set(
        surface,
        position,
        tx::Point {
            x: new.hotspot_x,
            y: new.hotspot_y,
        },
    )))
}
