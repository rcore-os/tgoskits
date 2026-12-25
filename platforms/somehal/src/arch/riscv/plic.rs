use alloc::{format, vec, vec::Vec};
use core::{num::NonZeroU32, ptr::NonNull};

use ax_riscv_plic::{PLICRegs, Plic, PlicIrqHandler};
use rdif_intc::Interface;
use rdrive::{
    DriverGeneric, Phandle, module_driver,
    probe::OnProbeError,
    register::{FdtInfo, ProbeFdt},
};

use super::irq::{ExternalIrqBackend, external_backend, install_backend};
use crate::{
    common::ioremap,
    irq::{IrqDomainId, IrqError, IrqId},
    irq_routing::{riscv_plic_hwirq_from_source, riscv_source_from_plic_hwirq},
};

const SUPERVISOR_EXTERNAL_INTERRUPT: u32 = 9;
const DEFAULT_PRIORITY: u32 = 1;
const DEFAULT_PLIC_SIZE: usize = 0x400_0000;

const MAX_PLIC_SOURCES: usize = 1023;
const MAX_PLIC_CONTEXTS: usize = 15872;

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

pub(super) fn irq_set_affinity(
    irq: IrqId,
    affinity: crate::irq::IrqAffinity,
) -> Result<(), IrqError> {
    let intc = crate::irq::intc_by_domain(irq.domain)?;
    let mut intc = intc.lock().map_err(|_| IrqError::Controller)?;
    let plic = intc.typed_mut::<RiscvPlic>().ok_or(IrqError::Controller)?;
    let source = NonZeroU32::new(irq.hwirq.0).ok_or(IrqError::InvalidIrq)?;
    plic.set_source_affinity(source, affinity)
        .ok_or(IrqError::InvalidIrq)
}

#[derive(Clone, Copy)]
pub(super) struct PlicClaim {
    handler: &'static RiscvPlicIrqHandler,
    context: usize,
    source: NonZeroU32,
}

impl PlicClaim {
    pub(super) const fn into_parts(self) -> (usize, NonZeroU32) {
        (self.context, self.source)
    }

    pub(super) fn complete(self) {
        self.handler.inner.complete(self.context, self.source);
    }
}

fn probe_plic(probe: ProbeFdt<'_>) -> Result<(), OnProbeError> {
    let (info, dev) = probe.into_parts();
    let contexts = parse_supervisor_contexts(&info)?;
    let Some(last_context) = contexts.iter().flatten().copied().max() else {
        // A machine-only PLIC has no context this backend may touch.
        return Ok(());
    };
    let reg = info
        .node
        .regs()
        .into_iter()
        .next()
        .ok_or_else(|| OnProbeError::other(format!("[{}] has no reg", info.node.name())))?;
    let size = reg.size.unwrap_or(DEFAULT_PLIC_SIZE as u64);
    let required_size = (0x20_0000 + last_context * 0x1000 + 8) as u64;
    if size < required_size || reg.address & 3 != 0 || reg.address.checked_add(size).is_none() {
        return Err(OnProbeError::other(
            "PLIC register window does not cover its supervisor contexts",
        ));
    }
    let ndev = match info.node.as_node().get_property("riscv,ndev") {
        Some(property) => property
            .get_u32()
            .map(|count| count as usize)
            .filter(|count| (1..=MAX_PLIC_SOURCES).contains(count))
            .ok_or_else(|| OnProbeError::other("PLIC source count must be between 1 and 1023"))?,
        None => MAX_PLIC_SOURCES,
    };
    let size = usize::try_from(size)
        .map_err(|_| OnProbeError::other("PLIC register window exceeds usize"))?;
    install_backend(|| {
        let mmio = ioremap(reg.address, size)
            .map_err(|err| OnProbeError::other(format!("failed to map PLIC: {err:?}")))?;
        let base = NonNull::new(mmio.as_ptr().cast::<PLICRegs>())
            .ok_or_else(|| OnProbeError::other("PLIC MMIO mapping is null"))?;
        let domain = crate::irq::alloc_irq_domain(
            dev.descriptor.device_id(),
            crate::irq::IrqDomainKind::RiscvPlic,
        )
        .map_err(|err| OnProbeError::other(format!("failed to register PLIC domain: {err:?}")))?;
        // SAFETY: the selected PLIC owns its aligned MMIO mapping, which covers
        // the validated sources and the supervisor contexts used by this driver.
        let mut plic = unsafe { Plic::new(base) };
        plic.disable_all_sources(ndev);
        for context in contexts.iter().flatten() {
            plic.disable_context_sources(*context);
        }
        let handler = RiscvPlicIrqHandler {
            inner: plic.irq_handler(),
            domain,
            context_by_cpu: contexts.clone(),
            sources: ndev,
        };
        dev.register(rdif_intc::Intc::new(
            domain,
            RiscvPlic {
                inner: plic,
                context_by_cpu: contexts,
                affinity_by_source: vec![crate::irq::IrqAffinity::Any; ndev + 1],
                enabled_by_source: vec![false; ndev + 1],
                sources: ndev,
            },
        ));
        Ok(ExternalIrqBackend::Plic(handler))
    })
}

fn parse_supervisor_contexts(info: &FdtInfo<'_>) -> Result<Vec<Option<usize>>, OnProbeError> {
    let mut contexts = vec![None; someboot::smp::cpu_count()];
    let Some(prop) = info.node.as_node().get_property("interrupts-extended") else {
        return Ok(contexts);
    };
    if prop.data.len() % 8 != 0 {
        return Err(OnProbeError::other("invalid PLIC interrupts-extended"));
    }
    let mut reader = prop.as_reader();
    let mut context = 0;
    while let (Some(phandle), Some(interrupt)) = (reader.read_u32(), reader.read_u32()) {
        if interrupt == SUPERVISOR_EXTERNAL_INTERRUPT {
            if context >= MAX_PLIC_CONTEXTS {
                return Err(OnProbeError::other(
                    "PLIC supervisor context exceeds hardware limit",
                ));
            }
            let hart = super::cpu_hart_from_intc(info, Phandle::from(phandle))?;
            if let Some(cpu_idx) = someboot::smp::cpu_id_to_idx(hart)
                && contexts[cpu_idx].replace(context).is_some()
            {
                return Err(OnProbeError::other(
                    "duplicate PLIC supervisor context for one CPU",
                ));
            }
        }
        context += 1;
    }
    Ok(contexts)
}

struct RiscvPlic {
    inner: Plic,
    context_by_cpu: Vec<Option<usize>>,
    affinity_by_source: Vec<crate::irq::IrqAffinity>,
    enabled_by_source: Vec<bool>,
    sources: usize,
}

pub(super) struct RiscvPlicIrqHandler {
    inner: PlicIrqHandler,
    domain: IrqDomainId,
    context_by_cpu: Vec<Option<usize>>,
    sources: usize,
}

impl RiscvPlicIrqHandler {
    pub(super) fn domain(&self) -> IrqDomainId {
        self.domain
    }

    pub(super) fn validate_hwirq(&self, hwirq: rdif_intc::HwIrq) -> Result<(), IrqError> {
        riscv_source_from_plic_hwirq(hwirq, self.sources).map(|_| ())
    }

    pub(super) fn init_context(&self, cpu_idx: usize) -> bool {
        let Some(context) = self.context_by_cpu.get(cpu_idx).copied().flatten() else {
            warn!("PLIC supervisor context for logical CPU {cpu_idx} is not found");
            return false;
        };
        self.inner.init_by_context(context);
        trace!("PLIC context {context} initialized");
        true
    }

    pub(super) fn claim_current(&'static self) -> Option<PlicClaim> {
        let Some(context) = current_context(&self.context_by_cpu) else {
            warn_missing_current_context();
            return None;
        };
        let Some(source) = self.inner.claim(context) else {
            debug!("Spurious external IRQ");
            return None;
        };
        Some(PlicClaim {
            handler: self,
            context,
            source,
        })
    }
}

pub(super) fn complete_deferred_claim(context: usize, source: NonZeroU32) -> bool {
    let Some(ExternalIrqBackend::Plic(handler)) = external_backend() else {
        warn!("RISC-V PLIC IRQ handler is not registered when completing a deferred claim");
        return false;
    };
    PlicClaim {
        handler,
        context,
        source,
    }
    .complete();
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
        let current = current_context(&self.context_by_cpu);
        for context in self.contexts_for_source(source) {
            self.inner.enable(source, context);
        }
        if current.is_none() {
            warn_missing_current_context();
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
