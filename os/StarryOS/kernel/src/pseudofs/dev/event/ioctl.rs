use alloc::{vec, vec::Vec};
use core::{ffi::CStr, mem::offset_of};

use ax_input::{EventType, InputDevice, InputDeviceId};
use axfs_ng_vfs::{VfsError, VfsResult};
use linux_raw_sys::ioctl::{EVIOCGID, EVIOCGVERSION};
use zerocopy::IntoBytes;

use super::{EventDevice, InputAbsInfo, input_error_to_vfs_error};
use crate::mm::UserPtr;

fn write_user_bytes(
    current: &crate::task::UserTaskRef,
    arg: usize,
    capacity: usize,
    source: &[u8],
) -> VfsResult<usize> {
    let len = source.len().min(capacity);
    UserPtr::<u8>::from(arg).write_slice(current, &source[..len])?;
    Ok(len)
}

fn return_str(
    current: &crate::task::UserTaskRef,
    arg: usize,
    size: usize,
    s: &CStr,
) -> VfsResult<usize> {
    write_user_bytes(current, arg, size, s.to_bytes_with_nul())
}

fn return_zero_bits(
    current: &crate::task::UserTaskRef,
    arg: usize,
    size: usize,
    bits: usize,
) -> VfsResult<usize> {
    let len = bits.div_ceil(8).min(size);
    UserPtr::<u8>::from(arg).write_slice(current, &vec![0; len])?;
    Ok(len)
}

impl EventDevice {
    fn get_event_bits(
        &self,
        current: &crate::task::UserTaskRef,
        arg: usize,
        size: usize,
        ty: u8,
    ) -> VfsResult<usize> {
        if ty == 0 {
            return write_user_bytes(current, arg, size, &self.info.events.to_ne_bytes());
        }
        let ty = EventType::from_repr(ty).ok_or(VfsError::InvalidInput)?;
        match self.info.codes(ty) {
            Some(bits) => write_user_bytes(current, arg, size, bits),
            None => return_zero_bits(current, arg, size, ty.bits_count()),
        }
    }

    pub(super) fn ioctl(
        &self,
        current: &crate::task::UserTaskRef,
        cmd: u32,
        arg: usize,
    ) -> VfsResult<usize> {
        match cmd {
            EVIOCGVERSION => {
                UserPtr::<u32>::from(arg).write(current, 0x10001)?;
                Ok(0)
            }
            EVIOCGID => {
                let device_id = self.info.product;
                let user = UserPtr::<InputDeviceId>::from(arg);
                user.write_field(
                    current,
                    offset_of!(InputDeviceId, bus_type),
                    device_id.bus_type,
                )?;
                user.write_field(current, offset_of!(InputDeviceId, vendor), device_id.vendor)?;
                user.write_field(
                    current,
                    offset_of!(InputDeviceId, product),
                    device_id.product,
                )?;
                user.write_field(
                    current,
                    offset_of!(InputDeviceId, version),
                    device_id.version,
                )?;
                Ok(0)
            }
            other => {
                // variable-length command
                let mut tmp = other;
                let nr = (tmp & 0xff) as u8;
                tmp >>= 8;
                let ty = (tmp & 0xff) as u8;
                tmp >>= 8;
                let size = (tmp & 0x3fff) as usize;
                tmp >>= 14;
                let dir = tmp & 0x3;

                if ty != b'E' {
                    warn!("unknown ioctl for evdev: {cmd} {arg}");
                    return Err(VfsError::InvalidInput);
                }

                match dir {
                    // IOC_WRITE
                    1 => return Err(VfsError::InvalidInput),
                    // IOC_READ
                    2 => {
                        #[allow(clippy::single_match)]
                        match nr {
                            // EVIOCGNAME, EVIOCGPHYS, EVIOCGUNIQ and EVIOCGPROP.
                            0x06 => return return_str(current, arg, size, &self.info.name),
                            0x07 => return return_str(current, arg, size, &self.info.phys),
                            0x08 => return return_str(current, arg, size, &self.info.uniq),
                            0x09 => {
                                return write_user_bytes(current, arg, size, &self.info.properties);
                            }
                            // EVIOCGKEY
                            0x18 => {
                                let key_state = {
                                    let inner = self.inner.lock_irqsave();
                                    let bytes = inner.key_state.as_bytes();
                                    let mut key_state = Vec::with_capacity(bytes.len());
                                    key_state.extend_from_slice(bytes);
                                    key_state
                                };
                                return write_user_bytes(current, arg, size, &key_state);
                            }
                            // EVIOCGLED
                            0x19 => {
                                return return_zero_bits(
                                    current,
                                    arg,
                                    size,
                                    EventType::Led.bits_count(),
                                );
                            }
                            // EVIOCGSND
                            0x1a => {
                                return return_zero_bits(
                                    current,
                                    arg,
                                    size,
                                    EventType::Sound.bits_count(),
                                );
                            }
                            // EVIOCGSW
                            0x1b => {
                                return return_zero_bits(
                                    current,
                                    arg,
                                    size,
                                    EventType::Switch.bits_count(),
                                );
                            }
                            _ => {}
                        }
                        if nr & !EventType::MAX == EventType::COUNT {
                            return self.get_event_bits(current, arg, size, nr & EventType::MAX);
                        }
                        const ABS_CNT: u8 = 0x40;
                        if nr & !(ABS_CNT - 1) == ABS_CNT {
                            // EVIOCGABS(axis) — absolute axis info.
                            // libinput needs min/max/res to map the
                            // virtio-tablet's 0..0x7FFF absolute range to
                            // screen pixels; without it motion is treated
                            // as noise.
                            if size < size_of::<InputAbsInfo>() {
                                return Err(VfsError::InvalidInput);
                            }
                            let axis = nr & (ABS_CNT - 1);
                            // Linux's evdev returns EINVAL for any axis the
                            // device does not advertise in its EV_ABS bitmap.
                            // virtio-drivers surfaces the same as Error::IoError
                            // (size==0 selector), so without this pre-check
                            // userspace would see EIO and reject the device.
                            if !self.info.supports(EventType::Absolute, axis as usize) {
                                return Err(VfsError::InvalidInput);
                            }
                            let info = match self.inner.lock_irqsave().device.get_abs_info(axis) {
                                Ok(info) => info,
                                Err(err) => return Err(input_error_to_vfs_error(err)),
                            };
                            let abs = InputAbsInfo {
                                value: 0,
                                minimum: info.min,
                                maximum: info.max,
                                fuzz: info.fuzz,
                                flat: info.flat,
                                resolution: info.res,
                            };
                            let bytes = abs.as_bytes();
                            UserPtr::<u8>::from(arg).write_slice(current, bytes)?;
                            return Ok(bytes.len());
                        }
                        return Err(VfsError::InvalidInput);
                    }
                    _ => {}
                }

                Err(VfsError::InvalidInput)
            }
        }
    }
}
