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
    drm_ioctl_types::{DRM_AUTH, DRM_MASTER, DRM_RENDER_ALLOW, DRM_ROOT_ONLY},
    drm_ioctl_upstream::{
        drm_getcap, drm_getclient, drm_getunique, drm_set_client_name, drm_setclientcap,
        drm_setversion,
    },
    drm_lease_upstream::{
        drm_mode_create_lease_ioctl, drm_mode_get_lease_ioctl, drm_mode_list_lessees_ioctl,
        drm_mode_revoke_lease_ioctl,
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
    drm_syncobj_upstream::{
        drm_syncobj_eventfd_ioctl, drm_syncobj_fd_to_handle_ioctl, drm_syncobj_handle_to_fd_ioctl,
        drm_syncobj_query_ioctl, drm_syncobj_reset_ioctl, drm_syncobj_signal_ioctl,
        drm_syncobj_timeline_signal_ioctl, drm_syncobj_timeline_wait_ioctl,
        drm_syncobj_transfer_ioctl, drm_syncobj_wait_ioctl,
    },
    drm_vblank_upstream::{
        drm_crtc_get_sequence_ioctl, drm_crtc_queue_sequence_ioctl, drm_wait_vblank_ioctl,
    },
};
use linux_drm_uapi::{uapi_drm_consts::*, virtgpu::*};

use super::super::backend::virtgpu;

type Callback = unsafe extern "C" fn(*mut DrmDevice, *mut c_void, *mut DrmFile) -> i32;

#[derive(Clone, Copy)]
pub(super) enum Handler {
    Version,
    Stats,
    Noop,
    Invalid,
    Syncobj,
    Registered(Callback),
}

#[derive(Clone, Copy)]
pub(super) struct Request {
    pub cmd: u32,
    pub flags: u32,
    pub handler: Handler,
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
    registered(DRM_IOCTL_GET_UNIQUE, drm_getunique, 0),
    registered(DRM_IOCTL_GET_MAGIC, drm_getmagic, 0),
    registered(DRM_IOCTL_GET_CLIENT, drm_getclient, 0),
    request(DRM_IOCTL_GET_STATS, Handler::Stats, 0),
    registered(DRM_IOCTL_GET_CAP, drm_getcap, DRM_RENDER_ALLOW),
    registered(DRM_IOCTL_SET_CLIENT_CAP, drm_setclientcap, 0),
    registered(DRM_IOCTL_SET_VERSION, drm_setversion, DRM_MASTER),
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
    registered(
        DRM_IOCTL_SET_CLIENT_NAME,
        drm_set_client_name,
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
    registered(
        DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD,
        drm_syncobj_handle_to_fd_ioctl,
        DRM_RENDER_ALLOW,
    ),
    registered(
        DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE,
        drm_syncobj_fd_to_handle_ioctl,
        DRM_RENDER_ALLOW,
    ),
    registered(
        DRM_IOCTL_SYNCOBJ_TRANSFER,
        drm_syncobj_transfer_ioctl,
        DRM_RENDER_ALLOW,
    ),
    registered(
        DRM_IOCTL_SYNCOBJ_WAIT,
        drm_syncobj_wait_ioctl,
        DRM_RENDER_ALLOW,
    ),
    registered(
        DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT,
        drm_syncobj_timeline_wait_ioctl,
        DRM_RENDER_ALLOW,
    ),
    registered(
        DRM_IOCTL_SYNCOBJ_EVENTFD,
        drm_syncobj_eventfd_ioctl,
        DRM_RENDER_ALLOW,
    ),
    registered(
        DRM_IOCTL_SYNCOBJ_RESET,
        drm_syncobj_reset_ioctl,
        DRM_RENDER_ALLOW,
    ),
    registered(
        DRM_IOCTL_SYNCOBJ_SIGNAL,
        drm_syncobj_signal_ioctl,
        DRM_RENDER_ALLOW,
    ),
    registered(
        DRM_IOCTL_SYNCOBJ_TIMELINE_SIGNAL,
        drm_syncobj_timeline_signal_ioctl,
        DRM_RENDER_ALLOW,
    ),
    registered(
        DRM_IOCTL_SYNCOBJ_QUERY,
        drm_syncobj_query_ioctl,
        DRM_RENDER_ALLOW,
    ),
    registered(DRM_IOCTL_CRTC_GET_SEQUENCE, drm_crtc_get_sequence_ioctl, 0),
    registered(
        DRM_IOCTL_CRTC_QUEUE_SEQUENCE,
        drm_crtc_queue_sequence_ioctl,
        0,
    ),
    registered(
        DRM_IOCTL_MODE_CREATE_LEASE,
        drm_mode_create_lease_ioctl,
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
    registered(DRM_IOCTL_VIRTGPU_MAP, virtgpu::ioctl_map, DRM_RENDER_ALLOW),
    registered(
        DRM_IOCTL_VIRTGPU_EXECBUFFER,
        virtgpu::ioctl_execbuffer,
        DRM_RENDER_ALLOW,
    ),
    registered(
        DRM_IOCTL_VIRTGPU_GETPARAM,
        virtgpu::ioctl_getparam,
        DRM_RENDER_ALLOW,
    ),
    registered(
        DRM_IOCTL_VIRTGPU_RESOURCE_CREATE,
        virtgpu::ioctl_resource_create,
        DRM_RENDER_ALLOW,
    ),
    registered(
        DRM_IOCTL_VIRTGPU_RESOURCE_INFO,
        virtgpu::ioctl_resource_info,
        DRM_RENDER_ALLOW,
    ),
    registered(
        DRM_IOCTL_VIRTGPU_TRANSFER_FROM_HOST,
        virtgpu::ioctl_transfer_from_host,
        DRM_RENDER_ALLOW,
    ),
    registered(
        DRM_IOCTL_VIRTGPU_TRANSFER_TO_HOST,
        virtgpu::ioctl_transfer_to_host,
        DRM_RENDER_ALLOW,
    ),
    registered(
        DRM_IOCTL_VIRTGPU_WAIT,
        virtgpu::ioctl_wait,
        DRM_RENDER_ALLOW,
    ),
    registered(
        DRM_IOCTL_VIRTGPU_GET_CAPS,
        virtgpu::ioctl_get_caps,
        DRM_RENDER_ALLOW,
    ),
    registered(
        DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB,
        virtgpu::ioctl_blob_create,
        DRM_RENDER_ALLOW,
    ),
    registered(
        DRM_IOCTL_VIRTGPU_CONTEXT_INIT,
        virtgpu::ioctl_context_init,
        DRM_RENDER_ALLOW,
    ),
];
