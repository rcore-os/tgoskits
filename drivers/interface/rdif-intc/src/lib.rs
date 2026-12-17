#![no_std]

extern crate alloc;

use alloc::boxed::Box;
use core::ops::{Deref, DerefMut};

pub use irq_framework::{CpuId, HwIrq, IrqAffinity, IrqDomainId, IrqError, IrqId};
pub use rdif_base::{
    DriverGeneric, KError, io,
    irq::{AcpiGsiController, AcpiGsiRoute, AcpiIrqPolarity, AcpiIrqTrigger, IrqConfig, Trigger},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IrqTranslation {
    pub id: IrqId,
    pub trigger: Option<Trigger>,
}

impl IrqTranslation {
    pub const fn new(id: IrqId) -> Self {
        Self { id, trigger: None }
    }

    pub const fn with_trigger(id: IrqId, trigger: Trigger) -> Self {
        Self {
            id,
            trigger: Some(trigger),
        }
    }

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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ControllerIrqTranslation {
    pub hwirq: HwIrq,
    pub trigger: Option<Trigger>,
}

impl ControllerIrqTranslation {
    pub const fn new(hwirq: HwIrq) -> Self {
        Self {
            hwirq,
            trigger: None,
        }
    }

    pub const fn with_trigger(hwirq: HwIrq, trigger: Trigger) -> Self {
        Self {
            hwirq,
            trigger: Some(trigger),
        }
    }
}

pub trait Interface: DriverGeneric {
    /// Returns whether `hwirq` names a line this controller instance can act on.
    ///
    /// Implementations must validate against the controller's own register
    /// layout and must not access registers: the answer decides whether a
    /// control request may start at all.
    fn validate_irq(&self, hwirq: HwIrq) -> Result<(), IrqError>;

    fn translate_fdt(&self, _irq_prop: &[u32]) -> Result<ControllerIrqTranslation, IrqError> {
        Err(IrqError::Unsupported)
    }

    fn supports_acpi_gsi(&self, _route: &AcpiGsiRoute) -> bool {
        false
    }

    fn translate_acpi(&self, _route: &AcpiGsiRoute) -> Result<ControllerIrqTranslation, IrqError> {
        Err(IrqError::Unsupported)
    }

    fn configure(&mut self, _translation: &IrqTranslation) -> Result<(), IrqError> {
        Ok(())
    }

    fn configure_acpi(
        &mut self,
        translation: &IrqTranslation,
        _route: &AcpiGsiRoute,
    ) -> Result<(), IrqError> {
        self.configure(translation)
    }

    fn set_enabled(&mut self, _hwirq: HwIrq, _enabled: bool) -> Result<(), IrqError> {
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

pub struct Intc {
    domain: IrqDomainId,
    inner: Box<dyn Interface>,
}

impl Intc {
    pub fn new<T: Interface>(domain: IrqDomainId, driver: T) -> Self {
        Self {
            domain,
            inner: Box::new(driver),
        }
    }

    pub const fn domain(&self) -> IrqDomainId {
        self.domain
    }

    pub fn translate_fdt(&self, irq_prop: &[u32]) -> Result<IrqTranslation, IrqError> {
        self.inner
            .translate_fdt(irq_prop)
            .map(|translation| IrqTranslation::from_controller(self.domain, translation))
    }

    pub fn supports_acpi_gsi(&self, route: &AcpiGsiRoute) -> bool {
        self.inner.supports_acpi_gsi(route)
    }

    pub fn translate_acpi(&self, route: &AcpiGsiRoute) -> Result<IrqTranslation, IrqError> {
        self.inner
            .translate_acpi(route)
            .map(|translation| IrqTranslation::from_controller(self.domain, translation))
    }

    pub fn configure(&mut self, translation: &IrqTranslation) -> Result<(), IrqError> {
        if translation.id.domain != self.domain {
            return Err(IrqError::InvalidIrq);
        }
        self.inner.configure(translation)
    }

    pub fn configure_acpi(
        &mut self,
        translation: &IrqTranslation,
        route: &AcpiGsiRoute,
    ) -> Result<(), IrqError> {
        if translation.id.domain != self.domain {
            return Err(IrqError::InvalidIrq);
        }
        let expected = self.translate_acpi(route)?;
        if expected.id != translation.id {
            return Err(IrqError::InvalidIrq);
        }
        self.inner.configure_acpi(translation, route)
    }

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

    /// Routes `irq` through this controller using the requested affinity.
    pub fn set_affinity(&mut self, irq: IrqId, affinity: IrqAffinity) -> Result<(), IrqError> {
        self.validate_irq(irq)?;
        self.inner.set_affinity(irq.hwirq, affinity)
    }

    pub fn typed_ref<T: Interface>(&self) -> Option<&T> {
        self.raw_any()?.downcast_ref()
    }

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

        assert_eq!(
            intc.set_affinity(irq, IrqAffinity::Fixed(CpuId(0))),
            Err(IrqError::Unsupported)
        );
    }
}
