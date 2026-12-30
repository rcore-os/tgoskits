#![cfg(any(
    test,
    target_arch = "loongarch64",
    any(target_arch = "riscv32", target_arch = "riscv64")
))]

#[cfg(any(test, target_arch = "riscv32", target_arch = "riscv64"))]
use crate::irq::HwIrq;
#[cfg(any(test, target_arch = "loongarch64"))]
use crate::irq::IrqDomainId;
#[cfg(any(test, target_arch = "riscv32", target_arch = "riscv64"))]
use crate::irq::{
    CPU_LOCAL_IRQ_DOMAIN, IrqSource,
    endpoint::{CpuEndpointBindError, CpuEndpoints, CpuEndpointsBuilder},
};
use crate::irq::{IrqError, IrqId};

// Scan all instances before the first hardware write. A second matching
// controller makes the firmware route ambiguous even if both use the same pin.
#[cfg(any(test, target_arch = "loongarch64"))]
pub(super) fn with_unique_gsi_owner(
    candidates: impl Iterator<Item = Result<Option<IrqDomainId>, IrqError>>,
    configure: impl FnOnce(IrqDomainId) -> Result<IrqId, IrqError>,
) -> Result<IrqId, IrqError> {
    let mut selected = None;
    for candidate in candidates {
        if let Some(domain) = candidate?
            && selected.replace(domain).is_some()
        {
            return Err(IrqError::Controller);
        }
    }
    configure(selected.ok_or(IrqError::Unsupported)?)
}

#[cfg(any(test, target_arch = "loongarch64"))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum RawIrq {
    Timer,
    Ipi,
    External,
    Unknown,
}

#[cfg(any(test, target_arch = "loongarch64"))]
pub(super) const fn classify_cpu_irq(
    raw: usize,
    timer_irq: usize,
    ipi_irq: usize,
    external_irq: usize,
) -> RawIrq {
    if raw == timer_irq {
        RawIrq::Timer
    } else if raw == ipi_irq {
        RawIrq::Ipi
    } else if raw == external_irq {
        RawIrq::External
    } else {
        RawIrq::Unknown
    }
}

#[cfg(any(test, target_arch = "loongarch64"))]
pub(super) const fn cpu_local_hwirq_is_runtime_irq(
    raw: usize,
    timer_irq: usize,
    ipi_irq: usize,
    eiointc_irq: usize,
) -> bool {
    matches!(
        classify_cpu_irq(raw, timer_irq, ipi_irq, eiointc_irq),
        RawIrq::Timer | RawIrq::Ipi
    )
}

#[cfg(any(test, target_arch = "loongarch64"))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PchPicFirmwareCount {
    ExplicitInputCount(usize),
    AcpiGsiRoutingSpan(usize),
}

#[cfg(any(test, target_arch = "loongarch64"))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PchPicInputCountSource {
    HardwareId,
    Explicit(usize),
}

#[cfg(any(test, target_arch = "loongarch64"))]
pub(super) const fn pch_pic_input_count_source(
    firmware_count: PchPicFirmwareCount,
) -> PchPicInputCountSource {
    match firmware_count {
        PchPicFirmwareCount::ExplicitInputCount(count) => PchPicInputCountSource::Explicit(count),
        // BIO_PIC describes the GSI routing span, not the number of inputs
        // implemented by the controller. The hardware ID is authoritative.
        PchPicFirmwareCount::AcpiGsiRoutingSpan(_) => PchPicInputCountSource::HardwareId,
    }
}

#[cfg(any(test, target_arch = "loongarch64"))]
#[derive(Debug, Eq, PartialEq)]
pub(super) enum CascadeTransitionError<E> {
    Parent(E),
    Local(E),
    Rollback { local: E, rollback: E },
}

/// Applies one parent-first cascade transition without retaining either
/// controller borrow across the other operation.
#[cfg(any(test, target_arch = "loongarch64"))]
pub(super) fn apply_parent_first_transition<E>(
    enabled: bool,
    mut set_parent: impl FnMut(bool) -> Result<bool, E>,
    set_local: impl FnOnce(bool) -> Result<(), E>,
) -> Result<(), CascadeTransitionError<E>> {
    let previous = set_parent(enabled).map_err(CascadeTransitionError::Parent)?;
    let local = match set_local(enabled) {
        Ok(()) => return Ok(()),
        Err(error) => error,
    };
    if previous == enabled {
        return Err(CascadeTransitionError::Local(local));
    }
    match set_parent(previous) {
        Ok(_) => Err(CascadeTransitionError::Local(local)),
        Err(rollback) => Err(CascadeTransitionError::Rollback { local, rollback }),
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ExternalVectorResolveFailure {
    KeepPending,
    Complete,
}

#[cfg(test)]
pub(super) const fn external_vector_failure_policy(err: IrqError) -> ExternalVectorResolveFailure {
    if matches!(err, IrqError::Busy) {
        ExternalVectorResolveFailure::KeepPending
    } else {
        ExternalVectorResolveFailure::Complete
    }
}

/// Install the sole supervisor external backend without starting a conflicting
/// candidate's register setup. An unsuccessful setup leaves the slot empty.
#[cfg(any(test, target_arch = "riscv32", target_arch = "riscv64"))]
pub(crate) fn publish_riscv_external_backend<T>(
    backend: &ax_lazyinit::OnceLock<T>,
    setup: impl FnOnce() -> Result<T, rdrive::probe::OnProbeError>,
) -> Result<(), rdrive::probe::OnProbeError> {
    use rdrive::probe::OnProbeError;

    let mut installed = false;
    backend.get_or_try_init(|| {
        let controller = setup()?;
        installed = true;
        Ok::<_, OnProbeError>(controller)
    })?;
    if !installed {
        return Err(OnProbeError::Unsupported(
            "conflicting RISC-V supervisor external interrupt backends",
        ));
    }
    Ok(())
}

#[cfg(any(test, target_arch = "riscv32", target_arch = "riscv64"))]
pub(crate) const RISCV_INTERRUPT_BIT: usize = 1usize << (usize::BITS as usize - 1);
#[cfg(any(test, target_arch = "riscv32", target_arch = "riscv64"))]
pub(crate) const RISCV_S_SOFT_CAUSE: usize = 1;
#[cfg(any(test, target_arch = "riscv32", target_arch = "riscv64"))]
pub(crate) const RISCV_S_TIMER_CAUSE: usize = 5;
#[cfg(any(test, target_arch = "riscv32", target_arch = "riscv64"))]
pub(crate) const RISCV_S_EXT_CAUSE: usize = 9;
#[cfg(any(test, target_arch = "riscv32", target_arch = "riscv64"))]
pub(crate) const RISCV_S_SOFT_IRQ: usize = RISCV_INTERRUPT_BIT | RISCV_S_SOFT_CAUSE;
#[cfg(any(test, target_arch = "riscv32", target_arch = "riscv64"))]
pub(crate) const RISCV_S_TIMER_IRQ: usize = RISCV_INTERRUPT_BIT | RISCV_S_TIMER_CAUSE;
#[cfg(test)]
pub(crate) const RISCV_S_EXT_IRQ: usize = RISCV_INTERRUPT_BIT | RISCV_S_EXT_CAUSE;

#[cfg(any(test, target_arch = "riscv32", target_arch = "riscv64"))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RiscvTrapIrq {
    Timer,
    Ipi,
    External,
    UnknownInterrupt { cause: usize },
    BareSource(usize),
}

#[cfg(any(test, target_arch = "riscv32", target_arch = "riscv64"))]
pub(crate) fn classify_riscv_trap(raw: usize) -> RiscvTrapIrq {
    if raw & RISCV_INTERRUPT_BIT == 0 {
        return RiscvTrapIrq::BareSource(raw);
    }

    match raw & !RISCV_INTERRUPT_BIT {
        RISCV_S_TIMER_CAUSE => RiscvTrapIrq::Timer,
        RISCV_S_SOFT_CAUSE => RiscvTrapIrq::Ipi,
        RISCV_S_EXT_CAUSE => RiscvTrapIrq::External,
        cause => RiscvTrapIrq::UnknownInterrupt { cause },
    }
}

#[cfg(any(test, target_arch = "riscv32", target_arch = "riscv64"))]
pub(crate) fn riscv_cpu_local_hwirq_is_runtime_irq(hwirq: HwIrq) -> bool {
    matches!(
        hwirq.0 as usize,
        RISCV_S_TIMER_CAUSE | RISCV_S_SOFT_CAUSE | RISCV_S_EXT_CAUSE
    )
}

#[cfg(any(test, target_arch = "riscv32", target_arch = "riscv64"))]
pub(crate) fn riscv_cpu_local_irq_from_raw(raw: usize) -> Option<IrqId> {
    let cause = raw & !RISCV_INTERRUPT_BIT;
    let hwirq = HwIrq(u32::try_from(cause).ok()?);
    riscv_cpu_local_hwirq_is_runtime_irq(hwirq).then_some(IrqId::new(CPU_LOCAL_IRQ_DOMAIN, hwirq))
}

#[cfg(any(test, target_arch = "riscv32", target_arch = "riscv64"))]
pub(crate) fn riscv_local_irq_raw(irq: IrqId) -> Result<usize, IrqError> {
    if irq.domain != CPU_LOCAL_IRQ_DOMAIN || !riscv_cpu_local_hwirq_is_runtime_irq(irq.hwirq) {
        return Err(IrqError::InvalidIrq);
    }
    Ok(RISCV_INTERRUPT_BIT | irq.hwirq.0 as usize)
}

#[cfg(any(test, target_arch = "riscv32", target_arch = "riscv64"))]
pub(crate) fn valid_plic_window(
    address: u64,
    size: usize,
    mut occupied: impl Iterator<Item = (u64, usize)>,
) -> bool {
    let Some(end) = address.checked_add(size as u64) else {
        return false;
    };
    address.is_multiple_of(4)
        && size != 0
        && occupied.all(|(base, len)| {
            end <= base
                || base
                    .checked_add(len as u64)
                    .is_some_and(|limit| limit <= address)
        })
}

#[cfg(any(test, target_arch = "riscv32", target_arch = "riscv64"))]
pub(crate) fn riscv_plic_hwirq_from_source(
    source: usize,
    source_count: usize,
) -> Result<HwIrq, IrqError> {
    if source == 0 || source > source_count {
        return Err(IrqError::InvalidIrq);
    }
    let source = u32::try_from(source).map_err(|_| IrqError::InvalidIrq)?;
    Ok(HwIrq(source))
}

#[cfg(any(test, target_arch = "riscv32", target_arch = "riscv64"))]
pub(crate) fn riscv_source_from_plic_hwirq(
    hwirq: HwIrq,
    source_count: usize,
) -> Result<usize, IrqError> {
    let source = hwirq.0 as usize;
    if source == 0 || source > source_count {
        return Err(IrqError::InvalidIrq);
    }
    Ok(source)
}

#[cfg(any(test, target_arch = "riscv32", target_arch = "riscv64"))]
pub(crate) fn riscv_resolve_controller_line(
    source: IrqSource,
    is_external_domain: impl FnOnce() -> bool,
) -> Result<(), IrqError> {
    match source {
        IrqSource::ControllerLine { domain, hwirq } if domain == CPU_LOCAL_IRQ_DOMAIN => {
            if riscv_cpu_local_hwirq_is_runtime_irq(hwirq) {
                Ok(())
            } else {
                Err(IrqError::InvalidIrq)
            }
        }
        IrqSource::ControllerLine { .. } if is_external_domain() => Ok(()),
        IrqSource::ControllerLine { .. } => Err(IrqError::InvalidIrq),
        IrqSource::AcpiGsi(_) | IrqSource::AcpiGsiRoute(_) => Err(IrqError::Unsupported),
    }
}

/// RISC-V interrupt cause value selecting the supervisor external interrupt.
#[cfg(any(test, target_arch = "riscv32", target_arch = "riscv64"))]
pub(crate) const PLIC_SUPERVISOR_EXTERNAL_CAUSE: u32 = 9;

/// Largest source ID representable by the PLIC register layout.
///
/// Source 0 is reserved by the specification; `riscv,ndev` counts implemented
/// sources starting at source 1.
#[cfg(any(test, target_arch = "riscv32", target_arch = "riscv64"))]
pub(crate) const PLIC_SOURCE_ID_MAX: usize = ax_riscv_plic::SOURCE_COUNT - 1;

#[cfg(any(test, target_arch = "riscv32", target_arch = "riscv64"))]
pub(crate) use ax_riscv_plic::PlicContextId;

#[cfg(any(test, target_arch = "riscv32", target_arch = "riscv64"))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PlicTopologyError {
    /// `riscv,ndev` is zero or exceeds the represented layout.
    InvalidSourceCount { declared: usize },
    /// A pair ordinal does not fit the context register layout.
    ContextOutOfRange { pair: usize },
    /// The pair references a phandle that does not exist in the FDT.
    UnknownPhandle { phandle: u32 },
    /// The pair references an interrupt controller that does not describe a CPU.
    NonCpuInterruptController { phandle: u32 },
    /// The pair stream is not a sequence of complete phandle/specifier pairs.
    MalformedContexts,
    /// One logical CPU is bound more than once by the same controller.
    DuplicateCpu { cpu_idx: usize },
    /// A resolved logical CPU is outside the configured CPU capacity.
    CpuOutOfRange { cpu_idx: usize },
    /// The controller describes no supervisor external context at all.
    NoSupervisorContext,
}

#[cfg(any(test, target_arch = "riscv32", target_arch = "riscv64"))]
impl core::fmt::Display for PlicTopologyError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::InvalidSourceCount { declared } => {
                write!(f, "invalid riscv,ndev value {declared}")
            }
            Self::ContextOutOfRange { pair } => {
                write!(f, "context ordinal {pair} exceeds the PLIC layout")
            }
            Self::UnknownPhandle { phandle } => {
                write!(f, "unknown interrupt-controller phandle {phandle:#x}")
            }
            Self::NonCpuInterruptController { phandle } => {
                write!(
                    f,
                    "phandle {phandle:#x} does not resolve to a CPU interrupt controller"
                )
            }
            Self::MalformedContexts => write!(f, "malformed interrupts-extended pair stream"),
            Self::DuplicateCpu { cpu_idx } => {
                write!(f, "logical CPU {cpu_idx} is bound more than once")
            }
            Self::CpuOutOfRange { cpu_idx } => {
                write!(f, "logical CPU {cpu_idx} is outside the CPU capacity")
            }
            Self::NoSupervisorContext => {
                write!(f, "no supervisor external interrupt context")
            }
        }
    }
}

/// Parses raw `interrupts-extended` bytes into complete phandle/specifier pairs.
///
/// The property is a flat sequence of 32-bit cells: one phandle followed by one
/// interrupt specifier word. A trailing cell or a byte count that is not a
/// multiple of a pair is malformed, not a partial list.
#[cfg(any(test, target_arch = "riscv32", target_arch = "riscv64"))]
pub(crate) fn parse_interrupt_pairs(
    data: &[u8],
) -> Result<alloc::vec::Vec<(u32, u32)>, PlicTopologyError> {
    let pair_bytes = 2 * core::mem::size_of::<u32>();
    if !data.len().is_multiple_of(pair_bytes) {
        return Err(PlicTopologyError::MalformedContexts);
    }
    Ok(data
        .chunks_exact(pair_bytes)
        .map(|pair| {
            let phandle = u32::from_be_bytes([pair[0], pair[1], pair[2], pair[3]]);
            let interrupt = u32::from_be_bytes([pair[4], pair[5], pair[6], pair[7]]);
            (phandle, interrupt)
        })
        .collect())
}

/// Validated `riscv,ndev` value: the largest implemented source ID.
#[cfg(any(test, target_arch = "riscv32", target_arch = "riscv64"))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PlicSourceCount(usize);

#[cfg(any(test, target_arch = "riscv32", target_arch = "riscv64"))]
impl PlicSourceCount {
    /// Validates the device-tree `riscv,ndev` count.
    pub(crate) fn new(ndev: u32) -> Result<Self, PlicTopologyError> {
        let declared = ndev as usize;
        if declared == 0 || declared > PLIC_SOURCE_ID_MAX {
            return Err(PlicTopologyError::InvalidSourceCount { declared });
        }
        Ok(Self(declared))
    }

    /// Returns the largest addressable source ID.
    pub(crate) const fn max_source_id(self) -> usize {
        self.0
    }
}

/// Logical-CPU to PLIC-context mapping derived from `interrupts-extended`.
#[cfg(any(test, target_arch = "riscv32", target_arch = "riscv64"))]
#[derive(Debug, Eq, PartialEq)]
pub(crate) struct PlicContextPlan {
    contexts: CpuEndpoints<PlicContextId>,
    supervisor_pairs: usize,
    max_bound_context: Option<PlicContextId>,
}

#[cfg(any(test, target_arch = "riscv32", target_arch = "riscv64"))]
impl PlicContextPlan {
    /// Returns the per-logical-CPU context slots.
    pub(crate) fn contexts(&self) -> &CpuEndpoints<PlicContextId> {
        &self.contexts
    }

    /// Returns how many pairs describe a supervisor external interrupt.
    ///
    /// Only topology tests need the raw count; production code consumes the
    /// planner's `NoSupervisorContext` error instead.
    #[cfg(test)]
    pub(crate) fn supervisor_pairs(&self) -> usize {
        self.supervisor_pairs
    }

    /// Returns the highest context ordinal that produced a CPU endpoint.
    pub(crate) fn max_bound_context(&self) -> Option<PlicContextId> {
        self.max_bound_context
    }

    /// Transfers the frozen slots to the controller.
    #[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))]
    pub(crate) fn into_contexts(self) -> CpuEndpoints<PlicContextId> {
        self.contexts
    }
}

/// Plans one PLIC instance's CPU contexts.
///
/// Every complete pair occupies an ordinal slot, including M-mode, non-external
/// and boot-excluded contexts. `resolve_cpu` returns `Ok(None)` for a valid CPU
/// interrupt controller whose CPU is not part of this boot's logical CPU set,
/// and an error for a pair that cannot be interpreted. A controller with no
/// supervisor external pair at all is rejected.
#[cfg(any(test, target_arch = "riscv32", target_arch = "riscv64"))]
pub(crate) fn plan_plic_contexts(
    pairs: impl IntoIterator<Item = (u32, u32)>,
    cpu_capacity: usize,
    mut resolve_cpu: impl FnMut(u32) -> Result<Option<usize>, PlicTopologyError>,
) -> Result<PlicContextPlan, PlicTopologyError> {
    let mut builder = CpuEndpointsBuilder::new(cpu_capacity);
    let mut supervisor_pairs = 0;
    let mut max_bound_context = None;

    for (pair, (phandle, interrupt)) in pairs.into_iter().enumerate() {
        let context =
            PlicContextId::new(pair).map_err(|_| PlicTopologyError::ContextOutOfRange { pair })?;
        let cpu_idx = resolve_cpu(phandle)?;
        if interrupt != PLIC_SUPERVISOR_EXTERNAL_CAUSE {
            continue;
        }
        supervisor_pairs += 1;

        let Some(cpu_idx) = cpu_idx else {
            // A valid CPU that is not part of this boot's logical CPU set has
            // a hardware context but no endpoint in this run.
            continue;
        };
        builder
            .bind(cpu_idx, context)
            .map_err(|error| match error {
                CpuEndpointBindError::CpuOutOfRange { cpu_idx } => {
                    PlicTopologyError::CpuOutOfRange { cpu_idx }
                }
                CpuEndpointBindError::AlreadyBound { cpu_idx } => {
                    PlicTopologyError::DuplicateCpu { cpu_idx }
                }
            })?;
        max_bound_context = Some(context);
    }

    if supervisor_pairs == 0 {
        return Err(PlicTopologyError::NoSupervisorContext);
    }

    Ok(PlicContextPlan {
        contexts: builder.freeze(),
        supervisor_pairs,
        max_bound_context,
    })
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use super::*;
    use crate::irq::{CPU_LOCAL_IRQ_DOMAIN, HwIrq, IrqDomainId, IrqError, IrqId, IrqSource};

    #[test]
    fn acpi_gsi_programs_only_a_unique_controller_after_a_complete_scan() {
        let first = Ok(Some(IrqDomainId(3)));
        let second = Ok(Some(IrqDomainId(4)));
        for (candidates, expected) in [
            ([Ok(None), Ok(None)], IrqError::Unsupported),
            ([first, second], IrqError::Controller),
            ([first, Err(IrqError::Busy)], IrqError::Busy),
        ] {
            assert_eq!(
                with_unique_gsi_owner(candidates.into_iter(), |_| panic!("premature GSI write")),
                Err(expected)
            );
        }
        let irq = IrqId::new(IrqDomainId(4), HwIrq(9));
        let candidates = [Ok(None), second, Ok(None)];
        assert_eq!(
            with_unique_gsi_owner(candidates.into_iter(), |owner| {
                Ok(IrqId::new(owner, HwIrq(9)))
            }),
            Ok(irq)
        );
        assert_eq!(
            with_unique_gsi_owner(candidates.into_iter(), |_| Err(IrqError::InvalidIrq)),
            Err(IrqError::InvalidIrq)
        );
    }
    #[test]
    fn acpi_routing_span_does_not_override_pch_hardware_input_count() {
        assert_eq!(
            pch_pic_input_count_source(PchPicFirmwareCount::AcpiGsiRoutingSpan(256)),
            PchPicInputCountSource::HardwareId
        );
        assert_eq!(
            pch_pic_input_count_source(PchPicFirmwareCount::ExplicitInputCount(32)),
            PchPicInputCountSource::Explicit(32)
        );
    }

    #[test]
    fn parent_first_cascade_transition_rolls_parent_back_after_local_failure() {
        let calls = core::cell::RefCell::new(alloc::vec::Vec::new());

        let result = apply_parent_first_transition(
            true,
            |enabled| {
                calls.borrow_mut().push(("parent", enabled));
                Ok::<_, u8>(!enabled)
            },
            |enabled| {
                calls.borrow_mut().push(("local", enabled));
                Err(7)
            },
        );

        assert_eq!(result, Err(CascadeTransitionError::Local(7)));
        assert_eq!(
            *calls.borrow(),
            alloc::vec![("parent", true), ("local", true), ("parent", false)]
        );

        // A repeated mask during rollback must not unmask an already
        // disabled parent when the local controller is busy.
        let parent = core::cell::Cell::new(false);
        let result = apply_parent_first_transition(
            false,
            |enabled| Ok::<_, u8>(parent.replace(enabled)),
            |_| Err(7),
        );
        assert_eq!(result, Err(CascadeTransitionError::Local(7)));
        assert!(!parent.get());
    }

    #[test]
    fn parent_first_cascade_transition_does_not_touch_local_after_parent_failure() {
        let local_called = core::cell::Cell::new(false);

        let result = apply_parent_first_transition(
            false,
            |_| Err::<bool, _>(3u8),
            |_| {
                local_called.set(true);
                Ok(())
            },
        );

        assert_eq!(result, Err(CascadeTransitionError::Parent(3)));
        assert!(!local_called.get());
    }

    #[test]
    fn parent_first_cascade_transition_reports_failed_rollback() {
        let parent_calls = core::cell::Cell::new(0);

        let result = apply_parent_first_transition(
            true,
            |_| {
                let call = parent_calls.get();
                parent_calls.set(call + 1);
                if call == 0 { Ok(false) } else { Err(9u8) }
            },
            |_| Err(7u8),
        );

        assert_eq!(
            result,
            Err(CascadeTransitionError::Rollback {
                local: 7,
                rollback: 9,
            })
        );
    }

    #[test]
    fn cpu_irq_classifier_keeps_unknown_lines_local_only() {
        assert_eq!(classify_cpu_irq(11, 11, 12, 3), RawIrq::Timer);
        assert_eq!(classify_cpu_irq(12, 11, 12, 3), RawIrq::Ipi);
        assert_eq!(classify_cpu_irq(3, 11, 12, 3), RawIrq::External);
        assert_eq!(classify_cpu_irq(7, 11, 12, 3), RawIrq::Unknown);

        assert!(cpu_local_hwirq_is_runtime_irq(11, 11, 12, 3));
        assert!(cpu_local_hwirq_is_runtime_irq(12, 11, 12, 3));
        assert!(!cpu_local_hwirq_is_runtime_irq(3, 11, 12, 3));
        assert!(!cpu_local_hwirq_is_runtime_irq(7, 11, 12, 3));
    }

    #[test]
    fn busy_external_vector_resolution_keeps_interrupt_pending() {
        assert_eq!(
            external_vector_failure_policy(IrqError::Busy),
            ExternalVectorResolveFailure::KeepPending
        );
        assert_eq!(
            external_vector_failure_policy(IrqError::Unsupported),
            ExternalVectorResolveFailure::Complete
        );
        assert_eq!(
            external_vector_failure_policy(IrqError::Controller),
            ExternalVectorResolveFailure::Complete
        );
    }

    #[test]
    fn riscv_backend_retries_failed_setup_and_never_runs_conflicting_setup() {
        use rdrive::probe::OnProbeError;

        let selected = ax_lazyinit::OnceLock::new();
        let failing_setup = || Err(OnProbeError::other("invalid register window"));
        assert!(publish_riscv_external_backend(&selected, failing_setup).is_err());
        assert!(selected.get().is_none());

        publish_riscv_external_backend(&selected, || Ok(IrqDomainId(7))).unwrap();
        let conflict = publish_riscv_external_backend(&selected, || {
            panic!("a conflicting setup must not access the controller")
        });
        assert!(matches!(conflict, Err(OnProbeError::Unsupported(_))));
        assert_eq!(selected.get(), Some(&IrqDomainId(7)));
    }

    #[test]
    fn riscv_classifies_only_real_trap_causes_as_runtime_irqs() {
        assert_eq!(classify_riscv_trap(RISCV_S_TIMER_IRQ), RiscvTrapIrq::Timer);
        assert_eq!(classify_riscv_trap(RISCV_S_SOFT_IRQ), RiscvTrapIrq::Ipi);
        assert_eq!(classify_riscv_trap(RISCV_S_EXT_IRQ), RiscvTrapIrq::External);
        assert_eq!(
            classify_riscv_trap(RISCV_INTERRUPT_BIT | 3),
            RiscvTrapIrq::UnknownInterrupt { cause: 3 }
        );
        assert_eq!(classify_riscv_trap(10), RiscvTrapIrq::BareSource(10));
    }

    #[test]
    fn riscv_cpu_local_hwirq_accepts_only_timer_ipi_and_external_cascade() {
        assert!(riscv_cpu_local_hwirq_is_runtime_irq(HwIrq(
            RISCV_S_TIMER_CAUSE as u32
        )));
        assert!(riscv_cpu_local_hwirq_is_runtime_irq(HwIrq(
            RISCV_S_SOFT_CAUSE as u32
        )));
        assert!(riscv_cpu_local_hwirq_is_runtime_irq(HwIrq(
            RISCV_S_EXT_CAUSE as u32
        )));
        assert!(!riscv_cpu_local_hwirq_is_runtime_irq(HwIrq(0)));
        assert!(!riscv_cpu_local_hwirq_is_runtime_irq(HwIrq(10)));
    }

    #[test]
    fn plic_windows_must_be_valid_and_disjoint_before_probe() {
        let valid = |base, size| valid_plic_window(base, size, [(0x1000, 0x1000)].into_iter());
        assert!(valid(0, 0x1000));
        assert!(valid(0x2000, 0x1000));
        assert!(!valid(0x1000, 0x1000));
        assert!(!valid(0x800, 0x1000));
        assert!(!valid(0x1800, 0x1000));
        assert!(!valid(0xc00_0002, 0x400_0000));
        assert!(!valid(0, 0));
        assert!(!valid(u64::MAX - 3, 8));
    }

    #[test]
    fn riscv_plic_sources_are_nonzero_and_bounded() {
        assert_eq!(riscv_plic_hwirq_from_source(1, 8), Ok(HwIrq(1)));
        assert_eq!(riscv_plic_hwirq_from_source(8, 8), Ok(HwIrq(8)));
        assert_eq!(
            riscv_plic_hwirq_from_source(0, 8),
            Err(IrqError::InvalidIrq)
        );
        assert_eq!(
            riscv_plic_hwirq_from_source(9, 8),
            Err(IrqError::InvalidIrq)
        );
        assert_eq!(
            riscv_source_from_plic_hwirq(HwIrq(0), 8),
            Err(IrqError::InvalidIrq)
        );
        assert_eq!(
            riscv_source_from_plic_hwirq(HwIrq(9), 8),
            Err(IrqError::InvalidIrq)
        );
        // The register layout addresses source 1023; 1024 is outside it even
        // though `riscv,ndev` itself accepts up to 1023.
        assert_eq!(
            riscv_plic_hwirq_from_source(PLIC_SOURCE_ID_MAX, PLIC_SOURCE_ID_MAX),
            Ok(HwIrq(PLIC_SOURCE_ID_MAX as u32))
        );
        assert_eq!(
            riscv_plic_hwirq_from_source(PLIC_SOURCE_ID_MAX + 1, PLIC_SOURCE_ID_MAX),
            Err(IrqError::InvalidIrq)
        );
        assert_eq!(
            riscv_source_from_plic_hwirq(HwIrq(PLIC_SOURCE_ID_MAX as u32), PLIC_SOURCE_ID_MAX),
            Ok(PLIC_SOURCE_ID_MAX)
        );
        assert_eq!(
            riscv_source_from_plic_hwirq(HwIrq(PLIC_SOURCE_ID_MAX as u32 + 1), PLIC_SOURCE_ID_MAX),
            Err(IrqError::InvalidIrq)
        );
    }

    #[test]
    fn interrupt_pairs_are_big_endian_and_keep_pair_order() {
        let mut data = Vec::new();
        for (phandle, interrupt) in [(0x08u32, 0x0bu32), (0x06, 0x09)] {
            data.extend_from_slice(&phandle.to_be_bytes());
            data.extend_from_slice(&interrupt.to_be_bytes());
        }

        assert_eq!(
            parse_interrupt_pairs(&data),
            Ok(alloc::vec![(0x08, 0x0b), (0x06, 0x09)])
        );
    }

    #[test]
    fn interrupt_pairs_reject_a_partial_pair() {
        // One complete pair followed by a lone phandle cell is malformed, not
        // a truncated-but-valid list.
        let mut data = Vec::new();
        data.extend_from_slice(&0x08u32.to_be_bytes());
        data.extend_from_slice(&0x09u32.to_be_bytes());
        data.extend_from_slice(&0x06u32.to_be_bytes());

        assert_eq!(
            parse_interrupt_pairs(&data),
            Err(PlicTopologyError::MalformedContexts)
        );
    }

    #[test]
    fn riscv_local_irq_raw_encodes_only_runtime_cpu_local_irqs() {
        let ipi = IrqId::new(CPU_LOCAL_IRQ_DOMAIN, HwIrq(RISCV_S_SOFT_CAUSE as u32));
        let invalid_local = IrqId::new(CPU_LOCAL_IRQ_DOMAIN, HwIrq(10));
        let external = IrqId::new(IrqDomainId(7), HwIrq(1));

        assert_eq!(riscv_local_irq_raw(ipi), Ok(RISCV_S_SOFT_IRQ));
        assert_eq!(
            riscv_local_irq_raw(invalid_local),
            Err(IrqError::InvalidIrq)
        );
        assert_eq!(riscv_local_irq_raw(external), Err(IrqError::InvalidIrq));
    }

    #[test]
    fn riscv_bare_plic_source_is_not_a_cpu_trap_cause() {
        let irq = riscv_cpu_local_irq_from_raw(10);

        assert_eq!(irq, None);
    }

    #[test]
    fn riscv_resolve_controller_line_keeps_cpu_local_and_plic_domains_separate() {
        let cpu_local = IrqSource::ControllerLine {
            domain: CPU_LOCAL_IRQ_DOMAIN,
            hwirq: HwIrq(RISCV_S_TIMER_CAUSE as u32),
        };
        let invalid_cpu_local = IrqSource::ControllerLine {
            domain: CPU_LOCAL_IRQ_DOMAIN,
            hwirq: HwIrq(10),
        };
        let plic = IrqSource::ControllerLine {
            domain: IrqDomainId(7),
            hwirq: HwIrq(10),
        };
        let other = IrqSource::ControllerLine {
            domain: IrqDomainId(8),
            hwirq: HwIrq(10),
        };

        assert_eq!(riscv_resolve_controller_line(cpu_local, || false), Ok(()));
        assert_eq!(
            riscv_resolve_controller_line(invalid_cpu_local, || false),
            Err(IrqError::InvalidIrq)
        );
        assert_eq!(riscv_resolve_controller_line(plic, || true), Ok(()));
        assert_eq!(
            riscv_resolve_controller_line(other, || false),
            Err(IrqError::InvalidIrq)
        );
    }

    #[test]
    fn plic_context_plan_preserves_pair_ordinals_across_non_supervisor_pairs() {
        let pairs = [(10, u32::MAX), (10, 9), (11, 11), (11, 9)];
        let plan = plan_plic_contexts(pairs, 2, |phandle| match phandle {
            10 => Ok(Some(0)),
            11 => Ok(Some(1)),
            _ => Err(PlicTopologyError::UnknownPhandle { phandle }),
        })
        .unwrap();

        assert!(
            plan.contexts()
                .iter()
                .map(|(cpu, id)| (cpu, id.ordinal()))
                .eq([(0, 1), (1, 3)])
        );
        assert_eq!(plan.supervisor_pairs(), 2);
        assert_eq!(plan.max_bound_context().unwrap().ordinal(), 3);
    }

    #[test]
    fn plic_context_plan_rejects_unknown_and_non_cpu_phandles() {
        assert_eq!(
            plan_plic_contexts([(10, 9)], 1, |phandle| {
                Err(PlicTopologyError::UnknownPhandle { phandle })
            }),
            Err(PlicTopologyError::UnknownPhandle { phandle: 10 })
        );
        assert_eq!(
            plan_plic_contexts([(10, 9)], 1, |phandle| {
                Err(PlicTopologyError::NonCpuInterruptController { phandle })
            }),
            Err(PlicTopologyError::NonCpuInterruptController { phandle: 10 })
        );
    }

    #[test]
    fn plic_context_plan_rejects_duplicate_cpu_bindings() {
        let result = plan_plic_contexts([(10, 9), (10, 9)], 1, |_| Ok(Some(0)));

        assert_eq!(result, Err(PlicTopologyError::DuplicateCpu { cpu_idx: 0 }));
    }

    #[test]
    fn plic_context_plan_rejects_out_of_range_cpu_index() {
        let result = plan_plic_contexts([(10, 9)], 1, |_| Ok(Some(1)));

        assert_eq!(result, Err(PlicTopologyError::CpuOutOfRange { cpu_idx: 1 }));
    }

    #[test]
    fn plic_context_plan_allows_supervisor_contexts_for_boot_excluded_cpus() {
        let plan = plan_plic_contexts([(10, 9)], 1, |_| Ok(None)).unwrap();

        assert_eq!(plan.supervisor_pairs(), 1);
        assert!(!plan.contexts().has_bound());
        assert_eq!(plan.contexts().get(0), None);
        assert_eq!(plan.max_bound_context(), None);
    }

    #[test]
    fn plic_context_plan_requires_a_supervisor_external_pair() {
        assert_eq!(
            plan_plic_contexts([(10, u32::MAX), (11, 11)], 2, |phandle| {
                Ok(Some(phandle as usize - 10))
            }),
            Err(PlicTopologyError::NoSupervisorContext)
        );
    }

    #[test]
    fn plic_context_ordinals_are_validated_at_the_layout_boundary() {
        let limit = ax_riscv_plic::CONTEXT_COUNT;
        let pairs = core::iter::repeat_n((1, 11), limit - 1).chain([(1, 9)]);
        let plan = plan_plic_contexts(pairs.clone(), 1, |_| Ok(Some(0))).unwrap();
        assert_eq!(plan.max_bound_context().unwrap().ordinal(), limit - 1);
        assert_eq!(
            plan_plic_contexts(pairs.chain([(1, 11)]), 1, |_| Ok(Some(0))),
            Err(PlicTopologyError::ContextOutOfRange { pair: limit })
        );
    }

    #[test]
    fn plic_source_count_uses_the_largest_addressable_source_id() {
        assert_eq!(
            PlicSourceCount::new(0),
            Err(PlicTopologyError::InvalidSourceCount { declared: 0 })
        );
        assert_eq!(PlicSourceCount::new(95).unwrap().max_source_id(), 95);
        assert_eq!(
            PlicSourceCount::new(PLIC_SOURCE_ID_MAX as u32)
                .unwrap()
                .max_source_id(),
            PLIC_SOURCE_ID_MAX
        );
        assert_eq!(
            PlicSourceCount::new(PLIC_SOURCE_ID_MAX as u32 + 1),
            Err(PlicTopologyError::InvalidSourceCount {
                declared: PLIC_SOURCE_ID_MAX + 1,
            })
        );
    }
}
