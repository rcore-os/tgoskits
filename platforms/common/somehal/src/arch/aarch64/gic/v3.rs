use alloc::format;
use core::{
    cell::UnsafeCell,
    sync::atomic::{AtomicU64, Ordering},
};

use aarch64_cpu::{
    asm::barrier,
    registers::{ID_AA64PFR0_EL1, Read},
};
use arm_gic_driver::{checked_intid, v3::*};
use ax_lazyinit::OnceLock;
use irq_framework::IrqId;
use rdrive::{module_driver, probe::OnProbeError, register::ProbeFdt};

use crate::{
    common::ioremap,
    irq::endpoint::{CpuEndpoints, CpuEndpointsBuilder},
};

static CPU_IF_INIT: OnceLock<CpuInterfaceInit> = OnceLock::new();
static CPU_IF: OnceLock<CpuEndpoints<CpuInterfaceSlot>> = OnceLock::new();
static PRIMARY_GICR_PHYS_BASE: AtomicU64 = AtomicU64::new(0);

struct CpuInterfaceSlot {
    inner: UnsafeCell<Option<CpuInterface>>,
}

// SAFETY: CPU_IF is initialized once by the BSP with all logical CPU slots
// preallocated, so the frozen CpuEndpoints table is immutable afterwards. Each
// CPU writes only its own slot during interrupt-controller initialization, and
// private interrupt configuration only reads the initialized current CPU slot.
unsafe impl Sync for CpuInterfaceSlot {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CpuInterfaceInitKind {
    Initialized,
    Reinitialized,
}

impl CpuInterfaceSlot {
    const fn empty() -> Self {
        Self {
            inner: UnsafeCell::new(None),
        }
    }

    /// Initializes or reinitializes this CPU's GICv3 interface slot.
    ///
    /// # Safety
    /// Only the logical CPU owning this slot may call this while offline with
    /// local interrupts masked, ensuring no concurrent reader or writer
    /// accesses this `UnsafeCell`.
    unsafe fn init_or_reinit(
        &self,
        make_new: impl FnOnce() -> CpuInterface,
        init_fn: impl FnOnce(&mut CpuInterface) -> Result<(), &'static str>,
    ) -> Result<CpuInterfaceInitKind, &'static str> {
        // SAFETY: caller guarantees exclusive access to this CPU's slot while
        // local IRQs are masked and no shared reference exists.
        let slot = unsafe { &mut *self.inner.get() };
        if let Some(cpu_if) = slot.as_mut() {
            init_fn(cpu_if)?;
            Ok(CpuInterfaceInitKind::Reinitialized)
        } else {
            let mut cpu_if = make_new();
            init_fn(&mut cpu_if)?;
            *slot = Some(cpu_if);
            Ok(CpuInterfaceInitKind::Initialized)
        }
    }

    unsafe fn get(&self, cpu_idx: usize) -> &CpuInterface {
        unsafe { &*self.inner.get() }.as_ref().unwrap_or_else(|| {
            panic!("GICv3 CPU interface for CPU index {cpu_idx} is not initialized")
        })
    }
}

module_driver!(
    name: "GICv3",
    level: ProbeLevel::PreKernel,
    priority: ProbePriority::INTC,
    probe_kinds: &[
        ProbeKind::Fdt {
            compatibles: &["arm,gic-v3"],
            on_probe: probe_gic
        }
    ],
);

fn probe_gic(probe: ProbeFdt<'_>) -> Result<(), OnProbeError> {
    let (info, dev) = probe.into_parts();
    let mut reg = info.node.regs().into_iter();
    let gicd_reg = reg.next().ok_or(OnProbeError::other(format!(
        "[{}] has no reg",
        info.node.name()
    )))?;
    let gicr_reg = reg.next().unwrap();
    PRIMARY_GICR_PHYS_BASE.store(gicr_reg.address, Ordering::Release);

    let gicd = ioremap(
        gicd_reg.address,
        gicd_reg.size.unwrap_or(0x1000).try_into().unwrap(),
    )
    .unwrap();
    let gicr = ioremap(
        gicr_reg.address,
        gicr_reg.size.unwrap_or(0x1000).try_into().unwrap(),
    )
    .unwrap();

    let mut gic = unsafe { Gic::new(gicd.as_ptr().into(), gicr.as_ptr().into()) };
    gic.init();
    super::set_backend(super::GicBackend::V3);
    info!(
        "GICv3 initialized (GICD={:#x}, GICR={:#x})",
        gicd_reg.address, gicr_reg.address
    );

    CPU_IF_INIT.call_once(|| gic.cpu_interface_init());
    init_cpu_interface_map()?;
    let cpu_idx =
        crate::cpu::current_cpu_idx().unwrap_or_else(someboot::smp::early_current_cpu_idx);

    let domain = crate::irq::register_root(
        dev.descriptor.device_id(),
        crate::irq::IrqDomainKind::AArch64Gic,
        None,
    )
    .map_err(|err| OnProbeError::other(format!("failed to register GICv3 domain: {err:?}")))?;
    dev.register(rdif_intc::Intc::new(domain, gic));
    super::publish_domain(domain).map_err(|existing| {
        OnProbeError::other(format!(
            "AArch64 GIC domain is already published as {existing:?}"
        ))
    })?;
    // Enable this CPU's GIC interface only after the controller identity and
    // rdrive registration are visible.
    init_cpu(cpu_idx)
        .map_err(|error| OnProbeError::other(format!("GICv3 boot interface: {error:?}")))?;

    Ok(())
}

/// Check if support GIC cpu interface.
pub fn is_support_icc() -> bool {
    let val = ID_AA64PFR0_EL1.get();
    // Check GIC field
    val >> 24 & 0xf > 0
}

pub struct ActiveIrq {
    irq: rdrive::IrqId,
    ack: IntId,
    priority_drop_pending: bool,
    two_step_eoi: bool,
}

impl ActiveIrq {
    pub fn id(&self) -> rdrive::IrqId {
        self.irq
    }

    pub fn acknowledge_ipi(&mut self) {
        if self.two_step_eoi {
            self.drop_priority();
        }
    }

    fn drop_priority(&mut self) {
        if self.priority_drop_pending {
            eoi1(self.ack);
            self.priority_drop_pending = false;
        }
    }
}

impl Drop for ActiveIrq {
    fn drop(&mut self) {
        self.drop_priority();
        if self.two_step_eoi {
            dir(self.ack);
        }
    }
}

pub fn begin_irq() -> Option<ActiveIrq> {
    let ack = ack1();
    if ack.is_special() {
        return None;
    }

    Some(ActiveIrq {
        irq: (ack.to_u32() as usize).into(),
        ack,
        priority_drop_pending: true,
        two_step_eoi: eoi_mode(),
    })
}

pub fn irq_set_enable(irq: IrqId, enable: bool) -> Result<(), crate::irq::IrqError> {
    if irq.hwirq.0 < 32 {
        let intid = checked_private_intid(irq.hwirq.0)?;
        current_cpu_interface().set_irq_enable(intid, enable);
        return Ok(());
    }
    if irq.hwirq.0 >= super::its::LPI_INTID_BASE {
        return super::its::set_lpi_enabled(irq, enable);
    }

    crate::irq::set_controller_irq_enabled(irq, enable)
}

pub fn irq_set_trigger(irq: IrqId, trigger: Trigger) -> Result<(), crate::irq::IrqError> {
    super::trigger::dispatch_trigger_configuration(
        irq.hwirq.0,
        Some(super::its::LPI_INTID_BASE),
        |raw| {
            let intid = checked_private_intid(raw)?;
            current_cpu_interface().set_cfg(intid, trigger);
            Ok(())
        },
        |raw| {
            super::with_gic_line::<Gic, _>(irq, |gic| {
                let intid = checked_runtime_intid(raw, gic.max_intid())?;
                gic.set_cfg(intid, trigger);
                Ok(())
            })
        },
        || crate::irq::IrqError::Unsupported,
    )
}

pub(super) fn spi_targets(irq: IrqId) -> Result<crate::irq::CpuMask, crate::irq::IrqError> {
    super::with_gic_line::<Gic, _>(irq, |gic| {
        crate::irq::CpuMask::try_from_cpus((0..someboot::smp::cpu_count()).filter_map(|cpu| {
            let affinity = affinity_from_mpidr(super::hardware_cpu_id(cpu).ok()?);
            gic.collection_target_for_affinity(0, false, affinity)?;
            Some(crate::irq::CpuId(cpu))
        }))
    })
}

pub(super) fn spi_state(irq: IrqId) -> Result<crate::irq::IrqLineState, crate::irq::IrqError> {
    super::with_gic_line::<Gic, _>(irq, |gic| {
        let intid = checked_runtime_intid(irq.hwirq.0, gic.spi_limit())?;
        let affinity = match gic.get_target_cpu(intid) {
            Some(target) => {
                let cpu = (0..someboot::smp::cpu_count())
                    .find(|&cpu| super::hardware_cpu_id(cpu).map(affinity_from_mpidr) == Ok(target))
                    .ok_or(crate::irq::IrqError::Unsupported)?;
                crate::irq::IrqAffinity::Fixed(crate::irq::CpuId(cpu))
            }
            None => crate::irq::IrqAffinity::Any,
        };
        Ok(crate::irq::IrqLineState {
            affinity,
            enabled: gic.is_irq_enable(intid),
        })
    })
}

pub fn irq_set_affinity(
    irq: IrqId,
    affinity: crate::irq::IrqAffinity,
) -> Result<(), crate::irq::IrqError> {
    if irq.hwirq.0 < 32 {
        return Err(crate::irq::IrqError::Unsupported);
    }
    if irq.hwirq.0 >= super::its::LPI_INTID_BASE {
        return super::its::set_lpi_affinity(irq, affinity);
    }
    let target = match affinity {
        crate::irq::IrqAffinity::Any => None,
        crate::irq::IrqAffinity::Fixed(cpu) => {
            Some(affinity_from_mpidr(super::hardware_cpu_id(cpu.0)?))
        }
    };
    super::with_gic_line::<Gic, _>(irq, |gic| {
        let intid = checked_runtime_intid(irq.hwirq.0, gic.spi_limit())?;
        gic.set_target_cpu(intid, target)
            .map_err(|_| crate::irq::IrqError::Timeout)
    })
}

fn checked_private_intid(raw: u32) -> Result<IntId, crate::irq::IrqError> {
    checked_runtime_intid(raw, 32)
}

fn checked_runtime_intid(raw: u32, max_intid: u32) -> Result<IntId, crate::irq::IrqError> {
    checked_intid(raw, max_intid).map_err(|_| crate::irq::IrqError::InvalidIrq)
}

pub fn send_ipi(raw: usize, target: crate::irq::IpiTarget) -> Result<(), crate::irq::IrqError> {
    let raw = u32::try_from(raw).map_err(|_| crate::irq::IrqError::InvalidIrq)?;
    if raw >= 16 {
        return Err(crate::irq::IrqError::InvalidIrq);
    }
    let sgi = IntId::sgi(raw);
    let target = match target {
        crate::irq::IpiTarget::Current => SGITarget::current(),
        crate::irq::IpiTarget::Cpu(cpu) => {
            SGITarget::list([affinity_from_mpidr(super::hardware_cpu_id(cpu.0)?)])
        }
    };
    // ICC_SGI1R_EL1 is the IPI doorbell. Complete prior Inner-Shareable
    // Normal-memory stores before issuing the SGI; the driver's trailing ISB
    // only forces execution of the system-register write.
    barrier::dsb(barrier::ISHST);
    // SGI generation uses only banked system registers, not redistributor state.
    arm_gic_driver::v3::send_sgi(sgi, target);
    Ok(())
}

fn affinity_from_mpidr(mpidr: usize) -> Affinity {
    Affinity::from_mpidr(mpidr as u64)
}

pub(super) fn primary_gicr_phys_base() -> Option<u64> {
    match PRIMARY_GICR_PHYS_BASE.load(Ordering::Acquire) {
        0 => None,
        phys => Some(phys),
    }
}

pub fn init_cpu(cpu_idx: usize) -> Result<(), crate::irq::IrqError> {
    let init = CPU_IF_INIT.get().ok_or(crate::irq::IrqError::Controller)?;
    if CPU_IF.get().and_then(|slots| slots.get(cpu_idx)).is_none() {
        return Err(crate::irq::IrqError::InvalidCpu);
    }
    match init_cpu_interface(init, cpu_idx) {
        Ok(CpuInterfaceInitKind::Initialized) => {
            debug!("GICv3 CPU {cpu_idx} interface initialized");
            Ok(())
        }
        Ok(CpuInterfaceInitKind::Reinitialized) => {
            info!("GICv3 CPU {cpu_idx} interface reinitialized");
            Ok(())
        }
        Err(error) => {
            warn!("failed to initialize GICv3 CPU interface for CPU {cpu_idx}: {error}");
            Err(crate::irq::IrqError::Controller)
        }
    }
}

fn init_cpu_interface_map() -> Result<(), OnProbeError> {
    let cpu_count = someboot::smp::cpu_count();
    if cpu_count == 0 {
        return Err(OnProbeError::other(
            "GICv3 cannot publish CPU interfaces without logical CPUs",
        ));
    }

    let mut builder = CpuEndpointsBuilder::new(cpu_count);
    for cpu_idx in 0..cpu_count {
        builder
            .bind(cpu_idx, CpuInterfaceSlot::empty())
            .map_err(|error| {
                OnProbeError::other(format!(
                    "failed to bind GICv3 CPU interface slot {cpu_idx}: {error:?}"
                ))
            })?;
    }
    CPU_IF.call_once(|| builder.freeze());
    Ok(())
}

fn init_cpu_interface(
    cpu_interface_init: &CpuInterfaceInit,
    cpu_idx: usize,
) -> Result<CpuInterfaceInitKind, &'static str> {
    // SAFETY: CPU_IF was preallocated during BSP probe. Each CPU initializes
    // or reinitializes only its own logical CPU slot while offline with IRQs
    // masked, before sending or receiving SGIs through that slot.
    unsafe {
        cpu_interface_slot(cpu_idx).init_or_reinit(
            || cpu_interface_init.cpu_interface(),
            |cpu| {
                cpu.init_current_cpu()?;
                #[cfg(feature = "hv")]
                {
                    // Hypervisor-owned physical interrupts must remain active after EOIR
                    // until the guest completes the corresponding virtual interrupt. The
                    // normal host path still performs both operations in `ActiveIrq::drop`.
                    cpu.set_eoi_mode(true);
                    info!("GICv3 CPU {cpu_idx} EOI mode: two_step={}", cpu.eoi_mode());
                }
                Ok(())
            },
        )
    }
}

fn current_cpu_interface() -> &'static CpuInterface {
    let cpu_idx = someboot::smp::early_current_cpu_idx();
    // SAFETY: GICv3 private IRQ operations can run before the OS per-CPU
    // register is initialized, so use the architecture CPU-id convention that
    // someboot also uses to enter this secondary CPU.
    unsafe { cpu_interface_slot(cpu_idx).get(cpu_idx) }
}

fn cpu_interface_slot(cpu_idx: usize) -> &'static CpuInterfaceSlot {
    let Some(cpu_interfaces) = CPU_IF.get() else {
        panic!("GICv3 CPU interface table is not initialized");
    };
    cpu_interfaces
        .get(cpu_idx)
        .unwrap_or_else(|| panic!("GICv3 CPU interface slot for CPU {cpu_idx} is not registered"))
}
