use alloc::{boxed::Box, vec::Vec};
use core::any::Any;

use rdif_base::DriverGeneric;

use crate::{
    ConfigSetting, ConfigTarget, FunctionId, GpioBank, GpioBankId, GpioIrqHandler, GpioIrqSourceId,
    GpioIrqSourceInfo, GpioRange, GroupId, PinDesc, PinFunction, PinGroup, PinState, PinctrlError,
};
#[cfg(feature = "fdt")]
use crate::{FdtPinctrl, FdtPinctrlParser};

#[cfg(feature = "fdt")]
/// Boxed, thread-safe FDT pin-control parser.
pub type BFdtPinctrlParser = Box<dyn FdtPinctrlParser + Send>;

/// Boxed, heap-allocated pin-control interface.
pub type BPinctrl = Box<dyn Interface>;
/// Boxed, heap-allocated GPIO bank interface.
pub type BGpioBank = Box<dyn GpioBank>;
/// Boxed, heap-allocated GPIO interrupt handler.
pub type BGpioIrqHandler = Box<dyn GpioIrqHandler>;

/// Type-erased pin controller with optional FDT descriptor parsing.
pub struct PinctrlDevice {
    interface: BPinctrl,
    #[cfg(feature = "fdt")]
    fdt_parser: Option<BFdtPinctrlParser>,
}

impl PinctrlDevice {
    /// Wraps `interface` in a type-erased pin controller without an FDT parser.
    pub fn new(interface: impl Interface + 'static) -> Self {
        Self {
            interface: Box::new(interface),
            #[cfg(feature = "fdt")]
            fdt_parser: None,
        }
    }

    #[cfg(feature = "fdt")]
    /// Wraps `interface` with an FDT parser for applying firmware pin states.
    pub fn with_fdt_parser(
        interface: impl Interface + 'static,
        parser: impl FdtPinctrlParser + Send + 'static,
    ) -> Self {
        Self {
            interface: Box::new(interface),
            fdt_parser: Some(Box::new(parser)),
        }
    }

    /// Creates a pin controller from an existing boxed interface.
    pub fn boxed(interface: BPinctrl) -> Self {
        Self {
            interface,
            #[cfg(feature = "fdt")]
            fdt_parser: None,
        }
    }

    #[cfg(feature = "fdt")]
    /// Creates a pin controller from an existing boxed interface and FDT parser.
    pub fn boxed_with_fdt_parser(interface: BPinctrl, parser: BFdtPinctrlParser) -> Self {
        Self {
            interface,
            fdt_parser: Some(parser),
        }
    }

    /// Borrows the wrapped pinctrl interface.
    pub fn interface(&self) -> &dyn Interface {
        self.interface.as_ref()
    }

    /// Borrows the wrapped pinctrl interface mutably.
    pub fn interface_mut(&mut self) -> &mut dyn Interface {
        self.interface.as_mut()
    }

    /// Borrows the wrapped controller as `T` when its concrete type is `T`.
    pub fn typed_ref<T: Interface>(&self) -> Option<&T> {
        self.raw_any()?.downcast_ref()
    }

    /// Borrows the wrapped controller as `T` mutably when its concrete type is
    /// `T`.
    pub fn typed_mut<T: Interface>(&mut self) -> Option<&mut T> {
        self.raw_any_mut()?.downcast_mut()
    }

    #[cfg(feature = "fdt")]
    /// Returns the installed FDT parser, if any.
    pub fn fdt_parser(&self) -> Option<&dyn FdtPinctrlParser> {
        self.fdt_parser
            .as_deref()
            .map(|parser| parser as &dyn FdtPinctrlParser)
    }

    #[cfg(feature = "fdt")]
    /// Parses and applies the default (`pinctrl-0`) state for `node`.
    ///
    /// Returns `Ok(())` without accessing hardware when the node has no
    /// `pinctrl-0` property or no FDT parser is installed.
    pub fn apply_fdt_default_state(
        &mut self,
        fdt: &fdt_edit::Fdt,
        node: &fdt_edit::Node,
    ) -> Result<(), PinctrlError> {
        if node.get_property("pinctrl-0").is_none() {
            return Ok(());
        }
        let Self {
            interface,
            fdt_parser,
        } = self;
        let Some(parser) = fdt_parser.as_deref() else {
            return Ok(());
        };
        FdtPinctrl::apply_state_from_consumer(interface.as_mut(), fdt, node, 0, parser)
    }

    #[cfg(feature = "fdt")]
    /// Applies the pin state for a fixed regulator node and drives its GPIOs
    /// using `owner`.
    ///
    /// Returns `Ok(())` when no FDT parser is installed.
    pub fn apply_fdt_fixed_regulator(
        &mut self,
        fdt: &fdt_edit::Fdt,
        regulator_node: &fdt_edit::Node,
        owner: &str,
    ) -> Result<(), PinctrlError> {
        let Self {
            interface,
            fdt_parser,
        } = self;
        let Some(parser) = fdt_parser.as_deref() else {
            return Ok(());
        };
        FdtPinctrl::apply_fixed_regulator(interface.as_mut(), fdt, regulator_node, parser, owner)
    }
}

impl DriverGeneric for PinctrlDevice {
    fn name(&self) -> &str {
        self.interface.name()
    }

    fn raw_any(&self) -> Option<&dyn Any> {
        Some(self.interface.as_ref() as &dyn Any)
    }

    fn raw_any_mut(&mut self) -> Option<&mut dyn Any> {
        Some(self.interface.as_mut() as &mut dyn Any)
    }
}

impl Interface for PinctrlDevice {
    fn pins(&self) -> &[PinDesc] {
        self.interface.pins()
    }

    fn groups(&self) -> &[PinGroup] {
        self.interface.groups()
    }

    fn functions(&self) -> &[PinFunction] {
        self.interface.functions()
    }

    fn gpio_ranges(&self) -> &[GpioRange] {
        self.interface.gpio_ranges()
    }

    fn can_mux(&self, group: GroupId, function: FunctionId) -> bool {
        self.interface.can_mux(group, function)
    }

    fn validate_state(&self, state: &PinState) -> Result<(), PinctrlError> {
        self.interface.validate_state(state)
    }

    fn apply_state(&mut self, state: &PinState) -> Result<(), PinctrlError> {
        self.interface.apply_state(state)
    }

    fn apply_mux(&mut self, setting: &crate::MuxSetting) -> Result<(), PinctrlError> {
        self.interface.apply_mux(setting)
    }

    fn apply_config(&mut self, setting: &ConfigSetting) -> Result<(), PinctrlError> {
        self.interface.apply_config(setting)
    }

    fn create_gpio_bank(&mut self, bank_id: GpioBankId) -> Option<BGpioBank> {
        self.interface.create_gpio_bank(bank_id)
    }

    fn irq_sources(&self) -> Vec<GpioIrqSourceInfo> {
        self.interface.irq_sources()
    }

    fn take_irq_handler(&mut self, source_id: GpioIrqSourceId) -> Option<BGpioIrqHandler> {
        self.interface.take_irq_handler(source_id)
    }
}

/// Pin-control controller operations for discovery, muxing, electrical
/// configuration, GPIO banks, and interrupt sources.
pub trait Interface: DriverGeneric {
    /// Returns descriptors for all pins known to the controller.
    fn pins(&self) -> &[PinDesc] {
        &[]
    }

    /// Returns pin groups available for multiplexing.
    fn groups(&self) -> &[PinGroup] {
        &[]
    }

    /// Returns functions and the groups each can be muxed to.
    fn functions(&self) -> &[PinFunction] {
        &[]
    }

    /// Returns mappings between GPIO bank lines and global pin numbers.
    fn gpio_ranges(&self) -> &[GpioRange] {
        &[]
    }

    /// Returns `true` when `function` can be multiplexed onto `group`.
    fn can_mux(&self, group: GroupId, function: FunctionId) -> bool {
        self.functions()
            .iter()
            .find(|candidate| candidate.id == function)
            .is_some_and(|candidate| candidate.groups.contains(&group))
    }

    /// Validates all mux and configuration targets in `state` without touching
    /// hardware.
    fn validate_state(&self, state: &PinState) -> Result<(), PinctrlError> {
        for mux in state.muxes() {
            if !self.groups().iter().any(|group| group.id == mux.group) {
                return Err(PinctrlError::InvalidGroup(mux.group));
            }
            if !self
                .functions()
                .iter()
                .any(|function| function.id == mux.function)
            {
                return Err(PinctrlError::InvalidFunction(mux.function));
            }
            if !self.can_mux(mux.group, mux.function) {
                return Err(PinctrlError::InvalidMux {
                    group: mux.group,
                    function: mux.function,
                });
            }
        }

        for config in state.configs() {
            match config.target {
                ConfigTarget::Pin(pin) => {
                    if !self.pins().iter().any(|desc| desc.id == pin) {
                        return Err(PinctrlError::InvalidPin(pin));
                    }
                }
                ConfigTarget::Group(group) => {
                    if !self.groups().iter().any(|desc| desc.id == group) {
                        return Err(PinctrlError::InvalidGroup(group));
                    }
                }
            }
        }

        Ok(())
    }

    /// Validates `state`, then applies its mux settings followed by its
    /// configuration settings, stopping at the first error.
    fn apply_state(&mut self, state: &PinState) -> Result<(), PinctrlError> {
        self.validate_state(state)?;
        for mux in state.muxes() {
            self.apply_mux(mux)?;
        }
        for config in state.configs() {
            self.apply_config(config)?;
        }
        Ok(())
    }

    /// Programs one mux-selector setting.
    ///
    /// The default implementation returns [`PinctrlError::NotSupported`].
    fn apply_mux(&mut self, _setting: &crate::MuxSetting) -> Result<(), PinctrlError> {
        Err(PinctrlError::NotSupported)
    }

    /// Programs one electrical or drive configuration for a pin or group.
    ///
    /// The default implementation returns [`PinctrlError::NotSupported`].
    fn apply_config(&mut self, _setting: &ConfigSetting) -> Result<(), PinctrlError> {
        Err(PinctrlError::NotSupported)
    }

    /// Creates the GPIO bank identified by `bank_id`, if available.
    fn create_gpio_bank(&mut self, _bank_id: GpioBankId) -> Option<BGpioBank> {
        None
    }

    /// Returns GPIO interrupt sources exposed by the controller.
    fn irq_sources(&self) -> Vec<GpioIrqSourceInfo> {
        Vec::new()
    }

    /// Transfers ownership of the IRQ handler for `source_id`, if present.
    fn take_irq_handler(&mut self, _source_id: GpioIrqSourceId) -> Option<BGpioIrqHandler> {
        None
    }
}
