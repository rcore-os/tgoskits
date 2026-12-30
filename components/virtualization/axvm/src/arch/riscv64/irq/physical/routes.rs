//! One preallocated route per guest source. The source is only an array
//! index. The installed key also checks controller, slot and lease identity.

use std::sync::{Arc, atomic::Ordering};

use ax_irq::riscv64_hv::{
    ExternalClaimToken as Token, HostIrqBinding, complete_guest_external_claim,
    valid_guest_external_claim,
};
use ax_std::os::arceos::sync::RawSpinLock;
use riscv_vplic::PLIC_NUM_SOURCES;

use super::{Guest, RunInputs, busy, delivery::Delivery, host_error};
use crate::AxVmResult;

static ROUTES: [RouteSlot; PLIC_NUM_SOURCES] =
    [const { RouteSlot(RawSpinLock::new(None)) }; PLIC_NUM_SOURCES];

pub(super) fn route(source: usize) -> &'static RouteSlot {
    &ROUTES[source]
}

pub(in super::super) fn publish_physical_claim_from_irq(token: Token) -> Result<(), Token> {
    let source = token.irq().hwirq.0 as usize;
    if !(1..PLIC_NUM_SOURCES).contains(&source) || !valid_guest_external_claim(&token) {
        return Err(token);
    }
    route(source).publish(token, |inputs| inputs.notify.notify())
}

pub(super) struct RouteSlot(RawSpinLock<Option<Route>>);

struct Route {
    key: HostIrqBinding,
    inputs: Arc<RunInputs>,
    readers: usize,
    delivery: Delivery,
}

impl RouteSlot {
    pub(super) fn install(&self, key: HostIrqBinding, inputs: &Arc<RunInputs>) -> AxVmResult {
        let mut slot = self.0.lock_irqsave();
        if slot.is_some() {
            drop(slot);
            return Err(busy("source is already assigned"));
        }
        *slot = Some(Route {
            key,
            inputs: inputs.clone(),
            readers: 0,
            delivery: Delivery::Idle,
        });
        Ok(())
    }

    pub(super) fn publish(
        &self,
        token: Token,
        notify: impl FnOnce(&RunInputs),
    ) -> Result<(), Token> {
        let inputs = {
            let mut slot = self.0.lock_irqsave();
            let Some(route) = slot.as_mut() else {
                return Err(token);
            };
            if route.key != token.binding() || !route.inputs.accepting.load(Ordering::Acquire) {
                return Err(token);
            }
            route.delivery.publish(token)?;
            route.readers += 1;
            route.inputs.clone()
        };
        // Even an immediate guest EOI can complete while we notify. Keep the
        // route's strong reference until this temporary one has been dropped.
        notify(&inputs);
        drop(inputs);
        self.0
            .lock_irqsave()
            .as_mut()
            .expect("reader pins route")
            .readers -= 1;
        Ok(())
    }

    pub(super) fn inject(
        &self,
        inputs: &Arc<RunInputs>,
        publish: impl FnOnce() -> AxVmResult,
    ) -> AxVmResult {
        let owner = {
            let mut slot = self.0.lock_irqsave();
            let Some(route) = slot.as_mut() else {
                return Ok(());
            };
            if !Arc::ptr_eq(&route.inputs, inputs) || !inputs.accepting.load(Ordering::Acquire) {
                return Ok(());
            }
            route.delivery.begin_injection()
        };
        let Some(owner) = owner else {
            return Ok(());
        };
        let result = publish();
        let completion = self
            .0
            .lock_irqsave()
            .as_mut()
            .expect("injection pins route")
            .delivery
            .finish_injection(owner, result.is_ok());
        if let Some(token) = completion {
            self.complete(token)?;
        }
        result
    }

    pub(super) fn guest_eoi(&self, guest: &Arc<Guest>) -> AxVmResult {
        let owner = {
            let mut slot = self.0.lock_irqsave();
            slot.as_mut()
                .filter(|route| Arc::ptr_eq(&route.inputs.guest, guest))
                .and_then(|route| route.delivery.eoi())
        };
        if let Some(token) = owner {
            self.complete(token)?;
        }
        Ok(())
    }

    pub(super) fn check_quiet(&self, inputs: &Arc<RunInputs>) -> AxVmResult {
        let quiet = self
            .0
            .lock_irqsave()
            .as_ref()
            .is_some_and(|route| route.quiet(inputs));
        if !quiet {
            return Err(busy(
                "physical IRQ ingress, injection or completion in progress",
            ));
        }
        Ok(())
    }

    pub(super) fn drain(&self, inputs: &Arc<RunInputs>) -> AxVmResult {
        let owner = {
            let mut slot = self.0.lock_irqsave();
            let Some(route) = slot.as_mut().filter(|route| route.quiet(inputs)) else {
                drop(slot);
                return Err(busy("physical IRQ completion in progress"));
            };
            route.delivery.take_for_completion()
        };
        if let Some(token) = owner {
            self.complete(token)?;
        }
        Ok(())
    }

    fn complete(&self, owner: Token) -> AxVmResult {
        complete_guest_external_claim(owner, &mut || self.finish_completion(None)).map_err(
            |failure| {
                let (retry, error) = failure.into_parts();
                self.finish_completion(Some(retry));
                host_error("complete physical IRQ claim", error)
            },
        )
    }

    fn finish_completion(&self, retry: Option<Token>) {
        self.0
            .lock_irqsave()
            .as_mut()
            .expect("completion pins route")
            .delivery
            .finish_completion(retry);
    }

    pub(super) fn remove(&self, inputs: &Arc<RunInputs>) -> AxVmResult {
        let removed = self
            .0
            .lock_irqsave()
            .take_if(|route| route.quiet(inputs) && matches!(route.delivery, Delivery::Idle));
        if removed.is_none() {
            return Err(busy("cannot remove another run or an active PLIC source"));
        }
        Ok(())
    }
}

impl Route {
    fn quiet(&self, inputs: &Arc<RunInputs>) -> bool {
        Arc::ptr_eq(&self.inputs, inputs)
            && !inputs.accepting.load(Ordering::Acquire)
            && self.readers == 0
            && !self.delivery.executing()
    }
}
