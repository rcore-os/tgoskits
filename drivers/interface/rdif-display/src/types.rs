/// Opaque identifier for one display output within a controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct OutputId(u32);

impl OutputId {
    /// Creates an output identifier from its controller-specific numeric value.
    pub const fn new(id: u32) -> Self {
        Self(id)
    }

    /// Returns the raw numeric identifier.
    pub const fn id(self) -> u32 {
        self.0
    }
}

/// Connector category of a display output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputKind {
    /// Connector type is unknown or was not reported.
    Unknown,
    /// Virtual or headless output.
    Virtual,
    /// Internal panel or built-in connector.
    Internal,
    /// HDMI connector.
    Hdmi,
    /// DisplayPort connector.
    DisplayPort,
    /// VGA or other analog connector.
    Vga,
}
