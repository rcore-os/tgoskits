//! x86_64 platform integration for IOAPIC, LAPIC, MSI, and timer interrupts.

use alloc::vec::Vec;

use ax_lazyinit::OnceLock;
use rdif_intc::{AcpiGsiRoute, AcpiIrqPolarity, AcpiIrqTrigger};
use rdrive::{
    module_driver,
    probe::{
        OnProbeError,
        acpi::{AcpiId, ProbeAcpi},
    },
};
use x86_apic_driver::{IoApicIntc, VirtAddr, ioapic::IoApicInfo};

use crate::{
    common::PlatOp,
    irq::{CPU_LOCAL_IRQ_DOMAIN, HwIrq, IrqDomainId, IrqError, IrqId, IrqSource, X86_LAPIC_DOMAIN},
};

mod lapic;
mod msi;
/// Local-APIC-backed system timer integration for x86_64.
pub mod timer;
mod vector;

#[cfg(test)]
use vector::{APIC_ERROR_VECTOR, APIC_IPI_VECTOR, APIC_TIMER_VECTOR, ioapic_gsi_irq_id};
use vector::{
    SPURIOUS_VECTOR, VectorClaim, X86IoApicCpuInterface, lapic_ipi_irq_id, lapic_timer_irq_id,
    local_vector_irq_id,
};

static IOAPIC_CPU_IF: X86IoApicCpuInterface = X86IoApicCpuInterface::new();
// Publish during probe: hard-IRQ masking must not look up either registry.
// The controller handle carries its own domain identity so control paths can
// validate an IRQ without querying the domain registry.
static IOAPIC_INTC: OnceLock<(IrqDomainId, rdrive::Device<rdif_intc::Intc>)> = OnceLock::new();

/// x86_64 platform operations used by the generic IRQ framework.
pub struct Plat;

module_driver!(
    name: "ACPI IOAPIC",
    level: ProbeLevel::PreKernel,
    priority: ProbePriority::INTC,
    probe_kinds: &[ProbeKind::Acpi {
        ids: &[AcpiId {
            hid: "ACPIIOAP",
            cids: &[],
        }],
        on_probe: probe_ioapic
    }],
);

fn probe_ioapic(probe: ProbeAcpi<'_>) -> Result<(), OnProbeError> {
    let (info, dev) = probe.into_parts();
    let ioapics = info.root.routing().io_apics();
    if ioapics.is_empty() {
        return Err(OnProbeError::NotMatch);
    }

    let owner = dev.descriptor.device_id();
    let domain = crate::irq::register_root(owner, crate::irq::IrqDomainKind::X86IoApic, None)
        .map_err(|err| OnProbeError::other(format!("failed to register IOAPIC domain: {err:?}")))?;
    let infos: Vec<IoApicInfo> = ioapics
        .iter()
        .copied()
        .map(|ioapic| IoApicInfo {
            id: ioapic.id,
            phys_address: u64::from(ioapic.address),
            // SAFETY: the boot mapping of the ACPI-reported chip address is
            // valid for the whole kernel lifetime and the redirection tables
            // are untouched until this probe masks them.
            mmio_base: VirtAddr::new(someboot::mem::phys_to_virt(ioapic.address as usize) as usize),
            gsi_base: ioapic.gsi_base,
        })
        .collect();
    let destination = physical_destination(crate::irq::CpuId(0))
        .map_err(|_| OnProbeError::other("primary APIC ID cannot receive IOAPIC interrupts"))?;
    // SAFETY: the firmware-selected IOAPIC pages are mapped for the kernel
    // lifetime and this probe has sole access until device publication.
    let intc = unsafe { IoApicIntc::new(&infos, destination) };
    dev.register(rdif_intc::Intc::new(domain, intc));
    IOAPIC_INTC
        .get_or_try_init(|| rdrive::get::<rdif_intc::Intc>(owner).map(|device| (domain, device)))
        .map_err(|err| {
            OnProbeError::other(format!("failed to publish IOAPIC controller: {err:?}"))
        })?;
    let msi = msi::X86MsiProvider::new(owner).map_err(|err| {
        OnProbeError::other(format!("failed to register x86 MSI domain: {err:?}"))
    })?;
    dev.register(rdif_msi::Msi::new(msi.provider_id(), msi));
    Ok(())
}

// Both the IOAPIC redirection entry and the physical MSI address encode
// an eight-bit destination, even when the local APIC uses x2APIC IDs.
fn physical_destination(cpu: crate::irq::CpuId) -> Result<u8, IrqError> {
    let id = someboot::smp::cpu_idx_to_id(cpu.0).ok_or(IrqError::InvalidCpu)?;
    // 0xff is the broadcast destination in an eight-bit physical address.
    u8::try_from(id)
        .ok()
        .filter(|&dest| dest != u8::MAX)
        .ok_or(IrqError::InvalidCpu)
}

fn physical_state(destination: u8, enabled: bool) -> Result<crate::irq::IrqLineState, IrqError> {
    let cpu =
        someboot::smp::cpu_id_to_idx(usize::from(destination)).ok_or(IrqError::Unsupported)?;
    if destination == u8::MAX {
        return Err(IrqError::Unsupported);
    }
    Ok(crate::irq::IrqLineState {
        affinity: crate::irq::IrqAffinity::Fixed(crate::irq::CpuId(cpu)),
        enabled,
    })
}

/// Synchronizes a masked global interrupt before changing its owner or route.
pub fn synchronize_irq_entry(irq: IrqId, cpu: crate::irq::CpuId) -> Result<(), IrqError> {
    let Some((_, intc)) = IOAPIC_INTC
        .get()
        .filter(|(domain, _)| *domain == irq.domain)
    else {
        // MSI-X has a separate receiver fence owned by the PCI lease.
        // SAFETY: this barrier neither borrows nor dereferences any data.
        return unsafe { ax_irq::run_on_cpu_sync(cpu, |_| {}, core::ptr::null_mut()) };
    };
    let vector = {
        let mut intc = intc.try_lock().map_err(|_| IrqError::Busy)?;
        intc.typed_mut::<IoApicIntc>()
            .ok_or(IrqError::Controller)?
            .masked_gsi_vector(irq.hwirq.0)?
    };
    // The registry still admits the old owner. Drop the IOAPIC lock before
    // calling the receiver, which may need to finish that owner's handler.
    if lapic::vector_busy(cpu, vector)? {
        return Err(IrqError::Busy);
    }
    Ok(())
}

impl PlatOp for Plat {
    type ActiveIrq = ActiveIrq;

    fn irq_set_enable(irq: IrqId, enable: bool) -> Result<(), IrqError> {
        if irq.domain == CPU_LOCAL_IRQ_DOMAIN {
            return (irq == Self::ipi_irq())
                .then_some(())
                .ok_or(IrqError::InvalidIrq);
        }

        if irq.domain == X86_LAPIC_DOMAIN {
            if irq.hwirq.0 == 0 {
                if enable {
                    timer::irq_enable();
                } else {
                    timer::irq_disable();
                }
                return Ok(());
            }
            return Err(IrqError::InvalidIrq);
        }

        if let Some((ioapic_domain, intc)) = IOAPIC_INTC.get()
            && *ioapic_domain == irq.domain
        {
            let mut intc = intc.try_lock().map_err(|_| IrqError::Busy)?;
            return match intc.set_enabled(irq, enable) {
                // The GSI was never routed through configure_acpi; resolve
                // its firmware routes on demand.
                Err(IrqError::NotFound) => enable_unconfigured_gsi(&mut intc, irq.hwirq.0, enable),
                other => other,
            };
        }

        // PCI owns MSI-X masking. Verify the complete vector identity.
        crate::irq::route::with_control_target(irq, |parent| {
            IOAPIC_CPU_IF
                .irq_for_vector(parent.hwirq.0 as usize)
                .filter(|registered| *registered == parent)
                .map(|_| ())
                .ok_or(IrqError::InvalidIrq)
        })
    }

    fn reachable_cpus(irq: IrqId) -> Result<crate::irq::CpuMask, IrqError> {
        if irq.domain == X86_LAPIC_DOMAIN || irq.domain == CPU_LOCAL_IRQ_DOMAIN {
            return Err(IrqError::Unsupported);
        }
        if IOAPIC_INTC
            .get()
            .is_some_and(|(domain, _)| *domain == irq.domain)
        {
            crate::irq::with_intc_by_domain(irq.domain, |intc| intc.validate_irq(irq))?;
        } else {
            crate::irq::route::with_control_target(irq, msi::validate_irq)?;
        }
        crate::irq::CpuMask::try_from_cpus(
            (0..someboot::smp::cpu_count())
                .map(crate::irq::CpuId)
                .filter(|&cpu| physical_destination(cpu).is_ok()),
        )
    }

    fn global_state(irq: IrqId) -> Result<crate::irq::IrqLineState, IrqError> {
        if irq.domain == X86_LAPIC_DOMAIN || irq.domain == CPU_LOCAL_IRQ_DOMAIN {
            return Err(IrqError::Unsupported);
        }
        if IOAPIC_INTC
            .get()
            .is_some_and(|(domain, _)| *domain == irq.domain)
        {
            return crate::irq::with_intc_by_domain(irq.domain, |intc| {
                intc.validate_irq(irq)?;
                let controller = intc
                    .typed_mut::<IoApicIntc>()
                    .ok_or(IrqError::Unsupported)?;
                let (destination, enabled) = controller.gsi_state(irq.hwirq.0)?;
                physical_state(destination, enabled)
            });
        }
        crate::irq::route::with_control_target(irq, msi::global_state)
    }

    fn irq_set_affinity(irq: IrqId, affinity: crate::irq::IrqAffinity) -> Result<(), IrqError> {
        if irq.domain == X86_LAPIC_DOMAIN || irq.domain == CPU_LOCAL_IRQ_DOMAIN {
            return Err(IrqError::Unsupported);
        }
        if IOAPIC_INTC
            .get()
            .is_none_or(|(domain, _)| *domain != irq.domain)
        {
            // The MSI provider owns affinity for vectors below the IOAPIC
            // domain and rejects unrelated domains itself.
            return crate::irq::route::with_control_target(irq, |parent| {
                msi::set_irq_affinity(parent, affinity)
            });
        }

        let dest = match affinity {
            crate::irq::IrqAffinity::Any => physical_destination(crate::irq::CpuId(0))?,
            crate::irq::IrqAffinity::Fixed(cpu) => physical_destination(cpu)?,
        };
        if set_ioapic_gsi_destination(irq.domain, irq.hwirq.0, dest)? {
            Ok(())
        } else {
            Err(IrqError::NotFound)
        }
    }

    fn send_ipi(irq: IrqId, target: crate::irq::IpiTarget) -> Result<(), IrqError> {
        let vector = lapic::ipi_vector(irq)?;

        match target {
            crate::irq::IpiTarget::Current => lapic::send_ipi(vector),
            crate::irq::IpiTarget::Cpu(cpu) => {
                let apic_id = someboot::smp::cpu_idx_to_id(cpu.0).ok_or(IrqError::InvalidCpu)?;
                lapic::send_ipi_to_apic_id(
                    u32::try_from(apic_id).map_err(|_| IrqError::InvalidCpu)?,
                    vector,
                )
            }
        }
    }

    fn ipi_irq() -> IrqId {
        lapic_ipi_irq_id()
    }

    fn begin_irq(raw: usize) -> Option<Self::ActiveIrq> {
        if raw == SPURIOUS_VECTOR {
            return None;
        }

        if let Some(irq) = local_vector_irq_id(raw) {
            return Some(ActiveIrq::new(ActiveLine::Local(irq)));
        }

        match IOAPIC_CPU_IF.claim_vector(raw) {
            Some(claim) => Some(ActiveIrq::new(ActiveLine::External(claim))),
            None => {
                warn!("unrouted x86 interrupt vector {raw:#x}");
                lapic::eoi();
                None
            }
        }
    }

    fn resolve_active_irq(physical: IrqId) -> Option<crate::irq::route::ResolvedIrq> {
        match msi::MSI_ROUTES.get() {
            Some(routes) => routes.resolve(physical),
            None => Some(crate::irq::route::ResolvedIrq::direct(physical)),
        }
    }

    fn active_irq_id(active: &Self::ActiveIrq) -> IrqId {
        active.id()
    }

    fn acknowledge_ipi(active: &mut Self::ActiveIrq) {
        active.complete();
    }

    fn systick_irq() -> IrqId {
        lapic_timer_irq_id()
    }

    fn resolve_irq_source(source: IrqSource) -> Result<IrqId, IrqError> {
        match source {
            IrqSource::AcpiGsi(gsi) => resolve_acpi_gsi(gsi),
            IrqSource::AcpiGsiRoute(route) => resolve_acpi_route(route),
            IrqSource::ControllerLine { domain, hwirq }
                if IOAPIC_INTC
                    .get()
                    .is_some_and(|(ioapic_domain, _)| *ioapic_domain == domain) =>
            {
                let irq = IrqId::new(domain, hwirq);
                crate::irq::validate_controller_irq(irq)?;
                Ok(irq)
            }
            IrqSource::ControllerLine {
                domain: X86_LAPIC_DOMAIN,
                hwirq: HwIrq(0),
            } => Ok(lapic_timer_irq_id()),
            IrqSource::ControllerLine { .. } => Err(IrqError::InvalidIrq),
        }
    }

    fn secondary_init() {}

    fn init_boot_irq_cpu(_cpu_idx: usize, _role: crate::irq::CpuBootRole) -> Result<(), IrqError> {
        Ok(())
    }

    fn send_ipi_to_cpu(cpu_id: usize) -> Result<(), IrqError> {
        Self::send_ipi(
            lapic_ipi_irq_id(),
            crate::irq::IpiTarget::Cpu(crate::irq::CpuId(cpu_id)),
        )
    }
}

/// An acknowledged LAPIC interrupt whose EOI is deferred until completion.
pub struct ActiveIrq {
    line: ActiveLine,
    completion_pending: bool,
}

enum ActiveLine {
    Local(IrqId),
    External(VectorClaim<'static>),
}

impl ActiveIrq {
    const fn new(line: ActiveLine) -> Self {
        Self {
            line,
            completion_pending: true,
        }
    }

    /// Returns the framework IRQ identifier of this active interrupt.
    pub fn id(&self) -> IrqId {
        match &self.line {
            ActiveLine::Local(irq) => *irq,
            ActiveLine::External(claim) => claim.irq,
        }
    }

    fn complete(&mut self) {
        if self.completion_pending {
            lapic::eoi();
            self.completion_pending = false;
        }
    }
}

impl Drop for ActiveIrq {
    fn drop(&mut self) {
        self.complete();
    }
}

fn resolve_acpi_gsi(gsi: u32) -> Result<IrqId, IrqError> {
    let route = firmware_gsi_routes(gsi)
        .into_iter()
        .next()
        .ok_or(IrqError::InvalidIrq)?;

    resolve_acpi_route(route_to_irq_framework(route))
}

fn resolve_acpi_route(route: irq_framework::AcpiGsiRoute) -> Result<IrqId, IrqError> {
    let route = route_to_rdif(route);
    let (domain, intc) = IOAPIC_INTC.get().ok_or(IrqError::Unsupported)?;
    let mut intc = intc.try_lock().map_err(|_| IrqError::Busy)?;
    if intc.domain() != *domain {
        return Err(IrqError::Controller);
    }

    if !intc.supports_acpi_gsi(&route) {
        return Err(IrqError::Unsupported);
    }

    let translation = intc.translate_acpi(&route)?;
    // Pin the vector route in the dispatch cache before programming hardware
    // so a conflicting route cannot claim an entry the cache already owns.
    let inserted = IOAPIC_CPU_IF.remember_vector_route(route.vector, translation.id)?;
    match intc.configure_acpi(&translation, &route) {
        Ok(()) => Ok(translation.id),
        Err(err) => {
            if inserted {
                IOAPIC_CPU_IF.forget_vector_route(route.vector, translation.id)?;
            }
            Err(err)
        }
    }
}

/// Applies an enable/disable to a GSI that was never routed through
/// `configure_acpi`, resolving its firmware routes on demand.
fn enable_unconfigured_gsi(
    intc: &mut rdif_intc::Intc,
    gsi: u32,
    enable: bool,
) -> Result<(), IrqError> {
    let routes = firmware_gsi_routes(gsi);
    if routes.is_empty() {
        return Err(IrqError::InvalidIrq);
    }

    let ioapic = intc
        .typed_mut::<IoApicIntc>()
        .ok_or(IrqError::Unsupported)?;
    let mut applied = false;
    for route in &routes {
        applied |= ioapic.set_route_enable(route, enable);
    }
    if applied {
        Ok(())
    } else {
        Err(IrqError::InvalidIrq)
    }
}

fn firmware_gsi_routes(gsi: u32) -> Vec<AcpiGsiRoute> {
    rdrive::probe::acpi::with_acpi(|system| system.routing().resolve_gsi(gsi))
        .flatten()
        .into_iter()
        .collect()
}

fn route_to_irq_framework(route: AcpiGsiRoute) -> irq_framework::AcpiGsiRoute {
    irq_framework::AcpiGsiRoute {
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
            AcpiIrqTrigger::Edge => irq_framework::AcpiIrqTrigger::Edge,
            AcpiIrqTrigger::Level => irq_framework::AcpiIrqTrigger::Level,
        },
        polarity: match route.polarity {
            AcpiIrqPolarity::ActiveHigh => irq_framework::AcpiIrqPolarity::ActiveHigh,
            AcpiIrqPolarity::ActiveLow => irq_framework::AcpiIrqPolarity::ActiveLow,
        },
    }
}

fn route_to_rdif(route: irq_framework::AcpiGsiRoute) -> AcpiGsiRoute {
    AcpiGsiRoute {
        gsi: route.gsi,
        vector: route.vector,
        controller: match route.controller {
            irq_framework::AcpiGsiController::IoApic => rdif_intc::AcpiGsiController::IoApic,
            irq_framework::AcpiGsiController::PchPic => rdif_intc::AcpiGsiController::PchPic,
            irq_framework::AcpiGsiController::LioPic => rdif_intc::AcpiGsiController::LioPic,
        },
        controller_id: route.controller_id,
        controller_address: route.controller_address,
        controller_input: route.controller_input,
        trigger: match route.trigger {
            irq_framework::AcpiIrqTrigger::Edge => AcpiIrqTrigger::Edge,
            irq_framework::AcpiIrqTrigger::Level => AcpiIrqTrigger::Level,
        },
        polarity: match route.polarity {
            irq_framework::AcpiIrqPolarity::ActiveHigh => AcpiIrqPolarity::ActiveHigh,
            irq_framework::AcpiIrqPolarity::ActiveLow => AcpiIrqPolarity::ActiveLow,
        },
    }
}

fn set_ioapic_gsi_destination(
    domain: crate::irq::IrqDomainId,
    gsi: u32,
    dest: u8,
) -> Result<bool, IrqError> {
    let (ioapic_domain, intc) = IOAPIC_INTC.get().ok_or(IrqError::Unsupported)?;
    if *ioapic_domain != domain {
        return Err(IrqError::InvalidIrq);
    }
    let mut intc = intc.try_lock().map_err(|_| IrqError::Busy)?;
    intc.validate_irq(IrqId::new(domain, HwIrq(gsi)))?;
    let ioapic = intc
        .typed_mut::<IoApicIntc>()
        .ok_or(IrqError::Unsupported)?;
    if ioapic.set_gsi_destination(gsi, dest) {
        return Ok(true);
    }
    // GSIs never routed through configure_acpi fall back to firmware routes.
    let routes = firmware_gsi_routes(gsi);
    let mut applied = false;
    for route in &routes {
        applied |= ioapic.set_route_destination(route, dest);
    }
    Ok(applied)
}

#[cfg(all(test, any(unix, windows)))]
mod tests {
    use super::*;

    #[test]
    fn lapic_timer_and_ioapic_gsi_zero_are_different_irq_domains() {
        assert_eq!(lapic_timer_irq_id().domain, X86_LAPIC_DOMAIN);
        assert_ne!(lapic_timer_irq_id(), ioapic_gsi_irq_id(0));
    }

    #[test]
    fn lapic_ipi_vector_is_cpu_local_not_ioapic_gsi() {
        let irq = lapic_ipi_irq_id();
        assert_eq!(irq.domain, CPU_LOCAL_IRQ_DOMAIN);
        assert_eq!(local_vector_irq_id(APIC_IPI_VECTOR), Some(irq));
        assert_ne!(
            irq,
            ioapic_gsi_irq_id((APIC_IPI_VECTOR - rdrive::probe::acpi::PCI_INTX_VECTOR_BASE) as u32)
        );
    }

    #[test]
    fn ioapic_gsi_irq_ids_preserve_host_gsi_as_hwirq() {
        assert_eq!(ioapic_gsi_irq_id(4).hwirq, HwIrq(4));
        assert_eq!(ioapic_gsi_irq_id(18).hwirq, HwIrq(18));
    }

    #[test]
    fn ioapic_cpu_interface_resolves_vector_without_controller_device() {
        let vector = rdrive::probe::acpi::PCI_INTX_VECTOR_BASE + 5;
        let irq = ioapic_gsi_irq_id(21);
        let cpu_if = X86IoApicCpuInterface::new();

        cpu_if.remember_vector_route(vector, irq).unwrap();

        assert_eq!(cpu_if.irq_for_vector(vector), Some(irq));
        assert_eq!(cpu_if.irq_for_vector(vector + 1), None);
    }

    #[test]
    fn a_selected_vector_cannot_be_recycled_before_logical_resolution() {
        let cpu_if = X86IoApicCpuInterface::new();
        let vector = 0x88;
        let parent = IrqId::new(IrqDomainId(8), HwIrq(vector as u32));
        cpu_if.remember_vector_route(vector, parent).unwrap();

        // Pause an interrupt after the local vector lookup, before the
        // dynamic route can supply its normal logical reader.
        let pending = cpu_if.claim_vector(vector).unwrap();
        assert_eq!(pending.irq, parent);
        assert_eq!(cpu_if.close_vector_route(vector, parent), Ok(false));
        assert!(cpu_if.claim_vector(vector).is_none());
        assert_eq!(
            cpu_if.forget_vector_route(vector, parent),
            Err(IrqError::Busy)
        );
        assert_eq!(
            cpu_if.remember_vector_route(vector, parent),
            Err(IrqError::Busy)
        );
        drop(pending);
        assert_eq!(cpu_if.close_vector_route(vector, parent), Ok(true));
        cpu_if.forget_vector_route(vector, parent).unwrap();
        assert_eq!(cpu_if.remember_vector_route(vector, parent), Ok(true));
        assert_eq!(cpu_if.claim_vector(vector).unwrap().irq, parent);
    }

    #[test]
    fn ioapic_cpu_interface_rejects_vector_conflicts() {
        let vector = rdrive::probe::acpi::PCI_INTX_VECTOR_BASE + 6;
        let irq = ioapic_gsi_irq_id(22);
        let conflicting = ioapic_gsi_irq_id(23);
        let cpu_if = X86IoApicCpuInterface::new();

        assert_eq!(cpu_if.remember_vector_route(vector, irq), Ok(true));
        assert_eq!(cpu_if.remember_vector_route(vector, irq), Ok(false));
        assert_eq!(
            cpu_if.remember_vector_route(vector, conflicting),
            Err(IrqError::Busy)
        );
        assert_eq!(cpu_if.irq_for_vector(vector), Some(irq));
    }

    #[test]
    fn unknown_vector_is_not_dispatched_as_cpu_local_irq() {
        let vector = 0x71;

        assert_eq!(local_vector_irq_id(vector), None);
    }

    #[test]
    fn spurious_vector_is_not_dispatched() {
        assert_eq!(local_vector_irq_id(SPURIOUS_VECTOR), None);
    }

    #[test]
    fn vector_route_rejects_reserved_out_of_range_and_collision() {
        let cpu_if = X86IoApicCpuInterface::new();
        assert_eq!(
            cpu_if.remember_vector_route(APIC_TIMER_VECTOR, ioapic_gsi_irq_id(1)),
            Err(IrqError::Busy)
        );
        assert_eq!(
            cpu_if.remember_vector_route(APIC_IPI_VECTOR, ioapic_gsi_irq_id(1)),
            Err(IrqError::Busy)
        );
        assert_eq!(
            cpu_if.remember_vector_route(APIC_ERROR_VECTOR, ioapic_gsi_irq_id(1)),
            Err(IrqError::Busy)
        );
        assert_eq!(
            cpu_if.remember_vector_route(SPURIOUS_VECTOR, ioapic_gsi_irq_id(1)),
            Err(IrqError::Busy)
        );
        assert_eq!(
            cpu_if.remember_vector_route(0x1f, ioapic_gsi_irq_id(1)),
            Err(IrqError::Busy)
        );
        assert_eq!(
            cpu_if.remember_vector_route(usize::from(u8::MAX) + 1, ioapic_gsi_irq_id(1)),
            Err(IrqError::InvalidIrq)
        );

        let vector = 0x72;
        let irq = ioapic_gsi_irq_id(7);
        cpu_if.remember_vector_route(vector, irq).unwrap();
        assert_eq!(
            cpu_if.remember_vector_route(vector, ioapic_gsi_irq_id(8)),
            Err(IrqError::Busy)
        );
        assert_eq!(cpu_if.remember_vector_route(vector, irq), Ok(false));
    }

    #[test]
    fn ipi_vector_requires_runtime_ipi_irq_identity() {
        assert_eq!(
            lapic::ipi_vector(lapic_ipi_irq_id()),
            Ok(APIC_IPI_VECTOR as u8)
        );
        assert_eq!(
            lapic::ipi_vector(lapic_timer_irq_id()),
            Err(IrqError::InvalidIrq)
        );
        assert_eq!(
            lapic::ipi_vector(IrqId::new(CPU_LOCAL_IRQ_DOMAIN, HwIrq(0x41))),
            Err(IrqError::InvalidIrq)
        );
    }

    #[test]
    fn acpi_route_conversion_preserves_trigger_and_polarity() {
        let route = AcpiGsiRoute {
            gsi: 10,
            vector: 0x3a,
            controller: rdif_intc::AcpiGsiController::IoApic,
            controller_id: 0,
            controller_address: 0xfec0_0000,
            controller_input: 10,
            trigger: AcpiIrqTrigger::Level,
            polarity: AcpiIrqPolarity::ActiveLow,
        };

        assert_eq!(route_to_rdif(route_to_irq_framework(route)), route);
    }
}
