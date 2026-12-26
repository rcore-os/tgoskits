use alloc::{format, vec, vec::Vec};
use core::{num::NonZeroU32, ptr::NonNull};

use ax_riscv_plic::{PLICRegs, Plic, PlicIrqHandler};
use ax_sync::RawSpinLock;
use kernutil::StaticCell;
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
static PLIC_HANDLER: StaticCell<RiscvPlicIrqHandler> = StaticCell::uninit();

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
    let index = plic.source_from_hwirq(irq.hwirq)?;
    plic.handler.check_host_access(index)?;
    plic.set_source_affinity(source, affinity)
        .ok_or(IrqError::InvalidIrq)
}

#[derive(Clone, Copy)]
pub(super) struct PlicClaim {
    handler: &'static RiscvPlicIrqHandler,
    context: usize,
    source: NonZeroU32,
    pub(super) guest_owned: bool,
}

impl PlicClaim {
    pub(super) const fn into_parts(self) -> (usize, NonZeroU32) {
        (self.context, self.source)
    }

    pub(super) fn complete(self) {
        if !self.handler.complete_claim(self) {
            warn!("PLIC completion remains outstanding");
        }
    }
}

#[derive(Clone, Copy, Default)]
#[cfg_attr(not(target_arch = "riscv64"), allow(dead_code))]
struct PlicSourceState {
    #[cfg_attr(not(target_arch = "riscv64"), allow(dead_code))]
    host_actions: usize,
    #[cfg_attr(not(target_arch = "riscv64"), allow(dead_code))]
    guest: GuestSource,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(not(target_arch = "riscv64"), allow(dead_code))]
enum GuestSource {
    #[default]
    Free,
    Active {
        claimed_context: Option<usize>,
    },
    Retired {
        completed_context: Option<usize>,
    },
}

#[cfg_attr(not(target_arch = "riscv64"), allow(dead_code))]
pub(crate) fn claim_host_line(hwirq: rdif_intc::HwIrq) -> Result<(), rdif_intc::IrqError> {
    use crate::irq::IrqError;

    let index = NonZeroU32::new(hwirq.0).ok_or(IrqError::InvalidIrq)?.get() as usize;
    let handler = get_irq_handler().ok_or(IrqError::Controller)?;
    let mut sources = handler.states.lock_irqsave();
    let source = sources.get_mut(index).ok_or(IrqError::InvalidIrq)?;
    if source.guest != GuestSource::Free {
        return Err(IrqError::Busy);
    }
    source.host_actions = source.host_actions.checked_add(1).ok_or(IrqError::Busy)?;
    Ok(())
}

#[cfg_attr(not(target_arch = "riscv64"), allow(dead_code))]
pub(crate) fn release_host_line(hwirq: rdif_intc::HwIrq) {
    let handler = get_irq_handler().expect("reserved host PLIC IRQ has a controller");
    let mut sources = handler.states.lock_irqsave();
    let actions = &mut sources[hwirq.0 as usize].host_actions;
    *actions = actions.checked_sub(1).expect("reserved host PLIC IRQ");
}

#[cfg_attr(not(target_arch = "riscv64"), allow(dead_code))]
pub(super) fn activate_guest_sources(
    sources: &[(u32, Option<rdif_intc::Trigger>)],
    target_cpu: usize,
) -> Result<(), crate::irq::IrqError> {
    use crate::irq::{IrqAffinity, IrqError};

    let handler = get_irq_handler().ok_or(IrqError::Controller)?;
    with_plic("activating guest PLIC sources", |plic| {
        if plic
            .context_by_cpu
            .get(target_cpu)
            .copied()
            .flatten()
            .is_none()
        {
            return Err(IrqError::InvalidCpu);
        }
        {
            // Keep host action reservations stable through the whole batch commit.
            let mut states = handler.states.lock_irqsave();
            let mut seen = [0u64; (MAX_PLIC_SOURCES + 1) / u64::BITS as usize];
            for &(source, trigger) in sources {
                if trigger.is_some() {
                    return Err(IrqError::Unsupported);
                }
                let index = plic.source_from_hwirq(rdif_intc::HwIrq(source))?;
                let word = &mut seen[index / u64::BITS as usize];
                let bit = 1 << (index % u64::BITS as usize);
                if *word & bit != 0 {
                    return Err(IrqError::InvalidIrq);
                }
                *word |= bit;
                let state = &states[index];
                if plic.host_reserved[index]
                    || state.host_actions != 0
                    || state.guest != GuestSource::Free
                {
                    return Err(IrqError::Busy);
                }
            }
            for &(source, _) in sources {
                states[source as usize].guest = GuestSource::Active {
                    claimed_context: None,
                };
            }
        }
        // SAFETY: this fence orders publication of the validated owner and
        // bridge state before the PLIC MMIO writes that allow delivery.
        unsafe { core::arch::asm!("fence w, o", options(nostack)) };
        let affinity = IrqAffinity::Fixed { cpu_id: target_cpu };
        for &(source, _) in sources {
            let source = NonZeroU32::new(source).expect("validated PLIC source");
            plic.set_source_affinity(source, affinity)
                .expect("validated PLIC source and CPU");
            plic.enable_source(source).expect("validated PLIC source");
        }
        // SAFETY: commit context enables before another hart can acquire the
        // controller lock and retire those sources.
        unsafe { core::arch::asm!("fence o, w", options(nostack)) };
        Ok(())
    })
    .ok_or(IrqError::Controller)?
}

#[cfg_attr(not(target_arch = "riscv64"), allow(dead_code))]
pub(super) fn deactivate_guest_source(source: NonZeroU32) -> Result<(), crate::irq::IrqError> {
    use crate::irq::IrqError;

    let handler = get_irq_handler().ok_or(IrqError::Controller)?;
    with_plic("deactivating guest PLIC source", |plic| {
        let index = plic.source_from_hwirq(rdif_intc::HwIrq(source.get()))?;
        let mut states = handler.states.lock_irqsave();
        let guest = &mut states[index].guest;
        let GuestSource::Active { claimed_context } = *guest else {
            return match *guest {
                GuestSource::Free => Err(IrqError::Busy),
                _ => Ok(()),
            };
        };
        if let Some(context) = claimed_context {
            handler.complete_on_context(context, source)?;
        }
        plic.disable_source(source)?;
        // SAFETY: publish the hardware masks before releasing the claim lock.
        unsafe { core::arch::asm!("fence o, w", options(nostack)) };
        *guest = GuestSource::Retired {
            completed_context: claimed_context,
        };
        Ok(())
    })
    .ok_or(IrqError::Controller)?
}

fn get_irq_handler() -> Option<&'static RiscvPlicIrqHandler> {
    match external_backend()? {
        ExternalIrqBackend::Plic(handler) => Some(*handler),
        #[cfg(target_arch = "riscv64")]
        ExternalIrqBackend::AplicImsic(_) => None,
    }
}

fn with_plic<R>(op: &str, f: impl FnOnce(&mut RiscvPlic) -> R) -> Option<R> {
    let handler = get_irq_handler()?;
    let intc = crate::irq::intc_by_domain(handler.domain()).ok()?;
    let Ok(mut intc) = intc.lock() else {
        warn!("PLIC controller lock failed while {op}");
        return None;
    };
    intc.typed_mut::<RiscvPlic>().map(f)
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
            states: RawSpinLock::new_initialized(vec![PlicSourceState::default(); ndev + 1]),
        };
        PLIC_HANDLER.init(handler);
        let handler = &*PLIC_HANDLER;
        dev.register(rdif_intc::Intc::new(
            domain,
            RiscvPlic {
                inner: plic,
                handler,
                host_reserved: vec![false; ndev + 1],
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
    handler: &'static RiscvPlicIrqHandler,
    host_reserved: Vec<bool>,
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
    // Lock order is Intc then source state. The trap path takes only source state.
    states: RawSpinLock<Vec<PlicSourceState>>,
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
        let mut states = self.states.lock_irqsave();
        // SAFETY: order the acquired lock before reading the claim register.
        unsafe { core::arch::asm!("fence r, i", options(nostack)) };
        let Some(source) = self.inner.claim(context) else {
            drop(states);
            debug!("Spurious external IRQ");
            return None;
        };
        // SAFETY: publish the context only after the hardware claim.
        unsafe { core::arch::asm!("fence i, rw", options(nostack)) };
        let guest_owned = if let Some(state) = states.get_mut(source.get() as usize)
            && let GuestSource::Active { claimed_context } = &mut state.guest
        {
            debug_assert!(claimed_context.is_none());
            *claimed_context = Some(context);
            true
        } else {
            false
        };
        Some(PlicClaim {
            handler: self,
            context,
            source,
            guest_owned,
        })
    }

    fn check_host_access(&self, source: usize) -> Result<(), rdif_intc::IrqError> {
        if self.states.lock_irqsave()[source].guest != GuestSource::Free {
            return Err(rdif_intc::IrqError::Busy);
        }
        Ok(())
    }

    // The caller holds the source state lock across the check and MMIO.
    fn complete_on_context(&self, context: usize, source: NonZeroU32) -> Result<(), IrqError> {
        // SAFETY: order the locked source state before reading its enable bit.
        unsafe { core::arch::asm!("fence r, i", options(nostack)) };
        if !self.inner.is_enabled(source, context) {
            return Err(IrqError::Controller);
        }
        // SAFETY: a disabled context silently ignores completion writes.
        unsafe { core::arch::asm!("fence i, o", options(nostack)) };
        self.inner.complete(context, source);
        // SAFETY: order the write before masking or releasing the source lock.
        unsafe { core::arch::asm!("fence o, ow", options(nostack)) };
        Ok(())
    }

    fn complete_claim(&self, claim: PlicClaim) -> bool {
        if !claim.guest_owned {
            self.inner.complete(claim.context, claim.source);
            return true;
        }
        let mut states = self.states.lock_irqsave();
        match &mut states[claim.source.get() as usize].guest {
            GuestSource::Active { claimed_context } if *claimed_context == Some(claim.context) => {
                if self
                    .complete_on_context(claim.context, claim.source)
                    .is_err()
                {
                    return false;
                }
                *claimed_context = None;
                true
            }
            GuestSource::Retired { completed_context }
                if *completed_context == Some(claim.context) =>
            {
                // Retirement wrote the original context before masking it.
                *completed_context = None;
                true
            }
            _ => false,
        }
    }
}

#[cfg_attr(not(target_arch = "riscv64"), allow(dead_code))]
pub(super) fn complete_deferred_claim(context: usize, source: NonZeroU32) -> bool {
    let Some(ExternalIrqBackend::Plic(handler)) = external_backend() else {
        warn!("RISC-V PLIC IRQ handler is not registered when completing a deferred claim");
        return false;
    };
    handler.complete_claim(PlicClaim {
        handler,
        context,
        source,
        guest_owned: true,
    })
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

    fn configure(&mut self, translation: &rdif_intc::IrqTranslation) -> Result<(), IrqError> {
        let index = self.source_from_hwirq(translation.id.hwirq)?;
        self.handler.check_host_access(index)?;
        self.host_reserved[index] = true;
        Ok(())
    }

    fn set_enabled(
        &mut self,
        hwirq: rdif_intc::HwIrq,
        enabled: bool,
    ) -> Result<(), rdif_intc::IrqError> {
        let source = NonZeroU32::new(self.source_from_hwirq(hwirq)? as u32)
            .ok_or(rdif_intc::IrqError::InvalidIrq)?;
        let index = source.get() as usize;
        self.handler.check_host_access(index)?;
        if enabled {
            self.host_reserved[index] = true;
            self.enable_source(source)
        } else {
            self.disable_source(source)
        }
    }
}
