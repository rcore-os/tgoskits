//! Input reports for the three-interface Linkr USB gadget.
use alloc::{collections::VecDeque, sync::Arc, vec::Vec};

use ax_input::{
    AbsInfo, ErasedInputDevice, Event, EventType, InputDevice, InputDeviceId, InputError,
    InputResult,
};

use super::EventDevice;
use crate::{pseudofs::usbfs, sync::RawSpinLock};

// USB keyboard page usages 0x04..0x67, indexed by usage. Zero means unmapped.
const KEYS: &[u16] = &[
    0, 0, 0, 0, 30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50, 49, 24, 25, 16, 19, 31, 20, 22,
    47, 17, 45, 21, 44, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 28, 1, 14, 15, 57, 12, 13, 26, 27, 43, 86,
    39, 40, 41, 51, 52, 53, 58, 59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 87, 88, 99, 70, 119, 110,
    102, 104, 111, 107, 109, 106, 105, 108, 103, 69, 98, 55, 74, 78, 96, 79, 80, 81, 75, 76, 77,
    71, 72, 73, 82, 83, 86, 127, 116, 117,
];
const MODIFIERS: [u16; 8] = [29, 42, 56, 125, 97, 54, 100, 126];
const BUTTONS: [u16; 5] = [272, 273, 274, 275, 276];
type Queue = Arc<RawSpinLock<VecDeque<Event>>>;
struct Input {
    interface: u8,
    events: Queue,
}
impl InputDevice for Input {
    fn name(&self) -> &str {
        match self.interface {
            0 => "Linkr Keyboard",
            1 => "Linkr Absolute Mouse",
            _ => "Linkr Relative Mouse",
        }
    }
    fn unique_id(&self) -> &str {
        ""
    }
    fn physical_location(&self) -> &str {
        match self.interface {
            0 => "usb-linkr/input0",
            1 => "usb-linkr/input1",
            _ => "usb-linkr/input2",
        }
    }
    fn device_id(&self) -> InputDeviceId {
        InputDeviceId {
            bus_type: 3,
            vendor: 0x1d6b,
            product: 0x0104,
            version: 0x507,
        }
    }
    fn read_event(&mut self) -> InputResult<Event> {
        self.events
            .lock_irqsave()
            .pop_front()
            .ok_or(InputError::Again)
    }
    fn get_event_bits(&mut self, ty: EventType, out: &mut [u8]) -> InputResult<bool> {
        let mut set = |i: u16| {
            if let Some(b) = out.get_mut(usize::from(i / 8)) {
                *b |= 1 << (i % 8);
            }
        };
        match (self.interface, ty) {
            (0, EventType::Key) => {
                for &k in KEYS.iter().chain(&MODIFIERS) {
                    if k != 0 {
                        set(k)
                    }
                }
            }
            (_, EventType::Key) => BUTTONS.into_iter().for_each(set),
            (1, EventType::Absolute) => {
                set(0);
                set(1)
            }
            (1 | 2, EventType::Relative) => {
                if self.interface == 2 {
                    set(0);
                    set(1)
                }
                set(6);
                set(8)
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
    fn get_abs_info(&mut self, axis: u8) -> InputResult<AbsInfo> {
        if self.interface != 1 || axis > 1 {
            return Err(InputError::Unsupported);
        }
        Ok(AbsInfo {
            min: 0,
            max: 32767,
            fuzz: 0,
            flat: 0,
            res: 0,
        })
    }
}
fn decode(interface: u8, old: &[u8; 8], new: &[u8; 8], out: &mut VecDeque<Event>) {
    let mut emit = |event_type: u16, code: u16, value: i32| {
        out.push_back(Event {
            event_type,
            code,
            value,
        })
    };
    let bits = if interface == 0 {
        &MODIFIERS[..]
    } else {
        &BUTTONS[..]
    };
    for (i, &code) in bits.iter().enumerate() {
        if (old[0] ^ new[0]) & (1 << i) != 0 {
            emit(1, code, i32::from((new[0] >> i) & 1));
        }
    }
    if interface == 0 {
        for (i, &code) in KEYS.iter().enumerate().skip(4) {
            let pressed = new[2..].contains(&(i as u8));
            if code != 0 && pressed != old[2..].contains(&(i as u8)) {
                emit(1, code, i32::from(pressed));
            }
        }
    } else {
        let wheel = if interface == 1 {
            for (offset, code) in [(1, 0), (3, 1)] {
                if old[offset..offset + 2] != new[offset..offset + 2] {
                    emit(
                        3,
                        code,
                        i32::from(u16::from_le_bytes([new[offset], new[offset + 1]]) & 0x7fff),
                    );
                }
            }
            5
        } else {
            3
        };
        for (offset, code) in [(1, 0), (2, 1), (wheel, 8), (wheel + 1, 6)] {
            if (interface == 2 || offset >= wheel) && new[offset] != 0 {
                emit(2, code, i32::from(new[offset] as i8));
            }
        }
    }
    if !out.is_empty() {
        out.push_back(Event {
            event_type: 0,
            code: 0,
            value: 0,
        })
    }
}

pub(super) struct Reader {
    handle: usbfs::UsbDeviceHandle,
    interface: u8,
    events: Queue,
}
impl Reader {
    pub(super) fn start(self, target: Arc<EventDevice>) {
        if let Err(err) =
            crate::task::kernel_thread_builder("linkr-hid".into()).spawn(move || self.run(target))
        {
            log::warn!("Linkr worker start failed: {err:?}");
        }
    }
    fn run(self, target: Arc<EventDevice>) {
        let interface = self.interface;
        let size = [8, 7, 5][usize::from(interface)];
        let mut old = [0; 8];
        let mut first = true;
        loop {
            let mut new = [0; 8];
            match self.handle.interrupt_in(0x81 + interface, &mut new[..size]) {
                Ok(n) if n == size => {}
                Ok(_) => continue,
                Err(err) => {
                    log::warn!("Linkr interface {interface} stopped: {err:?}");
                    break;
                }
            }
            if interface == 0 && new[2..].iter().any(|k| (1..=3).contains(k)) {
                continue;
            }
            if first {
                log::info!("Linkr interface {interface} received a report");
                first = false;
            }
            decode(interface, &old, &new, &mut self.events.lock_irqsave());
            old = new;
            target.drain_irq_events();
        }
        // Drop held keys and buttons if the interrupt pipe goes away.
        let mut released = old;
        released[0] = 0;
        if interface != 1 {
            released.fill(0);
        }
        released[5..].fill(0);
        decode(interface, &old, &released, &mut self.events.lock_irqsave());
        target.drain_irq_events();
    }
}
pub(super) fn devices() -> Vec<(ErasedInputDevice, Option<Reader>)> {
    let mut devices = Vec::new();
    for (handle, interface) in usbfs::linkr_interfaces() {
        let events = Arc::new(RawSpinLock::new(VecDeque::with_capacity(32)));
        let input = Input {
            interface,
            events: events.clone(),
        };
        let reader = Reader {
            handle,
            interface,
            events,
        };
        devices.push((ErasedInputDevice::new(input), Some(reader)));
    }
    devices
}
