//! `rdif-intc` capability implementation for the x86 ACPI GSI domain.
//!
//! [`IoApicIntc`] aggregates every I/O APIC chip discovered in the MADT and
//! implements the [`rdif_intc::Interface`] contract, so the OS glue can
//! register it through `rdrive` exactly like `arm-gic-driver`:
//!
//! ```text
//! glue: probe MADT -> ioremap -> IoApicIntc::new(&infos)
//!     -> register_root -> dev.register(rdif_intc::Intc::new(domain, intc))
//! ```
//!
//! Firmware route resolution (ACPI GSI -> controller/input/trigger lookup)
//! and the vector-to-IRQ dispatch cache stay in the OS glue; this driver only
//! remembers the routes explicitly configured through it. [`IrqError::NotFound`]
//! from [`Interface::set_enabled`] therefore means "GSI not configured
//! through this controller yet" and is the glue's signal to fall back to
//! firmware-resolved routes.

use alloc::vec::Vec;

use rdif_intc::{
    AcpiGsiController, AcpiGsiRoute, AcpiIrqPolarity, AcpiIrqTrigger, ControllerIrqTranslation,
    DriverGeneric, HwIrq, Interface, IrqError, IrqTranslation,
};
use x2apic::ioapic::IrqFlags;

use crate::ioapic::{IoApicInfo, PinPolarity, TriggerMode, X86IoApic};

/// Multi-chip I/O APIC interrupt controller for one ACPI GSI domain.
pub struct IoApicIntc {
    ioapics: Vec<X86IoApic>,
    routes: Vec<AcpiGsiRoute>,
    destinations: Vec<(usize, u8)>,
    default_destination: u8,
}

impl IoApicIntc {
    /// Probes and masks every listed I/O APIC chip. New routes target the
    /// supplied physical APIC ID until a controller operation selects another.
    ///
    /// # Safety
    ///
    /// Every `info.mmio_base` must be the mapped register page of the chip it
    /// describes, and no other code may race the redirection tables during
    /// the probe.
    pub unsafe fn new(ioapics: &[IoApicInfo], default_destination: u8) -> Self {
        Self {
            ioapics: ioapics
                .iter()
                .copied()
                // SAFETY: the constructor requires the mapped chip pages to
                // be valid and exclusively controlled throughout discovery.
                .map(|info| unsafe { X86IoApic::new(info) })
                .collect(),
            routes: Vec::new(),
            destinations: Vec::new(),
            default_destination,
        }
    }

    /// Programs one firmware GSI route, masked (`enable == false`) or armed.
    ///
    /// Returns `false` when no chip in this controller owns the route or the
    /// route's vector cannot be programmed.
    pub fn set_route_enable(&mut self, route: &AcpiGsiRoute, enable: bool) -> bool {
        let Ok(vector) = u8::try_from(route.vector) else {
            return false;
        };
        let destination = self.destination_for_vector(route.vector);
        let Some(ioapic) = self.ioapic_for_route_mut(route) else {
            return false;
        };

        let programmed = ioapic.program_input_masked(
            route.controller_input,
            vector,
            trigger_mode(route.trigger),
            pin_polarity(route.polarity),
            destination,
        );
        match programmed {
            Ok(()) if enable => ioapic.unmask_input(route.controller_input).is_ok(),
            Ok(()) => true,
            Err(_) => false,
        }
    }

    /// Reads the physical APIC destination and enable bit for a GSI.
    /// Ambiguous routing cannot be rolled back with a single snapshot.
    pub fn gsi_state(&mut self, gsi: u32) -> Result<(u8, bool), IrqError> {
        let (chip, input) = self.gsi_input(gsi)?;
        chip.input_state(input).map_err(|_| IrqError::Controller)
    }

    /// Reads back the mask and the programmed vector before a receiver
    /// fence. A send still in progress could reach the LAPIC after its probe.
    pub fn masked_gsi_vector(&mut self, gsi: u32) -> Result<u8, IrqError> {
        let (chip, input) = self.gsi_input(gsi)?;
        let entry = chip.input_entry(input).map_err(|_| IrqError::Controller)?;
        let flags = entry.flags();
        if !flags.contains(IrqFlags::MASKED)
            || flags.intersects(IrqFlags::SEND_PENDING | IrqFlags::REMOTE_IRR)
        {
            return Err(IrqError::Busy);
        }
        Ok(entry.vector())
    }

    fn gsi_input(&mut self, gsi: u32) -> Result<(&mut X86IoApic, u8), IrqError> {
        let mut routes = self.routes.iter().filter(|route| route.gsi == gsi);
        let route = routes.next().copied();
        if routes.next().is_some() {
            return Err(IrqError::Unsupported);
        }
        if let Some(route) = route {
            let chip = self
                .ioapic_for_route_mut(&route)
                .ok_or(IrqError::InvalidIrq)?;
            Ok((chip, route.controller_input))
        } else {
            let chip = self
                .ioapics
                .iter_mut()
                .find(|chip| chip.contains_gsi(gsi))
                .ok_or(IrqError::InvalidIrq)?;
            let input =
                u8::try_from(gsi - chip.info().gsi_base).map_err(|_| IrqError::InvalidIrq)?;
            Ok((chip, input))
        }
    }

    /// Retargets every remembered route of `gsi` to `destination` (APIC id).
    ///
    /// Returns `false` when the GSI has no remembered routes or no owning
    /// chip accepted the change.
    pub fn set_gsi_destination(&mut self, gsi: u32, destination: u8) -> bool {
        let routes: Vec<_> = self
            .routes
            .iter()
            .copied()
            .filter(|r| r.gsi == gsi)
            .collect();
        let mut applied = false;
        for route in routes {
            applied |= self.set_route_destination(&route, destination);
        }
        applied
    }

    /// Retargets one firmware GSI route to `destination`, remembering it so
    /// later reprogramming keeps the target.
    pub fn set_route_destination(&mut self, route: &AcpiGsiRoute, destination: u8) -> bool {
        let Some(ioapic) = self.ioapic_for_route_mut(route) else {
            return false;
        };
        if ioapic
            .set_input_destination(route.controller_input, destination)
            .is_err()
        {
            return false;
        }
        self.remember_destination(route.vector, destination);
        true
    }

    fn ioapic_for_route_mut(&mut self, route: &AcpiGsiRoute) -> Option<&mut X86IoApic> {
        self.ioapics
            .iter_mut()
            .find(|ioapic| chip_owns_route(ioapic, route))
    }

    fn remember_destination(&mut self, vector: usize, destination: u8) {
        if let Some((_, existing)) = self
            .destinations
            .iter_mut()
            .find(|(known_vector, _)| *known_vector == vector)
        {
            *existing = destination;
        } else {
            self.destinations.push((vector, destination));
        }
    }

    fn destination_for_vector(&self, vector: usize) -> u8 {
        self.destinations
            .iter()
            .find_map(|(known_vector, dest)| (*known_vector == vector).then_some(*dest))
            .unwrap_or(self.default_destination)
    }
}

/// Returns whether `route` addresses this chip by ACPI controller identity
/// and GSI range.
fn chip_owns_route(ioapic: &X86IoApic, route: &AcpiGsiRoute) -> bool {
    let info = ioapic.info();
    u16::from(info.id) == route.controller_id
        && info.phys_address == route.controller_address
        && ioapic.contains_gsi(route.gsi)
}

fn trigger_mode(trigger: AcpiIrqTrigger) -> TriggerMode {
    match trigger {
        AcpiIrqTrigger::Edge => TriggerMode::Edge,
        AcpiIrqTrigger::Level => TriggerMode::Level,
    }
}

fn pin_polarity(polarity: AcpiIrqPolarity) -> PinPolarity {
    match polarity {
        AcpiIrqPolarity::ActiveHigh => PinPolarity::ActiveHigh,
        AcpiIrqPolarity::ActiveLow => PinPolarity::ActiveLow,
    }
}

impl DriverGeneric for IoApicIntc {
    fn name(&self) -> &str {
        "x86 ACPI IOAPIC"
    }
}

impl Interface for IoApicIntc {
    fn validate_irq(&self, hwirq: HwIrq) -> Result<(), IrqError> {
        if self
            .ioapics
            .iter()
            .any(|ioapic| ioapic.contains_gsi(hwirq.0))
        {
            Ok(())
        } else {
            Err(IrqError::InvalidIrq)
        }
    }

    fn supports_acpi_gsi(&self, route: &AcpiGsiRoute) -> bool {
        route.controller == AcpiGsiController::IoApic
            && self
                .ioapics
                .iter()
                .any(|ioapic| chip_owns_route(ioapic, route))
    }

    fn translate_acpi(&self, route: &AcpiGsiRoute) -> Result<ControllerIrqTranslation, IrqError> {
        if !self.supports_acpi_gsi(route) {
            return Err(IrqError::Unsupported);
        }
        Ok(ControllerIrqTranslation::new(HwIrq(route.gsi)))
    }

    fn configure_acpi(
        &mut self,
        translation: &IrqTranslation,
        route: &AcpiGsiRoute,
    ) -> Result<(), IrqError> {
        if translation.id.hwirq != HwIrq(route.gsi) {
            return Err(IrqError::InvalidIrq);
        }
        if let Some(known) = self.routes.iter().find(|known| {
            known.gsi == route.gsi
                || (known.controller_address == route.controller_address
                    && known.controller_input == route.controller_input)
        }) {
            // A shared requester can resolve firmware again while the first
            // action is live. Never mask or reconfigure that owner's input.
            return if known == route {
                Ok(())
            } else {
                Err(IrqError::Busy)
            };
        }
        if !self.set_route_enable(route, false) {
            return Err(IrqError::Unsupported);
        }
        self.routes.push(*route);
        Ok(())
    }

    fn set_enabled(&mut self, hwirq: HwIrq, enabled: bool) -> Result<(), IrqError> {
        let routes: Vec<_> = self
            .routes
            .iter()
            .copied()
            .filter(|r| r.gsi == hwirq.0)
            .collect();
        if routes.is_empty() {
            // The GSI was never configured through this controller; the glue
            // decides whether to fall back to firmware-resolved routes.
            return Err(IrqError::NotFound);
        }

        let mut applied = false;
        for route in routes {
            applied |= self.set_route_enable(&route, enabled);
        }
        if applied {
            Ok(())
        } else {
            Err(IrqError::InvalidIrq)
        }
    }
}

#[cfg(test)]
mod tests {
    use rdif_intc::{HwIrq, IrqDomainId, IrqId, IrqTranslation};

    use super::*;

    fn empty_intc() -> IoApicIntc {
        // An empty chip list performs no hardware access, so the aggregate's
        // bookkeeping can be verified on the host.
        unsafe { IoApicIntc::new(&[], 0) }
    }

    #[test]
    fn receiver_fence_requires_a_masked_idle_input_and_uses_its_vector() {
        // The selector is at 0, the data window at 0x10. Only the low
        // redirection word matters here. A zero version exposes one input.
        let registers = [const { core::cell::Cell::new(0u32) }; 5];
        let info = IoApicInfo {
            id: 0,
            phys_address: 0xfec0_0000,
            mmio_base: crate::VirtAddr::new(registers.as_ptr() as usize),
            gsi_base: 24,
        };
        // SAFETY: both aligned registers remain live for the controller's
        // lifetime. The fixture changes the window only between operations.
        let mut intc = unsafe { IoApicIntc::new(&[info], 0) };
        let window = &registers[4];
        let masked = IrqFlags::MASKED.bits() | 0x67;
        for word in [
            0x67,
            masked | IrqFlags::SEND_PENDING.bits(),
            masked | (IrqFlags::LEVEL_TRIGGERED | IrqFlags::REMOTE_IRR).bits(),
        ] {
            window.set(word);
            assert_eq!(intc.masked_gsi_vector(24), Err(IrqError::Busy));
        }
        window.set(masked);
        assert_eq!(intc.masked_gsi_vector(24), Ok(0x67));
    }

    fn sample_route(gsi: u32) -> AcpiGsiRoute {
        AcpiGsiRoute {
            gsi,
            vector: 0x3a,
            controller: AcpiGsiController::IoApic,
            controller_id: 0,
            controller_address: 0xfec0_0000,
            controller_input: gsi as u8,
            trigger: AcpiIrqTrigger::Level,
            polarity: AcpiIrqPolarity::ActiveLow,
        }
    }

    #[test]
    fn unknown_routes_are_unsupported_without_chips() {
        let intc = empty_intc();

        assert!(!intc.supports_acpi_gsi(&sample_route(4)));
        assert_eq!(
            intc.translate_acpi(&sample_route(4)),
            Err(IrqError::Unsupported)
        );
    }

    #[test]
    fn configure_acpi_rejects_translation_hwirq_mismatch() {
        let mut intc = empty_intc();
        let route = sample_route(9);
        let mismatched = IrqTranslation::new(IrqId::new(IrqDomainId(2), HwIrq(8)));

        assert_eq!(
            intc.configure_acpi(&mismatched, &route),
            Err(IrqError::InvalidIrq)
        );
    }

    #[test]
    fn configure_acpi_without_an_owning_chip_is_unsupported() {
        let mut intc = empty_intc();
        let route = sample_route(9);
        let translation = IrqTranslation::new(IrqId::new(IrqDomainId(2), HwIrq(9)));

        assert_eq!(
            intc.configure_acpi(&translation, &route),
            Err(IrqError::Unsupported)
        );
        assert_eq!(intc.set_enabled(HwIrq(9), true), Err(IrqError::NotFound));
    }

    #[test]
    fn set_enabled_reports_unconfigured_gsis_as_not_found() {
        let mut intc = empty_intc();

        assert_eq!(intc.set_enabled(HwIrq(11), true), Err(IrqError::NotFound));
    }

    #[test]
    fn set_gsi_destination_without_routes_changes_nothing() {
        let mut intc = empty_intc();

        assert!(!intc.set_gsi_destination(11, 3));
    }
}
