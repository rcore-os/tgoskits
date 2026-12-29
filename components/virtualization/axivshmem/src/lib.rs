#![no_std]

//! Message V1 queues, sessions, and shared payloads over ivshmem peer outputs.

#[cfg(test)]
extern crate std;

mod descriptor;
mod endpoint;
mod epoch;
mod event;
mod ivshmem;
mod message;
mod record;

pub use descriptor::{IvshmemPayloadDescriptor, IvshmemPayloadDescriptorError};
pub use endpoint::IvshmemEndpoints;
pub use epoch::PeerEpochTracker;
pub use event::{IvshmemPeerEventWaiter, fallback_poll, record_peer_event};
pub use ivshmem::{
    IVSHMEM_LANE_MAX_PEERS, IVSHMEM_LANE_PAYLOAD_OFFSET, IVSHMEM_PCI_FEATURE_MESSAGE_LANES,
    IvshmemFeatureNegotiation, IvshmemFeatures, IvshmemLaneError, IvshmemLaneLayout,
    IvshmemMessageError, IvshmemMessagePort, IvshmemPayloadError, IvshmemPayloadMetadata,
    IvshmemPayloadSession, IvshmemPayloadView, IvshmemPayloadWriter, IvshmemRegionRole,
    IvshmemSessionState,
};
pub use message::{
    IvshmemMessageId, IvshmemMessageMeta, IvshmemMessageReceiver, IvshmemMessageSender,
    IvshmemMessageTransferError, IvshmemReceiveProgress, IvshmemSendProgress,
};
pub use record::{MessageRecordEndpoint, RecordProgress};

/// Size in bytes of one opaque queue slot.
pub const IVSHMEM_SLOT_SIZE: usize = 256;
/// Size in bytes of the Message V1 frame header.
pub const IVSHMEM_MESSAGE_HEADER_SIZE: usize = 24;
/// Maximum logical-message fragment carried by one V1 slot.
pub const IVSHMEM_SLOT_FRAGMENT_CAPACITY: usize = IVSHMEM_SLOT_SIZE - IVSHMEM_MESSAGE_HEADER_SIZE;
/// Number of slots in one ivshmem message channel.
pub const IVSHMEM_RING_CAPACITY: usize = 31;
/// Bytes occupied by the fixed ivshmem message channel of one peer lane.
///
/// This is the control prefix reserved in every owner output section before
/// the optional direct-payload window.
pub const IVSHMEM_MESSAGE_CHANNEL_SIZE: usize =
    IVSHMEM_SLOT_SIZE + IVSHMEM_RING_CAPACITY * IVSHMEM_SLOT_SIZE;
/// Default bounded polling budget used after no peer IRQ event is observed.
pub const IVSHMEM_DEFAULT_FALLBACK_POLL_ROUNDS: usize = 100_000;

const _: () = assert!(IVSHMEM_MESSAGE_CHANNEL_SIZE == 8192);

#[cfg(test)]
mod tests;
