use alloc::{format, vec, vec::Vec};

use kernutil::StaticCell;
use rdrive::{
    Phandle, module_driver,
    probe::{OnProbeError, fdt::NodeType},
    register::{FdtInfo, ProbeFdt},
};
use riscv_aia_driver::{FileLayout, ImsicIdentity};

use crate::riscv_aia::ImsicTopology;

static IMSIC: StaticCell<RiscvImsic> = StaticCell::uninit();

module_driver!(
    name: "RISC-V IMSIC",
    level: ProbeLevel::PreKernel,
    // APLIC consumes the IMSIC topology even if its FDT node appears first.
    priority: ProbePriority(ProbePriority::INTC.0 - 1),
    probe_kinds: &[ProbeKind::Fdt {
        compatibles: &["riscv,imsics", "spacemit,k3-imsics"],
        on_probe: probe_imsic
    }],
);

pub(super) struct RiscvImsic {
    pub(super) phandle: Phandle,
    pub(super) topology: ImsicTopology,
}

pub(super) fn get() -> Option<&'static RiscvImsic> {
    IMSIC.is_init().then(|| &*IMSIC)
}

fn probe_imsic(probe: ProbeFdt<'_>) -> Result<(), OnProbeError> {
    let info = probe.info();
    let cells = interrupt_cells(&info.node)?;
    if !supervisor_cells(&cells)? {
        return Ok(());
    }
    if IMSIC.is_init() {
        return Err(OnProbeError::other(
            "multiple supervisor IMSIC instances are unsupported",
        ));
    }
    let imsic = parse_imsic(info, &cells)?;
    // Every CPU has a target here. Keep the boot diagnostic indexed by
    // logical CPU independently of the endpoint table's internal layout.
    let targets = core::fmt::from_fn(|f| {
        f.debug_list()
            .entries(
                imsic
                    .topology
                    .target_by_cpu
                    .iter()
                    .map(|(_, target)| target),
            )
            .finish()
    });
    info!(
        "RISC-V IMSIC registered: num_ids={}, target_by_cpu={:?}",
        imsic.topology.num_ids, targets
    );
    IMSIC.init(imsic);
    Ok(())
}

/// Only the S-level external interrupt file belongs to this driver.
pub(super) fn is_supervisor(node: &NodeType<'_>) -> Result<bool, OnProbeError> {
    supervisor_cells(&interrupt_cells(node)?)
}

fn supervisor_cells(cells: &[u32]) -> Result<bool, OnProbeError> {
    let cause = cells[1];
    if !matches!(cause, 9 | 11) || cells.as_chunks::<2>().0.iter().any(|pair| pair[1] != cause) {
        return Err(OnProbeError::other(
            "IMSIC must describe uniformly S- or M-level external interrupts",
        ));
    }
    Ok(cause == 9)
}

fn interrupt_cells(node: &NodeType<'_>) -> Result<Vec<u32>, OnProbeError> {
    let property = node
        .as_node()
        .get_property("interrupts-extended")
        .ok_or_else(|| OnProbeError::other("IMSIC requires interrupts-extended"))?;
    if property.data.is_empty() || property.data.len() % 8 != 0 {
        return Err(OnProbeError::other("invalid IMSIC interrupts-extended"));
    }
    Ok(property.get_u32_iter().collect())
}

fn parse_imsic(info: &FdtInfo<'_>, cells: &[u32]) -> Result<RiscvImsic, OnProbeError> {
    let num_ids = property(info, "riscv,num-ids")?
        .filter(|n| (63..=2047).contains(n) && (n + 1) % 64 == 0)
        .ok_or_else(|| OnProbeError::other("IMSIC num-ids must be 64*N-1 between 63 and 2047"))?
        as usize;
    let files = cells.len() / 2;
    let hart_bits = property(info, "riscv,hart-index-bits")?
        .unwrap_or(usize::BITS - (files - 1).leading_zeros());
    let layout = FileLayout::new(
        hart_bits,
        property(info, "riscv,guest-index-bits")?.unwrap_or(0),
        property(info, "riscv,group-index-bits")?.unwrap_or(0),
        property(info, "riscv,group-index-shift")?.unwrap_or(24),
    )
    .map_err(|err| OnProbeError::other(format!("invalid IMSIC layout: {err:?}")))?;
    let regs = info.node.regs();
    let mut addresses = vec![0; files];
    layout
        .file_addresses(
            regs.iter().map(|reg| (reg.address, reg.size)),
            &mut addresses,
        )
        .map_err(|err| OnProbeError::other(format!("invalid IMSIC file ranges: {err:?}")))?;
    let mut targets = crate::irq::endpoint::CpuEndpointsBuilder::new(someboot::smp::cpu_count());
    let mut seen_targets = Vec::new();
    let mut seen_harts = Vec::new();
    for (pair, address) in cells.as_chunks::<2>().0.iter().zip(addresses) {
        let intc = info
            .get_by_phandle(Phandle::from(pair[0]))
            .ok_or_else(|| OnProbeError::other("RISC-V CPU interrupt controller is missing"))?;
        let hart = crate::arch::cpu_hart_from_intc(intc)?;
        let target = layout
            .target(address)
            .map_err(|err| OnProbeError::other(format!("invalid IMSIC target: {err:?}")))?;
        if seen_targets.contains(&target) || seen_harts.contains(&hart) {
            return Err(OnProbeError::other("duplicate IMSIC hart or target index"));
        }
        seen_targets.push(target);
        seen_harts.push(hart);
        if let Some(cpu) = someboot::smp::cpu_id_to_idx(hart) {
            targets.bind(cpu, target).map_err(|error| {
                OnProbeError::other(format!("invalid supervisor IMSIC CPU binding: {error:?}"))
            })?;
        }
    }
    let target_by_cpu = targets.freeze();
    if target_by_cpu.iter().count() != target_by_cpu.len() {
        return Err(OnProbeError::other(
            "a selected boot CPU has no supervisor IMSIC file",
        ));
    }
    let phandle = info
        .node
        .as_node()
        .phandle()
        .ok_or_else(|| OnProbeError::other("supervisor IMSIC requires a phandle"))?;
    Ok(RiscvImsic {
        phandle,
        topology: ImsicTopology {
            num_ids,
            target_by_cpu,
        },
    })
}

fn property(info: &FdtInfo<'_>, name: &str) -> Result<Option<u32>, OnProbeError> {
    info.node
        .as_node()
        .get_property(name)
        .map(|property| {
            property
                .get_u32()
                .ok_or_else(|| OnProbeError::other(format!("invalid IMSIC {name}")))
        })
        .transpose()
}

/// Initialize the current hart's file before admitting external IRQs.
/// The APLIC owns interrupt identities up to `source_limit`.
pub(super) fn init_current(num_ids: usize, source_limit: usize) {
    // Native IRQ exclusion also works before scheduler context hooks exist.
    riscv::interrupt::supervisor::free(|| {
        // SAFETY: probing validated the current CPU's supervisor file.
        // Local IRQ exclusion prevents selector reentry and migration.
        unsafe { riscv_aia_driver::init_supervisor(num_ids, source_limit) }
            .expect("validated IMSIC identity count");
    });
}

/// A single stopei exchange acknowledges this hart's highest-priority EIID.
pub(super) fn claim() -> Option<ImsicIdentity> {
    // SAFETY: called only from the supervisor external-IRQ transaction after
    // successful IMSIC probe; stopei needs no shared indirect selector.
    unsafe { riscv_aia_driver::claim_supervisor() }
}
