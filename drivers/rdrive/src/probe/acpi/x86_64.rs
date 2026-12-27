//! x86-64 ACPI interrupt resources and legacy I/O access.

use acpi::{
    AcpiTables,
    platform::interrupt::{InterruptModel, Polarity, TriggerMode},
};

use super::{
    AcpiGsiController, AcpiGsiRoute, AcpiGsiSource, AcpiHandler, AcpiId, AcpiIrqPolarity,
    AcpiIrqTrigger, AcpiRouting, DriverError, acpi_error,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// I/O APIC discovered from the ACPI MADT.
pub struct AcpiIoApic {
    /// Hardware I/O APIC identifier.
    pub id: u8,
    /// Physical MMIO base address of the I/O APIC registers.
    pub address: u32,
    /// First Global System Interrupt routed by this I/O APIC.
    pub gsi_base: u32,
    /// Number of redirection entries supported by the I/O APIC.
    pub redirection_entries: u8,
}

impl AcpiIoApic {
    pub(super) fn gsi_source(self) -> AcpiGsiSource {
        AcpiGsiSource {
            controller: AcpiGsiController::IoApic,
            controller_id: u16::from(self.id),
            controller_address: u64::from(self.address),
            gsi_base: self.gsi_base,
            gsi_count: u16::from(self.redirection_entries),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// MADT Interrupt Source Override for a legacy ISA IRQ.
pub struct AcpiIsaIrqOverride {
    /// Legacy ISA IRQ number being overridden.
    pub source: u8,
    /// Global System Interrupt that replaces the legacy IRQ number.
    pub gsi: u32,
    /// Interrupt trigger mode required by the override.
    pub trigger: AcpiIrqTrigger,
    /// Interrupt polarity required by the override.
    pub polarity: AcpiIrqPolarity,
}

impl AcpiRouting {
    /// Adds an I/O APIC to the GSI routing model.
    pub fn add_io_apic(&mut self, io_apic: AcpiIoApic) {
        self.io_apics.push(io_apic);
    }

    /// Returns all registered I/O APICs in MADT order.
    pub fn io_apics(&self) -> &[AcpiIoApic] {
        &self.io_apics
    }

    /// Adds an ISA interrupt source override to the routing model.
    pub fn add_isa_irq_override(&mut self, irq_override: AcpiIsaIrqOverride) {
        self.isa_overrides.push(irq_override);
    }

    /// Resolves a legacy ISA IRQ through any MADT Interrupt Source Override.
    pub fn resolve_isa_irq(&self, irq: u8) -> Option<AcpiGsiRoute> {
        let gsi = self
            .isa_overrides
            .iter()
            .find(|irq_override| irq_override.source == irq)
            .map_or(u32::from(irq), |irq_override| irq_override.gsi);
        self.resolve_gsi(gsi)
    }
}

pub(super) fn read_apic_routing(
    tables: &AcpiTables<AcpiHandler>,
    routing: &mut AcpiRouting,
) -> Result<(), DriverError> {
    let (model, _) = InterruptModel::new(tables).map_err(acpi_error)?;
    if let InterruptModel::Apic(apic) = model {
        for io_apic in &apic.io_apics {
            routing.add_io_apic(AcpiIoApic {
                id: io_apic.id,
                address: io_apic.address,
                gsi_base: io_apic.global_system_interrupt_base,
                redirection_entries: 24,
            });
        }
        for irq_override in &apic.interrupt_source_overrides {
            routing.add_isa_irq_override(AcpiIsaIrqOverride {
                source: irq_override.isa_source,
                gsi: irq_override.global_system_interrupt,
                trigger: match irq_override.trigger_mode {
                    TriggerMode::Edge => AcpiIrqTrigger::Edge,
                    TriggerMode::Level => AcpiIrqTrigger::Level,
                    _ => AcpiIrqTrigger::Edge,
                },
                polarity: match irq_override.polarity {
                    Polarity::ActiveHigh => AcpiIrqPolarity::ActiveHigh,
                    Polarity::ActiveLow => AcpiIrqPolarity::ActiveLow,
                    _ => AcpiIrqPolarity::ActiveHigh,
                },
            });
        }
    }
    Ok(())
}

pub(super) fn has_ioapic_id(ids: &[AcpiId]) -> bool {
    ids.iter().any(|id| id.hid == "ACPIIOAP")
}

#[cfg(target_arch = "x86_64")]
pub(super) fn pci_legacy_read_u8(address: acpi::PciAddress, offset: u16) -> Option<u8> {
    let value = pci_legacy_read_aligned_u32(address, offset)?;
    let shift = u32::from(offset & 0b11) * 8;
    Some((value >> shift) as u8)
}

#[cfg(not(target_arch = "x86_64"))]
pub(super) fn pci_legacy_read_u8(_address: acpi::PciAddress, _offset: u16) -> Option<u8> {
    None
}

#[cfg(target_arch = "x86_64")]
pub(super) fn pci_legacy_write_u8(address: acpi::PciAddress, offset: u16, value: u8) {
    let Some(old) = pci_legacy_read_aligned_u32(address, offset) else {
        return;
    };
    let shift = u32::from(offset & 0b11) * 8;
    let mask = 0xff_u32 << shift;
    let new = (old & !mask) | (u32::from(value) << shift);
    pci_legacy_write_aligned_u32(address, offset, new);
}

#[cfg(not(target_arch = "x86_64"))]
pub(super) fn pci_legacy_write_u8(_address: acpi::PciAddress, _offset: u16, _value: u8) {}

#[cfg(target_arch = "x86_64")]
fn pci_legacy_config_address(address: acpi::PciAddress, offset: u16) -> Option<u32> {
    if address.segment() != 0 || offset >= 256 {
        return None;
    }

    Some(
        0x8000_0000
            | (u32::from(address.bus()) << 16)
            | (u32::from(address.device()) << 11)
            | (u32::from(address.function()) << 8)
            | u32::from(offset & !0b11),
    )
}

#[cfg(target_arch = "x86_64")]
fn pci_legacy_read_aligned_u32(address: acpi::PciAddress, offset: u16) -> Option<u32> {
    let config_address = pci_legacy_config_address(address, offset)?;
    unsafe {
        x86::io::outl(0xcf8, config_address);
        Some(x86::io::inl(0xcfc))
    }
}

#[cfg(target_arch = "x86_64")]
fn pci_legacy_write_aligned_u32(address: acpi::PciAddress, offset: u16, value: u32) {
    if let Some(config_address) = pci_legacy_config_address(address, offset) {
        unsafe {
            x86::io::outl(0xcf8, config_address);
            x86::io::outl(0xcfc, value);
        }
    }
}

#[cfg(target_arch = "x86_64")]
pub(super) fn read_io_u8(port: u16) -> u8 {
    unsafe { x86::io::inb(port) }
}

#[cfg(not(target_arch = "x86_64"))]
pub(super) fn read_io_u8(_port: u16) -> u8 {
    0
}

#[cfg(target_arch = "x86_64")]
pub(super) fn read_io_u16(port: u16) -> u16 {
    unsafe { x86::io::inw(port) }
}

#[cfg(not(target_arch = "x86_64"))]
pub(super) fn read_io_u16(_port: u16) -> u16 {
    0
}

#[cfg(target_arch = "x86_64")]
pub(super) fn read_io_u32(port: u16) -> u32 {
    unsafe { x86::io::inl(port) }
}

#[cfg(not(target_arch = "x86_64"))]
pub(super) fn read_io_u32(_port: u16) -> u32 {
    0
}

#[cfg(target_arch = "x86_64")]
pub(super) fn write_io_u8(port: u16, value: u8) {
    unsafe { x86::io::outb(port, value) }
}

#[cfg(not(target_arch = "x86_64"))]
pub(super) fn write_io_u8(_port: u16, _value: u8) {}

#[cfg(target_arch = "x86_64")]
pub(super) fn write_io_u16(port: u16, value: u16) {
    unsafe { x86::io::outw(port, value) }
}

#[cfg(not(target_arch = "x86_64"))]
pub(super) fn write_io_u16(_port: u16, _value: u16) {}

#[cfg(target_arch = "x86_64")]
pub(super) fn write_io_u32(port: u16, value: u32) {
    unsafe { x86::io::outl(port, value) }
}

#[cfg(not(target_arch = "x86_64"))]
pub(super) fn write_io_u32(_port: u16, _value: u32) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ioapic_routes_map_gsi_to_stable_vector() {
        let mut routing = AcpiRouting::new();
        routing.add_io_apic(AcpiIoApic {
            id: 0,
            address: 0xfec0_0000,
            gsi_base: 0,
            redirection_entries: 24,
        });

        let legacy_irq = routing
            .resolve_gsi(4)
            .expect("legacy ISA GSI 4 should be handled by the IOAPIC");
        assert_eq!(legacy_irq.vector, 0x34);
        assert_eq!(legacy_irq.controller_input, 4);
        assert_eq!(legacy_irq.trigger, AcpiIrqTrigger::Edge);
        assert_eq!(legacy_irq.polarity, AcpiIrqPolarity::ActiveHigh);

        let irq = routing
            .resolve_gsi(16)
            .expect("gsi 16 should be handled by the IOAPIC");
        assert_eq!(irq.gsi, 16);
        assert_eq!(irq.controller, AcpiGsiController::IoApic);
        assert_eq!(irq.controller_id, 0);
        assert_eq!(irq.controller_address, 0xfec0_0000);
        assert_eq!(irq.controller_input, 16);
        assert_eq!(irq.vector, 0x40);
        assert_eq!(irq.trigger, AcpiIrqTrigger::Level);
        assert_eq!(irq.polarity, AcpiIrqPolarity::ActiveLow);
        assert!(routing.resolve_gsi(24).is_none());
    }

    #[test]
    fn ioapic_routes_apply_isa_interrupt_source_overrides() {
        let mut routing = AcpiRouting::new();
        routing.add_io_apic(AcpiIoApic {
            id: 0,
            address: 0xfec0_0000,
            gsi_base: 0,
            redirection_entries: 24,
        });
        routing.add_isa_irq_override(AcpiIsaIrqOverride {
            source: 0,
            gsi: 2,
            trigger: AcpiIrqTrigger::Level,
            polarity: AcpiIrqPolarity::ActiveLow,
        });

        let route = routing
            .resolve_gsi(2)
            .expect("overridden ISA GSI should still route through the IOAPIC");
        assert_eq!(route.vector, 0x32);
        assert_eq!(route.controller_input, 2);
        assert_eq!(route.trigger, AcpiIrqTrigger::Level);
        assert_eq!(route.polarity, AcpiIrqPolarity::ActiveLow);
    }

    #[test]
    fn isa_irq_resolution_uses_legacy_gsi_without_an_override() {
        let mut routing = AcpiRouting::new();
        routing.add_io_apic(AcpiIoApic {
            id: 0,
            address: 0xfec0_0000,
            gsi_base: 0,
            redirection_entries: 24,
        });

        let route = routing.resolve_isa_irq(4).unwrap();

        assert_eq!(route.gsi, 4);
        assert_eq!(route.controller_input, 4);
        assert_eq!(route.trigger, AcpiIrqTrigger::Edge);
        assert_eq!(route.polarity, AcpiIrqPolarity::ActiveHigh);
    }

    #[test]
    fn isa_irq_resolution_applies_source_override_before_selecting_ioapic_input() {
        let mut routing = AcpiRouting::new();
        routing.add_io_apic(AcpiIoApic {
            id: 0,
            address: 0xfec0_0000,
            gsi_base: 0,
            redirection_entries: 24,
        });
        routing.add_isa_irq_override(AcpiIsaIrqOverride {
            source: 4,
            gsi: 18,
            trigger: AcpiIrqTrigger::Level,
            polarity: AcpiIrqPolarity::ActiveLow,
        });

        let route = routing.resolve_isa_irq(4).unwrap();

        assert_eq!(route.gsi, 18);
        assert_eq!(route.controller_input, 18);
        assert_eq!(route.trigger, AcpiIrqTrigger::Level);
        assert_eq!(route.polarity, AcpiIrqPolarity::ActiveLow);
    }
}
