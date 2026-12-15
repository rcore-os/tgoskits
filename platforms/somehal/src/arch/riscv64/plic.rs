use alloc::{format, sync::Arc, vec, vec::Vec};
use core::{
    num::NonZeroU32,
    sync::atomic::{AtomicBool, Ordering},
};

use ax_lazyinit::OnceLock;
use ax_riscv_plic::{Plic, PlicError, PlicIrqHandler};
use ax_sync::RawSpinLock;
use rdif_intc::Interface;
use rdrive::{
    DriverGeneric, Phandle, module_driver,
    probe::OnProbeError,
    register::{FdtInfo, ProbeFdt},
};

use super::{
    irq::{ExternalIrqBackend, external_backend, install_backend},
    plic_control::{PlicControl, PlicGates, PlicRegisters},
};
use crate::{
    common::ioremap_owned,
    cpu::current_cpu_idx,
    irq::{
        CpuBootRole, HwIrq, IrqAffinity, IrqDomainId, IrqDomainKind, IrqError, IrqId,
        endpoint::{CpuEndpoints, CpuEndpointsBuilder},
    },
    irq_routing::{
        PLIC_SOURCE_ID_MAX, PlicContextId, PlicContextPlan, PlicSourceCount, PlicTopologyError,
        parse_interrupt_pairs, plan_plic_contexts, riscv_plic_hwirq_from_source,
        riscv_source_from_plic_hwirq,
    },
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

/// A stable, immutable register capability for one PLIC instance.
///
/// The instance, frozen CPU endpoints and completion tokens share this port.
/// It owns the MMIO mapping lease so the mapping cannot be released while a
/// claim still needs to complete. Control transactions and completion run
/// through one gate set, so a routing change and a completion of the same
/// source are never interleaved.
struct PlicRegisterPort {
    handler: PlicIrqHandler,
    sources: usize,
    gates: PlicGates,
    _mapping: mmio_api::Mmio,
}

impl PlicRegisterPort {
    /// Completes one real claim through the shared register port.
    fn complete_claim(&self, context: PlicContextId, source: NonZeroU32) -> bool {
        let Ok(gate) = self.gates.lock_source(self, source) else {
            warn!(
                "refuse to complete out-of-range PLIC source {} in context {}",
                source.get(),
                context.ordinal()
            );
            return false;
        };
        gate.complete(context.ordinal());
        true
    }
}

impl PlicRegisters for PlicRegisterPort {
    fn source_count(&self) -> usize {
        self.sources
    }

    fn set_priority(&self, source: NonZeroU32, value: u32) {
        self.handler
            .set_priority(source, value)
            .expect("validated PLIC priority write");
    }

    fn priority(&self, source: NonZeroU32) -> u32 {
        self.handler
            .get_priority(source)
            .expect("validated PLIC priority read")
    }

    fn enable(&self, source: NonZeroU32, context: usize) {
        self.handler
            .enable(source, context)
            .expect("validated PLIC enable write");
    }

    fn disable(&self, source: NonZeroU32, context: usize) {
        self.handler
            .disable(source, context)
            .expect("validated PLIC disable write");
    }

    fn is_enabled(&self, source: NonZeroU32, context: usize) -> bool {
        self.handler
            .is_enabled(source, context)
            .expect("validated PLIC enable read")
    }

    fn complete(&self, source: NonZeroU32, context: usize) {
        self.handler
            .complete(context, source)
            .expect("validated PLIC completion write");
    }
}

/// One probed PLIC instance: controller identity, stable register port and the
/// single immutable CPU-to-context truth used to derive endpoints.
struct PlicInstance {
    domain: IrqDomainId,
    register_port: Arc<PlicRegisterPort>,
    contexts: Arc<CpuEndpoints<PlicContextId>>,
}

/// One frozen route entry for a logical CPU.
struct PlicEndpoint {
    domain: IrqDomainId,
    register_port: Arc<PlicRegisterPort>,
    context: PlicContextId,
}

impl PlicEndpoint {
    fn claim(&self) -> Option<PlicClaim> {
        let source = match self.register_port.handler.claim(self.context.ordinal()) {
            Ok(source) => source?,
            Err(error) => {
                warn!(
                    "failed to claim PLIC context {}: {error:?}",
                    self.context.ordinal()
                );
                return None;
            }
        };
        if source.get() as usize > self.register_port.sources {
            warn!(
                "PLIC context {} claimed source {} outside riscv,ndev {}",
                self.context.ordinal(),
                source.get(),
                self.register_port.sources
            );
            // Complete the unexpected claim in its original context so the
            // gateway cannot remain claimed after the line is rejected.
            if let Err(error) = self
                .register_port
                .handler
                .complete(self.context.ordinal(), source)
            {
                warn!(
                    "failed to complete rejected PLIC source {} in context {}: {error:?}",
                    source.get(),
                    self.context.ordinal()
                );
            }
            return None;
        }
        Some(PlicClaim {
            domain: self.domain,
            register_port: Arc::clone(&self.register_port),
            context: self.context,
            source,
            completed: false,
        })
    }

    fn init_context(&self) -> Result<(), PlicError> {
        self.register_port
            .handler
            .init_by_context(self.context.ordinal())
    }
}

/// One in-flight external IRQ transaction.
///
/// The token owns the original controller identity, context and source, and
/// completes through the port it was claimed from. It never re-queries the
/// current CPU or the domain registry.
pub(crate) struct PlicClaim {
    domain: IrqDomainId,
    register_port: Arc<PlicRegisterPort>,
    context: PlicContextId,
    source: NonZeroU32,
    completed: bool,
}

impl PlicClaim {
    /// Returns the complete host identity of the claimed transaction.
    pub(crate) fn id(&self) -> IrqId {
        IrqId::new(self.domain, HwIrq(self.source.get()))
    }

    /// Attempts the hardware completion without losing the claim owner.
    ///
    /// On failure the claim is returned so a platform slot can keep it for a
    /// retry instead of publishing an empty completion state. Dropping the
    /// returned claim performs one best-effort completion through `Drop`.
    pub(crate) fn try_complete(mut self) -> Result<(), Self> {
        if self.register_port.complete_claim(self.context, self.source) {
            self.completed = true;
            Ok(())
        } else {
            Err(self)
        }
    }
}

impl Drop for PlicClaim {
    fn drop(&mut self) {
        if !self.completed {
            self.register_port.complete_claim(self.context, self.source);
        }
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
        return Ok(false);
    };
    // The primary context was prepared before the endpoint table was published.
    if role == CpuBootRole::Secondary {
        endpoint.init_context().map_err(|_| IrqError::Controller)?;
    }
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
        if let Some(endpoint) = endpoints.get(primary_cpu) {
            // Context preparation can fail before publication; SEXT must not
            // be enabled with a partially initialized context.
            endpoint.init_context().map_err(|_| IrqError::Controller)?;
        }
        CPU_ENDPOINTS
            .get_or_try_init(|| Ok(endpoints))
            .map_err(|_: IrqError| IrqError::Controller)?;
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
    let mut builder = CpuEndpointsBuilder::new(someboot::smp::cpu_count());
    for instance in instances {
        for (cpu_idx, context) in instance.contexts.iter() {
            builder
                .bind(
                    cpu_idx,
                    PlicEndpoint {
                        domain: instance.domain,
                        register_port: Arc::clone(&instance.register_port),
                        context: *context,
                    },
                )
                .map_err(|error| {
                    warn!("PLIC endpoint topology conflict for logical CPU {cpu_idx}: {error:?}");
                    IrqError::Busy
                })?;
        }
    }
    let endpoints = builder.freeze();

    if !endpoints.has_bound() {
        warn!("RISC-V PLIC topology has no supervisor context for any logical CPU");
        return Err(IrqError::Controller);
    }
    if endpoints.get(primary_cpu).is_none() {
        warn!("RISC-V PLIC topology has no supervisor context for the primary CPU {primary_cpu}");
        return Err(IrqError::Controller);
    }
    Ok(endpoints)
}

fn probe_plic(probe: ProbeFdt<'_>) -> Result<(), OnProbeError> {
    if matches!(external_backend(), Some(ExternalIrqBackend::Plic)) {
        return register_plic(probe);
    }
    install_backend(|| {
        register_plic(probe)?;
        Ok(ExternalIrqBackend::Plic)
    })
}

fn register_plic(probe: ProbeFdt<'_>) -> Result<(), OnProbeError> {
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
    if !crate::irq_routing::valid_plic_window(reg.address, mapping_size) {
        return Err(OnProbeError::other(format!(
            "[{}] invalid PLIC reg window",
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
    let plan = parse_context_plan(&info)?;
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

    let mmio = ioremap_owned(reg.address, mapping_size)
        .map_err(|error| OnProbeError::other(format!("failed to map PLIC: {error:?}")))?;
    // SAFETY: `ioremap_owned` produced a live mapping of `mmio.size()` bytes,
    // with a word-aligned base and space for all bound contexts and sources.
    let handler = unsafe { Plic::new(mmio.as_nonnull_ptr(), mmio.size()) }.irq_handler();

    handler
        .disable_all_sources(source_count.max_source_id())
        .map_err(|error| {
            OnProbeError::other(format!(
                "[{}] failed to clear PLIC priorities: {error:?}",
                info.node.name()
            ))
        })?;
    for context in plan.contexts().iter().filter_map(|context| *context) {
        handler.reset_context(context.ordinal()).map_err(|error| {
            OnProbeError::other(format!(
                "[{}] failed to reset PLIC context {}: {error:?}",
                info.node.name(),
                context.ordinal()
            ))
        })?;
    }

    let domain =
        crate::irq::register_root(dev.descriptor.device_id(), IrqDomainKind::RiscvPlic, None)
            .map_err(|error| {
                OnProbeError::other(format!(
                    "[{}] failed to register PLIC domain: {error:?}",
                    info.node.name()
                ))
            })?;

    let mut builder = CpuEndpointsBuilder::new(plan.cpu_capacity());
    for (cpu_idx, context) in plan.contexts().iter().enumerate() {
        let Some(context) = *context else {
            continue;
        };
        builder.bind(cpu_idx, context).map_err(|error| {
            OnProbeError::other(format!(
                "[{}] failed to bind PLIC context to CPU {cpu_idx}: {error:?}",
                info.node.name()
            ))
        })?;
    }
    let contexts = Arc::new(builder.freeze());
    let sources = source_count.max_source_id();
    let port = Arc::new(PlicRegisterPort {
        handler,
        sources,
        gates: PlicGates::new(sources),
        _mapping: mmio,
    });

    let plic = RiscvPlic {
        port: Arc::clone(&port),
        contexts: Arc::clone(&contexts),
        affinity_by_source: vec![IrqAffinity::Any; source_count.max_source_id() + 1],
        enabled_by_source: vec![false; source_count.max_source_id() + 1],
    };
    info!(
        "RISC-V PLIC {} registered as {domain:?} with CPU contexts {:?}",
        info.node.name(),
        plan.contexts()
    );
    dev.register(rdif_intc::Intc::new(domain, plic));
    PLIC_INSTANCES.lock_irqsave().push(PlicInstance {
        domain,
        register_port: port,
        contexts,
    });
    Ok(())
}

fn parse_context_plan(info: &FdtInfo<'_>) -> Result<PlicContextPlan, OnProbeError> {
    let cpu_capacity = someboot::smp::cpu_count();
    let pairs = match info.node.as_node().get_property("interrupts-extended") {
        Some(property) => parse_interrupt_pairs(&property.data)
            .map_err(|error| OnProbeError::other(format!("[{}] {error}", info.node.name())))?,
        None => Vec::new(),
    };
    plan_plic_contexts(pairs, cpu_capacity, |phandle| {
        resolve_cpu_phandle(info, phandle)
    })
    .map_err(|error| OnProbeError::other(format!("[{}] {error}", info.node.name())))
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

struct RiscvPlic {
    port: Arc<PlicRegisterPort>,
    contexts: Arc<CpuEndpoints<PlicContextId>>,
    affinity_by_source: Vec<IrqAffinity>,
    enabled_by_source: Vec<bool>,
}

impl RiscvPlic {
    fn hwirq_from_source(&self, source: usize) -> Result<rdif_intc::HwIrq, IrqError> {
        riscv_plic_hwirq_from_source(source, self.port.sources)
    }

    fn source_from_hwirq(&self, hwirq: rdif_intc::HwIrq) -> Result<usize, IrqError> {
        riscv_source_from_plic_hwirq(hwirq, self.port.sources)
    }

    /// Builds the shared control transaction view over this instance.
    fn control(&self) -> PlicControl<'_> {
        PlicControl::new(self.port.as_ref(), self.contexts.as_ref(), &self.port.gates)
    }

    /// Enables a source already validated by [`Self::source_from_hwirq`].
    fn enable_source(&mut self, source: NonZeroU32) -> Result<(), IrqError> {
        let source_index = source.get() as usize;
        let affinity = self.affinity_by_source[source_index];
        self.control().enable_source(source, affinity)?;
        self.enabled_by_source[source_index] = true;
        Ok(())
    }

    /// Disables a source already validated by [`Self::source_from_hwirq`].
    fn disable_source(&mut self, source: NonZeroU32) -> Result<(), IrqError> {
        let source_index = source.get() as usize;
        self.control().disable_source(source)?;
        self.enabled_by_source[source_index] = false;
        Ok(())
    }

    /// Moves one source to a new target set without transiently arming it on
    /// both the old and the new routing.
    fn set_source_affinity(
        &mut self,
        source: NonZeroU32,
        affinity: IrqAffinity,
    ) -> Result<(), IrqError> {
        let source_index = source.get() as usize;
        let was_enabled = self.enabled_by_source[source_index];
        self.control()
            .set_source_affinity(source, affinity, was_enabled)?;
        self.affinity_by_source[source_index] = affinity;
        Ok(())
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

    fn set_affinity(
        &mut self,
        hwirq: rdif_intc::HwIrq,
        affinity: rdif_intc::IrqAffinity,
    ) -> Result<(), rdif_intc::IrqError> {
        let source = NonZeroU32::new(self.source_from_hwirq(hwirq)? as u32)
            .ok_or(rdif_intc::IrqError::InvalidIrq)?;
        self.set_source_affinity(source, affinity)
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
