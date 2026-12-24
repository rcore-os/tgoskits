/// Linux evdev event type codes.
#[repr(u8)]
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum EventType {
    /// Event stream synchronization marker.
    Synchronization = 0x00,
    /// Key or button state change.
    Key             = 0x01,
    /// Relative axis movement.
    Relative        = 0x02,
    /// Absolute axis position.
    Absolute        = 0x03,
    /// Miscellaneous event.
    Misc            = 0x04,
    /// Switch state change.
    Switch          = 0x05,
    /// LED control event.
    Led             = 0x11,
    /// Sound or buzzer event.
    Sound           = 0x12,
    /// Force-feedback event.
    ForceFeedback   = 0x15,
}

impl EventType {
    /// Maximum numeric event type value recognized by the input ABI.
    pub const MAX: u8 = 0x1f;
    /// Number of event type slots, equal to `MAX + 1`.
    pub const COUNT: u8 = Self::MAX + 1;

    /// Decodes a numeric evdev event type, returning `None` if unsupported.
    pub const fn from_repr(value: u8) -> Option<Self> {
        match value {
            0x00 => Some(Self::Synchronization),
            0x01 => Some(Self::Key),
            0x02 => Some(Self::Relative),
            0x03 => Some(Self::Absolute),
            0x04 => Some(Self::Misc),
            0x05 => Some(Self::Switch),
            0x11 => Some(Self::Led),
            0x12 => Some(Self::Sound),
            0x15 => Some(Self::ForceFeedback),
            _ => None,
        }
    }

    /// Returns the number of event-code bits in this type's capability bitmap.
    pub const fn bits_count(self) -> usize {
        match self {
            Self::Synchronization => 0x10,
            Self::Key => 0x300,
            Self::Relative => 0x10,
            Self::Absolute => 0x40,
            Self::Misc => 0x08,
            Self::Switch => 0x12,
            Self::Led => 0x10,
            Self::Sound => 0x08,
            Self::ForceFeedback => 0x80,
        }
    }
}

/// An input event, as defined by the Linux input subsystem.
#[repr(C)]
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct Event {
    /// Numeric evdev event type such as `EV_KEY` or `EV_REL`.
    pub event_type: u16,
    /// Type-specific event code, such as a key or axis identifier.
    pub code: u16,
    /// Signed event value, such as key state or relative movement.
    pub value: i32,
}

/// Metadata describing one absolute input axis.
#[repr(C)]
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct AbsInfo {
    /// The minimum value for the axis.
    pub min: i32,
    /// The maximum value for the axis.
    pub max: i32,
    /// The fuzz value used to filter noise from the event stream.
    pub fuzz: i32,
    /// The size of the dead zone; values less than this will be reported as 0.
    pub flat: i32,
    /// The resolution for values reported for the axis.
    pub res: i32,
}
