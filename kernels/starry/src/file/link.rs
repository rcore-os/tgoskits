//! Linux link attributes shared by ioctl, routing netlink and sysfs.

use ax_net::{InterfaceFlags, InterfaceKind};
use linux_raw_sys::net::net_device_flags as LinuxInterfaceFlags;

pub(super) const ARPHRD_ETHER: u16 = 1;
const ARPHRD_LOOPBACK: u16 = 772;
const ARPHRD_NONE: u16 = 0xfffe;

pub(crate) fn hardware_type(kind: InterfaceKind) -> u16 {
    match kind {
        InterfaceKind::Ethernet | InterfaceKind::Tap => ARPHRD_ETHER,
        InterfaceKind::Loopback => ARPHRD_LOOPBACK,
        InterfaceKind::Tun => ARPHRD_NONE,
        InterfaceKind::Monitor => 801, // ARPHRD_IEEE80211
    }
}

pub(super) fn ifreq_flags(flags: InterfaceFlags) -> i16 {
    // The legacy ifreq field only carries the low 16 bits.
    device_flags(flags) as i16
}

pub(super) fn device_flags(flags: InterfaceFlags) -> u32 {
    let mut result = administrative_flags(flags);
    if flags.contains(InterfaceFlags::RUNNING) {
        result |=
            LinuxInterfaceFlags::IFF_RUNNING as u32 | LinuxInterfaceFlags::IFF_LOWER_UP as u32;
    }
    result
}

pub(crate) fn administrative_flags(flags: InterfaceFlags) -> u32 {
    // Linux sysfs exposes net_device.flags. Unlike SIOCGIFFLAGS and RTNL,
    // this field omits the derived RUNNING and LOWER_UP bits.
    let mut result = 0;
    for (flag, linux_flag) in [
        (InterfaceFlags::UP, LinuxInterfaceFlags::IFF_UP),
        (
            InterfaceFlags::BROADCAST,
            LinuxInterfaceFlags::IFF_BROADCAST,
        ),
        (InterfaceFlags::LOOPBACK, LinuxInterfaceFlags::IFF_LOOPBACK),
        (
            InterfaceFlags::POINTOPOINT,
            LinuxInterfaceFlags::IFF_POINTOPOINT,
        ),
        (InterfaceFlags::NOARP, LinuxInterfaceFlags::IFF_NOARP),
        (
            InterfaceFlags::MULTICAST,
            LinuxInterfaceFlags::IFF_MULTICAST,
        ),
    ] {
        if flags.contains(flag) {
            result |= linux_flag as u32;
        }
    }
    result
}
