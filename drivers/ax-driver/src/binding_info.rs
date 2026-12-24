use alloc::vec::Vec;

use axklib::irq::{legacy_irq_raw, try_legacy_irq};
use irq_framework::{AcpiGsiRoute, IrqId, IrqSource};
use rdrive::DeviceId;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
/// Resolved interrupt bindings for one device.
///
/// A device may expose multiple interrupt sources; each binding associates a
/// device-specific source index with a `BindingIrq`.
pub struct BindingInfo {
    irqs: Vec<BindingIrqBinding>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
/// One interrupt source and its resolved binding.
pub struct BindingIrqBinding {
    /// Device-specific interrupt source index; `0` is the primary source.
    pub source_id: usize,
    /// Resolved interrupt identifier or deferred source description.
    pub irq: BindingIrq,
}

#[derive(Clone, Debug, Eq, PartialEq)]
/// Interrupt reference either resolved to an [`IrqId`] or described by source.
pub enum BindingIrq {
    /// Fully resolved interrupt framework identifier.
    Id(IrqId),
    /// Deferred interrupt source resolved by the platform IRQ subsystem.
    Source(BindingIrqSource),
}

#[derive(Clone, Debug, Eq, PartialEq)]
/// Platform-specific interrupt source description.
pub enum BindingIrqSource {
    /// ACPI Global System Interrupt number without a controller route.
    AcpiGsi(u32),
    /// ACPI GSI together with its resolved controller and trigger metadata.
    AcpiGsiRoute(AcpiGsiRoute),
    /// FDT interrupt specifier bound to an interrupt-controller device.
    FdtInterrupt(FdtIrqSpec),
}

/// Fully described FDT interrupt specifier.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FdtIrqSpec {
    /// Device ID of the interrupt-controller provider named by the FDT.
    pub controller: DeviceId,
    /// Raw interrupt specifier cells interpreted by that controller.
    pub cells: Vec<u32>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg(feature = "pci")]
/// Whether an interrupt binding is mandatory for a PCI device.
pub enum PciIrqRequirement {
    /// A device without a resolvable interrupt may continue without one.
    Optional,
    /// Failure to resolve an interrupt is an error.
    Required,
}

impl BindingInfo {
    /// Creates an empty binding set.
    pub const fn empty() -> Self {
        Self { irqs: Vec::new() }
    }

    /// Creates bindings from an optional legacy interrupt number.
    ///
    /// A present number is validated and converted into a legacy interrupt ID
    /// and stored as source `0`; `None` produces an empty binding set.
    ///
    /// # Errors
    ///
    /// Returns an `IrqError` if `irq` is not a valid legacy interrupt number.
    pub fn with_irq(irq: Option<usize>) -> Result<Self, irq_framework::IrqError> {
        Ok(Self::with_binding_irq(
            irq.map(BindingIrq::try_legacy).transpose()?,
        ))
    }

    /// Creates bindings from an optional already validated interrupt ID.
    ///
    /// A present ID is stored as source `0`; `None` produces an empty set.
    pub fn with_irq_id(irq: Option<IrqId>) -> Self {
        Self::with_binding_irq(irq.map(BindingIrq::id))
    }

    /// Creates bindings from an optional resolved or deferred interrupt.
    ///
    /// A present binding is stored as source `0`; `None` produces an empty set.
    pub fn with_binding_irq(irq: Option<BindingIrq>) -> Self {
        match irq {
            Some(irq) => Self::with_irq_sources([(0, irq)]),
            None => Self::empty(),
        }
    }

    /// Creates a binding set from `(source_id, irq)` pairs.
    pub fn with_irq_sources(irqs: impl IntoIterator<Item = (usize, BindingIrq)>) -> Self {
        Self {
            irqs: irqs
                .into_iter()
                .map(|(source_id, irq)| BindingIrqBinding { source_id, irq })
                .collect(),
        }
    }

    /// Returns the primary interrupt binding.
    ///
    /// This prefers source `0` and otherwise returns the first stored binding.
    pub fn irq(&self) -> Option<&BindingIrq> {
        self.irq_for_source(0)
            .or_else(|| self.irqs.first().map(|binding| &binding.irq))
    }

    /// Returns a cloned primary interrupt binding.
    pub fn irq_cloned(&self) -> Option<BindingIrq> {
        self.irq().cloned()
    }

    /// Returns the binding for the device-specific `source_id`.
    pub fn irq_for_source(&self, source_id: usize) -> Option<&BindingIrq> {
        self.irqs
            .iter()
            .find(|binding| binding.source_id == source_id)
            .map(|binding| &binding.irq)
    }

    /// Returns a cloned binding for the device-specific `source_id`.
    pub fn irq_for_source_cloned(&self, source_id: usize) -> Option<BindingIrq> {
        self.irq_for_source(source_id).cloned()
    }

    /// Returns all interrupt bindings in insertion order.
    pub fn irq_sources(&self) -> &[BindingIrqBinding] {
        &self.irqs
    }

    /// Returns the primary binding's legacy interrupt number, when available.
    pub fn irq_num(&self) -> Option<usize> {
        self.irq().and_then(BindingIrq::legacy_num)
    }

    /// Returns the legacy interrupt number for `source_id`, when available.
    pub fn irq_num_for_source(&self, source_id: usize) -> Option<usize> {
        self.irq_for_source(source_id)
            .and_then(BindingIrq::legacy_num)
    }
}

impl BindingIrq {
    /// Wraps an already resolved interrupt ID directly.
    pub const fn id(id: IrqId) -> Self {
        Self::Id(id)
    }

    /// Validates raw platform interrupt `raw` and wraps it as a resolved ID.
    ///
    /// # Errors
    ///
    /// Returns an `IrqError` if `raw` cannot be represented as a valid legacy
    /// interrupt identifier.
    pub fn try_legacy(raw: usize) -> Result<Self, irq_framework::IrqError> {
        Ok(Self::Id(try_legacy_irq(raw)?))
    }

    /// Creates a deferred binding from an ACPI Global System Interrupt number.
    pub const fn acpi_gsi(gsi: u32) -> Self {
        Self::Source(BindingIrqSource::AcpiGsi(gsi))
    }

    /// Creates a deferred binding from a fully resolved ACPI GSI route.
    pub const fn acpi_gsi_route(route: AcpiGsiRoute) -> Self {
        Self::Source(BindingIrqSource::AcpiGsiRoute(route))
    }

    /// Creates a deferred FDT interrupt binding for `controller` and its
    /// specifier `cells`.
    pub fn fdt_interrupt_with_controller(controller: DeviceId, cells: impl Into<Vec<u32>>) -> Self {
        Self::Source(BindingIrqSource::fdt_interrupt_with_controller(
            controller, cells,
        ))
    }

    /// Returns the resolved interrupt ID, or `None` for deferred sources.
    pub const fn irq_id(&self) -> Option<IrqId> {
        match self {
            Self::Id(id) => Some(*id),
            Self::Source(_) => None,
        }
    }

    /// Returns the legacy interrupt number if this is an ID in the legacy range.
    pub fn legacy_num(&self) -> Option<usize> {
        self.irq_id().and_then(legacy_irq_raw)
    }

    /// Converts a deferred source into an interrupt-framework source.
    ///
    /// Returns `None` for resolved IDs and FDT interrupt specs, which cannot be
    /// represented directly as an interrupt-framework source.
    pub fn as_irq_source(&self) -> Option<IrqSource> {
        match self {
            Self::Id(_) => None,
            Self::Source(source) => source.as_irq_source(),
        }
    }
}

impl BindingIrqSource {
    /// Creates an ACPI GSI source without controller metadata.
    pub const fn acpi_gsi(gsi: u32) -> Self {
        Self::AcpiGsi(gsi)
    }

    /// Creates an ACPI GSI source with a resolved controller route.
    pub const fn acpi_gsi_route(route: AcpiGsiRoute) -> Self {
        Self::AcpiGsiRoute(route)
    }

    /// Creates an FDT interrupt source for `controller` and its specifier
    /// `cells`.
    pub fn fdt_interrupt_with_controller(controller: DeviceId, cells: impl Into<Vec<u32>>) -> Self {
        Self::FdtInterrupt(FdtIrqSpec {
            controller,
            cells: cells.into(),
        })
    }

    /// Converts the ACPI source into an interrupt-framework source.
    ///
    /// Returns `None` for FDT interrupt specs, which must be routed through
    /// their named interrupt-controller device.
    pub fn as_irq_source(&self) -> Option<IrqSource> {
        match self {
            Self::AcpiGsi(gsi) => Some(IrqSource::AcpiGsi(*gsi)),
            Self::AcpiGsiRoute(route) => Some(IrqSource::AcpiGsiRoute(*route)),
            Self::FdtInterrupt(_) => None,
        }
    }
}

impl From<rdif_intc::AcpiGsiRoute> for BindingIrq {
    fn from(route: rdif_intc::AcpiGsiRoute) -> Self {
        Self::Source(BindingIrqSource::from(route))
    }
}

impl From<rdif_intc::AcpiGsiRoute> for BindingIrqSource {
    fn from(route: rdif_intc::AcpiGsiRoute) -> Self {
        Self::AcpiGsiRoute(AcpiGsiRoute {
            gsi: route.gsi,
            vector: route.vector,
            controller: match route.controller {
                rdif_intc::AcpiGsiController::IoApic => irq_framework::AcpiGsiController::IoApic,
                rdif_intc::AcpiGsiController::PchPic => irq_framework::AcpiGsiController::PchPic,
                rdif_intc::AcpiGsiController::LioPic => irq_framework::AcpiGsiController::LioPic,
            },
            controller_id: route.controller_id,
            controller_address: route.controller_address,
            controller_input: route.controller_input,
            trigger: match route.trigger {
                rdif_intc::AcpiIrqTrigger::Edge => irq_framework::AcpiIrqTrigger::Edge,
                rdif_intc::AcpiIrqTrigger::Level => irq_framework::AcpiIrqTrigger::Level,
            },
            polarity: match route.polarity {
                rdif_intc::AcpiIrqPolarity::ActiveHigh => {
                    irq_framework::AcpiIrqPolarity::ActiveHigh
                }
                rdif_intc::AcpiIrqPolarity::ActiveLow => irq_framework::AcpiIrqPolarity::ActiveLow,
            },
        })
    }
}
