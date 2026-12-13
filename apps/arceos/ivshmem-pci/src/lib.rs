#![no_std]

//! ArceOS glue for the AxVisor ivshmem PCI endpoint.
//!
//! The device API is compiled only with the `arceos` feature so that other
//! users of this package do not accidentally acquire ArceOS mappings. Guest
//! protocol state machines remain outside this low-level device boundary.

mod record;

pub use record::{MessageRecordEndpoint, RecordProgress};

#[cfg(feature = "arceos")]
mod arceos;
#[cfg(feature = "arceos")]
mod ivshmem;

#[cfg(feature = "arceos")]
pub use arceos::{
    DOORBELL_SOURCE_BITMAP_WORDS, EVENT_STATUS_DOORBELL, EVENT_STATUS_PEER_EPOCH, IvshmemIdentity,
    IvshmemLayout, IvshmemPciDevice, IvshmemPciError, OutputSection,
};
#[cfg(feature = "arceos")]
pub use ivshmem::{
    IVSHMEM_MAX_RECORD_BYTES, IVSHMEM_MAX_TIMEOUT_MS, IvshmemDevice, IvshmemDeviceError,
    IvshmemDeviceInfo, IvshmemEndpoint, IvshmemEndpointInfo, IvshmemError, IvshmemPeerList,
    IvshmemPeerRole, IvshmemPendingEndpoint, IvshmemPendingInfo, IvshmemSession, ivshmem_close,
    ivshmem_list_peers, ivshmem_open, ivshmem_open_peer, ivshmem_read_shared, ivshmem_recv,
    ivshmem_send, ivshmem_write_shared,
};
