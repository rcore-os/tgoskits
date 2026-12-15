//! Real core property, helper-expansion and transaction-lifetime contracts.

use alloc::{boxed::Box, vec::Vec};
use core::{cell::UnsafeCell, ptr};
use std::{process::Command, string::String};

use linux_drm_uapi::{uapi_drm_consts::*, uapi_drm_types::*};

use super as atomic;
use super::DrmAtomicCommit;
use crate::compat::drm::{
    backend::output::OutputObjects,
    buffer::{
        framebuffer::{drm_framebuffer_cleanup, drm_framebuffer_init, drm_framebuffer_put},
        framebuffer_types::{DrmFramebuffer, DrmFramebufferFuncs},
    },
    display::{
        atomic::{
            drm_atomic_check_only, drm_atomic_commit_clear, drm_atomic_get_connector_state,
            drm_atomic_get_crtc_state, drm_atomic_get_plane_state,
        },
        atomic_helper::{
            drm_atomic_helper_check, drm_atomic_helper_commit, drm_atomic_helper_commit_tail,
        },
        atomic_state_helper::{
            drm_atomic_helper_connector_destroy_state, drm_atomic_helper_connector_duplicate_state,
            drm_atomic_helper_connector_reset, drm_atomic_helper_plane_destroy_state,
            drm_atomic_helper_plane_duplicate_state, drm_atomic_helper_plane_reset,
        },
        atomic_uapi::{
            drm_atomic_set_crtc_for_connector, drm_atomic_set_crtc_for_plane,
            drm_atomic_set_fb_for_plane, drm_atomic_set_mode_for_crtc, drm_atomic_set_property,
        },
        commit::Commit,
        connector::{drm_connector_cleanup, drm_connector_init},
        connector_types::{DrmConnector, DrmConnectorFuncs},
        damage_helper::drm_atomic_helper_dirtyfb,
        encoder_types::DrmEncoder,
        mode_config::{drm_mode_config_reset, drmm_mode_config_init},
        mode_config_types::DrmModeConfigFuncs,
        mode_object::{DRIVER_ATOMIC, DRIVER_MODESET},
        modes::{drm_cvt_mode, drm_mode_destroy},
        modeset_helper_vtables_types::{DrmConnectorHelperFuncs, DrmModeConfigHelperFuncs},
        modeset_lock::{
            drm_modeset_acquire_fini, drm_modeset_acquire_init, drm_modeset_drop_locks,
        },
        modeset_lock_types::DrmModesetAcquireCtx,
        plane::{drm_plane_cleanup, drm_universal_plane_init},
        plane_types::{DRM_PLANE_TYPE_OVERLAY, DrmPlane, DrmPlaneFuncs},
    },
    runtime::{config::is_err, list::init_list_head, locks::spin_lock_init, memory::kref_init},
    session::{device_types::DrmDevice, drv_types::DrmDriver, managed::drm_managed_release},
};

struct Scene {
    pipe: UnsafeCell<OutputObjects>,
    connector: UnsafeCell<DrmConnector>,
    idle_connector: UnsafeCell<DrmConnector>,
    submissions: UnsafeCell<Vec<bool>>,
    dev: Box<UnsafeCell<DrmDevice>>,
    _driver: Box<DrmDriver>,
    _funcs: Box<DrmModeConfigFuncs>,
    _helpers: Box<DrmModeConfigHelperFuncs>,
    _connector_helpers: Box<DrmConnectorHelperFuncs>,
    _connector_funcs: Box<DrmConnectorFuncs>,
    _overlay_funcs: Box<DrmPlaneFuncs>,
    _fb_funcs: Box<DrmFramebufferFuncs>,
    overlay: Box<UnsafeCell<DrmPlane>>,
    framebuffer: *mut DrmFramebuffer,
}

unsafe fn commit(state: &Commit, nonblock: bool) -> i32 {
    // SAFETY: The fixture owns the checked state and retains all registered objects.
    unsafe {
        drm_atomic_helper_commit(state, nonblock, pre_swap, |state, ()| {
            drm_atomic_helper_commit_tail(state)
        })
    }
}

unsafe fn pre_swap(state: *mut DrmAtomicCommit) -> Result<(), i32> {
    // SAFETY: Core calls under commit serialization while Scene remains live.
    let scene = unsafe { &*((*(*state).dev).dev_private.cast::<Scene>()) };
    // Record the actual production decision at the core/adapter boundary.
    // This host test does not submit to a GPU or claim native scanout timing.
    // SAFETY: Each callback is blocking, so it is the only recorder writer.
    unsafe {
        let pipe = scene.pipe.get();
        (*scene.submissions.get()).push(atomic::needs_primary_commit(
            state,
            ptr::addr_of_mut!((*pipe).crtc),
            ptr::addr_of_mut!((*pipe).plane),
        ));
    }
    Ok(())
}

unsafe extern "C" fn best_encoder(connector: *mut DrmConnector) -> *mut DrmEncoder {
    // SAFETY: Core retains the connector and its initialized fixture device.
    unsafe {
        let scene = &*((*(*connector).dev).dev_private.cast::<Scene>());
        ptr::addr_of_mut!((*scene.pipe.get()).encoder)
    }
}

unsafe extern "C" fn destroy_overlay(plane: *mut DrmPlane) {
    // SAFETY: Cleanup owns this initialized standalone plane before Box drop.
    unsafe { drm_plane_cleanup(plane) };
}

unsafe extern "C" fn destroy_framebuffer(fb: *mut DrmFramebuffer) {
    // SAFETY: Core invokes at the last reference of this core-only fixture FB.
    unsafe {
        drm_framebuffer_cleanup(fb);
        drop(Box::from_raw(fb));
    }
}

impl Scene {
    fn new() -> Box<Self> {
        // SAFETY: These C-layout records follow core zero-init construction.
        // Every intrusive list/lock is initialized at its final boxed address.
        unsafe {
            let mut driver: Box<DrmDriver> = Box::new(core::mem::zeroed());
            driver.driver_features = DRIVER_MODESET | DRIVER_ATOMIC;
            let dev: Box<UnsafeCell<DrmDevice>> = Box::new(UnsafeCell::new(core::mem::zeroed()));
            (*dev.get()).driver = &mut *driver;
            (*dev.get()).driver_features = driver.driver_features;
            init_list_head(ptr::addr_of_mut!((*dev.get()).managed.resources));
            spin_lock_init(&mut (*dev.get()).managed.lock);
            spin_lock_init(&mut (*dev.get()).event_lock);
            kref_init(ptr::addr_of_mut!((*dev.get()).r#ref));
            let mut scene = Box::new(Self {
                pipe: UnsafeCell::new(OutputObjects::new()),
                connector: UnsafeCell::new(core::mem::zeroed()),
                idle_connector: UnsafeCell::new(core::mem::zeroed()),
                submissions: UnsafeCell::new(Vec::new()),
                dev,
                _driver: driver,
                _funcs: Box::new(core::mem::zeroed()),
                _helpers: Box::new(core::mem::zeroed()),
                _connector_helpers: Box::new(core::mem::zeroed()),
                _connector_funcs: Box::new(core::mem::zeroed()),
                _overlay_funcs: Box::new(core::mem::zeroed()),
                _fb_funcs: Box::new(core::mem::zeroed()),
                overlay: Box::new(UnsafeCell::new(core::mem::zeroed())),
                framebuffer: ptr::null_mut(),
            });
            let dev = scene.dev.get();
            (*dev).dev_private = ptr::from_mut(&mut *scene).cast();
            assert_eq!(drmm_mode_config_init(dev), 0);
            (*dev).mode_config.max_width = 8192;
            (*dev).mode_config.max_height = 8192;
            scene._funcs.atomic_check = Some(drm_atomic_helper_check);
            scene._funcs.atomic_commit = Some(commit);
            (*dev).mode_config.funcs = &mut *scene._funcs;
            scene._helpers.atomic_commit_tail = Some(drm_atomic_helper_commit_tail);
            (*dev).mode_config.helper_private = &mut *scene._helpers;
            scene._connector_funcs.reset = Some(drm_atomic_helper_connector_reset);
            scene._connector_funcs.atomic_duplicate_state =
                Some(drm_atomic_helper_connector_duplicate_state);
            scene._connector_funcs.atomic_destroy_state =
                Some(drm_atomic_helper_connector_destroy_state);
            scene._connector_funcs.destroy = Some(drm_connector_cleanup);
            let connector = scene.connector.get();
            // Only the second output participates. A transaction may have
            // empty slots even when the device has multiple connectors.
            for output in [scene.idle_connector.get(), connector] {
                assert_eq!(
                    drm_connector_init(
                        dev,
                        output,
                        &*scene._connector_funcs,
                        DRM_MODE_CONNECTOR_VIRTUAL as i32
                    ),
                    0
                );
            }
            scene._connector_helpers.best_encoder = Some(best_encoder);
            (*connector).helper_private = ptr::addr_of_mut!(*scene._connector_helpers).cast();
            let pipe = scene.pipe.get();
            assert_eq!((*pipe).register(dev, connector, &[DRM_FORMAT_XRGB8888]), 0);
            scene._overlay_funcs.reset = Some(drm_atomic_helper_plane_reset);
            scene._overlay_funcs.atomic_duplicate_state =
                Some(drm_atomic_helper_plane_duplicate_state);
            scene._overlay_funcs.atomic_destroy_state = Some(drm_atomic_helper_plane_destroy_state);
            scene._overlay_funcs.destroy = Some(destroy_overlay);
            assert_eq!(
                drm_universal_plane_init(
                    dev,
                    scene.overlay.get(),
                    1,
                    &*scene._overlay_funcs,
                    [DRM_FORMAT_XRGB8888].as_ptr(),
                    1,
                    ptr::null(),
                    DRM_PLANE_TYPE_OVERLAY,
                    ptr::null()
                ),
                0
            );
            drm_mode_config_reset(dev);
            // This core-only framebuffer has no DMA/GEM storage. Hardware
            // allocation, presentation and IRQ contracts belong to KVM tests.
            let fb = Box::into_raw(Box::new(DrmFramebuffer::default()));
            (*fb).dev = dev;
            (*fb).width = 640;
            (*fb).height = 480;
            (*fb).pitches[0] = 640 * 4;
            (*fb).format =
                crate::compat::drm::buffer::fourcc::drm_format_info(DRM_FORMAT_XRGB8888).unwrap();
            scene._fb_funcs.destroy = Some(destroy_framebuffer);
            assert_eq!(drm_framebuffer_init(dev, fb, &*scene._fb_funcs), 0);
            scene.framebuffer = fb;
            scene
        }
    }
    fn submit(&self, prepare: impl FnOnce(*mut DrmAtomicCommit, &Self)) {
        // SAFETY: This single-threaded scene owns all device objects. The
        // acquire context holds every core modeset lock until commit returns.
        unsafe {
            let mut ctx: DrmModesetAcquireCtx = core::mem::zeroed();
            drm_modeset_acquire_init(&mut ctx, 0);
            let owner = Commit::new(self.dev.get()).unwrap();
            let state = owner.as_ptr();
            (*state).acquire_ctx = &mut ctx;
            prepare(state, self);
            let result = owner.submit(false);
            drop(owner);
            drm_modeset_drop_locks(&mut ctx);
            drm_modeset_acquire_fini(&mut ctx);
            assert_eq!(result, 0, "real atomic commit failed");
        }
    }

    fn active(&self, active: bool) {
        self.submit(|state, scene| {
            // SAFETY: The live CRTC/property belong to this retained device.
            unsafe {
                assert_eq!(
                    drm_atomic_set_property(
                        state,
                        ptr::null_mut(),
                        ptr::addr_of_mut!((*scene.pipe.get()).crtc.base),
                        (*scene.dev.get()).mode_config.prop_active,
                        u64::from(active),
                        false
                    ),
                    0
                );
            }
        });
    }

    fn count(&self) -> usize {
        // SAFETY: All callbacks are blocking on this same thread.
        unsafe {
            (*self.submissions.get())
                .iter()
                .filter(|update| **update)
                .count()
        }
    }

    fn initialize_scanout(&self) {
        self.submit(|state, scene| {
            // SAFETY: All objects remain pinned, and state owns the locks
            // and temporary references acquired by these real core setters.
            unsafe {
                let pipe = scene.pipe.get();
                let crtc = ptr::addr_of_mut!((*pipe).crtc);
                let crtc_state = drm_atomic_get_crtc_state(state, crtc);
                assert!(!is_err(crtc_state));
                let mode = drm_cvt_mode((*state).dev, 640, 480, 60, false, false, false);
                assert!(!mode.is_null());
                assert_eq!(drm_atomic_set_mode_for_crtc(crtc_state, mode), 0);
                drm_mode_destroy((*state).dev, mode);
                (*crtc_state).active = true;
                let connector = drm_atomic_get_connector_state(state, scene.connector.get());
                assert!(!is_err(connector));
                assert_eq!(drm_atomic_set_crtc_for_connector(connector, crtc), 0);
                for plane in [ptr::addr_of_mut!((*pipe).plane), scene.overlay.get()] {
                    let new = drm_atomic_get_plane_state(state, plane);
                    assert!(!is_err(new));
                    assert_eq!(drm_atomic_set_crtc_for_plane(new, crtc), 0);
                    drm_atomic_set_fb_for_plane(new, scene.framebuffer);
                    (*new).crtc_w = 640;
                    (*new).crtc_h = 480;
                    (*new).src_w = 640 << 16;
                    (*new).src_h = 480 << 16;
                }
            }
        });
    }
}

impl Drop for Scene {
    fn drop(&mut self) {
        // SAFETY: All blocking transactions have released their references;
        // managed cleanup destroys embedded objects before their Box owners.
        unsafe {
            drm_framebuffer_put(self.framebuffer);
            drm_managed_release(self.dev.get());
        }
    }
}

#[test]
fn atomic_primary_intent_survives_helper_expansion_and_clear() {
    const CHILD: &str = "AX_DRM_TRANSACTION_TEST_CHILD";
    const DONE: &str = "atomic primary transaction flow completed";
    if std::env::var_os(CHILD).is_none() {
        // Kernel-service providers are process-wide/install-once. Isolate
        // this real modeset-lock context from tests of provider absence.
        let current = std::thread::current();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", current.name().unwrap(), "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains(DONE),
            "{stdout}
{stderr}"
        );
        return;
    }
    let scene = Scene::new();
    scene.initialize_scanout();
    assert_eq!(scene.count(), 1);
    let mut observed = Vec::new();
    let before = scene.count();
    scene.active(true);
    observed.push((
        "unchanged ACTIVE without a primary request",
        scene.count() - before,
        0,
    ));
    let before = scene.count();
    scene.submit(|state, scene| {
        // SAFETY: The initialized overlay is attached to the same CRTC;
        // setting its scalar property exercises real get-plane expansion.
        unsafe {
            assert_eq!(
                drm_atomic_set_property(
                    state,
                    ptr::null_mut(),
                    ptr::addr_of_mut!((*scene.overlay.get()).base),
                    (*scene.dev.get()).mode_config.prop_crtc_x,
                    0,
                    false
                ),
                0
            );
            assert_eq!(drm_atomic_check_only(state), 0);
            // A repeated check sees helper-expanded planes; that must not
            // turn the original non-primary transaction into primary intent.
            assert_eq!(drm_atomic_check_only(state), 0);
        }
    });
    observed.push((
        "overlay transaction after repeated helper checks",
        scene.count() - before,
        0,
    ));
    let before = scene.count();
    scene.submit(|state, scene| {
        // SAFETY: Clear abandons this checked primary request under the same
        // acquire context, exactly as a modeset backoff/retry would do.
        unsafe {
            let primary = ptr::addr_of_mut!((*scene.pipe.get()).plane);
            assert!(!is_err(drm_atomic_get_plane_state(state, primary)));
            assert_eq!(drm_atomic_check_only(state), 0);
            drm_atomic_commit_clear(state);
            assert_eq!(
                drm_atomic_set_property(
                    state,
                    ptr::null_mut(),
                    ptr::addr_of_mut!((*scene.pipe.get()).crtc.base),
                    (*scene.dev.get()).mode_config.prop_active,
                    1,
                    false
                ),
                0
            );
        }
    });
    observed.push((
        "cleared primary request reused for unrelated CRTC property",
        scene.count() - before,
        0,
    ));
    // Damage blobs are transient plane state. A previous explicit damage
    // update must not make a later ordinary transaction look like DIRTYFB.
    let mut clip = DrmClipRect {
        x1: 0,
        y1: 0,
        x2: 8,
        y2: 8,
    };
    // SAFETY: The real helper owns a new atomic context and copies this clip.
    unsafe {
        assert_eq!(
            drm_atomic_helper_dirtyfb(scene.framebuffer, ptr::null_mut(), 0, 0, &mut clip, 1),
            0
        );
    }
    let before = scene.count();
    scene.active(true);
    observed.push((
        "ordinary transaction after explicit damage",
        scene.count() - before,
        0,
    ));
    let before = scene.count();
    // SAFETY: The real dirtyfb helper obtains its own context/state. NULL
    // damage is a whole-frame update even when the framebuffer is unchanged.
    unsafe {
        assert_eq!(
            drm_atomic_helper_dirtyfb(scene.framebuffer, ptr::null_mut(), 0, 0, ptr::null_mut(), 0),
            0
        );
        assert_eq!(
            drm_atomic_helper_dirtyfb(scene.framebuffer, ptr::null_mut(), 0, 0, ptr::null_mut(), 0),
            0
        );
    }
    observed.push((
        "same framebuffer and NULL damage twice",
        scene.count() - before,
        2,
    ));
    scene.active(false);
    // SAFETY: The synchronous generic tail has published the OFF state.
    assert!(!unsafe { (*(*scene.pipe.get()).crtc.state).active });
    let before = scene.count();
    scene.active(true);
    observed.push((
        "off/on requires primary replay with the same framebuffer",
        scene.count() - before,
        1,
    ));
    // SAFETY: The synchronous generic tail publishes the original framebuffer
    // and active CRTC; real scanout commands are covered by the KVM suite.
    unsafe {
        assert!((*(*scene.pipe.get()).crtc.state).active);
        assert_eq!((*(*scene.pipe.get()).plane.state).fb, scene.framebuffer);
    }
    let before = scene.count();
    scene.submit(|state, scene| {
        // SAFETY: The core owns this new primary state and its binding refs.
        unsafe {
            let plane = ptr::addr_of_mut!((*scene.pipe.get()).plane);
            let new = drm_atomic_get_plane_state(state, plane);
            assert!(!is_err(new));
            drm_atomic_set_fb_for_plane(new, ptr::null_mut());
            assert_eq!(drm_atomic_set_crtc_for_plane(new, ptr::null_mut()), 0);
        }
    });
    observed.push((
        "primary detach retains its required update",
        scene.count() - before,
        1,
    ));
    let before = scene.count();
    scene.submit(|state, scene| {
        // SAFETY: The detached primary and CRTC belong to this transaction.
        unsafe {
            let pipe = scene.pipe.get();
            let new = drm_atomic_get_plane_state(state, ptr::addr_of_mut!((*pipe).plane));
            assert!(!is_err(new));
            drm_atomic_set_fb_for_plane(new, scene.framebuffer);
            assert_eq!(
                drm_atomic_set_crtc_for_plane(new, ptr::addr_of_mut!((*pipe).crtc)),
                0
            );
        }
    });
    observed.push((
        "primary rebind retains its required update",
        scene.count() - before,
        1,
    ));
    let before = scene.count();
    scene.submit(|state, scene| {
        // SAFETY: Detaching this non-primary plane preserves the primary.
        unsafe {
            let new = drm_atomic_get_plane_state(state, scene.overlay.get());
            assert!(!is_err(new));
            drm_atomic_set_fb_for_plane(new, ptr::null_mut());
            assert_eq!(drm_atomic_set_crtc_for_plane(new, ptr::null_mut()), 0);
        }
    });
    scene.submit(|state, scene| {
        // SAFETY: The scalar property belongs to this now-unbound overlay.
        unsafe {
            assert_eq!(
                drm_atomic_set_property(
                    state,
                    ptr::null_mut(),
                    ptr::addr_of_mut!((*scene.overlay.get()).base),
                    (*scene.dev.get()).mode_config.prop_crtc_x,
                    1,
                    false
                ),
                0
            );
        }
    });
    observed.push((
        "unbound non-primary changes preserve scanout",
        scene.count() - before,
        0,
    ));
    for (reason, actual, expected) in &observed {
        std::println!("{reason}: {actual}, expected {expected}");
    }
    for (reason, actual, expected) in observed {
        assert_eq!(actual, expected, "{reason}");
    }
    std::println!("{DONE}");
}
