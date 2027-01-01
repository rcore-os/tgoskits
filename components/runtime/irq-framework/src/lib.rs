//! Interrupt domain registry, action management, and typed dispatch framework.

#![no_std]

extern crate alloc;

mod action;
mod descriptor;
mod lock;
mod registry;
mod threaded;
mod types;

pub use registry::{GlobalIrqReservation, Registry, ThreadedIrq, ThreadedRoute};
pub use threaded::DeferredActivation;
pub use types::{
    AcpiGsiController, AcpiGsiRoute, AcpiIrqPolarity, AcpiIrqTrigger, AutoEnable, BoxedIrqHandler,
    ConcurrentBoxedIrqHandler, CpuId, CpuMask, CpuMaskIter, HwIrq, IrqAffinity, IrqContext,
    IrqDomainId, IrqError, IrqExecution, IrqFault, IrqHandle, IrqId, IrqLineState, IrqOps,
    IrqOrigin, IrqOutcome, IrqPlacement, IrqRequest, IrqReturn, IrqScope, IrqSource, IrqStatus,
    IrqTrigger, ShareMode, TrapVector,
};
