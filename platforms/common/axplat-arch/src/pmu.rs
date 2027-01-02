//! Performance-monitoring capability helpers.

pub use ax_cpu::pmu::{CounterId, EventConfig, EventSupport, Pmu, PmuError, PmuInfo};

/// Returns the capability information of the current CPU's PMU.
pub fn info() -> Option<PmuInfo> {
    // SAFETY: copying immutable capabilities does not alter CPU ownership.
    unsafe { with_current(|pmu| pmu.info()) }
}

/// Returns the raw CPU identification register used by PMU tooling.
pub fn cpu_id_raw() -> Option<u64> {
    Some(ax_cpu::capability::read_midr_el1())
}

/// Returns the platform IRQ id used for PMU overflows.
pub fn irq() -> Result<ax_plat::irq::IrqId, ax_plat::irq::IrqError> {
    static IRQ: ax_lazyinit::OnceLock<ax_plat::irq::IrqId> = ax_lazyinit::OnceLock::new();
    if let Some(irq) = IRQ.get() {
        return Ok(*irq);
    }
    if ax_irq::in_irq_context() {
        return Err(ax_plat::irq::IrqError::InIrqContext);
    }
    let discovered = discover_pmu_ppi()?;
    Ok(*IRQ.call_once(|| discovered))
}

/// Runs a bounded PMU operation on the pinned, IRQ-excluded current CPU.
///
/// # Safety
/// The operation must not block, enable interrupts, recursively access the PMU,
/// or retain hardware access. The caller owns the affected counter slots.
pub unsafe fn with_current<R>(operation: impl FnOnce(&mut Pmu) -> R) -> Option<R> {
    struct Irqs(bool);
    impl Drop for Irqs {
        fn drop(&mut self) {
            if self.0 {
                ax_cpu::interrupt::enable_irqs();
            }
        }
    }
    let enabled = ax_cpu::interrupt::irqs_enabled();
    ax_cpu::interrupt::disable_irqs();
    let _irqs = Irqs(enabled);
    // SAFETY: IRQ exclusion prevents migration and PMU IRQ reentry. The
    // runtime's CPU pin and exclusive scope serialize local hardware users.
    unsafe {
        ax_percpu::with_cpu_pin(|pin| {
            ax_percpu::with_exclusive_cpu(pin, |_| {
                ax_cpu::pmu::Pmu::current()
                    .ok()
                    .map(|mut pmu| operation(&mut pmu))
            })
        })
    }
    .ok()
    .flatten()
}

/// Resolves the supported common-PPI firmware topology before IRQ registration.
fn discover_pmu_ppi() -> Result<ax_plat::irq::IrqId, ax_plat::irq::IrqError> {
    use ax_plat::irq::{HwIrq, IrqError, IrqTrigger};
    let fdt = ax_plat::boot::get_fdt().ok_or(IrqError::Unsupported)?;
    let mut selected = None;
    let mut affinity = heapless::Vec::<u32, { usize::BITS as usize }>::new();
    let mut all_cpus = false;
    for node in fdt.find_compatible(&[
        "arm,armv8-pmuv3",
        "arm,cortex-a53-pmu",
        "arm,cortex-a55-pmu",
        "arm,cortex-a72-pmu",
        "arm,cortex-a76-pmu",
    ]) {
        let node = node.map_err(|_| IrqError::InvalidIrq)?;
        let status = optional_fdt_property(node.find_property("status"))?
            .map(|property| property.str())
            .transpose()
            .map_err(|_| IrqError::InvalidIrq)?;
        if !matches!(status, None | Some("okay" | "ok")) {
            continue;
        }
        if let Some(property) = optional_fdt_property(node.find_property("interrupt-affinity"))? {
            if property.raw_value().is_empty() || !property.raw_value().len().is_multiple_of(4) {
                return Err(IrqError::InvalidIrq);
            }
            for phandle in property.u32_list() {
                let cpu = fdt
                    .get_node_by_phandle(phandle.into())
                    .map_err(|_| IrqError::InvalidIrq)?;
                let device_type = cpu
                    .find_property("device_type")
                    .and_then(|property| property.str())
                    .map_err(|_| IrqError::InvalidIrq)?;
                if device_type != "cpu" {
                    return Err(IrqError::InvalidIrq);
                }
                if !affinity.contains(&phandle) {
                    affinity.push(phandle).map_err(|_| IrqError::Unsupported)?;
                }
            }
        } else {
            all_cpus = true;
        }
        // Resolve the inherited phandle directly: fdt-parser 0.5.1's base
        // interrupt_parent() misclassifies standard interrupt-controller nodes.
        if let Some(property) = optional_fdt_property(node.find_property("interrupt-parent"))?
            && property.raw_value().len() != 4
        {
            return Err(IrqError::InvalidIrq);
        }
        let parent = fdt
            .get_node_by_phandle(
                node.get_interrupt_parent_phandle()
                    .ok_or(IrqError::InvalidIrq)?,
            )
            .map_err(|_| IrqError::InvalidIrq)?;
        let interrupt_cells = parent
            .find_property("#interrupt-cells")
            .map_err(|_| IrqError::InvalidIrq)?;
        if interrupt_cells.raw_value().len() != 4
            || interrupt_cells.u32().map_err(|_| IrqError::InvalidIrq)? != 3
            || !parent
                .compatibles()
                .map_err(|_| IrqError::InvalidIrq)?
                .any(|compatible| {
                    matches!(
                        compatible,
                        "arm,gic-v3" | "arm,cortex-a15-gic" | "arm,gic-400"
                    )
                })
        {
            return Err(IrqError::Unsupported);
        }
        // Read complete GIC triples ourselves rather than using the affected
        // typed-controller path or silently dropping a partial trailing row.
        let interrupts = node
            .find_property("interrupts")
            .map_err(|_| IrqError::InvalidIrq)?;
        if interrupts.raw_value().is_empty() || !interrupts.raw_value().len().is_multiple_of(12) {
            return Err(IrqError::InvalidIrq);
        }
        let mut cells = interrupts.u32_list();
        let kind = cells.next().ok_or(IrqError::InvalidIrq)?;
        let number = cells.next().ok_or(IrqError::InvalidIrq)?;
        let flags = cells.next().ok_or(IrqError::InvalidIrq)?;
        // Per-core SPI and partitioned-PPI routing need a platform affinity
        // owner. Do not invent one from a CPU index or fall back to IRQ 23.
        if kind != 1 || number >= 16 || cells.next().is_some() {
            return Err(IrqError::Unsupported);
        }
        let trigger = match flags & 15 {
            1 | 2 => IrqTrigger::Edge,
            4 | 8 => IrqTrigger::Level,
            _ => return Err(IrqError::InvalidIrq),
        };
        let candidate = (number + 16, trigger);
        if selected.is_some_and(|previous| previous != candidate) {
            return Err(IrqError::Unsupported);
        }
        selected = Some(candidate);
    }
    let (number, trigger) = selected.ok_or(IrqError::NotFound)?;
    if !all_cpus {
        // Multiple cluster nodes may describe one common PPI. Accept their
        // union only when every enabled CPU is covered; this API deliberately
        // does not manufacture a CPU-mask owner for a partial PMU topology.
        let mut found_cpu = false;
        for cpu in fdt.all_nodes() {
            let cpu = cpu.map_err(|_| IrqError::InvalidIrq)?;
            let device_type = optional_fdt_property(cpu.find_property("device_type"))?
                .map(|property| property.str())
                .transpose()
                .map_err(|_| IrqError::InvalidIrq)?;
            if device_type != Some("cpu") {
                continue;
            }
            let status = optional_fdt_property(cpu.find_property("status"))?
                .map(|property| property.str())
                .transpose()
                .map_err(|_| IrqError::InvalidIrq)?;
            if !matches!(status, None | Some("okay" | "ok")) {
                continue;
            }
            found_cpu = true;
            let handle = cpu
                .find_property("phandle")
                .map_err(|_| IrqError::Unsupported)?;
            if handle.raw_value().len() != 4
                || !affinity.contains(&handle.u32().map_err(|_| IrqError::InvalidIrq)?)
            {
                return Err(IrqError::Unsupported);
            }
        }
        if !found_cpu {
            return Err(IrqError::Unsupported);
        }
    }
    let irq = ax_plat::irq::resolve_percpu(HwIrq(number))?;
    ax_plat::irq::set_trigger(irq, trigger)?;
    Ok(irq)
}

/// Keeps an absent optional property distinct from malformed firmware.
fn optional_fdt_property<T>(
    property: Result<T, ax_plat::boot::FdtError>,
) -> Result<Option<T>, ax_plat::irq::IrqError> {
    match property {
        Ok(property) => Ok(Some(property)),
        Err(ax_plat::boot::FdtError::NotFound) => Ok(None),
        Err(_) => Err(ax_plat::irq::IrqError::InvalidIrq),
    }
}
