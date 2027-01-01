//! RISC-V trap transactions, local IRQ inputs, and SBI IPI delivery.
use ax_lazyinit::OnceLock;
use rdrive::probe::OnProbeError;
use riscv::register::{sie, sip};
use sbi_rt::HartMask;

#[cfg(target_arch = "riscv64")]
use super::aia::AplicController;
use super::plic;
use crate::{
    irq::{CpuBootRole, IrqDomainId, IrqDomainKind, IrqError, IrqId},
    irq_routing::{
        RISCV_S_SOFT_IRQ, RISCV_S_TIMER_IRQ, RiscvTrapIrq, classify_riscv_trap,
        publish_riscv_external_backend, riscv_cpu_local_irq_from_raw,
    },
};

pub(super) enum ExternalIrqBackend {
    Plic,
    #[cfg(target_arch = "riscv64")]
    AplicImsic(&'static AplicController),
}

static EXTERNAL_IRQ: OnceLock<ExternalIrqBackend> = OnceLock::new();

pub(super) fn is_external_domain(domain: IrqDomainId) -> bool {
    match external_backend() {
        Some(ExternalIrqBackend::Plic) => {
            crate::irq::domain_is_kind(domain, IrqDomainKind::RiscvPlic)
        }
        #[cfg(target_arch = "riscv64")]
        Some(ExternalIrqBackend::AplicImsic(controller)) => controller.domain() == domain,
        None => false,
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

/// One physical gateway request. Each variant retains its original port
/// and completes on drop unless ownership moved to the guest.
pub(crate) enum ExternalIrqClaim {
    Plic(plic::PlicClaim),
    #[cfg(target_arch = "riscv64")]
    Aplic(super::aia::AplicClaim),
}

impl ExternalIrqClaim {
    #[cfg(target_arch = "riscv64")]
    pub(crate) fn id(&self) -> IrqId {
        match self {
            Self::Plic(claim) => claim.id(),
            #[cfg(target_arch = "riscv64")]
            Self::Aplic(claim) => claim.id(),
        }
    }

    #[cfg(target_arch = "riscv64")]
    pub(crate) fn try_complete(self) -> Result<(), Self> {
        match self {
            Self::Plic(claim) => claim.try_complete().map_err(Self::Plic),
            #[cfg(target_arch = "riscv64")]
            Self::Aplic(claim) => claim.try_complete().map_err(Self::Aplic),
        }
    }
}

pub struct ActiveIrq {
    id: IrqId,
    completion: Option<ExternalIrqClaim>,
}

impl Drop for ActiveIrq {
    fn drop(&mut self) {
        // A forwarded claim has already left this transaction. Host PLIC
        // failures must be visible even if this source never fires again.
        if let Some(ExternalIrqClaim::Plic(claim)) = self.completion.take() {
            claim.complete_host();
        }
    }
}

impl ActiveIrq {
    pub(crate) const fn id(&self) -> IrqId {
        self.id
    }

    pub(super) fn is_external(&self) -> bool {
        self.completion.is_some()
    }

    #[cfg(target_arch = "riscv64")]
    pub(crate) fn forward_external(
        &mut self,
        publish: impl FnOnce(ExternalIrqClaim) -> Result<(), ExternalIrqClaim>,
    ) -> bool {
        let Some(mut claim) = self.completion.take() else {
            return false;
        };
        // An IMSIC read has already consumed the message. Only a guest APLIC
        // source may defer the gateway, and it must be masked before handoff.
        #[cfg(target_arch = "riscv64")]
        if let ExternalIrqClaim::Aplic(aplic) = &mut claim
            && !aplic.defer()
        {
            self.completion = Some(claim);
            return false;
        }
        self.completion = publish(claim).err();
        self.completion.is_none()
    }
}

pub(super) fn begin_irq(raw: usize) -> Option<ActiveIrq> {
    match classify_riscv_trap(raw) {
        RiscvTrapIrq::Timer => Some(ActiveIrq {
            id: systick_irq(),
            completion: None,
        }),
        RiscvTrapIrq::Ipi => {
            // SAFETY: acknowledge only this hart's supervisor software IRQ;
            // the trap transaction owns this pending notification.
            unsafe {
                sip::clear_ssoft();
            }
            Some(ActiveIrq {
                id: riscv_cpu_local_irq_from_raw(raw).expect("classified supervisor software IRQ"),
                completion: None,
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

pub(super) fn local_irq_set_enable(raw: usize, enable: bool) -> Result<(), IrqError> {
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
pub(super) fn init_cpu(cpu_idx: usize, role: CpuBootRole) -> Result<(), IrqError> {
    // SAFETY: only changes local supervisor IRQ inputs during boot.
    unsafe {
        sie::clear_sext();
        sie::set_ssoft();
        sie::set_stimer();
    }
    let ready = match external_backend() {
        Some(ExternalIrqBackend::Plic) => plic::init_cpu(cpu_idx, role)?,
        #[cfg(target_arch = "riscv64")]
        Some(ExternalIrqBackend::AplicImsic(controller)) => {
            controller.init_current_imsic(cpu_idx, role)
        }
        None => false,
    };
    if ready {
        // SAFETY: this hart's external endpoint is initialized, and this only
        // opens the local external input without changing global SIE.
        unsafe { sie::set_sext() };
    }
    Ok(())
}

fn begin_external_irq() -> Option<ActiveIrq> {
    // Boot opens SEIE only after initializing the selected local endpoint.
    if !sie::read().sext() {
        return None;
    }
    match external_backend()? {
        ExternalIrqBackend::Plic => {
            let claim = plic::claim_external_irq()?;
            Some(ActiveIrq {
                id: claim.id(),
                completion: Some(ExternalIrqClaim::Plic(claim)),
            })
        }
        #[cfg(target_arch = "riscv64")]
        ExternalIrqBackend::AplicImsic(controller) => {
            let claim = controller.claim_current()?;
            Some(ActiveIrq {
                id: claim.id(),
                completion: Some(ExternalIrqClaim::Aplic(claim)),
            })
        }
    }
}
