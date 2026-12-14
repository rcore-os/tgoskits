//! RISC-V trap transactions, local IRQ inputs, and SBI IPI delivery.
#[cfg(target_arch = "riscv64")]
use core::num::NonZeroU32;

use ax_lazyinit::OnceLock;
use rdrive::probe::OnProbeError;
use riscv::register::{sie, sip};
use sbi_rt::HartMask;

#[cfg(target_arch = "riscv64")]
use super::aia::AplicController;
use super::plic::RiscvPlicIrqHandler;
use crate::{
    irq::{HwIrq, IrqDomainId, IrqError, IrqId},
    irq_routing::{
        RISCV_S_SOFT_IRQ, RISCV_S_TIMER_IRQ, RiscvTrapIrq, classify_riscv_trap,
        publish_riscv_external_backend, riscv_cpu_local_irq_from_raw,
    },
};

/// Whether local interrupt delivery goes through the CLIC window.
fn clic_active() -> bool {
    #[cfg(target_arch = "riscv32")]
    {
        super::clic::is_active()
    }
    #[cfg(target_arch = "riscv64")]
    {
        false
    }
}

pub(super) enum ExternalIrqBackend {
    Plic(&'static RiscvPlicIrqHandler),
    #[cfg(target_arch = "riscv64")]
    AplicImsic(&'static AplicController),
}

static EXTERNAL_IRQ: OnceLock<ExternalIrqBackend> = OnceLock::new();

impl ExternalIrqBackend {
    pub(super) fn domain(&self) -> IrqDomainId {
        match self {
            Self::Plic(controller) => controller.domain(),
            #[cfg(target_arch = "riscv64")]
            Self::AplicImsic(controller) => controller.domain(),
        }
    }
}

/// Run controller setup only if this probe owns the only supervisor backend.
/// All candidate resource validation must precede setup.
pub(super) fn install_backend(
    setup: impl FnOnce() -> Result<ExternalIrqBackend, OnProbeError>,
) -> Result<(), OnProbeError> {
    publish_riscv_external_backend(&EXTERNAL_IRQ, setup)
}

pub(super) fn external_backend() -> Option<&'static ExternalIrqBackend> {
    EXTERNAL_IRQ.get()
}

enum Completion {
    None,
    Plic(super::plic::PlicClaim),
    #[cfg(target_arch = "riscv64")]
    Aplic(super::aia::AplicClaim),
}

/// Controller-specific completion owned exclusively by SomeHAL.
#[cfg(target_arch = "riscv64")]
#[derive(Debug)]
pub(crate) enum ExternalIrqClaim {
    Plic { context: usize, source: NonZeroU32 },
    Aplic { source: NonZeroU32 },
}

#[cfg(target_arch = "riscv64")]
impl ExternalIrqClaim {
    pub(crate) const fn source(&self) -> u32 {
        match self {
            Self::Plic { source, .. } | Self::Aplic { source } => source.get(),
        }
    }
}

pub struct ActiveIrq {
    id: IrqId,
    completion: Completion,
}

impl ActiveIrq {
    pub(super) const fn id(&self) -> IrqId {
        self.id
    }

    #[cfg(target_arch = "riscv64")]
    pub(super) fn take_external_claim(&mut self) -> Option<crate::irq::RiscvExternalIrqClaim> {
        let claim = match &self.completion {
            Completion::Plic(claim) if claim.guest_owned => {
                let (context, source) = (*claim).into_parts();
                ExternalIrqClaim::Plic { context, source }
            }
            #[cfg(target_arch = "riscv64")]
            Completion::Aplic(claim) => ExternalIrqClaim::Aplic {
                source: claim.defer()?,
            },
            _ => return None,
        };
        self.completion = Completion::None;
        Some(crate::irq::RiscvExternalIrqClaim::new(claim))
    }
}

impl Drop for ActiveIrq {
    fn drop(&mut self) {
        match core::mem::replace(&mut self.completion, Completion::None) {
            Completion::None => {}
            Completion::Plic(claim) => claim.complete(),
            #[cfg(target_arch = "riscv64")]
            Completion::Aplic(claim) => claim.complete(),
        }
    }
}

#[cfg(target_arch = "riscv32")]
pub(super) fn clic_soft_active() -> ActiveIrq {
    ActiveIrq {
        id: IrqId::new(
            crate::irq::CPU_LOCAL_IRQ_DOMAIN,
            HwIrq(crate::irq_routing::RISCV_S_SOFT_CAUSE as u32),
        ),
        completion: Completion::None,
    }
}

#[cfg(target_arch = "riscv32")]
pub(super) fn clic_external_irq(input: usize) -> ActiveIrq {
    ActiveIrq {
        id: IrqId::new(crate::irq::CPU_LOCAL_IRQ_DOMAIN, HwIrq(input as u32)),
        completion: Completion::None,
    }
}

pub(super) fn begin_irq(raw: usize) -> Option<ActiveIrq> {
    match classify_riscv_trap(raw) {
        RiscvTrapIrq::Timer => Some(ActiveIrq {
            id: systick_irq(),
            completion: Completion::None,
        }),
        RiscvTrapIrq::Ipi => {
            // CLIC pending state is acknowledged from the trap path; the
            // CLINT-style SSIP bit is not authoritative there.
            if !clic_active() {
                // SAFETY: acknowledge only this hart's supervisor software IRQ;
                // the trap transaction owns this pending notification.
                unsafe {
                    sip::clear_ssoft();
                }
            }
            Some(ActiveIrq {
                id: riscv_cpu_local_irq_from_raw(raw).expect("classified supervisor software IRQ"),
                completion: Completion::None,
            })
        }
        RiscvTrapIrq::External => begin_external_irq(),
        RiscvTrapIrq::UnknownInterrupt { cause } => {
            warn!("unsupported RISC-V interrupt cause {cause}");
            None
        }
        RiscvTrapIrq::BareSource(source) => {
            warn!("ignore bare RISC-V source {source} outside external interrupt claim path");
            None
        }
    }
}

pub(super) fn systick_irq() -> IrqId {
    riscv_cpu_local_irq_from_raw(RISCV_S_TIMER_IRQ).expect("supervisor timer IRQ")
}

#[cfg(target_arch = "riscv32")]
pub(super) fn clic_external_irq(input: usize) -> ActiveIrq {
    ActiveIrq {
        id: IrqId::new(crate::irq::CPU_LOCAL_IRQ_DOMAIN, HwIrq(input as u32)),
        completion: Completion::None,
    }
}

pub(super) fn local_irq_set_enable(raw: usize, enable: bool) -> Result<(), IrqError> {
    #[cfg(target_arch = "riscv32")]
    if super::clic::is_active() {
        let input = match raw {
            RISCV_S_TIMER_IRQ => ax_cpu::boot::CLIC_TIMER_INPUT,
            // Local input 1 does not arbitrate on the ESP32-S31 revision;
            // self-IPIs use external input 16 with software-set edge pending.
            RISCV_S_SOFT_IRQ => 16,
            other => {
                warn!("unsupported CLIC-routed local IRQ {other:#x}");
                return Err(IrqError::InvalidIrq);
            }
        };
        ax_cpu::boot::set_clic_input_enabled(input, enable);
        return Ok(());
    }
    match raw {
        // SAFETY: only changes this hart's supervisor timer IRQ input.
        RISCV_S_TIMER_IRQ => unsafe {
            if enable {
                sie::set_stimer();
            } else {
                sie::clear_stimer();
            }
            Ok(())
        },
        // SAFETY: only changes this hart's supervisor software IRQ input.
        RISCV_S_SOFT_IRQ => unsafe {
            if enable {
                sie::set_ssoft();
            } else {
                sie::clear_ssoft();
            }
            Ok(())
        },
        _ => Err(IrqError::InvalidIrq),
    }
}

pub(super) fn send_ipi_to_cpu(cpu_id: usize) -> Result<(), IrqError> {
    #[cfg(target_arch = "riscv32")]
    if super::clic::is_active() {
        let current = crate::cpu::current_cpu_idx().ok_or(IrqError::InvalidCpu)?;
        if cpu_id != current {
            return Err(IrqError::Unsupported);
        }
        ax_cpu::barrier::data_fence();
        return super::clic::raise_ipi();
    }
    let hart_id = someboot::smp::cpu_idx_to_id(cpu_id).ok_or(IrqError::InvalidCpu)?;
    // An SBI IPI is only a doorbell. Complete the shared-memory publication
    // before entering firmware, whose later MMIO/IMSIC operation may otherwise
    // become visible to the target hart first under RVWMO.
    ax_cpu::barrier::data_fence();
    let res = sbi_rt::send_ipi(HartMask::from_mask_base(1, hart_id));
    if res.is_ok() {
        Ok(())
    } else {
        Err(IrqError::Controller)
    }
}

/// Initialize this hart's selected external controller before enabling SEIE.
/// Called once on each hart with global supervisor interrupts still disabled.
pub(super) fn init_cpu(cpu_idx: usize) {
    if !clic_active() {
        // SAFETY: only changes local supervisor IRQ inputs during boot.
        unsafe {
            sie::clear_sext();
            sie::set_ssoft();
            sie::set_stimer();
        }
    }
    let ready = match external_backend() {
        Some(ExternalIrqBackend::Plic(controller)) => controller.init_context(cpu_idx),
        #[cfg(target_arch = "riscv64")]
        Some(ExternalIrqBackend::AplicImsic(controller)) => controller.init_current_imsic(cpu_idx),
        None => false,
    };
    if ready {
        // SAFETY: this hart's external endpoint is initialized, and this only
        // opens the local external input without changing global SIE.
        unsafe { sie::set_sext() };
    }
}

fn begin_external_irq() -> Option<ActiveIrq> {
    // Boot opens SEIE only after initializing the selected local endpoint.
    if !sie::read().sext() {
        return None;
    }
    match external_backend()? {
        ExternalIrqBackend::Plic(controller) => {
            let claim = controller.claim_current()?;
            let (_, source) = claim.into_parts();
            Some(ActiveIrq {
                id: IrqId::new(controller.domain(), HwIrq(source.get())),
                completion: Completion::Plic(claim),
            })
        }
        #[cfg(target_arch = "riscv64")]
        ExternalIrqBackend::AplicImsic(controller) => {
            let claim = controller.claim_current()?;
            Some(ActiveIrq {
                id: claim.id(),
                completion: Completion::Aplic(claim),
            })
        }
    }
}
