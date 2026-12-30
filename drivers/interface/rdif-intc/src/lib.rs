//! Interrupt controller driver interface for FDT and ACPI interrupt translation.

#![no_std]

extern crate alloc;

use alloc::boxed::Box;
use core::ops::{Deref, DerefMut};

pub use irq_framework::{
    CpuId, CpuMask, HwIrq, IrqAffinity, IrqDomainId, IrqError, IrqId, IrqLineState,
};
pub use rdif_base::{
    DriverGeneric, KError, io,
    irq::{AcpiGsiController, AcpiGsiRoute, AcpiIrqPolarity, AcpiIrqTrigger, IrqConfig, Trigger},
};

/// What the guest can access in addition to an interrupt input.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GuestIrqUse {
    /// The host owns the device throughout and can quiesce its interrupt.
    InterruptOnly,
    /// The guest can drive a physical device. Masking does not prove DMA
    /// has stopped, so an activated source must stay isolated until reset.
    AssignedDevice,
}

/// Resolved interrupt identifier and optional controller-specific trigger.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IrqTranslation {
    /// Global interrupt identifier in the controller's IRQ domain.
    pub id: IrqId,
    /// Trigger configuration resolved from firmware, if specified.
    pub trigger: Option<Trigger>,
}

impl IrqTranslation {
    /// Creates a translation without an explicit trigger.
    pub const fn new(id: IrqId) -> Self {
        Self { id, trigger: None }
    }

    /// Creates a translation with an explicit trigger configuration.
    pub const fn with_trigger(id: IrqId, trigger: Trigger) -> Self {
        Self {
            id,
            trigger: Some(trigger),
        }
    }

    /// Combines `domain` with a controller-local translation.
    pub const fn from_controller(
        domain: IrqDomainId,
        translation: ControllerIrqTranslation,
    ) -> Self {
        Self {
            id: IrqId::new(domain, translation.hwirq),
            trigger: translation.trigger,
        }
    }
}

/// Controller-local hardware interrupt and optional trigger.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ControllerIrqTranslation {
    /// Hardware interrupt number local to the controller.
    pub hwirq: HwIrq,
    /// Trigger configuration resolved from firmware, if specified.
    pub trigger: Option<Trigger>,
}

impl ControllerIrqTranslation {
    /// Creates a translation without an explicit trigger.
    pub const fn new(hwirq: HwIrq) -> Self {
        Self {
            hwirq,
            trigger: None,
        }
    }

    /// Creates a translation with an explicit trigger configuration.
    pub const fn with_trigger(hwirq: HwIrq, trigger: Trigger) -> Self {
        Self {
            hwirq,
            trigger: Some(trigger),
        }
    }
}

/// Interrupt controller operations for firmware translation and configuration.
pub trait Interface: DriverGeneric {
    /// Returns whether `hwirq` names a line this controller instance can act on.
    ///
    /// Implementations must validate against the controller's own register
    /// layout and must not access registers: the answer decides whether a
    /// control request may start at all.
    fn validate_irq(&self, hwirq: HwIrq) -> Result<(), IrqError>;

    /// Translates an FDT interrupt-specifier property into a controller-local
    /// hardware interrupt.
    ///
    /// The default implementation returns [`IrqError::Unsupported`].
    fn translate_fdt(&self, _irq_prop: &[u32]) -> Result<ControllerIrqTranslation, IrqError> {
        Err(IrqError::Unsupported)
    }

    /// Reports whether this controller can own the ACPI GSI described by `route`.
    fn supports_acpi_gsi(&self, _route: &AcpiGsiRoute) -> bool {
        false
    }

    /// Translates an ACPI GSI route into a controller-local hardware interrupt.
    ///
    /// The default implementation returns [`IrqError::Unsupported`].
    fn translate_acpi(&self, _route: &AcpiGsiRoute) -> Result<ControllerIrqTranslation, IrqError> {
        Err(IrqError::Unsupported)
    }

    /// Applies trigger and routing configuration for `translation`.
    fn configure(&mut self, _translation: &IrqTranslation) -> Result<(), IrqError> {
        Ok(())
    }

    /// Applies ACPI-specific configuration for `translation` and `route`.
    ///
    /// The default implementation delegates to [`Self::configure`].
    fn configure_acpi(
        &mut self,
        translation: &IrqTranslation,
        _route: &AcpiGsiRoute,
    ) -> Result<(), IrqError> {
        self.configure(translation)
    }

    /// Enables or disables delivery of hardware interrupt `hwirq`.
    ///
    /// The default implementation returns [`IrqError::Unsupported`].
    fn set_enabled(&mut self, _hwirq: HwIrq, _enabled: bool) -> Result<(), IrqError> {
        Err(IrqError::Unsupported)
    }

    /// Reports individually programmable logical targets without changing
    /// registers or cached configuration. Platform-owned encodings are
    /// resolved by the platform instead.
    fn reachable_cpus(&self, _hwirq: HwIrq) -> Result<CpuMask, IrqError> {
        Err(IrqError::Unsupported)
    }

    /// Snapshots the committed hardware route and enable state. A device
    /// whose fixed wiring has no programmable selector reports the platform
    /// default, which its adapter translates into the logical destination.
    fn global_state(&self, _hwirq: HwIrq) -> Result<IrqLineState, IrqError> {
        Err(IrqError::Unsupported)
    }

    /// Applies a routing preference this controller can encode by itself.
    ///
    /// Controllers whose target encoding depends on platform-owned CPU
    /// identity tables keep the default `Unsupported` answer; the platform
    /// adapter then performs the routing through its architecture capability.
    fn set_affinity(&mut self, _hwirq: HwIrq, _affinity: IrqAffinity) -> Result<(), IrqError> {
        Err(IrqError::Unsupported)
    }
}

/// Type-erased interrupt controller bound to one IRQ domain.
pub struct Intc {
    domain: IrqDomainId,
    inner: Box<dyn Interface>,
}

impl Intc {
    /// Creates a controller wrapper in `domain` around `driver`.
    pub fn new<T: Interface>(domain: IrqDomainId, driver: T) -> Self {
        Self {
            domain,
            inner: Box::new(driver),
        }
    }

    /// Returns the IRQ domain owned by this controller.
    pub const fn domain(&self) -> IrqDomainId {
        self.domain
    }

    /// Translates an FDT interrupt property and attaches this controller's IRQ
    /// domain.
    pub fn translate_fdt(&self, irq_prop: &[u32]) -> Result<IrqTranslation, IrqError> {
        self.inner
            .translate_fdt(irq_prop)
            .map(|translation| IrqTranslation::from_controller(self.domain, translation))
    }

    /// Reports whether the wrapped controller supports the ACPI GSI route.
    pub fn supports_acpi_gsi(&self, route: &AcpiGsiRoute) -> bool {
        self.inner.supports_acpi_gsi(route)
    }

    /// Translates an ACPI GSI route and attaches this controller's IRQ domain.
    pub fn translate_acpi(&self, route: &AcpiGsiRoute) -> Result<IrqTranslation, IrqError> {
        self.inner
            .translate_acpi(route)
            .map(|translation| IrqTranslation::from_controller(self.domain, translation))
    }

    /// Applies configuration after verifying that `translation` belongs to this
    /// controller's IRQ domain.
    ///
    /// Returns [`IrqError::InvalidIrq`] when the domain does not match.
    pub fn configure(&mut self, translation: &IrqTranslation) -> Result<(), IrqError> {
        self.validate_irq(translation.id)?;
        self.inner.configure(translation)
    }

    /// Applies ACPI configuration after verifying that `translation` belongs to
    /// this domain and matches the translation of `route`.
    ///
    /// Returns [`IrqError::InvalidIrq`] when either check fails.
    pub fn configure_acpi(
        &mut self,
        translation: &IrqTranslation,
        route: &AcpiGsiRoute,
    ) -> Result<(), IrqError> {
        self.validate_irq(translation.id)?;
        let expected = self.translate_acpi(route)?;
        if expected.id != translation.id {
            return Err(IrqError::InvalidIrq);
        }
        self.inner.configure_acpi(translation, route)
    }

    /// Enables or disables delivery of hardware interrupt `hwirq`.
    pub fn set_enabled(&mut self, irq: IrqId, enabled: bool) -> Result<(), IrqError> {
        self.validate_irq(irq)?;
        self.inner.set_enabled(irq.hwirq, enabled)
    }

    /// Validates the complete identity of one control request.
    ///
    /// The domain check runs before the controller sees the line, so a stale
    /// owner mapping cannot operate another instance of the same driver.
    pub fn validate_irq(&self, irq: IrqId) -> Result<(), IrqError> {
        if irq.domain != self.domain {
            return Err(IrqError::InvalidIrq);
        }
        self.inner.validate_irq(irq.hwirq)
    }

    /// Reads target capabilities only for a validated line of this instance.
    pub fn reachable_cpus(&self, irq: IrqId) -> Result<CpuMask, IrqError> {
        self.validate_irq(irq)?;
        self.inner.reachable_cpus(irq.hwirq)
    }

    /// Returns the validated source configuration without programming it.
    pub fn global_state(&self, irq: IrqId) -> Result<IrqLineState, IrqError> {
        self.validate_irq(irq)?;
        self.inner.global_state(irq.hwirq)
    }

    /// Routes `irq` through this controller using the requested affinity.
    pub fn set_affinity(&mut self, irq: IrqId, affinity: IrqAffinity) -> Result<(), IrqError> {
        self.validate_irq(irq)?;
        self.inner.set_affinity(irq.hwirq, affinity)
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
}

impl DriverGeneric for Intc {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn raw_any(&self) -> Option<&dyn core::any::Any> {
        Some(self.inner.as_ref() as &dyn core::any::Any)
    }

    fn raw_any_mut(&mut self) -> Option<&mut dyn core::any::Any> {
        Some(self.inner.as_mut() as &mut dyn core::any::Any)
    }
}

impl Deref for Intc {
    type Target = dyn Interface;

    fn deref(&self) -> &Self::Target {
        self.inner.as_ref()
    }
}

impl DerefMut for Intc {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.inner.as_mut()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockIntc {
        hwirq: HwIrq,
    }

    impl DriverGeneric for MockIntc {
        fn name(&self) -> &str {
            "mock-intc"
        }
    }

    impl Interface for MockIntc {
        fn validate_irq(&self, hwirq: HwIrq) -> Result<(), IrqError> {
            if hwirq == self.hwirq {
                Ok(())
            } else {
                Err(IrqError::InvalidIrq)
            }
        }

        fn translate_fdt(&self, _irq_prop: &[u32]) -> Result<ControllerIrqTranslation, IrqError> {
            Ok(ControllerIrqTranslation::new(self.hwirq))
        }

        fn translate_acpi(
            &self,
            _route: &AcpiGsiRoute,
        ) -> Result<ControllerIrqTranslation, IrqError> {
            Ok(ControllerIrqTranslation::new(self.hwirq))
        }
    }

    #[test]
    fn intc_translation_uses_its_own_domain() {
        let intc_a = Intc::new(IrqDomainId(11), MockIntc { hwirq: HwIrq(5) });
        let intc_b = Intc::new(IrqDomainId(12), MockIntc { hwirq: HwIrq(5) });

        assert_eq!(
            intc_a.translate_fdt(&[5]).unwrap().id,
            IrqId::new(IrqDomainId(11), HwIrq(5))
        );
        assert_eq!(
            intc_b.translate_fdt(&[5]).unwrap().id,
            IrqId::new(IrqDomainId(12), HwIrq(5))
        );
    }

    #[test]
    fn configure_acpi_rejects_route_translation_mismatch() {
        let mut intc = Intc::new(IrqDomainId(11), MockIntc { hwirq: HwIrq(5) });
        let route = AcpiGsiRoute {
            gsi: 5,
            vector: 37,
            controller: AcpiGsiController::IoApic,
            controller_id: 0,
            controller_address: 0xfec0_0000,
            controller_input: 5,
            trigger: AcpiIrqTrigger::Level,
            polarity: AcpiIrqPolarity::ActiveLow,
        };
        let mismatched = IrqTranslation::new(IrqId::new(IrqDomainId(11), HwIrq(6)));

        assert_eq!(
            intc.configure_acpi(&mismatched, &route),
            Err(IrqError::InvalidIrq)
        );
    }

    struct RecordingIntc {
        hwirq: HwIrq,
        enable_calls: usize,
        affinity_calls: usize,
        last_affinity: Option<IrqAffinity>,
    }

    impl RecordingIntc {
        fn new(hwirq: HwIrq) -> Self {
            Self {
                hwirq,
                enable_calls: 0,
                affinity_calls: 0,
                last_affinity: None,
            }
        }
    }

    impl DriverGeneric for RecordingIntc {
        fn name(&self) -> &str {
            "recording-intc"
        }
    }

    impl Interface for RecordingIntc {
        fn validate_irq(&self, hwirq: HwIrq) -> Result<(), IrqError> {
            if hwirq == self.hwirq {
                Ok(())
            } else {
                Err(IrqError::InvalidIrq)
            }
        }

        fn reachable_cpus(&self, _hwirq: HwIrq) -> Result<CpuMask, IrqError> {
            Ok(CpuMask::from_cpu(CpuId(3)))
        }

        fn set_enabled(&mut self, _hwirq: HwIrq, _enabled: bool) -> Result<(), IrqError> {
            self.enable_calls += 1;
            Ok(())
        }

        fn set_affinity(&mut self, _hwirq: HwIrq, affinity: IrqAffinity) -> Result<(), IrqError> {
            self.affinity_calls += 1;
            self.last_affinity = Some(affinity);
            Ok(())
        }
    }

    #[test]
    fn control_entries_reject_foreign_domains_without_reaching_the_driver() {
        let mut intc = Intc::new(IrqDomainId(11), RecordingIntc::new(HwIrq(5)));
        let foreign = IrqId::new(IrqDomainId(12), HwIrq(5));

        assert_eq!(intc.reachable_cpus(foreign), Err(IrqError::InvalidIrq));
        assert_eq!(intc.global_state(foreign), Err(IrqError::InvalidIrq));
        assert_eq!(intc.validate_irq(foreign), Err(IrqError::InvalidIrq));
        assert_eq!(intc.set_enabled(foreign, true), Err(IrqError::InvalidIrq));
        assert_eq!(
            intc.set_affinity(foreign, IrqAffinity::Fixed(CpuId(1))),
            Err(IrqError::InvalidIrq)
        );
        assert_eq!(intc.typed_ref::<RecordingIntc>().unwrap().enable_calls, 0);
        assert_eq!(intc.typed_ref::<RecordingIntc>().unwrap().affinity_calls, 0);
    }

    #[test]
    fn control_entries_reject_local_lines_the_driver_cannot_address() {
        let mut intc = Intc::new(IrqDomainId(11), RecordingIntc::new(HwIrq(5)));
        let unsupported_line = IrqId::new(IrqDomainId(11), HwIrq(6));

        assert_eq!(
            intc.reachable_cpus(unsupported_line),
            Err(IrqError::InvalidIrq)
        );
        assert_eq!(
            intc.set_enabled(unsupported_line, true),
            Err(IrqError::InvalidIrq)
        );
        assert_eq!(
            intc.set_affinity(unsupported_line, IrqAffinity::Any),
            Err(IrqError::InvalidIrq)
        );
        assert_eq!(intc.typed_ref::<RecordingIntc>().unwrap().enable_calls, 0);
        assert_eq!(intc.typed_ref::<RecordingIntc>().unwrap().affinity_calls, 0);
    }

    #[test]
    fn control_entries_deliver_the_local_line_to_the_driver() {
        let mut intc = Intc::new(IrqDomainId(11), RecordingIntc::new(HwIrq(5)));
        let irq = IrqId::new(IrqDomainId(11), HwIrq(5));

        assert_eq!(intc.reachable_cpus(irq), Ok(CpuMask::from_cpu(CpuId(3))));
        intc.set_enabled(irq, true).unwrap();
        intc.set_affinity(irq, IrqAffinity::Fixed(CpuId(3)))
            .unwrap();

        let driver = intc.typed_ref::<RecordingIntc>().unwrap();
        assert_eq!(driver.enable_calls, 1);
        assert_eq!(driver.affinity_calls, 1);
        assert_eq!(driver.last_affinity, Some(IrqAffinity::Fixed(CpuId(3))));
    }

    #[test]
    fn drivers_without_local_routing_report_unsupported_affinity() {
        let mut intc = Intc::new(IrqDomainId(11), MockIntc { hwirq: HwIrq(5) });
        let irq = IrqId::new(IrqDomainId(11), HwIrq(5));

        assert_eq!(intc.reachable_cpus(irq), Err(IrqError::Unsupported));
        assert_eq!(
            intc.set_affinity(irq, IrqAffinity::Fixed(CpuId(0))),
            Err(IrqError::Unsupported)
        );
    }
}
