use alloc::format;
use core::{
    num::NonZeroU32,
    ptr::NonNull,
    sync::atomic::{AtomicBool, Ordering},
};

use ax_sync::RawSpinLock;
use kernutil::StaticCell;
use rdif_intc::{Interface, Trigger};
use rdrive::{
    DriverGeneric, Phandle, module_driver,
    probe::{OnProbeError, fdt::NodeType},
    register::ProbeFdt,
};
use riscv_aia_driver::{Aplic, AplicSource};

use super::imsic;
use crate::{
    arch::irq::{ExternalIrqBackend, external_backend, install_backend},
    common::ioremap,
    irq::{HwIrq, IrqAffinity, IrqDomainId, IrqError, IrqId},
    riscv_aia::{AplicMsiRoutes, AplicState},
};

static APLIC_CONTROLLER: StaticCell<AplicController> = StaticCell::uninit();

module_driver!(
    name: "RISC-V APLIC",
    level: ProbeLevel::PreKernel,
    priority: ProbePriority::INTC,
    probe_kinds: &[ProbeKind::Fdt {
        compatibles: &["riscv,aplic", "spacemit,k3-aplic"],
        on_probe: probe_aplic
    }],
);

pub(in crate::arch) fn irq_set_affinity(irq: IrqId, affinity: IrqAffinity) -> Result<(), IrqError> {
    let intc = crate::irq::intc_by_domain(irq.domain)?;
    let mut intc = intc.lock().map_err(|_| IrqError::Controller)?;
    let aplic = intc.typed_mut::<RiscvAplic>().ok_or(IrqError::Controller)?;
    let controller = aplic.0;
    let source = controller.routes.checked_source(irq.hwirq)?;
    controller
        .state
        .lock_irqsave()
        .set_host_affinity(&controller.routes, source, affinity)
}

fn probe_aplic(probe: ProbeFdt<'_>) -> Result<(), OnProbeError> {
    let (info, dev) = probe.into_parts();
    let Some(parent) = msi_parent(&info.node)? else {
        return Ok(());
    };
    let parent_node = info
        .get_by_phandle(parent)
        .ok_or_else(|| OnProbeError::other("APLIC MSI parent is missing"))?;
    // Machine APLIC state belongs to SBI, including the MSI address registers.
    if !imsic::is_supervisor(&parent_node)? {
        return Ok(());
    }
    let imsic = imsic::get()
        .filter(|imsic| imsic.phandle == parent)
        .ok_or_else(|| {
            OnProbeError::other("APLIC MSI mode requires its probed supervisor IMSIC")
        })?;
    let sources = info
        .node
        .as_node()
        .get_property("riscv,num-sources")
        .and_then(|p| p.get_u32())
        .filter(|sources| (1..=1023).contains(sources))
        .ok_or_else(|| OnProbeError::other("APLIC source count must be between 1 and 1023"))?
        as usize;
    let reg = info
        .node
        .regs()
        .into_iter()
        .next()
        .ok_or_else(|| OnProbeError::other("APLIC requires reg"))?;
    let size = reg
        .size
        .ok_or_else(|| OnProbeError::other("APLIC requires a register window size"))?;
    if size < 0x4000 || reg.address & 3 != 0 || reg.address.checked_add(size).is_none() {
        return Err(OnProbeError::other(
            "APLIC requires an aligned 16 KiB register window",
        ));
    }
    let size = usize::try_from(size)
        .map_err(|_| OnProbeError::other("APLIC register window exceeds usize"))?;
    install_backend(|| {
        let mmio = ioremap(reg.address, size)
            .map_err(|err| OnProbeError::other(format!("failed to map APLIC: {err:?}")))?;
        let base = NonNull::new(mmio.as_ptr())
            .ok_or_else(|| OnProbeError::other("APLIC MMIO mapping is null"))?;
        // SAFETY: ioremap retains the aligned register window for the kernel
        // lifetime. This backend exclusively controls the supervisor APLIC.
        let mut registers = unsafe { Aplic::new(base, size, sources) }
            .map_err(|err| OnProbeError::other(format!("invalid mapped APLIC: {err:?}")))?;
        registers.reset_msi().map_err(|err| {
            OnProbeError::other(format!("failed to select APLIC MSI mode: {err}"))
        })?;
        let domain = crate::irq::alloc_irq_domain(
            dev.descriptor.device_id(),
            crate::irq::IrqDomainKind::RiscvAplic,
        )
        .map_err(|err| OnProbeError::other(format!("failed to register APLIC domain: {err:?}")))?;
        let routes = AplicMsiRoutes::new(domain, sources, &imsic.topology);
        let state = AplicState::new(registers, routes.usable_sources);
        APLIC_CONTROLLER.init(AplicController {
            routes,
            state: RawSpinLock::new_initialized(state),
            warned_unrouted_identity: AtomicBool::new(false),
        });
        let controller = &*APLIC_CONTROLLER;
        dev.register(rdif_intc::Intc::new(domain, RiscvAplic(controller)));
        info!(
            "RISC-V APLIC registered: node={}, base={:#x}, domain={:?}, sources={}, usable_ids={}",
            info.node.name(),
            reg.address,
            domain,
            sources,
            controller.routes.usable_sources
        );
        Ok(ExternalIrqBackend::AplicImsic(controller))
    })
}

fn msi_parent(node: &NodeType<'_>) -> Result<Option<Phandle>, OnProbeError> {
    let Some(property) = node.as_node().get_property("msi-parent") else {
        // A machine direct-delivery domain belongs to SBI too.
        if !imsic::is_supervisor(node)? {
            return Ok(None);
        }
        return Err(OnProbeError::Unsupported(
            "supervisor APLIC direct delivery",
        ));
    };
    property
        .get_u32()
        .map(Phandle::from)
        .map(Some)
        .ok_or_else(|| OnProbeError::other("invalid APLIC msi-parent"))
}

pub(in crate::arch) struct AplicController {
    routes: AplicMsiRoutes<'static>,
    // Control takes Intc then this IRQ-save lock. Completion takes only this lock.
    state: RawSpinLock<AplicState<'static>>,
    warned_unrouted_identity: AtomicBool,
}

pub(in crate::arch) struct AplicClaim {
    controller: &'static AplicController,
    source: AplicSource,
}

impl AplicClaim {
    pub(in crate::arch) fn id(&self) -> IrqId {
        self.controller.routes.irq_id(self.source)
    }

    pub(in crate::arch) fn defer(&self) -> Option<NonZeroU32> {
        self.controller
            .state
            .lock_irqsave()
            .defer_guest(self.source)
            .then(|| NonZeroU32::new(self.source.get()).expect("nonzero APLIC source"))
    }

    pub(in crate::arch) fn complete(self) {
        self.controller.state.lock_irqsave().complete(self.source);
    }
}

impl AplicController {
    pub(in crate::arch) fn domain(&self) -> IrqDomainId {
        self.routes.domain
    }

    pub(in crate::arch) fn validate_hwirq(&self, hwirq: HwIrq) -> Result<(), IrqError> {
        self.routes.checked_source(hwirq).map(|_| ())
    }

    pub(in crate::arch) fn init_current_imsic(&self, cpu_idx: usize) -> bool {
        if self.routes.topology.target_by_cpu.get(cpu_idx).is_none() {
            return false;
        }
        imsic::init_current(self.routes.topology.num_ids, self.routes.usable_sources);
        if cpu_idx == 0 {
            // S-level domains do not implement SMSICFGADDR/H. Firmware owns
            // the MSI address setup, and the selected boot hart opens delivery.
            self.state.lock_irqsave().open_delivery();
        }
        true
    }

    pub(in crate::arch) fn claim_current(&'static self) -> Option<AplicClaim> {
        let identity = imsic::claim()?;
        if let Some(source) = self.routes.source_for(identity) {
            if self.state.lock_irqsave().consume_masked_msi(source) {
                return None;
            }
            return Some(AplicClaim {
                controller: self,
                source,
            });
        }
        if !self.warned_unrouted_identity.swap(true, Ordering::Relaxed) {
            warn!(
                "discarding unrouted supervisor IMSIC EIID {}",
                identity.get()
            );
        }
        None
    }
}

fn guest_controller() -> Result<&'static AplicController, IrqError> {
    match external_backend() {
        Some(ExternalIrqBackend::AplicImsic(controller)) => Ok(*controller),
        _ => Err(IrqError::Unsupported),
    }
}

pub(in crate::arch) fn claim_host_line(hwirq: HwIrq) -> Result<(), IrqError> {
    let controller = guest_controller()?;
    let source = controller.routes.checked_source(hwirq)?;
    controller.state.lock_irqsave().claim_host(source)
}

pub(in crate::arch) fn release_host_line(hwirq: HwIrq) {
    let controller = guest_controller().expect("host APLIC reservation has a controller");
    let source = controller
        .routes
        .checked_source(hwirq)
        .expect("reserved host APLIC source");
    controller.state.lock_irqsave().release_host(source);
}

pub(in crate::arch) fn activate_guest_sources(
    sources: &[(u32, Option<Trigger>)],
    target_cpu: usize,
) -> Result<(), IrqError> {
    let controller = guest_controller()?;
    if controller
        .routes
        .topology
        .target_by_cpu
        .get(target_cpu)
        .is_none()
    {
        return Err(IrqError::InvalidCpu);
    }
    let local_boot_cpu_ready = target_cpu == 0
        && crate::cpu::current_cpu_idx() == Some(0)
        && riscv::register::sie::read().sext();
    if !local_boot_cpu_ready && !crate::setup::kernel().irq_cpu_online(target_cpu) {
        return Err(IrqError::CpuOffline);
    }
    let plan = controller.routes.plan_guest(sources, target_cpu)?;
    controller.state.lock_irqsave().activate_guest(&plan)
}

pub(in crate::arch) fn finish_deferred(source: NonZeroU32) -> bool {
    let Ok(controller) = guest_controller() else {
        return false;
    };
    let Ok(source) = controller.routes.checked_source(HwIrq(source.get())) else {
        return false;
    };
    controller.state.lock_irqsave().finish_guest(source)
}

pub(in crate::arch) fn retire_guest_source(source: NonZeroU32) -> Result<(), IrqError> {
    let controller = guest_controller()?;
    let source = controller.routes.checked_source(HwIrq(source.get()))?;
    controller.state.lock_irqsave().retire_guest(source)
}

struct RiscvAplic(&'static AplicController);

impl DriverGeneric for RiscvAplic {
    fn name(&self) -> &str {
        "RISC-V APLIC"
    }
}

impl Interface for RiscvAplic {
    fn translate_fdt(
        &self,
        irq_prop: &[u32],
    ) -> Result<rdif_intc::ControllerIrqTranslation, IrqError> {
        let [source, flags] = irq_prop else {
            return Err(IrqError::InvalidIrq);
        };
        let hwirq = HwIrq(*source);
        self.0.validate_hwirq(hwirq)?;
        let trigger = match flags {
            1 => Trigger::EdgeRising,
            2 => Trigger::EdgeFailling,
            4 => Trigger::LevelHigh,
            8 => Trigger::LevelLow,
            _ => return Err(IrqError::InvalidIrq),
        };
        Ok(rdif_intc::ControllerIrqTranslation {
            hwirq,
            trigger: Some(trigger),
        })
    }

    fn configure(&mut self, translation: &rdif_intc::IrqTranslation) -> Result<(), IrqError> {
        let source = self.0.routes.checked_source(translation.id.hwirq)?;
        self.0
            .state
            .lock_irqsave()
            .configure_host(&self.0.routes, source, translation.trigger)
    }

    fn set_enabled(&mut self, hwirq: HwIrq, enabled: bool) -> Result<(), IrqError> {
        let controller = self.0;
        let source = controller.routes.checked_source(hwirq)?;
        if !enabled {
            return controller.state.lock_irqsave().disable_host(source);
        }
        // Intc serializes control operations across both lock acquisitions.
        // Completion cannot change the configuration or source lifecycle.
        let Some(cpu) = controller
            .state
            .lock_irqsave()
            .enable_host_target_cpu(source)?
        else {
            return Ok(());
        };
        let local_boot_cpu_ready = cpu == 0
            && crate::cpu::current_cpu_idx() == Some(0)
            && riscv::register::sie::read().sext();
        if !local_boot_cpu_ready && !crate::setup::kernel().irq_cpu_online(cpu) {
            return Err(IrqError::CpuOffline);
        }
        controller
            .state
            .lock_irqsave()
            .enable_host(&controller.routes, source)
    }
}
