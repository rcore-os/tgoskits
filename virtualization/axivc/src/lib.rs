#![no_std]

//! Shared-memory logical-message protocol helpers for AxVisor IVC channels.
//!
//! The crate transports allocation-free, fragmented messages over either two
//! opaque single-producer/single-consumer slot rings or two owner-only ivshmem
//! output regions. Hypercalls, PCI discovery, GPA mapping, IRQ registration,
//! blocking waits, and application payload semantics remain in guest OS glue.

#[cfg(test)]
extern crate std;

mod descriptor;
mod endpoint;
mod event;
mod ivshmem;
mod message;
mod region;
mod ring;

pub use descriptor::{IvshmemPayloadDescriptor, IvshmemPayloadDescriptorError};
pub use endpoint::IvcEndpoints;
pub use event::{IvcPeerEventWaiter, fallback_poll, record_peer_event};
pub use ivshmem::{
    IVSHMEM_LANE_MAX_PEERS, IVSHMEM_LANE_PAYLOAD_OFFSET, IVSHMEM_PCI_FEATURE_MESSAGE_LANES,
    IvshmemFeatureNegotiation, IvshmemFeatures, IvshmemLaneError, IvshmemLaneLayout,
    IvshmemMessageError, IvshmemMessagePort, IvshmemPayloadError, IvshmemPayloadMetadata,
    IvshmemPayloadSession, IvshmemPayloadView, IvshmemPayloadWriter, IvshmemRegionRole,
    IvshmemSessionState,
};
pub use message::{
    IvcMessageError, IvcMessageId, IvcMessageMeta, IvcMessageReceiver, IvcMessageSender,
    IvcReceiveProgress, IvcSendProgress,
};
pub use region::IvcRegion;
pub use ring::IvcRingDirection;

/// Magic value stored in the IVC region header.
pub const IVC_REGION_MAGIC: u32 = 0x4956_4332;
/// Current incompatible shared-memory queue-layout version.
pub const IVC_REGION_VERSION: u16 = 3;
/// Size in bytes of one opaque queue slot.
pub const IVC_SLOT_SIZE: usize = 256;
/// Size in bytes of the Message V1 frame header.
pub const IVC_MESSAGE_HEADER_SIZE: usize = 24;
/// Maximum logical-message fragment carried by one V1 slot.
pub const IVC_SLOT_FRAGMENT_CAPACITY: usize = IVC_SLOT_SIZE - IVC_MESSAGE_HEADER_SIZE;
/// Number of slots per one-way ring.
pub const IVC_RING_CAPACITY: usize = 32;
/// Default bounded polling budget used after no peer IRQ event is observed.
pub const IVC_DEFAULT_FALLBACK_POLL_ROUNDS: usize = 100_000;

#[cfg(test)]
mod tests;
