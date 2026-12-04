//! ArceOS re-export of the shared logical-record interface.
//!
//! `axivshmem` owns the interface because every adapter needs it: the ArceOS
//! endpoint implements it, and non-ArceOS adapters that only consume records
//! must not depend on an ArceOS package. This module keeps the historical
//! `arceos_ivshmem_pci::{MessageRecordEndpoint, RecordProgress}` paths valid
//! for existing ArceOS consumers while there is exactly one definition.

pub use axivshmem::{MessageRecordEndpoint, RecordProgress};
