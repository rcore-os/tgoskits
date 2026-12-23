// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// DrmFile is internal and has no external layout contract.
//! Linux DRM type definitions. Source headers:
//! `include/drm/drm_file.h`

use core::{
    ffi::c_void,
    mem::size_of,
    sync::atomic::{AtomicBool, AtomicU8, Ordering},
};

use linux_drm_uapi::uapi_drm_types::DrmEvent;

use crate::compat::drm::{
    buffer::prime_cache::PrimeCache,
    runtime::types::{DmaFence, ListHead, Mutex, PiMutex, TaskSpinLock},
    session::{auth_types::DrmMaster, device_types::DrmDevice},
    sync::completion::Completion,
};

#[repr(C)]
pub struct DrmMinor {
    pub index: i32,
    pub r#type: i32,
    pub kdev: *mut c_void,
    pub dev: *mut DrmDevice,
    pub debugfs_symlink: *mut c_void,
    pub debugfs_root: *mut c_void,
}

#[repr(C)]
pub struct DrmPendingEvent {
    pub completion: *mut Completion,
    pub completion_release: Option<unsafe extern "C" fn(*mut Completion)>,
    pub event: *mut DrmEvent,
    pub fence: *mut DmaFence,
    pub file_priv: *mut DrmFile,
    pub link: ListHead,
    pub pending_link: ListHead,
    pub(crate) cleanup: Option<alloc::boxed::Box<super::event_cleanup::EventCleanup>>,
}

#[derive(Clone, Copy)]
#[repr(u8)]
pub enum ClientCapability {
    Stereo          = 1,
    UniversalPlanes = 1 << 1,
    Atomic          = 1 << 2,
    AspectRatio     = 1 << 3,
    Writeback       = 1 << 4,
    CursorHotspot   = 1 << 5,
    ColorPipeline   = 1 << 6,
}

#[derive(Clone, Copy)]
pub(crate) struct ClientView(u8);

impl ClientView {
    pub(crate) fn has(self, capability: ClientCapability) -> bool {
        self.0 & capability as u8 != 0
    }
}

/// All seven bits describe the same open file. A single update publishes
/// atomic modesetting together with both of its implied capabilities.
#[derive(Default)]
pub struct ClientCapabilities(AtomicU8);

impl ClientCapabilities {
    pub(crate) fn snapshot(&self) -> ClientView {
        ClientView(self.0.load(Ordering::Relaxed))
    }

    /// Reject dependent capabilities unless atomic mode is enabled at
    /// the instant the new flags are installed. No other data is published.
    pub fn set(&self, capability: ClientCapability, enabled: bool) -> Result<(), i32> {
        use ClientCapability::*;
        let mask = match capability {
            Atomic => Atomic as u8 | UniversalPlanes as u8 | AspectRatio as u8,
            other => other as u8,
        };
        self.0
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |old| {
                if matches!(capability, Writeback | CursorHotspot | ColorPipeline)
                    && !ClientView(old).has(Atomic)
                {
                    return None;
                }
                Some(if enabled { old | mask } else { old & !mask })
            })
            .map(|_| ())
            .map_err(|_| -crate::compat::drm::runtime::config::EINVAL)
    }
}

#[repr(C, align(8))]
// Per-open flags may be observed or changed by concurrent ioctls on shared fds.
// Each scalar is atomic; none publishes unrelated object storage. Master pointers
// retain their separate device/master lookup lock protocol.
#[derive(Default)]
pub struct DrmFile {
    pub authenticated: AtomicBool,
    pub capabilities: ClientCapabilities,
    pub was_master: AtomicBool,
    pub is_master: AtomicBool,
    pub master: *mut DrmMaster,
    pub master_lookup_lock: TaskSpinLock,
    pub client_id: u64,
    pub magic: u32,
    pub lhead: ListHead,
    pub minor: *mut DrmMinor,
    pub(crate) gem_handles:
        crate::compat::drm::session::handles::Handles<crate::compat::drm::buffer::gem::GemHandle>,
    pub driver_priv: *mut c_void,
    pub fbs: ListHead,
    pub fbs_lock: Mutex,
    pub(crate) blobs: alloc::vec::Vec<crate::compat::drm::display::property::BlobRef>,
    pub(crate) events: crate::compat::drm::runtime::events::EventSource,
    pub pending_event_list: ListHead,
    pub event_list: ListHead,
    pub event_space: i32,
    pub event_read_lock: Mutex,
    pub(crate) prime: PrimeCache,
    pub client_name: ClientName,
}

/// A file owns its bounded, printable client label. Zero bytes represent
/// the empty suffix, including the initial all-zero file state.
pub struct ClientName(PiMutex<[u8; Self::CAPACITY]>);

impl Drop for DrmFile {
    fn drop(&mut self) {
        // SAFETY: Every DrmFile is constructed with Default; final Rust
        // ownership excludes lookup guards and future file operations.
        unsafe { self.master_lookup_lock.destroy() };
    }
}

impl Default for ClientName {
    fn default() -> Self {
        Self(PiMutex::new([0; Self::CAPACITY]))
    }
}

impl ClientName {
    /// Linux counts the printable bytes, excluding any terminator.
    pub const CAPACITY: usize = linux_drm_uapi::uapi_drm_consts::DRM_CLIENT_NAME_MAX_LEN as usize;

    /// Publish a complete name only after validating the entire input.
    pub fn replace(&self, name: &[u8]) -> bool {
        if name.len() > Self::CAPACITY || !name.iter().all(u8::is_ascii_graphic) {
            return false;
        }
        let mut next = [0; Self::CAPACITY];
        next[..name.len()].copy_from_slice(name);
        *self.0.lock() = next;
        true
    }

    #[cfg(all(test, not(axtest)))]
    pub(crate) fn snapshot(&self) -> [u8; Self::CAPACITY] {
        *self.0.lock()
    }
}

const _: () = assert!(size_of::<DrmMinor>() == 40);
const _: () = assert!(core::mem::offset_of!(DrmMinor, index) == 0);
const _: () = assert!(core::mem::offset_of!(DrmMinor, r#type) == 4);
const _: () = assert!(core::mem::offset_of!(DrmMinor, kdev) == 8);
const _: () = assert!(core::mem::offset_of!(DrmMinor, dev) == 16);
const _: () = assert!(core::mem::offset_of!(DrmMinor, debugfs_symlink) == 24);
const _: () = assert!(core::mem::offset_of!(DrmMinor, debugfs_root) == 32);
const _: () = assert!(size_of::<DrmPendingEvent>() == 80);
const _: () = assert!(core::mem::offset_of!(DrmPendingEvent, completion) == 0);
const _: () = assert!(core::mem::offset_of!(DrmPendingEvent, completion_release) == 8);
const _: () = assert!(core::mem::offset_of!(DrmPendingEvent, event) == 16);
const _: () = assert!(core::mem::offset_of!(DrmPendingEvent, fence) == 24);
const _: () = assert!(core::mem::offset_of!(DrmPendingEvent, file_priv) == 32);
const _: () = assert!(core::mem::offset_of!(DrmPendingEvent, link) == 40);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmPendingEvent, pending_link) == 56);
const _: () = assert!(size_of::<ListHead>() == 16);

#[cfg(all(test, not(axtest)))]
mod tests {
    use super::ClientName;

    #[test]
    fn client_name_replacement_validates_before_publishing() {
        let name = ClientName::default();
        let full = [b'a'; ClientName::CAPACITY];
        assert!(name.replace(&full));
        for bad in [
            &b"bad name"[..],
            b"bad\nname",
            b"bad\0name",
            &[b'a'; ClientName::CAPACITY + 1],
        ] {
            assert!(!name.replace(bad));
            assert_eq!(name.snapshot(), full);
        }
        assert!(name.replace(b""));
        assert_eq!(name.snapshot(), [0; ClientName::CAPACITY]);
    }
}
