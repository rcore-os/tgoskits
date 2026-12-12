//! Supervisor APLIC sources backed by an exclusively owned IMSIC ID namespace.
mod aplic;
mod imsic;

pub(super) use aplic::{
    AplicClaim, AplicController, activate_guest_sources, claim_host_line, finish_deferred,
    irq_set_affinity, release_host_line, retire_guest_source,
};
