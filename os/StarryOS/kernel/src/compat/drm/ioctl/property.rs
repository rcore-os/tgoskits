//! Property metadata, blob records and user copies for the calling process.

use linux_drm_uapi::{
    uapi_drm_consts::{
        DRM_IOCTL_MODE_CREATEPROPBLOB, DRM_IOCTL_MODE_DESTROYPROPBLOB, DRM_IOCTL_MODE_GETGAMMA,
        DRM_IOCTL_MODE_GETPROPBLOB, DRM_IOCTL_MODE_GETPROPERTY, DRM_IOCTL_MODE_SETGAMMA,
        DRM_MODE_PROP_BITMASK, DRM_MODE_PROP_BLOB, DRM_MODE_PROP_ENUM,
    },
    uapi_drm_mode_types::{
        DrmModeCreateBlob, DrmModeCrtcLut, DrmModeDestroyBlob, DrmModeGetBlob, DrmModeGetProperty,
    },
};

use super::{Client, record, user_memory};
use crate::{
    compat::drm::{
        display::mode_object::DRIVER_MODESET,
        runtime::config::{EFAULT, EINVAL, EOPNOTSUPP},
    },
    task::UserTaskRef,
};

pub(super) fn handle(
    current: &UserTaskRef,
    open: &Client,
    cmd: u32,
    payload: &mut [u8],
) -> Result<(), i32> {
    if open.core.driver_features() & DRIVER_MODESET == 0 {
        return Err(-EOPNOTSUPP);
    }
    let pin = || {
        current
            .as_thread()
            .proc_data
            .pin_aspace()
            .map_err(|_| -EFAULT)
    };
    match cmd {
        DRM_IOCTL_MODE_GETGAMMA | DRM_IOCTL_MODE_SETGAMMA => {
            let args = record::<DrmModeCrtcLut>(payload)?;
            let addresses = [args.red, args.green, args.blue];
            let size = args.gamma_size as usize;
            if cmd == DRM_IOCTL_MODE_SETGAMMA {
                return open
                    .core
                    .set_gamma(args.crtc_id, args.gamma_size, |samples| {
                        let mm = pin()?;
                        for (address, channel) in
                            addresses.into_iter().zip(samples.chunks_exact_mut(size))
                        {
                            if !user_memory::read(
                                &mm,
                                address as usize,
                                bytemuck::cast_slice_mut(channel),
                            ) {
                                return Err(-EFAULT);
                            }
                        }
                        Ok(())
                    });
            }
            let samples = open.core.gamma(args.crtc_id, args.gamma_size)?;
            if !samples.is_empty() {
                let mm = pin()?;
                for (address, channel) in addresses.into_iter().zip(samples.chunks_exact(size)) {
                    if !user_memory::write(&mm, address as usize, bytemuck::cast_slice(channel)) {
                        return Err(-EFAULT);
                    }
                }
            }
            Ok(())
        }
        DRM_IOCTL_MODE_GETPROPERTY => metadata(current, open, record(payload)?),
        DRM_IOCTL_MODE_CREATEPROPBLOB => {
            let args = record::<DrmModeCreateBlob>(payload)?;
            args.blob_id = open.core.create_blob(args.length as usize, |bytes| {
                user_memory::read(&pin()?, args.data as usize, bytes)
                    .then_some(())
                    .ok_or(-EFAULT)
            })?;
            Ok(())
        }
        DRM_IOCTL_MODE_GETPROPBLOB => {
            let args = record::<DrmModeGetBlob>(payload)?;
            open.core.read_blob(args.blob_id, |bytes| {
                // The Linux ABI only copies when the supplied length is exact.
                if args.length as usize == bytes.len()
                    && !user_memory::write(&pin()?, args.data as usize, bytes)
                {
                    return Err(-EFAULT);
                }
                args.length = bytes.len() as u32;
                Ok(())
            })?
        }
        DRM_IOCTL_MODE_DESTROYPROPBLOB => open
            .core
            .destroy_blob(record::<DrmModeDestroyBlob>(payload)?.blob_id),
        _ => Err(-EINVAL),
    }
}

fn metadata(
    current: &UserTaskRef,
    open: &Client,
    args: &mut DrmModeGetProperty,
) -> Result<(), i32> {
    let info = open.core.property(args.prop_id)?;
    args.name = info.name;
    args.flags = info.flags;
    if args.count_values != 0 && !info.values.is_empty() {
        let mut output = user_memory::Output::new(current, args.values_ptr)?;
        for value in info.values.iter().take(args.count_values as usize) {
            output.push(value)?;
        }
    }
    args.count_values = info.values.len() as u32;
    if info.flags & (DRM_MODE_PROP_ENUM | DRM_MODE_PROP_BITMASK) != 0 {
        if args.count_enum_blobs != 0 && !info.enum_names.is_empty() {
            let mut output = user_memory::Output::new(current, args.enum_blob_ptr)?;
            let entries = info.values.iter().zip(info.enum_names);
            for (value, name) in entries.take(args.count_enum_blobs as usize) {
                // Linux writes the numeric value and fixed-size name separately.
                output.push(value)?;
                output.push(name)?;
            }
        }
        args.count_enum_blobs = info.enum_names.len() as u32;
    } else if info.flags & DRM_MODE_PROP_BLOB != 0 {
        args.count_enum_blobs = 0;
    }
    Ok(())
}
