//! Supervisor APLIC sources backed by an exclusively owned IMSIC ID namespace.
mod aplic;
mod imsic;

pub(super) use aplic::{AplicClaim, AplicController, irq_set_affinity};
