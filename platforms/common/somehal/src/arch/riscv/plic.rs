use alloc::{format, sync::Arc, vec, vec::Vec};
use core::{
    num::NonZeroU32,
    sync::atomic::{AtomicBool, Ordering},
};

use ax_lazyinit::OnceLock;
use ax_riscv_plic::{Plic, PlicPort};
use ax_sync::RawSpinLock;
use rdif_intc::Interface;
use rdrive::{
    DriverGeneric, Phandle, module_driver,
    probe::OnProbeError,
    register::{FdtInfo, ProbeFdt},
};

use super::irq::{ExternalIrqBackend, external_backend, install_backend};
use crate::{
    common::ioremap_owned,
    cpu::current_cpu_idx,
    irq::{
        CpuBootRole, HwIrq, IrqDomainId, IrqDomainKind, IrqError, IrqId, endpoint::CpuEndpoints,
    },
    irq_routing::{
        PLIC_SOURCE_ID_MAX, PlicContextId, PlicContextPlan, PlicSourceCount, PlicTopologyError,
        parse_interrupt_pairs, plan_plic_contexts, riscv_plic_hwirq_from_source,
        riscv_source_from_plic_hwirq,
    },
    riscv_plic::{Gate, SourceConfig},
};

const DEFAULT_PLIC_SIZE: usize = ax_riscv_plic::REGISTERS_SIZE;

/// Frozen logical-CPU to PLIC endpoint mapping.
///
/// Published once after all PreKernel PLIC probes complete. Hard-IRQ entry
/// reads this table with one current-CPU lookup and never queries rdrive or
/// the domain registry.
static CPU_ENDPOINTS: OnceLock<CpuEndpoints<PlicEndpoint>> = OnceLock::new();

/// PLIC instances collected during the synchronous PreKernel probe stage.
///
/// The probe stage is single-threaded; this lock only separates individual
/// probe callbacks from the final collect. It is never used from IRQ context.
static PLIC_INSTANCES: RawSpinLock<Vec<PlicInstance>> = RawSpinLock::new(Vec::new());

/// Set once the boot topology has been finalized, so a late static root is
/// rejected before it maps or modifies controller registers.
static PLIC_PROBES_SEALED: AtomicBool = AtomicBool::new(false);

/// Set when boot topology construction fails. A retry must not turn the same
/// failure into an empty successful publication.
static PLIC_TOPOLOGY_FAILED: AtomicBool = AtomicBool::new(false);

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

/// The device and frozen endpoints share this single mapping lease. The
/// driver is dropped first, before its register window can be unmapped.
struct MappedPlic {
    port: PlicPort<Gate>,
    mapping: mmio_api::Mmio,
}

/// One probed PLIC instance: controller identity, stable register port and the
/// single immutable CPU-to-context truth used to derive endpoints.
struct PlicInstance {
    domain: IrqDomainId,
    controller: Arc<MappedPlic>,
    contexts: Arc<CpuEndpoints<PlicContextId>>,
}

/// One frozen route entry for a logical CPU.
struct PlicEndpoint {
    domain: IrqDomainId,
    controller: Arc<MappedPlic>,
    context: PlicContextId,
}

impl PlicEndpoint {
    // The frozen table retains the Arc (and mapping) for the entire lifetime
    // of the kernel, including claims transferred to a guest completion slot.
    fn claim(&'static self) -> Option<PlicClaim> {
        match self.controller.port.claim(self.context) {
            Ok(inner) => Some(PlicClaim {
                domain: self.domain,
                inner: inner?,
            }),
            Err(error) => {
                warn!(
                    "PLIC {:?} context {} rejected claim: {error:?}",
                    self.domain,
                    self.context.ordinal()
                );
                None
            }
        }
    }
}

/// The domain supplies host identity. The driver owns the exact completion
/// obligation, even if the logical route changes during dispatch.
pub(crate) struct PlicClaim {
    domain: IrqDomainId,
    inner: ax_riscv_plic::PlicClaim<'static, Gate>,
}

impl PlicClaim {
    pub(crate) fn id(&self) -> IrqId {
        IrqId::new(self.domain, HwIrq(self.inner.source().get()))
    }

    pub(super) fn complete_host(self) {
        let irq = self.id();
        if let Err(error) = self.inner.complete_or_defer() {
            // The port has retained the claim and released its source gate.
            warn!("PLIC {irq:?} completion deferred until source recovery: {error:?}");
        }
    }

    #[cfg(target_arch = "riscv64")]
    pub(crate) fn try_complete(self) -> Result<(), Self> {
        self.inner.try_complete().map_err(|inner| Self {
            domain: self.domain,
            inner,
        })
    }
}

pub(super) fn claim_external_irq() -> Option<PlicClaim> {
    let cpu_idx = current_cpu_idx()?;
    let endpoint = CPU_ENDPOINTS.get()?.get(cpu_idx)?;
    endpoint.claim()
}

pub(super) fn init_cpu(cpu_idx: usize, role: CpuBootRole) -> Result<bool, IrqError> {
    let endpoints = CPU_ENDPOINTS.get().ok_or(IrqError::Controller)?;
    let Some(endpoint) = endpoints.get(cpu_idx) else {
        return match role {
            CpuBootRole::Primary => Err(IrqError::Controller),
            CpuBootRole::Secondary => Ok(false),
        };
    };
    endpoint
        .controller
        .port
        .init_context(endpoint.context)
        .map_err(|_| IrqError::Controller)?;
    Ok(true)
}

/// Finalizes the PLIC boot topology after all PreKernel probes completed.
///
/// The probe stage is synchronous and single-threaded, so the collected
/// instances are consumed exactly once. A topology with PLIC instances but no
/// endpoint for the primary CPU is rejected before publication and before
/// SEXT is enabled.
pub(super) fn finalize_boot_irq_topology(primary_cpu: usize) -> Result<(), IrqError> {
    PLIC_PROBES_SEALED.store(true, Ordering::Release);
    if !matches!(external_backend(), Some(ExternalIrqBackend::Plic)) {
        return Ok(());
    }
    if PLIC_TOPOLOGY_FAILED.load(Ordering::Acquire) {
        return Err(IrqError::Controller);
    }
    if CPU_ENDPOINTS.get().is_some() {
        return Ok(());
    }

    let result = (|| {
        let instances = core::mem::take(&mut *PLIC_INSTANCES.lock_irqsave());
        let endpoints = build_endpoints(&instances, primary_cpu)?;
        CPU_ENDPOINTS.call_once(|| endpoints);
        Ok(())
    })();
    if result.is_err() {
        PLIC_TOPOLOGY_FAILED.store(true, Ordering::Release);
    }
    result
}

fn build_endpoints(
    instances: &[PlicInstance],
    primary_cpu: usize,
) -> Result<CpuEndpoints<PlicEndpoint>, IrqError> {
    crate::irq::build_cpu_endpoints(
        someboot::smp::cpu_count(),
        primary_cpu,
        instances.iter().flat_map(|instance| {
            instance.contexts.iter().map(move |(cpu, context)| {
                (
                    cpu,
                    PlicEndpoint {
                        domain: instance.domain,
                        controller: Arc::clone(&instance.controller),
                        context: *context,
                    },
                )
            })
        }),
    )
}

fn probe_plic(probe: ProbeFdt<'_>) -> Result<(), OnProbeError> {
    // A machine-only PLIC belongs to firmware. Do not publish a supervisor
    // backend or touch its priority registers. Parse the context list once.
    let Some(plan) = parse_context_plan(probe.info())? else {
        return Ok(());
    };
    if matches!(external_backend(), Some(ExternalIrqBackend::Plic)) {
        return register_plic(probe, plan);
    }
    install_backend(|| {
        register_plic(probe, plan)?;
        Ok(ExternalIrqBackend::Plic)
    })
}

fn register_plic(probe: ProbeFdt<'_>, plan: PlicContextPlan) -> Result<(), OnProbeError> {
    let (info, dev) = probe.into_parts();
    if PLIC_PROBES_SEALED.load(Ordering::Acquire) {
        return Err(OnProbeError::other(format!(
            "[{}] PLIC probing is closed before any register access",
            info.node.name()
        )));
    }

    let reg = info
        .node
        .regs()
        .into_iter()
        .next()
        .ok_or_else(|| OnProbeError::other(format!("[{}] has no reg", info.node.name())))?;
    let declared_size = reg.size.unwrap_or(DEFAULT_PLIC_SIZE as u64);
    let mapping_size = usize::try_from(declared_size).map_err(|_| {
        OnProbeError::other(format!(
            "[{}] PLIC reg size {declared_size:#x} does not fit usize",
            info.node.name()
        ))
    })?;
    // Probes run synchronously. Reject aliases before a second node can
    // reset an active controller or give it a second set of gates.
    if !crate::irq_routing::valid_plic_window(
        reg.address,
        mapping_size,
        PLIC_INSTANCES.lock_irqsave().iter().map(|instance| {
            let mapping = &instance.controller.mapping;
            (mapping.phys_addr().as_usize() as u64, mapping.size())
        }),
    ) {
        return Err(OnProbeError::other(format!(
            "[{}] invalid or overlapping PLIC reg window",
            info.node.name()
        )));
    }

    let ndev = match info.node.as_node().get_property("riscv,ndev") {
        Some(property) => property.get_u32().ok_or_else(|| {
            OnProbeError::other(format!(
                "[{}] riscv,ndev is not a single u32",
                info.node.name()
            ))
        })?,
        None => PLIC_SOURCE_ID_MAX as u32,
    };
    let source_count = PlicSourceCount::new(ndev)
        .map_err(|error| OnProbeError::other(format!("[{}] {error}", info.node.name())))?;
    let max_context = plan.max_bound_context().map(PlicContextId::ordinal);

    let required = ax_riscv_plic::required_mapping_size(source_count.max_source_id(), max_context)
        .map_err(|error| {
            OnProbeError::other(format!(
                "[{}] invalid PLIC capacity: {error:?}",
                info.node.name()
            ))
        })?;
    if mapping_size < required {
        return Err(OnProbeError::other(format!(
            "[{}] PLIC MMIO window {mapping_size:#x} does not cover the required {required:#x} \
             bytes",
            info.node.name()
        )));
    }

    let mapping = ioremap_owned(reg.address, mapping_size)
        .map_err(|error| OnProbeError::other(format!("failed to map PLIC: {error:?}")))?;
    // SAFETY: The aligned, non-overlapping window covers the declared
    // sources and owned supervisor contexts. The sole handle moves into
    // MappedPlic with its mapping before publication to any CPU.
    let plic = unsafe { Plic::new(mapping.as_nonnull_ptr(), mapping.size()) };
    let sources = source_count.max_source_id();
    let port = plic
        .into_port(sources, plan.contexts().iter().map(|(_, id)| *id), || {
            Gate(RawSpinLock::new_initialized(()))
        })
        .map_err(|error| {
            OnProbeError::other(format!(
                "[{}] failed to initialize PLIC: {error:?}",
                info.node.name()
            ))
        })?;
    let controller = Arc::new(MappedPlic { port, mapping });

    let domain =
        crate::irq::register_root(dev.descriptor.device_id(), IrqDomainKind::RiscvPlic, None)
            .map_err(|error| {
                OnProbeError::other(format!(
                    "[{}] failed to register PLIC domain: {error:?}",
                    info.node.name()
                ))
            })?;

    let contexts = Arc::new(plan.into_contexts());
    let plic = RiscvPlic {
        controller: Arc::clone(&controller),
        contexts: Arc::clone(&contexts),
        config: vec![SourceConfig::default(); sources],
    };
    info!(
        "RISC-V PLIC {} registered as {domain:?} with CPU contexts {:?}",
        info.node.name(),
        contexts
    );
    dev.register(rdif_intc::Intc::new(domain, plic));
    PLIC_INSTANCES.lock_irqsave().push(PlicInstance {
        domain,
        controller,
        contexts,
    });
    Ok(())
}

fn parse_context_plan(info: &FdtInfo<'_>) -> Result<Option<PlicContextPlan>, OnProbeError> {
    let cpu_capacity = someboot::smp::cpu_count();
    let pairs = match info.node.as_node().get_property("interrupts-extended") {
        Some(property) => parse_interrupt_pairs(&property.data)
            .map_err(|error| OnProbeError::other(format!("[{}] {error}", info.node.name())))?,
        None => return Err(OnProbeError::other("PLIC has no interrupts-extended")),
    };
    if pairs.is_empty() {
        return Err(OnProbeError::other("PLIC has an empty context list"));
    }
    match plan_plic_contexts(pairs, cpu_capacity, |phandle| {
        resolve_cpu_phandle(info, phandle)
    }) {
        Ok(plan) => Ok(Some(plan)),
        Err(PlicTopologyError::NoSupervisorContext) => Ok(None),
        Err(error) => Err(OnProbeError::other(format!(
            "[{}] {error}",
            info.node.name()
        ))),
    }
}

/// Resolves one `interrupts-extended` phandle to a logical CPU.
///
/// `Ok(None)` means the phandle describes a valid CPU interrupt controller
/// whose CPU is not part of this boot's logical CPU set. Unknown phandles and
/// references that do not belong to a CPU are hard topology errors.
fn resolve_cpu_phandle(
    info: &FdtInfo<'_>,
    phandle: u32,
) -> Result<Option<usize>, PlicTopologyError> {
    let intc = info
        .get_by_phandle(Phandle::from(phandle))
        .ok_or(PlicTopologyError::UnknownPhandle { phandle })?;
    let hart_id = super::cpu_hart_from_intc(intc)
        .map_err(|_| PlicTopologyError::NonCpuInterruptController { phandle })?;
    Ok(someboot::smp::cpu_id_to_idx(hart_id))
}

pub(super) struct RiscvPlic {
    controller: Arc<MappedPlic>,
    contexts: Arc<CpuEndpoints<PlicContextId>>,
    config: Vec<SourceConfig>,
}

impl RiscvPlic {
    pub(super) fn config_mut(&mut self, hwirq: HwIrq) -> Result<&mut SourceConfig, IrqError> {
        let source = self.source_from_hwirq(hwirq)?;
        self.controller
            .port
            .retry_completion(source)
            .map_err(|_| IrqError::Controller)?;
        Ok(&mut self.config[source.get() as usize - 1])
    }

    #[cfg(target_arch = "riscv64")]
    pub(super) fn activate_guest(
        &mut self,
        routes: &[rdif_intc::IrqTranslation],
        cpu: crate::irq::CpuId,
        usage: rdif_intc::GuestIrqUse,
    ) -> Result<(), IrqError> {
        let context = *self.contexts.get(cpu.0).ok_or(IrqError::InvalidCpu)?;
        let port = &self.controller.port;
        let mut seen = [0u64; ax_riscv_plic::SOURCE_COUNT.div_ceil(64)];
        for route in routes {
            if route.trigger.is_some() {
                return Err(IrqError::Unsupported);
            }
            let source = self.source_from_hwirq(route.id.hwirq)?;
            let index = source.get() as usize - 1;
            let bit = 1 << (index % 64);
            if seen[index / 64] & bit != 0 {
                return Err(IrqError::InvalidIrq);
            }
            seen[index / 64] |= bit;
            self.config[index].check_reserved()?;
            port.validate_configuration(source, &[context])
                .map_err(|_| IrqError::Controller)?;
        }

        // A rejected MMIO write leaves only the attempted prefix in
        // Activating. Its leases will mask and drain it before unbinding.
        for route in routes {
            let source = NonZeroU32::new(route.id.hwirq.0).expect("validated PLIC source");
            self.config[source.get() as usize - 1].activate_guest(port, source, context)?;
        }
        for route in routes {
            self.config[route.id.hwirq.0 as usize - 1].commit_guest(usage);
        }
        Ok(())
    }

    #[cfg(target_arch = "riscv64")]
    pub(super) fn mask_guest(&mut self, hwirq: HwIrq) -> Result<(), IrqError> {
        let source = self.source_from_hwirq(hwirq)?;
        self.config[source.get() as usize - 1].mask_guest(&self.controller.port, source)
    }

    fn source_from_hwirq(&self, hwirq: rdif_intc::HwIrq) -> Result<NonZeroU32, IrqError> {
        riscv_source_from_plic_hwirq(hwirq, self.controller.port.source_count())?;
        NonZeroU32::new(hwirq.0).ok_or(IrqError::InvalidIrq)
    }
}

impl DriverGeneric for RiscvPlic {
    fn name(&self) -> &str {
        "RISC-V PLIC"
    }
}

impl Interface for RiscvPlic {
    fn validate_irq(&self, hwirq: rdif_intc::HwIrq) -> Result<(), rdif_intc::IrqError> {
        self.source_from_hwirq(hwirq).map(|_| ())
    }

    fn configure(&mut self, route: &rdif_intc::IrqTranslation) -> Result<(), IrqError> {
        self.config_mut(route.id.hwirq)?.configure_host()
    }

    fn reachable_cpus(&self, hwirq: HwIrq) -> Result<rdif_intc::CpuMask, IrqError> {
        let source = self.source_from_hwirq(hwirq)?;
        self.config[source.get() as usize - 1].check_host()?;
        self.contexts.bound_cpus()
    }

    fn global_state(&self, hwirq: HwIrq) -> Result<rdif_intc::IrqLineState, IrqError> {
        let source = self.source_from_hwirq(hwirq)?;
        let state = self.config[source.get() as usize - 1].snapshot(&self.contexts)?;
        // A temporary priority of zero is not the last committed route.
        self.controller
            .port
            .retry_completion(source)
            .map_err(|_| IrqError::Controller)?;
        Ok(state)
    }

    fn set_affinity(
        &mut self,
        hwirq: rdif_intc::HwIrq,
        affinity: rdif_intc::IrqAffinity,
    ) -> Result<(), rdif_intc::IrqError> {
        let source = self.source_from_hwirq(hwirq)?;
        self.config[source.get() as usize - 1].set_affinity(
            &self.controller.port,
            source,
            &self.contexts,
            affinity,
        )
    }

    fn translate_fdt(
        &self,
        irq_prop: &[u32],
    ) -> Result<rdif_intc::ControllerIrqTranslation, rdif_intc::IrqError> {
        let Some(source) = irq_prop.first().copied() else {
            warn!("empty PLIC interrupt specifier");
            return Err(rdif_intc::IrqError::InvalidIrq);
        };
        Ok(rdif_intc::ControllerIrqTranslation::new(
            riscv_plic_hwirq_from_source(source as usize, self.controller.port.source_count())?,
        ))
    }

    fn set_enabled(
        &mut self,
        hwirq: rdif_intc::HwIrq,
        enabled: bool,
    ) -> Result<(), rdif_intc::IrqError> {
        let source = self.source_from_hwirq(hwirq)?;
        self.config[source.get() as usize - 1].set_enabled(&self.controller.port, source, enabled)
    }
}
