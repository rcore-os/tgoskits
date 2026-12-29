//! Immutable input identity and capabilities shared by evdev and sysfs.
use alloc::{boxed::Box, ffi::CString, vec, vec::Vec};

use ax_input::{EventType, InputDevice, InputDeviceId, InputError, InputResult};
use axfs_ng_vfs::DeviceId;

pub(crate) struct InputDeviceInfo {
    pub dev_id: DeviceId,
    pub product: InputDeviceId,
    pub name: CString,
    pub phys: CString,
    pub uniq: CString,
    pub properties: [u8; 4],
    pub events: u32,
    codes: Vec<(EventType, Box<[u8]>)>,
}

impl InputDeviceInfo {
    pub(in crate::pseudofs) fn probe(
        device: &mut impl InputDevice,
        dev_id: DeviceId,
    ) -> InputResult<Self> {
        let mut info = Self {
            dev_id,
            product: device.device_id(),
            name: input_string(device.name())?,
            phys: input_string(device.physical_location())?,
            uniq: input_string(device.unique_id())?,
            properties: [0; 4],
            // EV_SYN is supplied by the input core, not a device capability.
            events: 1,
            codes: Vec::new(),
        };
        for ty in (1..EventType::COUNT).filter_map(EventType::from_repr) {
            let mut bits = vec![0; ty.bits_count().div_ceil(8)];
            if device.get_event_bits(ty, &mut bits)? {
                info.events |= 1 << ty as u8;
                info.codes.push((ty, bits.into_boxed_slice()));
            }
        }
        device.get_prop_bits(&mut info.properties)?;
        // Map indirect XY devices (including VirtIO tablets) to the pointer
        // without turning direct touch devices into mice.
        const POINTER: u8 = 1;
        const DIRECT: u8 = 2;
        if info.properties[0] & DIRECT == 0 && info.has_xy() {
            info.properties[0] |= POINTER;
        }
        Ok(info)
    }

    pub fn codes(&self, ty: EventType) -> Option<&[u8]> {
        self.codes
            .iter()
            .find(|(kind, _)| *kind == ty)
            .map(|(_, bits)| bits.as_ref())
    }

    pub(super) fn supports(&self, ty: EventType, code: usize) -> bool {
        self.codes(ty)
            .and_then(|bits| bits.get(code / 8))
            .is_some_and(|byte| byte & (1 << (code % 8)) != 0)
    }

    pub fn is_keyboard(&self) -> bool {
        // A full keyboard provides the number row and the first letter row.
        (2..=27).all(|key| self.supports(EventType::Key, key))
    }

    pub fn is_mouse(&self) -> bool {
        const BTN_MOUSE: usize = 0x110;
        self.has_xy() && self.supports(EventType::Key, BTN_MOUSE)
    }

    fn has_xy(&self) -> bool {
        [EventType::Relative, EventType::Absolute]
            .into_iter()
            .any(|ty| self.supports(ty, 0) && self.supports(ty, 1))
    }
}

// VirtIO names may already include a terminator. Store one copy suitable for
// the Linux string ioctls while keeping the terminator out of sysfs records.
fn input_string(value: &str) -> InputResult<CString> {
    CString::new(value.trim_end_matches('\0')).map_err(|_| InputError::InvalidInput)
}
