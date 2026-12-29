/// Raw input event type identifiers following the Linux evdev `EV_*` numbering.
#[repr(u8)]
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum EventType {
    /// Event boundary markers (`EV_SYN`) used to group simultaneous changes.
    Synchronization = 0x00,
    /// Key, button, or binary switch press and release events (`EV_KEY`).
    Key             = 0x01,
    /// Relative axis motion such as mouse movement (`EV_REL`).
    Relative        = 0x02,
    /// Absolute axis positions such as touch coordinates (`EV_ABS`).
    Absolute        = 0x03,
    /// Miscellaneous device-specific events (`EV_MSC`).
    Misc            = 0x04,
    /// Binary switch states such as lid or headphone detection (`EV_SW`).
    Switch          = 0x05,
    /// LED state events (`EV_LED`).
    Led             = 0x11,
    /// Simple sound or beep events (`EV_SND`).
    Sound           = 0x12,
    /// Force-feedback effect events (`EV_FF`).
    ForceFeedback   = 0x15,
}

impl EventType {
    /// Largest valid raw event type code.
    pub const MAX: u8 = 0x1f;
    /// Number of possible raw event type codes (`MAX + 1`).
    pub const COUNT: u8 = Self::MAX + 1;

    /// Returns the number of capability-bitmap slots reserved for codes of this
    /// event type.
    pub const fn bits_count(self) -> usize {
        match self {
            EventType::Synchronization => 0x10,
            EventType::Key => 0x300,
            EventType::Relative => 0x10,
            EventType::Absolute => 0x40,
            EventType::Misc => 0x08,
            EventType::Switch => 0x12,
            EventType::Led => 0x10,
            EventType::Sound => 0x08,
            EventType::ForceFeedback => 0x80,
        }
    }
}

/// Raw input event record produced or consumed by an input device.
#[repr(C)]
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct InputEvent {
    /// Raw event type code, usually matching an [`EventType`] discriminant.
    pub event_type: u16,
    /// Event-specific code identifying a key, axis, LED, or other control.
    pub code: u16,
    /// Event value whose meaning depends on `event_type` and `code`.
    pub value: i32,
}

/// Absolute axis metadata matching the evdev `input_absinfo` layout.
#[repr(C)]
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct AbsInfo {
    /// Minimum axis value reported by the device.
    pub min: i32,
    /// Maximum axis value reported by the device.
    pub max: i32,
    /// Fuzz value used to filter small variations around the current position.
    pub fuzz: i32,
    /// Width of the flat center region in which values are treated as equal.
    pub flat: i32,
    /// Axis resolution in device-specific units per millimeter.
    pub res: i32,
}
