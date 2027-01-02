//! Retained activations for controller-driven task-side interrupt dispatch.

use crate::{CpuId, CpuMask, IrqId};

/// Controller work associated with an acknowledged source.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeferredActivation {
    /// The owning CPU must deactivate the token after all callbacks return.
    Active(usize),
    /// The controller completed its message acknowledgement with no active state.
    Message,
}

pub(crate) const MAX_DISPATCH_CPUS: usize = CpuMask::CAPACITY;

#[derive(Clone, Copy)]
pub(crate) struct PendingDispatch {
    pub(crate) activation: DeferredActivation,
    pub(crate) cpu: CpuId,
    pub(crate) head: usize,
    pub(crate) count: usize,
}

#[derive(Default)]
pub(crate) struct DispatchQueue {
    pub(crate) first: Option<IrqId>,
    pub(crate) last: Option<IrqId>,
}
