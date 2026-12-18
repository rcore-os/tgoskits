/// Identifier of one physical pin within a pinctrl provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PinId(u32);

impl PinId {
    /// Creates a pin identifier from its provider-local raw value.
    pub const fn new(raw: u32) -> Self {
        Self(raw)
    }

    /// Returns the raw provider-local pin value.
    pub const fn raw(self) -> u32 {
        self.0
    }
}

/// Identifier of a pin group that can be muxed together.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GroupId(u32);

impl GroupId {
    /// Creates a group identifier from its provider-local raw value.
    pub const fn new(raw: u32) -> Self {
        Self(raw)
    }

    /// Returns the raw provider-local group value.
    pub const fn raw(self) -> u32 {
        self.0
    }
}

/// Identifier of a pin function supported by the controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FunctionId(u32);

impl FunctionId {
    /// Creates a function identifier from its provider-local raw value.
    pub const fn new(raw: u32) -> Self {
        Self(raw)
    }

    /// Returns the raw provider-local function value.
    pub const fn raw(self) -> u32 {
        self.0
    }
}

/// Identifier of one GPIO bank within a pinctrl provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GpioBankId(u32);

impl GpioBankId {
    /// Creates a bank identifier from its provider-local raw value.
    pub const fn new(raw: u32) -> Self {
        Self(raw)
    }

    /// Returns the raw provider-local bank value.
    pub const fn raw(self) -> u32 {
        self.0
    }
}

/// Address of a GPIO line by bank and bank-local offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GpioLineId {
    /// GPIO bank containing the line.
    pub bank: GpioBankId,
    /// Zero-based line offset within the bank.
    pub offset: u32,
}

impl GpioLineId {
    /// Creates a GPIO line identifier from `bank` and `offset`.
    pub const fn new(bank: GpioBankId, offset: u32) -> Self {
        Self { bank, offset }
    }
}

/// Identifier of a GPIO interrupt source exposed by a pinctrl provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GpioIrqSourceId(u32);

impl GpioIrqSourceId {
    /// Creates an interrupt-source identifier from its raw value.
    pub const fn new(raw: u32) -> Self {
        Self(raw)
    }

    /// Returns the raw interrupt-source identifier.
    pub const fn raw(self) -> u32 {
        self.0
    }
}

/// Opaque identifier of the caller that owns a requested GPIO line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OwnerId(u64);

impl OwnerId {
    /// Creates an owner identifier from its raw value.
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    /// Returns the raw owner identifier.
    pub const fn raw(self) -> u64 {
        self.0
    }
}
