use alloc::format;

use aarch64_cpu::asm::barrier;
use arm_gic_driver::{checked_intid, v2::*};
use irq_framework::IrqId;
use kernutil::StaticCell;
use rdrive::{
    PlatformDevice, module_driver,
    probe::OnProbeError,
    register::{ProbeAcpi, ProbeFdt},
};

use crate::common::ioremap;

static CPU_IF: StaticCell<CpuInterface> = StaticCell::uninit();
static TRAP: StaticCell<TrapOp> = StaticCell::uninit();
static CPU_TARGETS: CpuTargetMap = CpuTargetMap::new();

module_driver!(
    name: "GICv2",
    level: ProbeLevel::PreKernel,
    priority: ProbePriority::INTC,
    probe_kinds: &[
        ProbeKind::Fdt {
            compatibles: &["arm,cortex-a15-gic", "arm,gic-400"],
            on_probe: probe_gic_fdt
        },
        ProbeKind::Acpi { ids: &[], on_probe: probe_gic_acpi },
    ],
);

fn probe_gic_fdt(probe: ProbeFdt<'_>) -> Result<(), OnProbeError> {
    let (info, dev) = probe.into_parts();
    let mut reg = info.node.regs().into_iter();
    let gicd_reg = reg.next().ok_or(OnProbeError::other(format!(
        "[{}] has no reg",
        info.node.name()
    )))?;
    let gicc_reg = reg.next().unwrap();

    let gicd = ioremap(
        gicd_reg.address,
        gicd_reg.size.unwrap_or(0x1000).try_into().unwrap(),
    )
    .unwrap();
    let gicc = ioremap(
        gicc_reg.address,
        gicc_reg.size.unwrap_or(0x1000).try_into().unwrap(),
    )
    .unwrap();

    let mut hyper = None;

    if let Some(gich_reg) = reg.next()
        && let Some(gicv_reg) = reg.next()
    {
        let gich = ioremap(
            gich_reg.address,
            gich_reg.size.unwrap_or(0x1000).try_into().unwrap(),
        )
        .unwrap();
        let gicv = ioremap(
            gicv_reg.address,
            gicv_reg.size.unwrap_or(0x1000).try_into().unwrap(),
        )
        .unwrap();

        hyper = Some(HyperAddress::new(
            gich.as_ptr().into(),
            gicv.as_ptr().into(),
        ))
    }

    register_gic(dev, gicd, gicc, hyper)
}

fn probe_gic_acpi(probe: ProbeAcpi<'_>) -> Result<(), OnProbeError> {
    let (info, dev) = probe.into_parts();
    let resources = info
        .root
        .gic_v2_resources()
        .map_err(|error| OnProbeError::other(format!("invalid GICv2 MADT resources: {error}")))?
        .ok_or(OnProbeError::NotMatch)?;
    let map = |name, address: u64, size: usize| {
        if !address.is_multiple_of(0x1000) {
            return Err(OnProbeError::other(format!(
                "unaligned ACPI {name} address"
            )));
        }
        ioremap(address, size)
            .map_err(|error| OnProbeError::other(format!("cannot map ACPI {name}: {error}")))
    };
    let gicd = map("GICD", resources.distributor, 0x1000)?;
    let gicc = map("GICC", resources.cpu_interface, 0x2000)?;
    let hyper = if let Some((gich_base, gicv_base)) = resources.virtualization {
        let gich = map("GICH", gich_base, 0x1000)?;
        let gicv = map("GICV", gicv_base, 0x2000)?;
        Some(HyperAddress::new(
            gich.as_ptr().into(),
            gicv.as_ptr().into(),
        ))
    } else {
        None
    };
    info!("GICv2: using ACPI MADT resources");
    register_gic(dev, gicd, gicc, hyper)
}

fn register_gic(
    dev: PlatformDevice,
    gicd: mmio_api::MmioRaw,
    gicc: mmio_api::MmioRaw,
    hyper: Option<HyperAddress>,
) -> Result<(), OnProbeError> {
    // SAFETY: FDT or MADT supplies these GICv2 banks and ioremap maps them
    // for the kernel lifetime. One firmware probe owns the controller.
    let mut gic = unsafe { Gic::new(gicd.as_ptr().into(), gicc.as_ptr().into(), hyper) };
    gic.set_cpu_target_map(&CPU_TARGETS);
    gic.try_init().map_err(|error| {
        OnProbeError::other(format!(
            "failed to discover boot GICv2 CPU target: {error:?}"
        ))
    })?;
    let cpu = gic.cpu_interface();
    let trap = cpu.trap_operations();
    CPU_IF.init(cpu);
    TRAP.init(trap);
    super::set_backend(super::GicBackend::V2);

    let cpu_idx = crate::cpu::current_cpu_idx()
        .unwrap_or_else(|| panic!("current logical CPU index is not available for GICv2 init"));

    let domain = crate::irq::register_root(
        dev.descriptor.device_id(),
        crate::irq::IrqDomainKind::AArch64Gic,
        None,
    )
    .map_err(|err| OnProbeError::other(format!("failed to register GICv2 domain: {err:?}")))?;
    dev.register(rdif_intc::Intc::new(domain, gic));
    super::publish_domain(domain).map_err(|existing| {
        OnProbeError::other(format!(
            "AArch64 GIC domain is already published as {existing:?}"
        ))
    })?;
    // Enable this CPU's GIC interface only after the controller identity and
    // rdrive registration are visible.
    init_cpu(cpu_idx);

    Ok(())
}

pub struct ActiveIrq {
    irq: rdrive::IrqId,
    ack: Ack,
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
            TRAP.eoi(self.ack);
            self.priority_drop_pending = false;
        }
    }
}

impl Drop for ActiveIrq {
    fn drop(&mut self) {
        self.drop_priority();
        if self.two_step_eoi {
            TRAP.dir(self.ack);
        }
    }
}

pub fn begin_irq() -> Option<ActiveIrq> {
    let ack = TRAP.ack();
    if ack.is_special() {
        return None;
    }

    let irq_num = match ack {
        Ack::Other(intid) => intid,
        Ack::SGI { intid, cpu_id: _ } => intid,
    };

    let irq_num: u32 = irq_num.into();
    Some(ActiveIrq {
        irq: (irq_num as usize).into(),
        ack,
        priority_drop_pending: true,
        two_step_eoi: TRAP.eoi_mode_ns(),
    })
}

pub fn init_cpu(cpu_idx: usize) {
    let target = unsafe {
        CPU_IF.update(|cpu| {
            cpu.init_current_cpu();
            #[cfg(feature = "hv")]
            cpu.set_eoi_mode_ns(true);
            discover_cpu_target(cpu).unwrap_or_else(|error| {
                panic!("failed to discover GICv2 target for logical CPU {cpu_idx}: {error:?}")
            })
        })
    };
    let hardware_cpu_id = super::hardware_cpu_id(cpu_idx).unwrap_or_else(|error| {
        panic!("failed to resolve hardware ID for logical CPU {cpu_idx}: {error:?}")
    });
    CPU_TARGETS
        .record_cpu_interface_target(cpu_idx, hardware_cpu_id, target)
        .unwrap_or_else(|error| {
            panic!(
                "failed to record GICv2 route for logical CPU {cpu_idx}, hardware CPU \
                 {hardware_cpu_id:#x}, target {target:?}: {error:?}"
            )
        });

    debug!("GICCv2 initialized for logical CPU {cpu_idx}, target {target:?}");
}

pub fn irq_set_enable(irq: IrqId, enable: bool) -> Result<(), crate::irq::IrqError> {
    if irq.hwirq.0 < 32 {
        let intid = checked_private_intid(irq.hwirq.0)?;
        CPU_IF.set_irq_enable(intid, enable);
        return Ok(());
    }

    crate::irq::set_controller_irq_enabled(irq, enable)
}

pub fn irq_set_trigger(irq: IrqId, trigger: Trigger) -> Result<(), crate::irq::IrqError> {
    super::trigger::dispatch_trigger_configuration(
        irq.hwirq.0,
        None,
        |raw| {
            let intid = checked_private_intid(raw)?;
            CPU_IF.set_cfg(intid, trigger);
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

pub(super) fn spi_state(irq: IrqId) -> Result<crate::irq::IrqLineState, crate::irq::IrqError> {
    super::with_gic_line::<Gic, _>(irq, |gic| {
        let intid = checked_runtime_intid(irq.hwirq.0, gic.max_intid())?;
        let hardware = gic.get_target_cpu(intid);
        let cpu = (0..someboot::smp::cpu_count())
            .find(|&cpu| match cpu_target(cpu) {
                Some(CpuInterfaceTarget::Explicit(mask)) => mask == hardware,
                Some(CpuInterfaceTarget::ImplicitUniprocessor) => true,
                None => false,
            })
            .ok_or(crate::irq::IrqError::Unsupported)?;
        Ok(crate::irq::IrqLineState {
            affinity: crate::irq::IrqAffinity::Fixed(crate::irq::CpuId(cpu)),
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
    let cpu = match affinity {
        crate::irq::IrqAffinity::Fixed(cpu) => cpu.0,
        // GICv2 initializes SPIs to the primary CPU's discovered target bit.
        crate::irq::IrqAffinity::Any => 0,
    };
    let target_cpu = cpu_target(cpu).ok_or(crate::irq::IrqError::InvalidCpu)?;
    super::with_gic_line::<Gic, _>(irq, |gic| {
        let intid = checked_runtime_intid(irq.hwirq.0, gic.max_intid())?;
        gic.route_interrupt_to_cpu(intid, target_cpu);
        Ok::<(), crate::irq::IrqError>(())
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
        crate::irq::IpiTarget::Current => SGITarget::Current,
        crate::irq::IpiTarget::Cpu(cpu) => match cpu_target(cpu.0) {
            Some(CpuInterfaceTarget::Explicit(target)) => SGITarget::TargetList(target),
            Some(CpuInterfaceTarget::ImplicitUniprocessor) => SGITarget::Current,
            _ => return Err(crate::irq::IrqError::InvalidCpu),
        },
    };
    // The relaxed GICD_SGIR write is the IPI doorbell. Publish prior Normal-
    // memory stores before ringing it so the target cannot observe the SGI
    // before the associated payload.
    barrier::dmb(barrier::ISHST);
    CPU_IF.send_sgi(sgi, target);
    Ok(())
}

fn discover_cpu_target(cpu: &CpuInterface) -> Result<CpuInterfaceTarget, CpuTargetDiscoveryError> {
    cpu.discover_target()
}

pub(super) fn cpu_target(cpu_idx: usize) -> Option<CpuInterfaceTarget> {
    CPU_TARGETS.cpu_interface_target_for_logical_cpu(cpu_idx)
}
