//! Exercise the same host leases, claim slots and tokens used by AxVM.

use std::vec::Vec;

use ax_irq::{
    CpuId, HwIrq, IrqDomainId, IrqError, IrqId,
    riscv64_hv::{self as hv, ExternalClaimToken, GuestIrqLease, GuestIrqUse, IrqTranslation},
};
use ax_plat::irq::ControllerIrqTrigger;
use ax_sync::RawSpinLock;

static ACCEPTED: RawSpinLock<Option<ExternalClaimToken>> = RawSpinLock::new(None);

pub(super) fn accept(token: ExternalClaimToken) -> Result<(), ExternalClaimToken> {
    assert!(hv::valid_guest_external_claim(&token));
    let mut claim = ACCEPTED.lock_irqsave();
    if claim.is_some() {
        return Err(token);
    }
    *claim = Some(token);
    Ok(())
}

pub(super) fn complete(lease: &GuestIrqLease) {
    let token = ACCEPTED
        .lock_irqsave()
        .take()
        .expect("outstanding guest claim");
    assert_eq!(Some(token.binding()), lease.binding());
    // The controller can reassert immediately on EOI. Publication must
    // run on that same CPU before it can accept the next physical edge.
    let expected = token.binding().receiver().0;
    let mut committed_on = None;
    hv::complete_guest_external_claim(token, &mut || {
        assert!(
            committed_on
                .replace(arceos::percpu::this_cpu_id())
                .is_none()
        );
    })
    .unwrap();
    assert_eq!(
        committed_on,
        Some(expected),
        "completion published off the receiver CPU"
    );
}

pub(super) fn is_empty() -> bool {
    ACCEPTED.lock_irqsave().is_none()
}

pub(super) fn pin_to_boot_cpu() {
    use std::os::arceos::api::task::{AxCpuMask, ax_set_current_affinity};
    ax_set_current_affinity(AxCpuMask::one_shot(0)).unwrap();
    while arceos::percpu::this_cpu_id() != 0 {
        std::thread::yield_now();
    }
}

pub(super) fn activate(
    domain: IrqDomainId,
    sources: &[(u32, Option<ControllerIrqTrigger>)],
    cpu: usize,
) -> Result<Vec<GuestIrqLease>, IrqError> {
    let mut leases = Vec::with_capacity(sources.len());
    let result = (|| {
        for &(source, trigger) in sources {
            let id = IrqId::new(domain, HwIrq(source));
            leases.push(GuestIrqLease::acquire(
                IrqTranslation { id, trigger },
                CpuId(cpu),
                GuestIrqUse::AssignedDevice,
            )?);
        }
        GuestIrqLease::activate(&mut leases)
    })();
    match result {
        Ok(()) => Ok(leases),
        Err(error) => {
            close(leases);
            Err(error)
        }
    }
}

pub(super) fn close(mut leases: Vec<GuestIrqLease>) {
    for lease in leases.iter_mut().rev() {
        lease.mask().unwrap();
    }
    for lease in leases.iter_mut().rev() {
        lease.synchronize().unwrap();
        lease.release().unwrap();
    }
}
