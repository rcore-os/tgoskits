// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See components/kdrm-core/LICENSE-MIT.
//! Canonical request layouts, access flags and handlers for Starry DRM.

use core::ffi::c_void;

use kdrm_core::{
    drm_atomic_uapi_upstream::drm_mode_atomic_ioctl,
    drm_auth_upstream::{drm_authmagic, drm_dropmaster_ioctl, drm_getmagic, drm_setmaster_ioctl},
    drm_color_mgmt_upstream::{drm_mode_gamma_get_ioctl, drm_mode_gamma_set_ioctl},
    drm_connector_upstream::{drm_connector_property_set_ioctl, drm_mode_getconnector},
    drm_crtc_upstream::{drm_mode_getcrtc, drm_mode_setcrtc},
    drm_device_types::DrmDevice,
    drm_dumb_buffers_upstream::{
        drm_mode_create_dumb_ioctl, drm_mode_destroy_dumb_ioctl, drm_mode_mmap_dumb_ioctl,
    },
    drm_encoder_upstream::drm_mode_getencoder,
    drm_file_types::DrmFile,
    drm_framebuffer_upstream::{
        drm_mode_addfb_ioctl, drm_mode_addfb2_ioctl, drm_mode_closefb_ioctl,
        drm_mode_dirtyfb_ioctl, drm_mode_getfb, drm_mode_getfb2_ioctl, drm_mode_rmfb_ioctl,
    },
    drm_gem_upstream::{drm_gem_close_ioctl, drm_gem_flink_ioctl, drm_gem_open_ioctl},
    drm_lease_upstream::{
        drm_mode_get_lease_ioctl, drm_mode_list_lessees_ioctl, drm_mode_revoke_lease_ioctl,
    },
    drm_mode_config_upstream::drm_mode_getresources,
    drm_mode_object_upstream::{
        drm_mode_obj_get_properties_ioctl, drm_mode_obj_set_property_ioctl,
    },
    drm_plane_upstream::{
        drm_mode_cursor_ioctl, drm_mode_cursor2_ioctl, drm_mode_getplane, drm_mode_getplane_res,
        drm_mode_page_flip_ioctl, drm_mode_setplane,
    },
    drm_prime_upstream::{drm_prime_fd_to_handle_ioctl, drm_prime_handle_to_fd_ioctl},
    drm_property_upstream::{
        drm_mode_createblob_ioctl, drm_mode_destroyblob_ioctl, drm_mode_getblob_ioctl,
        drm_mode_getproperty_ioctl,
    },
    drm_vblank_upstream::{
        drm_crtc_get_sequence_ioctl, drm_crtc_queue_sequence_ioctl, drm_wait_vblank_ioctl,
    },
};
use linux_drm_uapi::{uapi_drm_consts::*, virtgpu::*};

use super::Client;
use crate::task::UserTaskRef;

const DRM_AUTH: u32 = 1;
const DRM_MASTER: u32 = 2;
const DRM_ROOT_ONLY: u32 = 4;
const DRM_RENDER_ALLOW: u32 = 32;

type Callback = unsafe extern "C" fn(*mut DrmDevice, *mut c_void, *mut DrmFile) -> i32;

#[derive(Clone, Copy)]
pub(super) enum Handler {
    CreateLease,
    Version,
    SetVersion,
    Unique,
    Client,
    Capabilities,
    SetClientName,
    Stats,
    Noop,
    Invalid,
    Syncobj,
    VirtGpu,
    Registered(Callback),
}

#[derive(Clone, Copy)]
pub(super) struct Request {
    pub cmd: u32,
    flags: u32,
    pub handler: Handler,
}

impl Request {
    pub(super) fn permits(self, current: &UserTaskRef, open: &Client) -> bool {
        if self.flags & DRM_ROOT_ONLY != 0
            && !current
                .as_thread()
                .cred()
                .has_cap(linux_raw_sys::general::CAP_SYS_ADMIN)
        {
            return false;
        }
        let file = open.core.as_ptr();
        // SAFETY: The session retains its minor. Authentication is atomic
        // and the master check takes the device's master mutex.
        unsafe {
            let render = (*(*file).minor).r#type == 2;
            if render && self.flags & DRM_RENDER_ALLOW == 0 {
                return false;
            }
            if !render
                && self.flags & DRM_AUTH != 0
                && !(*file)
                    .authenticated
                    .load(core::sync::atomic::Ordering::Relaxed)
            {
                return false;
            }
            self.flags & DRM_MASTER == 0
                || kdrm_core::drm_auth_upstream::drm_is_current_master(file)
        }
    }
}

const fn registered(cmd: u32, callback: Callback, flags: u32) -> Request {
    request(cmd, Handler::Registered(callback), flags)
}

const fn request(cmd: u32, handler: Handler, flags: u32) -> Request {
    Request {
        cmd,
        flags,
        handler,
    }
}

const fn virtgpu(cmd: u32) -> Request {
    request(cmd, Handler::VirtGpu, DRM_RENDER_ALLOW)
}

const fn syncobj(cmd: u32) -> Request {
    Request {
        cmd,
        flags: DRM_RENDER_ALLOW,
        handler: Handler::Syncobj,
    }
}

// Linux dispatches by type and number. Direction and size are negotiated
// separately by the payload envelope, including for older user headers.
pub(super) fn lookup(cmd: u32) -> Option<Request> {
    static TABLE: [Option<Request>; 256] = {
        let mut table = [None; 256];
        let mut i = 0;
        while i < REQUESTS.len() {
            let request = REQUESTS[i];
            assert!((request.cmd >> 8) as u8 == b'd');
            let index = request.cmd as u8 as usize;
            assert!(table[index].is_none(), "duplicate DRM ioctl number");
            table[index] = Some(request);
            i += 1;
        }
        table
    };
    TABLE[cmd as u8 as usize]
}

const REQUESTS: &[Request] = &[
    request(DRM_IOCTL_VERSION, Handler::Version, DRM_RENDER_ALLOW),
    request(DRM_IOCTL_GET_UNIQUE, Handler::Unique, 0),
    registered(DRM_IOCTL_GET_MAGIC, drm_getmagic, 0),
    request(DRM_IOCTL_GET_CLIENT, Handler::Client, 0),
    request(DRM_IOCTL_GET_STATS, Handler::Stats, 0),
    request(DRM_IOCTL_GET_CAP, Handler::Capabilities, DRM_RENDER_ALLOW),
    request(DRM_IOCTL_SET_CLIENT_CAP, Handler::Capabilities, 0),
    request(DRM_IOCTL_SET_VERSION, Handler::SetVersion, DRM_MASTER),
    request(
        DRM_IOCTL_SET_UNIQUE,
        Handler::Invalid,
        DRM_AUTH | DRM_MASTER | DRM_ROOT_ONLY,
    ),
    request(
        DRM_IOCTL_BLOCK,
        Handler::Noop,
        DRM_AUTH | DRM_MASTER | DRM_ROOT_ONLY,
    ),
    request(
        DRM_IOCTL_UNBLOCK,
        Handler::Noop,
        DRM_AUTH | DRM_MASTER | DRM_ROOT_ONLY,
    ),
    registered(DRM_IOCTL_AUTH_MAGIC, drm_authmagic, DRM_MASTER),
    registered(DRM_IOCTL_SET_MASTER, drm_setmaster_ioctl, 0),
    registered(DRM_IOCTL_DROP_MASTER, drm_dropmaster_ioctl, 0),
    request(
        DRM_IOCTL_ADD_DRAW,
        Handler::Noop,
        DRM_AUTH | DRM_MASTER | DRM_ROOT_ONLY,
    ),
    request(
        DRM_IOCTL_RM_DRAW,
        Handler::Noop,
        DRM_AUTH | DRM_MASTER | DRM_ROOT_ONLY,
    ),
    request(DRM_IOCTL_FINISH, Handler::Noop, DRM_AUTH),
    registered(DRM_IOCTL_WAIT_VBLANK, drm_wait_vblank_ioctl, 0),
    request(
        DRM_IOCTL_UPDATE_DRAW,
        Handler::Noop,
        DRM_AUTH | DRM_MASTER | DRM_ROOT_ONLY,
    ),
    registered(DRM_IOCTL_GEM_CLOSE, drm_gem_close_ioctl, DRM_RENDER_ALLOW),
    registered(DRM_IOCTL_GEM_FLINK, drm_gem_flink_ioctl, DRM_AUTH),
    registered(DRM_IOCTL_GEM_OPEN, drm_gem_open_ioctl, DRM_AUTH),
    request(
        DRM_IOCTL_GEM_CHANGE_HANDLE,
        Handler::Invalid,
        DRM_RENDER_ALLOW,
    ),
    registered(DRM_IOCTL_MODE_GETRESOURCES, drm_mode_getresources, 0),
    registered(
        DRM_IOCTL_PRIME_HANDLE_TO_FD,
        drm_prime_handle_to_fd_ioctl,
        DRM_RENDER_ALLOW,
    ),
    registered(
        DRM_IOCTL_PRIME_FD_TO_HANDLE,
        drm_prime_fd_to_handle_ioctl,
        DRM_RENDER_ALLOW,
    ),
    request(
        DRM_IOCTL_SET_CLIENT_NAME,
        Handler::SetClientName,
        DRM_RENDER_ALLOW,
    ),
    registered(DRM_IOCTL_MODE_GETPLANERESOURCES, drm_mode_getplane_res, 0),
    registered(DRM_IOCTL_MODE_GETCRTC, drm_mode_getcrtc, 0),
    registered(DRM_IOCTL_MODE_SETCRTC, drm_mode_setcrtc, DRM_MASTER),
    registered(DRM_IOCTL_MODE_GETPLANE, drm_mode_getplane, 0),
    registered(DRM_IOCTL_MODE_SETPLANE, drm_mode_setplane, DRM_MASTER),
    registered(DRM_IOCTL_MODE_CURSOR, drm_mode_cursor_ioctl, DRM_MASTER),
    registered(DRM_IOCTL_MODE_GETGAMMA, drm_mode_gamma_get_ioctl, 0),
    registered(
        DRM_IOCTL_MODE_SETGAMMA,
        drm_mode_gamma_set_ioctl,
        DRM_MASTER,
    ),
    registered(DRM_IOCTL_MODE_GETENCODER, drm_mode_getencoder, 0),
    registered(DRM_IOCTL_MODE_GETCONNECTOR, drm_mode_getconnector, 0),
    request(DRM_IOCTL_MODE_ATTACHMODE, Handler::Noop, DRM_MASTER),
    request(DRM_IOCTL_MODE_DETACHMODE, Handler::Noop, DRM_MASTER),
    registered(DRM_IOCTL_MODE_GETPROPERTY, drm_mode_getproperty_ioctl, 0),
    registered(
        DRM_IOCTL_MODE_SETPROPERTY,
        drm_connector_property_set_ioctl,
        DRM_MASTER,
    ),
    registered(DRM_IOCTL_MODE_GETPROPBLOB, drm_mode_getblob_ioctl, 0),
    registered(DRM_IOCTL_MODE_GETFB, drm_mode_getfb, 0),
    registered(DRM_IOCTL_MODE_GETFB2, drm_mode_getfb2_ioctl, 0),
    registered(DRM_IOCTL_MODE_ADDFB, drm_mode_addfb_ioctl, 0),
    registered(DRM_IOCTL_MODE_ADDFB2, drm_mode_addfb2_ioctl, 0),
    registered(DRM_IOCTL_MODE_RMFB, drm_mode_rmfb_ioctl, 0),
    registered(DRM_IOCTL_MODE_CLOSEFB, drm_mode_closefb_ioctl, 0),
    registered(
        DRM_IOCTL_MODE_PAGE_FLIP,
        drm_mode_page_flip_ioctl,
        DRM_MASTER,
    ),
    registered(DRM_IOCTL_MODE_DIRTYFB, drm_mode_dirtyfb_ioctl, DRM_MASTER),
    registered(DRM_IOCTL_MODE_CREATE_DUMB, drm_mode_create_dumb_ioctl, 0),
    registered(DRM_IOCTL_MODE_MAP_DUMB, drm_mode_mmap_dumb_ioctl, 0),
    registered(DRM_IOCTL_MODE_DESTROY_DUMB, drm_mode_destroy_dumb_ioctl, 0),
    registered(
        DRM_IOCTL_MODE_OBJ_GETPROPERTIES,
        drm_mode_obj_get_properties_ioctl,
        0,
    ),
    registered(
        DRM_IOCTL_MODE_OBJ_SETPROPERTY,
        drm_mode_obj_set_property_ioctl,
        DRM_MASTER,
    ),
    registered(DRM_IOCTL_MODE_CURSOR2, drm_mode_cursor2_ioctl, DRM_MASTER),
    registered(DRM_IOCTL_MODE_ATOMIC, drm_mode_atomic_ioctl, DRM_MASTER),
    registered(DRM_IOCTL_MODE_CREATEPROPBLOB, drm_mode_createblob_ioctl, 0),
    registered(
        DRM_IOCTL_MODE_DESTROYPROPBLOB,
        drm_mode_destroyblob_ioctl,
        0,
    ),
    syncobj(DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD),
    syncobj(DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE),
    syncobj(DRM_IOCTL_SYNCOBJ_TRANSFER),
    syncobj(DRM_IOCTL_SYNCOBJ_WAIT),
    syncobj(DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT),
    syncobj(DRM_IOCTL_SYNCOBJ_EVENTFD),
    syncobj(DRM_IOCTL_SYNCOBJ_RESET),
    syncobj(DRM_IOCTL_SYNCOBJ_SIGNAL),
    syncobj(DRM_IOCTL_SYNCOBJ_TIMELINE_SIGNAL),
    syncobj(DRM_IOCTL_SYNCOBJ_QUERY),
    registered(DRM_IOCTL_CRTC_GET_SEQUENCE, drm_crtc_get_sequence_ioctl, 0),
    registered(
        DRM_IOCTL_CRTC_QUEUE_SEQUENCE,
        drm_crtc_queue_sequence_ioctl,
        0,
    ),
    request(
        DRM_IOCTL_MODE_CREATE_LEASE,
        Handler::CreateLease,
        DRM_MASTER,
    ),
    registered(
        DRM_IOCTL_MODE_LIST_LESSEES,
        drm_mode_list_lessees_ioctl,
        DRM_MASTER,
    ),
    registered(
        DRM_IOCTL_MODE_GET_LEASE,
        drm_mode_get_lease_ioctl,
        DRM_MASTER,
    ),
    registered(
        DRM_IOCTL_MODE_REVOKE_LEASE,
        drm_mode_revoke_lease_ioctl,
        DRM_MASTER,
    ),
    syncobj(DRM_IOCTL_SYNCOBJ_CREATE),
    syncobj(DRM_IOCTL_SYNCOBJ_DESTROY),
    virtgpu(DRM_IOCTL_VIRTGPU_MAP),
    virtgpu(DRM_IOCTL_VIRTGPU_EXECBUFFER),
    virtgpu(DRM_IOCTL_VIRTGPU_GETPARAM),
    virtgpu(DRM_IOCTL_VIRTGPU_RESOURCE_CREATE),
    virtgpu(DRM_IOCTL_VIRTGPU_RESOURCE_INFO),
    virtgpu(DRM_IOCTL_VIRTGPU_TRANSFER_FROM_HOST),
    virtgpu(DRM_IOCTL_VIRTGPU_TRANSFER_TO_HOST),
    virtgpu(DRM_IOCTL_VIRTGPU_WAIT),
    virtgpu(DRM_IOCTL_VIRTGPU_GET_CAPS),
    virtgpu(DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB),
    virtgpu(DRM_IOCTL_VIRTGPU_CONTEXT_INIT),
];
