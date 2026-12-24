use alloc::{string::String, vec::Vec};

use crate::{FunctionId, GpioLineId, GroupId, PinId};

/// Descriptor of one physical pin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinDesc {
    /// Identifier of the pin.
    pub id: PinId,
    /// Optional human-readable pin name.
    pub name: Option<&'static str>,
}

impl PinDesc {
    /// Creates a pin descriptor for `id` and optional `name`.
    pub const fn new(id: PinId, name: Option<&'static str>) -> Self {
        Self { id, name }
    }
}

/// Descriptor of a group of pins that can be muxed together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinGroup {
    /// Identifier of the group.
    pub id: GroupId,
    /// Optional human-readable group name.
    pub name: Option<&'static str>,
    /// Pins belonging to the group.
    pub pins: Vec<PinId>,
}

impl PinGroup {
    /// Creates a pin-group descriptor.
    pub fn new(id: GroupId, name: Option<&'static str>, pins: Vec<PinId>) -> Self {
        Self { id, name, pins }
    }
}

/// Descriptor of a pin multiplexing function.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinFunction {
    /// Identifier of the function.
    pub id: FunctionId,
    /// Optional human-readable function name.
    pub name: Option<&'static str>,
    /// Groups to which this function can be muxed.
    pub groups: Vec<GroupId>,
}

impl PinFunction {
    /// Creates a pin-function descriptor.
    pub fn new(id: FunctionId, name: Option<&'static str>, groups: Vec<GroupId>) -> Self {
        Self { id, name, groups }
    }
}

/// Controller-specific mux value programmed for a group/function pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MuxValue(u32);

impl MuxValue {
    /// Creates a mux value from its raw controller encoding.
    pub const fn new(raw: u32) -> Self {
        Self(raw)
    }

    /// Returns the raw controller encoding.
    pub const fn raw(self) -> u32 {
        self.0
    }
}

/// Requested mux assignment for one pin group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MuxSetting {
    /// Group whose pins are muxed.
    pub group: GroupId,
    /// Function selected for the group.
    pub function: FunctionId,
    /// Raw hardware mux value to program.
    pub value: MuxValue,
}

impl MuxSetting {
    /// Creates a mux setting for `group` and `function` with raw `value`.
    pub const fn new(group: GroupId, function: FunctionId, value: MuxValue) -> Self {
        Self {
            group,
            function,
            value,
        }
    }
}

/// Electrical bias applied to a pin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bias {
    /// Disable internal pull-up and pull-down resistors.
    Disabled,
    /// Hold the last driven logic level when the bus is idle.
    BusHold,
    /// Enable the internal pull-up resistor.
    PullUp,
    /// Enable the internal pull-down resistor.
    PullDown,
    /// Use the controller's default pull configuration for the pin.
    PullPinDefault,
}

/// Output slew-rate setting for a pin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlewRate {
    /// Use the slower output transition rate.
    Slow,
    /// Use the faster output transition rate.
    Fast,
    /// Use a raw controller-specific slew-rate field value.
    Raw(#[doc = "Raw controller-specific slew-rate field value."] u32),
}

/// Low-power behavior of a pin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LowPowerMode {
    /// Use the controller's default low-power behavior.
    Default,
    /// Apply sleep-mode pin behavior.
    Sleep,
    /// Preserve the pin state through low-power retention.
    Retention,
    /// Place the pin in a high-impedance state.
    HiZ,
    /// Use a raw controller-specific low-power mode encoding.
    Raw(#[doc = "Raw controller-specific low-power mode encoding."] u32),
}

/// One electrical or drive configuration applied to a pin or group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinConfig {
    /// Configure internal pull/bias.
    Bias(Bias),
    /// Set output drive strength in microamperes.
    DriveStrengthUa(u32),
    /// Set output slew rate.
    SlewRate(SlewRate),
    /// Enable or disable the input buffer.
    InputEnable(bool),
    /// Enable or disable the output driver.
    OutputEnable(bool),
    /// Set the logic level driven by an enabled output.
    OutputValue(bool),
    /// Set the input debounce interval in microseconds.
    DebounceUs(u32),
    /// Set low-power pin behavior.
    LowPowerMode(LowPowerMode),
    /// Pass vendor-specific configuration to the controller.
    Vendor {
        /// Vendor-defined parameter identifier.
        param: u32,
        /// Vendor-defined parameter value.
        value: u32,
    },
}

/// Entity to which a [`PinConfig`] applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigTarget {
    /// Apply the configuration to one pin.
    Pin(PinId),
    /// Apply the configuration to every pin in one group.
    Group(GroupId),
}

/// A configuration value paired with its target pin or group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfigSetting {
    /// Pin or group receiving the configuration.
    pub target: ConfigTarget,
    /// Configuration to apply.
    pub config: PinConfig,
}

impl ConfigSetting {
    /// Creates a setting targeting one pin.
    pub const fn pin(pin: PinId, config: PinConfig) -> Self {
        Self {
            target: ConfigTarget::Pin(pin),
            config,
        }
    }

    /// Creates a setting targeting one pin group.
    pub const fn group(group: GroupId, config: PinConfig) -> Self {
        Self {
            target: ConfigTarget::Group(group),
            config,
        }
    }
}

/// Name or index of a pin state in firmware or platform configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StateName {
    /// Default state (`pinctrl-0` or platform default).
    Default,
    /// Initialization state.
    Init,
    /// Idle state.
    Idle,
    /// Sleep state.
    Sleep,
    /// Arbitrary firmware-provided state name.
    Named(String),
    /// Fallback state index when no name is provided.
    Index(u32),
}

/// Ordered set of mux and pin-configuration operations for a named state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinState {
    name: StateName,
    muxes: Vec<MuxSetting>,
    configs: Vec<ConfigSetting>,
}

impl PinState {
    /// Creates an empty state with `name`.
    pub fn named(name: StateName) -> Self {
        Self {
            name,
            muxes: Vec::new(),
            configs: Vec::new(),
        }
    }

    /// Appends `setting` and returns the updated state.
    pub fn with_mux(mut self, setting: MuxSetting) -> Self {
        self.muxes.push(setting);
        self
    }

    /// Appends `setting` and returns the updated state.
    pub fn with_config(mut self, setting: ConfigSetting) -> Self {
        self.configs.push(setting);
        self
    }

    /// Appends a mux setting.
    pub fn push_mux(&mut self, setting: MuxSetting) {
        self.muxes.push(setting);
    }

    /// Appends a configuration setting.
    pub fn push_config(&mut self, setting: ConfigSetting) {
        self.configs.push(setting);
    }

    /// Appends the mux and configuration settings from `other`, ignoring
    /// `other`'s name.
    pub fn extend(&mut self, other: PinState) {
        self.muxes.extend(other.muxes);
        self.configs.extend(other.configs);
    }

    /// Returns the name of this state.
    pub fn name(&self) -> &StateName {
        &self.name
    }

    /// Returns mux settings in application order.
    pub fn muxes(&self) -> &[MuxSetting] {
        &self.muxes
    }

    /// Returns configuration settings in application order.
    pub fn configs(&self) -> &[ConfigSetting] {
        &self.configs
    }
}

/// Firmware source used to describe pin states or GPIO resources.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirmwareKind {
    /// Board-static configuration not loaded from firmware.
    Static,
    /// Flattened Device Tree source.
    Fdt,
    /// ACPI source.
    Acpi,
}

/// Reference to an ACPI-described pin state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpiPinStateSpec {
    path: String,
    state_name: StateName,
}

impl AcpiPinStateSpec {
    /// Creates a specification for the named state at `path`.
    pub fn new(path: String, state_name: StateName) -> Self {
        Self { path, state_name }
    }

    /// Returns the ACPI path of the pin-state object.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Returns the requested state name.
    pub fn state_name(&self) -> &StateName {
        &self.state_name
    }
}

/// Reference to a GPIO line described by an ACPI resource.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpiGpioLineSpec {
    path: String,
    line: GpioLineId,
    resource_index: u32,
}

impl AcpiGpioLineSpec {
    /// Creates a specification for `line` at `path` and `resource_index`.
    pub fn new(path: String, line: GpioLineId, resource_index: u32) -> Self {
        Self {
            path,
            line,
            resource_index,
        }
    }

    /// Returns the ACPI path of the GPIO controller.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Returns the referenced GPIO line.
    pub fn line(&self) -> GpioLineId {
        self.line
    }

    /// Returns the zero-based index of the GPIO resource within the ACPI object.
    pub fn resource_index(&self) -> u32 {
        self.resource_index
    }
}
