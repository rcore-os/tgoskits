#![no_std]

//! ArceOS-facing re-export of the shared ivshmem demo protocol.
//!
//! The subscriber framing state machine has no operating-system dependency, so
//! it lives in `ivshmem-demo-protocol` and every adapter shares one copy. This
//! crate only re-exports it beside the record interface that the ArceOS
//! endpoint implements, keeping the ArceOS application surface unchanged.

pub use arceos_ivshmem_pci::{MessageRecordEndpoint, RecordProgress};
pub use ivshmem_demo_protocol::{
    MessageDemoError, MessageDemoEvent, MessageDemoSubscriber, PollOutcome,
};
