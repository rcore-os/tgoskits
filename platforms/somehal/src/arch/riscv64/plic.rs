use alloc::{format, vec, vec::Vec};
use core::{num::NonZeroU32, ptr::NonNull};

use ax_riscv_plic::{PLICRegs, Plic, PlicIrqHandler};
use ax_sync::RawSpinLock;
use kernutil::StaticCell;
use rdif_intc::Interface;
use rdrive::{
    DriverGeneric, Phandle, module_driver,
    probe::{OnProbeError, fdt::NodeType},
    register::{FdtInfo, ProbeFdt},
};
use riscv::register::{sie, sip};
use sbi_rt::HartMask;

use crate::{
    common::ioremap,
    irq_routing::{
        RISCV_S_EXT_IRQ, RISCV_S_SOFT_IRQ, RISCV_S_TIMER_IRQ, RiscvTrapIrq, classify_riscv_trap,
        riscv_plic_hwirq_from_source, riscv_source_from_plic_hwirq,
    },
};

const SUPERVISOR_EXTERNAL_INTERRUPT: u32 = 9;
const DEFAULT_PRIORITY: u32 = 1;
const DEFAULT_PLIC_SIZE: usize = 0x400_0000;

static PLIC_REGISTRATIONS: RawSpinLock<Vec<RiscvPlicIrqHandler>> = RawSpinLock::new(Vec::new());
static PLIC_ROUTING: StaticCell<PlicRouting> = StaticCell::uninit();

module_driver!(
    name: "RISC-V PLIC",
    level: ProbeLevel::PreKernel,
    priority: ProbePriority::INTC,
    probe_kinds: &[ProbeKind::Fdt {
        compatibles: &[
            "riscv,plic0",
            "sifive,plic-1.0.0",
            "starfive,jh7110-plic",
        ],
        on_probe: probe_plic
    }],
);

pub fn systick_irq() -> rdrive::IrqId {
    RISCV_S_TIMER_IRQ.into()
}

pub fn local_irq_set_enable(irq: rdrive::IrqId, enable: bool) -> Result<(), crate::irq::IrqError> {
    let raw: usize = irq.into();
    match raw {
        RISCV_S_TIMER_IRQ => unsafe {
            if enable {
                sie::set_stimer();
            } else {
                sie::clear_stimer();
            }
            Ok(())
        },
        RISCV_S_SOFT_IRQ => unsafe {
            if enable {
                sie::set_ssoft();
            } else {
                sie::clear_ssoft();
            }
            Ok(())
        },
        RISCV_S_EXT_IRQ => {
            if enable {
                let cpu_idx =
                    crate::cpu::current_cpu_idx().ok_or(crate::irq::IrqError::InvalidCpu)?;
                if cpu_endpoint(cpu_idx).is_none() {
                    warn!("cannot enable S-mode external interrupts before PLIC routing is ready");
                    return Err(crate::irq::IrqError::Controller);
                }
            }
            unsafe {
                if enable {
                    sie::set_sext();
                } else {
                    sie::clear_sext();
                }
            }
            Ok(())
        }
        other => {
            warn!("unsupported RISC-V local IRQ {other:#x}");
            Err(crate::irq::IrqError::InvalidIrq)
        }
    }
}

pub fn irq_set_affinity(
    irq: crate::irq::IrqId,
    affinity: crate::irq::IrqAffinity,
) -> Result<(), crate::irq::IrqError> {
    let source = NonZeroU32::new(irq.hwirq.0).ok_or(crate::irq::IrqError::InvalidIrq)?;
    with_plic(irq.domain, "setting PLIC IRQ affinity", |plic| {
        plic.set_source_affinity(source, affinity)
    })
    .flatten()
    .ok_or(crate::irq::IrqError::InvalidIrq)
}

enum Completion {
    None,
    Plic(PlicClaim),
}

pub(super) struct PlicClaim {
    domain: crate::irq::IrqDomainId,
    handler: PlicIrqHandler,
    context: usize,
    source: NonZeroU32,
}

impl PlicClaim {
    const fn new(
        domain: crate::irq::IrqDomainId,
        handler: PlicIrqHandler,
        context: usize,
        source: NonZeroU32,
    ) -> Self {
        Self {
            domain,
            handler,
            context,
            source,
        }
    }

    pub(super) const fn into_parts(self) -> (usize, NonZeroU32) {
        (self.context, self.source)
    }
}

pub struct ActiveIrq {
    irq: crate::irq::IrqId,
    completion: Completion,
}

impl ActiveIrq {
    pub fn id(&self) -> crate::irq::IrqId {
        self.irq
    }

    pub(super) fn take_plic_claim(&mut self) -> Option<PlicClaim> {
        match core::mem::replace(&mut self.completion, Completion::None) {
            Completion::None => None,
            Completion::Plic(claim) => Some(claim),
        }
    }
}

impl Drop for ActiveIrq {
    fn drop(&mut self) {
        if let Some(claim) = self.take_plic_claim() {
            complete_external_irq_claim(claim);
        }
    }
}

pub fn begin_irq(raw: usize) -> Option<ActiveIrq> {
    match classify_riscv_trap(raw) {
        RiscvTrapIrq::Timer => Some(ActiveIrq {
            irq: crate::irq_routing::riscv_cpu_local_irq_from_raw(RISCV_S_TIMER_IRQ)
                .expect("RISC-V timer IRQ must be a CPU-local interrupt"),
            completion: Completion::None,
        }),
        RiscvTrapIrq::Ipi => {
            unsafe {
                sip::clear_ssoft();
            }
            Some(ActiveIrq {
                irq: crate::irq_routing::riscv_cpu_local_irq_from_raw(RISCV_S_SOFT_IRQ)
                    .expect("RISC-V software IRQ must be a CPU-local interrupt"),
                completion: Completion::None,
            })
        }
        RiscvTrapIrq::External => begin_external_irq(),
        RiscvTrapIrq::UnknownInterrupt { cause } => {
            warn!("unsupported RISC-V interrupt cause {cause}");
            None
        }
        RiscvTrapIrq::BareSource(source) => {
            warn!("ignore bare RISC-V PLIC source {source} outside external interrupt claim path");
            None
        }
    }
}

fn begin_external_irq() -> Option<ActiveIrq> {
    let claim = claim_external_irq()?;
    Some(ActiveIrq {
        irq: crate::irq::IrqId::new(claim.domain, rdif_intc::HwIrq(claim.source.get())),
        completion: Completion::Plic(claim),
    })
}

fn complete_external_irq_claim(claim: PlicClaim) {
    claim.handler.complete(claim.context, claim.source);
}

pub fn finish_boot_irq_probe(cpu_idx: usize) -> Result<(), crate::irq::IrqError> {
    publish_irq_routing()?;
    if cpu_endpoint(cpu_idx).is_some() {
        enable_supervisor_external_interrupt();
    }
    Ok(())
}

pub fn secondary_init_intc(cpu_idx: usize) {
    enable_software_timer_interrupts();
    let Some(controller_idx) = cpu_endpoint(cpu_idx) else {
        warn!("PLIC supervisor context for logical CPU {cpu_idx} is not found");
        return;
    };
    let Some(handler) =
        get_plic_routing().and_then(|routing| routing.controllers.get(controller_idx))
    else {
        warn!("PLIC routing for logical CPU {cpu_idx} is not published");
        return;
    };
    handler.init_context(cpu_idx);
    enable_supervisor_external_interrupt();
}

pub fn send_ipi_to_cpu(cpu_id: usize) -> Result<(), crate::irq::IrqError> {
    let hart_id = someboot::smp::cpu_idx_to_id(cpu_id).ok_or(crate::irq::IrqError::InvalidCpu)?;
    // An SBI IPI is only a doorbell. Complete the shared-memory publication
    // before entering firmware, whose later MMIO/IMSIC operation may otherwise
    // become visible to the target hart first under RVWMO.
    ax_cpu::barrier::data_fence();
    let res = sbi_rt::send_ipi(HartMask::from_mask_base(1, hart_id));
    if res.is_ok() {
        Ok(())
    } else {
        Err(crate::irq::IrqError::Controller)
    }
}

fn probe_plic(probe: ProbeFdt<'_>) -> Result<(), OnProbeError> {
    let (info, dev) = probe.into_parts();
    if PLIC_ROUTING.is_init() {
        return Err(OnProbeError::other(format!(
            "[{}] was probed after PLIC routing was frozen",
            info.node.name()
        )));
    }
    #[cfg(feature = "hv")]
    if crate::irq::domain_by_kind_fast(crate::irq::IrqDomainKind::RiscvPlic).is_some() {
        return Err(OnProbeError::other(format!(
            "[{}] is unsupported with the source-only RISC-V hypervisor PLIC handoff",
            info.node.name()
        )));
    }
    unsafe {
        sie::clear_sext();
    }

    let reg = info
        .node
        .regs()
        .into_iter()
        .next()
        .ok_or_else(|| OnProbeError::other(format!("[{}] has no reg", info.node.name())))?;
    let mmio = ioremap(
        reg.address,
        reg.size.unwrap_or(DEFAULT_PLIC_SIZE as u64) as usize,
    )
    .map_err(|err| OnProbeError::other(format!("failed to map PLIC: {err:?}")))?;
    // SAFETY: `ioremap` provides a valid mapping for this FDT PLIC register block, and this raw
    // mapping remains live for the platform lifetime because it is not explicitly unmapped.
    let plic = unsafe {
        Plic::new(
            NonNull::new(mmio.as_ptr() as *mut PLICRegs)
                .ok_or_else(|| OnProbeError::other("PLIC MMIO mapping is null"))?,
        )
    };
    let ndev = info
        .node
        .as_node()
        .get_property("riscv,ndev")
        .and_then(|prop| prop.get_u32())
        .unwrap_or(1024) as usize;
    let mut plic = plic;
    plic.disable_all_sources(ndev);
    let contexts = parse_supervisor_contexts(&info)
        .map_err(|err| OnProbeError::other(format!("invalid PLIC contexts: {err:?}")))?;
    for context in contexts.iter().filter_map(|context| *context) {
        plic.disable_context_sources(context);
    }

    let domain = crate::irq::alloc_irq_domain(
        dev.descriptor.device_id(),
        crate::irq::IrqDomainKind::RiscvPlic,
    )
    .map_err(|err| OnProbeError::other(format!("failed to register PLIC domain: {err:?}")))?;
    info!(
        "RISC-V PLIC {} registered as {domain:?} with CPU contexts {contexts:?}",
        info.node.name()
    );
    let irq_handler = RiscvPlicIrqHandler {
        domain,
        inner: plic.irq_handler(),
        context_by_cpu: contexts.clone(),
    };
    irq_handler.reset_all_contexts();
    let plic = RiscvPlic {
        inner: plic,
        context_by_cpu: contexts,
        affinity_by_source: vec![crate::irq::IrqAffinity::Any; ndev.saturating_add(1)],
        enabled_by_source: vec![false; ndev.saturating_add(1)],
        sources: ndev,
    };
    dev.register(rdif_intc::Intc::new(domain, plic));
    PLIC_REGISTRATIONS.lock_irqsave().push(irq_handler);
    enable_software_timer_interrupts();
    Ok(())
}

fn parse_supervisor_contexts(
    info: &FdtInfo<'_>,
) -> Result<Vec<Option<usize>>, crate::irq::IrqError> {
    let mut contexts = Vec::new();
    let Some(prop) = info.node.as_node().get_property("interrupts-extended") else {
        return Ok(contexts);
    };

    let mut reader = prop.as_reader();
    let mut context = 0;
    while let (Some(phandle), Some(interrupt)) = (reader.read_u32(), reader.read_u32()) {
        if interrupt == SUPERVISOR_EXTERNAL_INTERRUPT
            && let Some(cpu_idx) = cpu_idx_from_intc_phandle(info, Phandle::from(phandle))
        {
            if contexts.get(cpu_idx).and_then(|context| *context).is_some() {
                return Err(crate::irq::IrqError::Busy);
            }
            if contexts.len() <= cpu_idx {
                contexts.resize(cpu_idx + 1, None);
            }
            contexts[cpu_idx] = Some(context);
        }
        context += 1;
    }
    Ok(contexts)
}

fn cpu_idx_from_intc_phandle(info: &FdtInfo<'_>, phandle: Phandle) -> Option<usize> {
    let intc = info.get_by_phandle(phandle)?;
    if let Some(cpu_idx) = intc.parent().and_then(|cpu| cpu_idx_from_cpu_node(&cpu)) {
        return Some(cpu_idx);
    }
    let cpu = info.get_by_phandle(intc.as_node().interrupt_parent()?)?;
    cpu_idx_from_cpu_node(&cpu)
}

fn cpu_idx_from_cpu_node(cpu: &NodeType<'_>) -> Option<usize> {
    let hart_id = cpu.regs().first()?.address as usize;
    someboot::smp::cpu_id_to_idx(hart_id)
}

fn enable_software_timer_interrupts() {
    unsafe {
        sie::set_ssoft();
        sie::set_stimer();
    }
}

fn enable_supervisor_external_interrupt() {
    unsafe {
        sie::set_sext();
    }
}

fn claim_external_irq() -> Option<PlicClaim> {
    let Some(routing) = get_plic_routing() else {
        warn!("RISC-V PLIC routing is not published for external IRQ");
        return None;
    };
    routing.claim_current()
}

fn with_plic<R>(
    domain: crate::irq::IrqDomainId,
    op: &str,
    f: impl FnOnce(&mut RiscvPlic) -> R,
) -> Option<R> {
    let Ok(intc) = crate::irq::intc_by_domain(domain) else {
        warn!("RISC-V PLIC domain {domain:?} is not registered when {op}");
        return None;
    };
    let Ok(mut intc) = intc.lock() else {
        warn!("failed to lock RISC-V PLIC when {op}");
        return None;
    };
    let Some(plic) = intc.typed_mut::<RiscvPlic>() else {
        warn!("IRQ domain {domain:?} is not a RISC-V PLIC when {op}");
        return None;
    };
    Some(f(plic))
}

fn get_plic_routing() -> Option<&'static PlicRouting> {
    PLIC_ROUTING.is_init().then_some(&PLIC_ROUTING)
}

fn cpu_endpoint(cpu_idx: usize) -> Option<usize> {
    get_plic_routing()?
        .cpu_routes
        .get(cpu_idx)
        .and_then(|endpoint| *endpoint)
}

struct RiscvPlic {
    inner: Plic,
    context_by_cpu: Vec<Option<usize>>,
    affinity_by_source: Vec<crate::irq::IrqAffinity>,
    enabled_by_source: Vec<bool>,
    sources: usize,
}

struct RiscvPlicIrqHandler {
    domain: crate::irq::IrqDomainId,
    inner: PlicIrqHandler,
    context_by_cpu: Vec<Option<usize>>,
}

impl RiscvPlicIrqHandler {
    fn current_context(&self) -> Option<usize> {
        current_context(&self.context_by_cpu)
    }

    fn init_context(&self, cpu_idx: usize) {
        if let Some(context) = self.context_by_cpu.get(cpu_idx).and_then(|ctx| *ctx) {
            self.init_context_by_context_id(context);
        } else {
            warn!("PLIC supervisor context for logical CPU {cpu_idx} is not found");
        }
    }

    fn init_context_by_context_id(&self, context: usize) {
        self.inner.init_by_context(context);
        trace!("PLIC context {context} initialized");
    }

    fn reset_all_contexts(&self) {
        for context in self.context_by_cpu.iter().filter_map(|context| *context) {
            self.reset_context_by_context_id(context);
        }
    }

    fn reset_context_by_context_id(&self, context: usize) {
        self.inner.reset_context(context);
        trace!("PLIC context {context} reset");
    }

    fn claim_current(&self) -> Option<PlicClaim> {
        let Some(context) = self.current_context() else {
            warn_missing_current_context();
            return None;
        };
        let Some(source) = self.inner.claim(context) else {
            debug!("Spurious external IRQ");
            return None;
        };
        Some(PlicClaim::new(self.domain, self.inner, context, source))
    }

    fn complete_claim(&self, context: usize, source: NonZeroU32) {
        self.inner.complete(context, source);
    }
}

struct PlicRouting {
    controllers: Vec<RiscvPlicIrqHandler>,
    cpu_routes: Vec<Option<usize>>,
}

impl PlicRouting {
    fn claim_current(&self) -> Option<PlicClaim> {
        let cpu_idx = crate::cpu::current_cpu_idx()?;
        let controller_idx = self.cpu_routes.get(cpu_idx).and_then(|route| *route)?;
        self.controllers.get(controller_idx)?.claim_current()
    }
}

fn build_cpu_routes<'a>(
    contexts_by_controller: impl IntoIterator<Item = &'a [Option<usize>]>,
    cpu_count: usize,
) -> Result<Vec<Option<usize>>, crate::irq::IrqError> {
    let mut cpu_routes = vec![None; cpu_count];
    for (controller_idx, contexts) in contexts_by_controller.into_iter().enumerate() {
        for (cpu_idx, context) in contexts.iter().enumerate() {
            if context.is_none() {
                continue;
            }
            let Some(route) = cpu_routes.get_mut(cpu_idx) else {
                return Err(crate::irq::IrqError::InvalidCpu);
            };
            if route.replace(controller_idx).is_some() {
                return Err(crate::irq::IrqError::Busy);
            }
        }
    }
    Ok(cpu_routes)
}

fn publish_irq_routing() -> Result<(), crate::irq::IrqError> {
    if PLIC_ROUTING.is_init() {
        return Ok(());
    }

    let mut registrations = PLIC_REGISTRATIONS.lock_irqsave();
    let cpu_routes = build_cpu_routes(
        registrations
            .iter()
            .map(|registration| registration.context_by_cpu.as_slice()),
        someboot::smp::cpu_count(),
    )?;
    info!("RISC-V PLIC CPU routes frozen: {cpu_routes:?}");
    let controllers = core::mem::take(&mut *registrations);
    PLIC_ROUTING.init(PlicRouting {
        controllers,
        cpu_routes,
    });
    Ok(())
}

pub(super) fn complete_deferred_claim(context: usize, source: NonZeroU32) -> bool {
    let Some(domain) = crate::irq::domain_by_kind_fast(crate::irq::IrqDomainKind::RiscvPlic) else {
        warn!("deferred PLIC completion requires a unique controller domain");
        return false;
    };
    let Some(handler) = get_plic_routing().and_then(|routing| {
        routing
            .controllers
            .iter()
            .find(|handler| handler.domain == domain)
    }) else {
        warn!("RISC-V PLIC routing is not published when completing a deferred claim");
        return false;
    };
    handler.complete_claim(context, source);
    true
}

impl RiscvPlic {
    fn hwirq_from_source(&self, source: usize) -> Result<rdif_intc::HwIrq, crate::irq::IrqError> {
        riscv_plic_hwirq_from_source(source, self.sources)
    }

    fn source_from_hwirq(&self, hwirq: rdif_intc::HwIrq) -> Result<usize, crate::irq::IrqError> {
        riscv_source_from_plic_hwirq(hwirq, self.sources)
    }

    fn enable_source(&mut self, source: NonZeroU32) -> Result<(), crate::irq::IrqError> {
        if source.get() as usize > self.sources {
            warn!("skip enabling out-of-range PLIC source {}", source.get());
            return Err(crate::irq::IrqError::InvalidIrq);
        }
        self.enabled_by_source[source.get() as usize] = true;
        self.inner.set_priority(source, DEFAULT_PRIORITY);
        let contexts = self.contexts_for_source(source);
        if contexts.is_empty() {
            warn!(
                "PLIC has no supervisor contexts for source {}",
                source.get()
            );
        }
        for context in contexts {
            self.inner.enable(source, context);
        }
        Ok(())
    }

    fn disable_source(&mut self, source: NonZeroU32) -> Result<(), crate::irq::IrqError> {
        if source.get() as usize > self.sources {
            warn!("skip disabling out-of-range PLIC source {}", source.get());
            return Err(crate::irq::IrqError::InvalidIrq);
        }
        self.enabled_by_source[source.get() as usize] = false;
        self.disable_source_contexts(source);
        Ok(())
    }

    fn disable_source_contexts(&mut self, source: NonZeroU32) {
        for context in self.context_by_cpu.iter().filter_map(|context| *context) {
            self.inner.disable(source, context);
        }
    }

    fn set_source_affinity(
        &mut self,
        source: NonZeroU32,
        affinity: crate::irq::IrqAffinity,
    ) -> Option<()> {
        if source.get() as usize > self.sources {
            warn!(
                "skip setting affinity for out-of-range PLIC source {}",
                source.get()
            );
            return None;
        }
        if let crate::irq::IrqAffinity::Fixed { cpu_id } = affinity
            && self
                .context_by_cpu
                .get(cpu_id)
                .and_then(|ctx| *ctx)
                .is_none()
        {
            warn!("PLIC supervisor context for affinity CPU {cpu_id} is not found");
            return None;
        }

        let was_enabled = self.enabled_by_source[source.get() as usize];
        self.disable_source_contexts(source);
        self.affinity_by_source[source.get() as usize] = affinity;
        if was_enabled {
            for context in self.contexts_for_source(source) {
                self.inner.enable(source, context);
            }
        }
        Some(())
    }

    fn contexts_for_source(&self, source: NonZeroU32) -> Vec<usize> {
        match self.affinity_by_source[source.get() as usize] {
            crate::irq::IrqAffinity::Any => {
                self.context_by_cpu.iter().filter_map(|ctx| *ctx).collect()
            }
            crate::irq::IrqAffinity::Fixed { cpu_id } => self
                .context_by_cpu
                .get(cpu_id)
                .and_then(|ctx| *ctx)
                .into_iter()
                .collect(),
        }
    }
}

fn current_context(context_by_cpu: &[Option<usize>]) -> Option<usize> {
    let cpu_idx = crate::cpu::current_cpu_idx()?;
    context_by_cpu.get(cpu_idx).and_then(|ctx| *ctx)
}

fn warn_missing_current_context() {
    if let Some(cpu_idx) = crate::cpu::current_cpu_idx() {
        warn!("PLIC supervisor context for logical CPU {cpu_idx} is not found");
    } else {
        warn!("PLIC supervisor context for current logical CPU is not found");
    }
}

pub fn source_from_hwirq(
    domain: crate::irq::IrqDomainId,
    hwirq: rdif_intc::HwIrq,
) -> Result<usize, crate::irq::IrqError> {
    with_plic(domain, "validating PLIC hardware IRQ", |plic| {
        plic.source_from_hwirq(hwirq)
    })
    .ok_or(crate::irq::IrqError::Controller)?
}

impl DriverGeneric for RiscvPlic {
    fn name(&self) -> &str {
        "RISC-V PLIC"
    }
}

impl Interface for RiscvPlic {
    fn translate_fdt(
        &self,
        irq_prop: &[u32],
    ) -> Result<rdif_intc::ControllerIrqTranslation, rdif_intc::IrqError> {
        let Some(source) = irq_prop.first().copied() else {
            warn!("empty PLIC interrupt specifier");
            return Err(rdif_intc::IrqError::InvalidIrq);
        };
        Ok(rdif_intc::ControllerIrqTranslation::new(
            self.hwirq_from_source(source as usize)?,
        ))
    }

    fn set_enabled(
        &mut self,
        hwirq: rdif_intc::HwIrq,
        enabled: bool,
    ) -> Result<(), rdif_intc::IrqError> {
        let source = NonZeroU32::new(self.source_from_hwirq(hwirq)? as u32)
            .ok_or(rdif_intc::IrqError::InvalidIrq)?;
        if enabled {
            self.enable_source(source)
        } else {
            self.disable_source(source)
        }
    }
}
