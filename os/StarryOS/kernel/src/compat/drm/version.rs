//! DRM_IOCTL_VERSION for both display and compute nodes.

use core::ffi::CStr;

use linux_drm_uapi::uapi_drm_types::DrmVersion;

use crate::{Errno, mm::vm_write_slice, task::UserTaskRef};

pub(crate) struct DriverVersion {
    pub numbers: [i32; 3],
    pub name: &'static CStr,
    pub date: &'static CStr,
    pub description: &'static CStr,
}

impl DriverVersion {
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
