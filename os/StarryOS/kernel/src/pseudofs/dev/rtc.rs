use core::ffi::c_int;

use axfs_ng_vfs::{DeviceId, NodeFlags, VfsError, VfsResult};
use chrono::{Datelike, Timelike};
use linux_raw_sys::ioctl::RTC_RD_TIME;

use crate::{
    device::{DeviceDriver, DeviceFamily},
    mm::VmMutPtr,
};

/// Publishes the builtin RTC driver family before its node becomes visible.
pub(crate) fn register_device() -> DeviceId {
    DeviceFamily::character(250, "rtc").register().device_id(0)
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::AnyBitPattern, bytemuck::NoUninit)]
#[allow(non_camel_case_types, dead_code)]
struct rtc_time {
    tm_sec: c_int,
    tm_min: c_int,
    tm_hour: c_int,
    tm_mday: c_int,
    tm_mon: c_int,
    tm_year: c_int,
    tm_wday: c_int,
    tm_yday: c_int,
    tm_isdst: c_int,
}

/// RTC device
pub struct Rtc;

impl DeviceDriver for Rtc {
    fn read_at(&self, _buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
        Ok(0)
    }

    fn write_at(&self, _buf: &[u8], _offset: u64) -> VfsResult<usize> {
        Ok(0)
    }

    fn ioctl(&self, current: &crate::task::UserTaskRef, cmd: u32, arg: usize) -> VfsResult<usize> {
        match cmd {
            RTC_RD_TIME => {
                let wall = chrono::DateTime::from_timestamp_nanos(
                    ax_runtime::hal::time::wall_time_nanos() as _,
                );
                (arg as *mut rtc_time)
                    .vm_write(
                        current,
                        rtc_time {
                            tm_sec: wall.second() as _,
                            tm_min: wall.minute() as _,
                            tm_hour: wall.hour() as _,
                            tm_mday: wall.day() as _,
                            tm_mon: wall.month0() as _,
                            tm_year: (wall.year() - 1900) as _,
                            tm_wday: 0,
                            tm_yday: 0,
                            tm_isdst: 0,
                        },
                    )
                    .map_err(|error| VfsError::from(crate::StarryError::from(error)))?;
            }
            _ => return Err(VfsError::NotATty),
        }
        Ok(0)
    }

    fn flags(&self) -> NodeFlags {
        NodeFlags::NON_CACHEABLE | NodeFlags::STREAM
    }
}
