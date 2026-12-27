use crate::{GpioBankId, GpioLineId, OwnerId, PinctrlError};

/// Direction and initial drive state for a GPIO line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// Configure the line as an input.
    Input,
    /// Configure the line as an output.
    Output {
        /// Initial logic level driven on the line.
        initial: bool,
    },
}

/// Mapping between one GPIO bank's line offsets and global pin numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpioRange {
    /// GPIO bank described by this range.
    pub bank: GpioBankId,
    /// Global pin number corresponding to `line_base`.
    pub pin_base: u32,
    /// First bank-local GPIO line offset in this range.
    pub line_base: u32,
    /// Number of consecutive lines covered by this range.
    pub count: u32,
}

impl GpioRange {
    /// Creates a bank-to-pin mapping range.
    pub const fn new(bank: GpioBankId, pin_base: u32, line_base: u32, count: u32) -> Self {
        Self {
            bank,
            pin_base,
            line_base,
            count,
        }
    }
}

/// Proof token that a caller owns a requested GPIO line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpioLineHandle {
    line: GpioLineId,
    owner: OwnerId,
}

impl GpioLineHandle {
    /// Creates a handle for `line` owned by `owner`.
    pub const fn new(line: GpioLineId, owner: OwnerId) -> Self {
        Self { line, owner }
    }

    /// Returns the GPIO line controlled by this handle.
    pub const fn line(&self) -> GpioLineId {
        self.line
    }

    /// Returns the identifier of the owner that requested the line.
    pub const fn owner(&self) -> OwnerId {
        self.owner
    }
}

/// Operations on one GPIO bank with explicit line ownership.
pub trait GpioBank: Send + 'static {
    /// Returns the identifier of this GPIO bank.
    fn bank_id(&self) -> GpioBankId;

    /// Returns the number of GPIO lines in the bank.
    fn line_count(&self) -> u32;

    /// Requests exclusive use of `line` for the named `owner`.
    ///
    /// Returns [`PinctrlError::LineBusy`] when another owner holds the line and
    /// [`PinctrlError::InvalidLine`] when the line does not exist.
    fn request_line(
        &mut self,
        line: GpioLineId,
        owner: &str,
    ) -> Result<GpioLineHandle, PinctrlError>;

    /// Releases a previously requested line, consuming `handle`.
    fn release_line(&mut self, handle: GpioLineHandle) -> Result<(), PinctrlError>;

    /// Configures the line direction and, for outputs, its initial level.
    fn set_direction(
        &mut self,
        handle: &GpioLineHandle,
        direction: Direction,
    ) -> Result<(), PinctrlError>;

    /// Reads the current logic level of the requested line.
    fn read(&self, handle: &GpioLineHandle) -> Result<bool, PinctrlError>;

    /// Drives the requested output line to `value`.
    fn write(&mut self, handle: &GpioLineHandle, value: bool) -> Result<(), PinctrlError>;
}
