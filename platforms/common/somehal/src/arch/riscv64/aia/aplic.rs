use alloc::{format, vec::Vec};
use core::{
    ptr::NonNull,
    sync::atomic::{AtomicBool, Ordering},
};

use ax_lazyinit::OnceLock;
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
    arch::irq::{ExternalIrqBackend, install_backend},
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
        let domain = crate::irq::register_root(
            dev.descriptor.device_id(),
            crate::irq::IrqDomainKind::RiscvAplic,
            None,
        )
        .map_err(|err| OnProbeError::other(format!("failed to register APLIC domain: {err:?}")))?;
        let routes = AplicMsiRoutes::new(domain, sources, &imsic.topology);
        let state = AplicState::new(registers, routes.usable_sources);
        APLIC_CONTROLLER.init(AplicController {
            host_triggers: (0..=routes.usable_sources)
                .map(|_| OnceLock::new())
                .collect(),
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
    // Host ownership and trigger mode are permanent after the first successful
    // enable, even while masked. Guest activation never publishes here.
    host_triggers: Vec<OnceLock<HostTrigger>>,
    // Control takes Intc then this IRQ-save lock. Completion takes only this lock.
    state: RawSpinLock<AplicState<'static>>,
    warned_unrouted_identity: AtomicBool,
}

pub(crate) struct AplicClaim {
    controller: &'static AplicController,
    source: AplicSource,
    completion: Option<Completion>,
}

enum HostTrigger {
    Edge,
    Level,
}

enum Completion {
    HostLevel,
    Unclassified,
    Deferred,
}

impl AplicClaim {
    pub(in crate::arch) fn id(&self) -> IrqId {
        self.controller.routes.irq_id(self.source)
    }

    pub(in crate::arch) fn defer(&mut self) -> bool {
        match self.completion {
            None | Some(Completion::HostLevel) => return false,
            Some(Completion::Deferred) => return true,
            Some(Completion::Unclassified) => {}
        }
        if !self
            .controller
            .state
            .lock_irqsave()
            .defer_guest(self.source)
        {
            return false;
        }
        self.completion = Some(Completion::Deferred);
        true
    }

    pub(in crate::arch) fn try_complete(mut self) -> Result<(), Self> {
        if self.finish() { Ok(()) } else { Err(self) }
    }

    fn finish(&mut self) -> bool {
        let Some(kind) = self.completion.as_ref() else {
            return true;
        };
        let mut state = self.controller.state.lock_irqsave();
        match kind {
            Completion::HostLevel | Completion::Unclassified => state.complete(self.source),
            Completion::Deferred if !state.finish_guest(self.source) => return false,
            Completion::Deferred => {}
        }
        self.completion = None;
        true
    }
}

impl Drop for AplicClaim {
    fn drop(&mut self) {
        if !self.finish() {
            error!("failed to finish rejected APLIC claim {:?}", self.id());
        }
    }
}

impl AplicController {
    pub(in crate::arch) fn domain(&self) -> IrqDomainId {
        self.routes.domain
    }

    pub(in crate::arch) fn init_current_imsic(
        &self,
        cpu_idx: usize,
        role: crate::irq::CpuBootRole,
    ) -> bool {
        if self.routes.topology.target_by_cpu.get(cpu_idx).is_none() {
            return false;
        }
        imsic::init_current(self.routes.topology.num_ids, self.routes.usable_sources);
        if role == crate::irq::CpuBootRole::Primary {
            // S-level domains do not implement SMSICFGADDR/H. Firmware owns
            // the MSI address setup, and the selected boot hart opens delivery.
            self.state.lock_irqsave().open_delivery();
        }
        true
    }

    pub(in crate::arch) fn claim_current(&'static self) -> Option<AplicClaim> {
        let identity = imsic::claim()?;
        if let Some(source) = self.routes.source_for(identity) {
            let completion = match self.host_triggers[source.get() as usize].get() {
                // The IMSIC claim already acknowledged a host edge.
                Some(HostTrigger::Edge) => None,
                Some(HostTrigger::Level) => Some(Completion::HostLevel),
                // Guest sources and claims racing first enable need the locked path.
                None => {
                    if self.state.lock_irqsave().consume_masked_msi(source) {
                        return None;
                    }
                    Some(Completion::Unclassified)
                }
            };
            return Some(AplicClaim {
                controller: self,
                source,
                completion,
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

pub(in crate::arch) struct RiscvAplic(&'static AplicController);

impl RiscvAplic {
    pub(in crate::arch) fn check_guest(&self, hwirq: HwIrq) -> Result<(), IrqError> {
        let source = self.0.routes.checked_source(hwirq)?;
        self.0.state.lock_irqsave().check_guest(source)
    }

    pub(in crate::arch) fn reserve_guest<T>(
        &mut self,
        hwirq: HwIrq,
        bind: impl FnOnce() -> Result<T, IrqError>,
    ) -> Result<T, IrqError> {
        let source = self.0.routes.checked_source(hwirq)?;
        self.0.state.lock_irqsave().reserve_guest(source, bind)
    }

    pub(in crate::arch) fn release_guest(
        &mut self,
        hwirq: HwIrq,
        unbind: impl FnOnce() -> Result<(), IrqError>,
    ) -> Result<(), IrqError> {
        let source = self.0.routes.checked_source(hwirq)?;
        self.0.state.lock_irqsave().release_guest(source, unbind)
    }

    pub(in crate::arch) fn mask_guest(&mut self, hwirq: HwIrq) -> Result<(), IrqError> {
        let source = self.0.routes.checked_source(hwirq)?;
        self.0.state.lock_irqsave().retire_guest(source)
    }

    pub(in crate::arch) fn activate_guest(
        &mut self,
        routes: &[rdif_intc::IrqTranslation],
        cpu: crate::irq::CpuId,
        usage: rdif_intc::GuestIrqUse,
    ) -> Result<(), IrqError> {
        if usage != rdif_intc::GuestIrqUse::AssignedDevice {
            // Software cannot withdraw an outstanding IMSIC message for reuse.
            return Err(IrqError::Unsupported);
        }
        let plan = self.0.routes.plan_guest(routes, cpu.0)?;
        self.0.state.lock_irqsave().activate_guest(&plan)
    }
}

impl DriverGeneric for RiscvAplic {
    fn name(&self) -> &str {
        "RISC-V APLIC"
    }
}

impl Interface for RiscvAplic {
    fn validate_irq(&self, hwirq: HwIrq) -> Result<(), IrqError> {
        self.0.routes.checked_source(hwirq).map(|_| ())
    }

    fn reachable_cpus(&self, hwirq: HwIrq) -> Result<rdif_intc::CpuMask, IrqError> {
        self.0
            .state
            .lock_irqsave()
            .reachable_cpus(&self.0.routes, hwirq)
    }

    fn global_state(&self, hwirq: HwIrq) -> Result<rdif_intc::IrqLineState, IrqError> {
        let source = self.0.routes.checked_source(hwirq)?;
        let state = self.0.state.lock_irqsave();
        state.check_host(source)?;
        Ok(state.snapshot(source))
    }

    fn set_affinity(&mut self, hwirq: HwIrq, affinity: IrqAffinity) -> Result<(), IrqError> {
        let controller = self.0;
        let source = controller.routes.checked_source(hwirq)?;
        controller
            .state
            .lock_irqsave()
            .set_affinity(&controller.routes, source, affinity)
    }

    fn translate_fdt(
        &self,
        irq_prop: &[u32],
    ) -> Result<rdif_intc::ControllerIrqTranslation, IrqError> {
        let [source, flags] = irq_prop else {
            return Err(IrqError::InvalidIrq);
        };
        let hwirq = HwIrq(*source);
        self.validate_irq(hwirq)?;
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
            .configure(&self.0.routes, source, translation.trigger)
    }

    fn set_enabled(&mut self, hwirq: HwIrq, enabled: bool) -> Result<(), IrqError> {
        let controller = self.0;
        let source = controller.routes.checked_source(hwirq)?;
        if !enabled {
            return controller.state.lock_irqsave().disable_host(source);
        }
        // Intc serializes control operations across both lock acquisitions.
        // Completion cannot change the configuration or source lifecycle.
        let Some(cpu) = ({
            let state = controller.state.lock_irqsave();
            state.check_host(source)?;
            state.enable_target_cpu(source)
        }) else {
            return Ok(());
        };
        let local_boot_cpu_ready = cpu == 0
            && crate::cpu::current_cpu_idx() == Some(0)
            && riscv::register::sie::read().sext();
        if !local_boot_cpu_ready && !crate::setup::kernel().irq_cpu_online(cpu) {
            return Err(IrqError::CpuOffline);
        }
        let mode = controller
            .state
            .lock_irqsave()
            .enable(&controller.routes, source)?;
        controller.host_triggers[source.get() as usize].call_once(|| {
            if mode.is_level() {
                HostTrigger::Level
            } else {
                HostTrigger::Edge
            }
        });
        Ok(())
    }
}
