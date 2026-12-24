custom_type!(
    #[doc = "Hardware Interrupt ID"],
    IrqId, usize, "{:#x}");

/// The trigger configuration for an interrupt.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Trigger {
    /// Trigger on both rising and falling edges.
    EdgeBoth,
    /// Trigger on a rising edge.
    EdgeRising,
    /// Trigger on a falling edge.
    EdgeFailling,
    /// Trigger while the signal is high.
    LevelHigh,
    /// Trigger while the signal is low.
    LevelLow,
}

/// The configuration for setup an interrupt.
#[derive(Debug, Clone)]
pub struct IrqConfig {
    /// Hardware interrupt identifier.
    pub irq: IrqId,
    /// Trigger mode and polarity.
    pub trigger: Trigger,
    /// Is cpu private interrupt?
    pub is_private: bool,
}

/// ACPI interrupt trigger mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcpiIrqTrigger {
    /// Edge-triggered interrupt.
    Edge,
    /// Level-triggered interrupt.
    Level,
}

/// ACPI interrupt signal polarity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcpiIrqPolarity {
    /// The interrupt is active when the signal is high.
    ActiveHigh,
    /// The interrupt is active when the signal is low.
    ActiveLow,
}

/// ACPI interrupt controller that owns a global system interrupt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcpiGsiController {
    /// I/O APIC controller.
    IoApic,
    /// 8259-compatible PCH PIC controller.
    PchPic,
    /// LoongArch LIO PIC controller.
    LioPic,
}

/// ACPI description of how a global system interrupt is routed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AcpiGsiRoute {
    /// Global system interrupt number.
    pub gsi: u32,
    /// Interrupt vector delivered to the CPU.
    pub vector: usize,
    /// Controller type that owns the GSI.
    pub controller: AcpiGsiController,
    /// ACPI identifier of the controller within its type.
    pub controller_id: u16,
    /// Physical base address of the controller, when applicable.
    pub controller_address: u64,
    /// Input pin on the controller connected to this GSI.
    pub controller_input: u8,
    /// Trigger mode for the route.
    pub trigger: AcpiIrqTrigger,
    /// Active polarity for the route.
    pub polarity: AcpiIrqPolarity,
}
