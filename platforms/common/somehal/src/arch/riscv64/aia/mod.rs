//! Supervisor APLIC sources backed by an exclusively owned IMSIC ID namespace.
mod aplic;
mod imsic;

pub(crate) use aplic::AplicClaim;
pub(super) use aplic::{AplicController, RiscvAplic};
