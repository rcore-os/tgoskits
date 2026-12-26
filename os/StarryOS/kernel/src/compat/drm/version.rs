//! DRM_IOCTL_VERSION for both display and compute nodes.

use core::ffi::CStr;

use linux_drm_uapi::uapi_drm_types::{DrmSetVersion, DrmVersion};

use crate::{Errno, mm::vm_write_slice, task::UserTaskRef};

pub(crate) struct DriverVersion {
    pub numbers: [i32; 3],
    pub name: &'static CStr,
    pub date: &'static CStr,
    pub description: &'static CStr,
}

impl DriverVersion {
    /// SET_VERSION reports both supported pairs on success and on EINVAL.
    /// A major of -1 skips negotiation for that pair alone.
    pub(super) fn negotiate(&self, request: &mut DrmSetVersion) -> Result<(), Errno> {
        let requested = *request;
        let [major, minor, _] = self.numbers;
        *request = DrmSetVersion {
            drm_di_major: 1,
            drm_di_minor: 4,
            drm_dd_major: major,
            drm_dd_minor: minor,
        };
        let supported = |want_major: i32, want_minor: i32, major: i32, minor: i32| {
            want_major == -1 || (want_major == major && (0..=minor).contains(&want_minor))
        };
        if supported(
            requested.drm_di_major,
            requested.drm_di_minor,
            request.drm_di_major,
            request.drm_di_minor,
        ) && supported(requested.drm_dd_major, requested.drm_dd_minor, major, minor)
        {
            Ok(())
        } else {
            Err(Errno::EINVAL)
        }
    }

    /// Report the full byte lengths even for probes and truncated buffers.
    /// Each nested user copy excludes the terminating NUL.
    pub(crate) fn query(&self, current: &UserTaskRef, payload: &mut [u8]) -> Result<(), Errno> {
        let ptr = payload.as_mut_ptr().cast::<DrmVersion>();
        if payload.len() < size_of::<DrmVersion>() || !ptr.is_aligned() {
            return Err(Errno::EINVAL);
        }
        // SAFETY: The checked, exclusive payload contains initialized bytes.
        // DrmVersion contains only integers and raw user addresses, which
        // are passed to the checked user writer and never dereferenced here.
        let v = unsafe { &mut *ptr };
        [v.version_major, v.version_minor, v.version_patchlevel] = self.numbers;
        for (address, length, field) in [
            (v.name, &mut v.name_len, self.name),
            (v.date, &mut v.date_len, self.date),
            (v.desc, &mut v.desc_len, self.description),
        ] {
            let bytes = field.to_bytes();
            let count = (*length).min(bytes.len());
            *length = bytes.len();
            if count != 0 && !address.is_null() {
                vm_write_slice(current, address.cast(), &bytes[..count])
                    .map_err(|_| Errno::EFAULT)?;
            }
        }
        Ok(())
    }
}
