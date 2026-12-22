//! Display event ownership moves from command completion to presentation.

use crate::compat::drm::display::{
    crtc_types::DrmCrtc,
    vblank::{
        drm_crtc_arm_vblank_event, drm_crtc_send_vblank_event, drm_crtc_vblank_get,
        drm_dev_has_vblank,
    },
    vblank_types::DrmPendingVblankEvent,
};

/// # Safety
/// If non-null, `crtc` and `event` must point to live, properly initialized `DrmCrtc` and `DrmPendingVblankEvent`.
pub(super) unsafe fn send_event(crtc: *mut DrmCrtc, event: *mut DrmPendingVblankEvent) {
    if crtc.is_null() || event.is_null() {
        return;
    }
    // Transfer the event to the vblank owner only after RDIF command completion,
    // as in Linux virtgpu's atomic_flush. This runs after wait_completion has left
    // the GPU lock, so event/fence callbacks cannot re-enter ax-graphics under it.
    // SAFETY: 'crtc' and 'event' are non-null and valid. (*crtc).dev is checked against null before accessing event_lock.
    unsafe {
        let dev = (*crtc).dev;
        if dev.is_null() {
            return;
        }
        let lock_ref_1 = &(*dev).event_lock;
        let lock_guard_1 = lock_ref_1.lock_irqsave();
        let cleanup = if drm_dev_has_vblank(dev) && drm_crtc_vblank_get(crtc) == 0 {
            // The queued event consumes the vblank reference on delivery and
            // signals its out-fence with the same sequence/timestamp boundary.
            drm_crtc_arm_vblank_event(crtc, event);
            None
        } else {
            // Disabled CRTCs or devices without vblank have no future edge.
            Some(drm_crtc_send_vblank_event(crtc, event))
        };
        drop(lock_guard_1);
        drop(cleanup);
    }
}

#[cfg(all(test, not(axtest)))]
pub(crate) mod tests {
    use core::{
        mem::size_of,
        ptr,
        sync::atomic::{AtomicU32, Ordering},
    };

    use linux_drm_uapi::uapi_drm_types::DrmEventVblank;

    use super::*;
    use crate::compat::drm::{
        display::{
            crtc_types::DrmCrtcFuncs, vblank::drm_handle_vblank, vblank_types::DrmVblankCrtc,
        },
        runtime::{config::GFP_KERNEL, memory::kfree},
        session::{
            device_types::DrmDevice, drv_types::DrmDriver, file::drm_event_reserve_init,
            file_types::DrmFile,
        },
        sync::{dma_fence::dma_fence_get, fence::FenceRef},
    };

    /// # Safety
    /// The caller retains the initialized test controller.
    unsafe extern "C" fn counter(crtc: *mut DrmCrtc) -> u32 {
        // SAFETY: Each fixture device points to its live atomic hardware counter.
        unsafe { &*(*(*crtc).dev).dev_private.cast::<AtomicU32>() }.load(Ordering::Acquire)
    }

    #[test]
    fn display_out_fence_and_event_share_the_next_vblank_boundary() {
        // SAFETY: All C-layout records are zero-valid and initialized below.
        // Every pointer remains live through synchronous core event delivery.
        unsafe {
            let mut driver: DrmDriver = core::mem::zeroed();
            driver.driver_features = crate::compat::drm::display::mode_object::DRIVER_MODESET;
            let mut dev: DrmDevice = core::mem::zeroed();
            let mut vblank: DrmVblankCrtc = core::mem::zeroed();
            let mut crtc: DrmCrtc = core::mem::zeroed();
            let mut funcs: DrmCrtcFuncs = core::mem::zeroed();
            let mut file = DrmFile::default();
            let hw = AtomicU32::new(0);
            ptr::addr_of_mut!(dev.event_lock)
                .write(crate::compat::drm::runtime::types::RawLock::new());
            ptr::addr_of_mut!(dev.vbl_lock)
                .write(crate::compat::drm::runtime::types::RawLock::new());
            ptr::addr_of_mut!(dev.vblank_time_lock)
                .write(crate::compat::drm::runtime::types::RawLock::new());
            ptr::addr_of_mut!(vblank.seqlock.lock)
                .write(crate::compat::drm::runtime::types::RawLock::new());
            dev.driver = ptr::addr_of!(driver).cast_mut();
            dev.driver_features = driver.driver_features;
            dev.dev_private = ptr::addr_of!(hw).cast_mut().cast();
            dev.num_crtcs = 1;
            dev.mode_config.num_crtc = 1;
            dev.vblank = &mut vblank;
            crate::compat::drm::runtime::list::init_list_head(ptr::addr_of_mut!(
                dev.mode_config.crtc_list
            ));
            crate::compat::drm::runtime::list::init_list_head(ptr::addr_of_mut!(
                dev.vblank_event_list
            ));
            crtc.dev = &mut dev;
            funcs.get_vblank_counter = Some(counter);
            crtc.funcs = &mut funcs;
            crate::compat::drm::runtime::list::list_add_tail(
                ptr::addr_of_mut!(crtc.head),
                ptr::addr_of_mut!(dev.mode_config.crtc_list),
            );
            vblank.dev = &mut dev;
            vblank.enabled.store(true, Ordering::Release);
            vblank
                .refcount
                .counter
                .store(1, core::sync::atomic::Ordering::Relaxed);
            vblank.max_vblank_count = u32::MAX;
            file.event_space = 4096;
            crate::compat::drm::runtime::list::init_list_head(ptr::addr_of_mut!(
                file.pending_event_list
            ));
            crate::compat::drm::runtime::list::init_list_head(ptr::addr_of_mut!(file.event_list));

            for active in [true, false] {
                vblank.enabled.store(active, Ordering::Release);
                let event = crate::compat::drm::runtime::memory::kzalloc(
                    size_of::<DrmPendingVblankEvent>(),
                    GFP_KERNEL,
                )
                .cast::<DrmPendingVblankEvent>();
                assert!(!event.is_null());
                let payload = ptr::addr_of_mut!((*event).event.vbl).cast::<DrmEventVblank>();
                (*payload).base.r#type = 2; // DRM_EVENT_FLIP_COMPLETE
                (*payload).base.length = size_of::<DrmEventVblank>() as u32;
                assert_eq!(
                    drm_event_reserve_init(
                        &mut dev,
                        &mut file,
                        ptr::addr_of_mut!((*event).base),
                        ptr::addr_of_mut!((*payload).base)
                    ),
                    0
                );
                let owner = FenceRef::software().unwrap();
                let out_fence = owner.as_ptr();
                (*event).base.fence = dma_fence_get(out_fence);
                send_event(&mut crtc, event);
                if active {
                    assert!(
                        !crate::compat::drm::sync::dma_fence::dma_fence_is_signaled(out_fence),
                        "RDIF completion is not presentation completion"
                    );
                    assert!(crate::compat::drm::runtime::list::list_empty(
                        &file.event_list
                    ));
                    hw.store(1, Ordering::Release);
                    assert!(drm_handle_vblank(&mut dev, 0));
                    assert_eq!((*payload).sequence, 1);
                    assert_eq!(
                        crate::compat::drm::sync::dma_fence::dma_fence_timestamp(out_fence),
                        vblank.time
                    );
                }
                assert!(crate::compat::drm::sync::dma_fence::dma_fence_is_signaled(
                    out_fence
                ));
                assert!(!crate::compat::drm::runtime::list::list_empty(
                    &file.event_list
                ));
                crate::compat::drm::runtime::list::list_del_init(ptr::addr_of_mut!(
                    (*event).base.link
                ));
                kfree(event);
            }
        }
    }
}
