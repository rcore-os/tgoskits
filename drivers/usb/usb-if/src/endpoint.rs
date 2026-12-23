use alloc::vec::Vec;
use core::ptr::NonNull;

use crate::{descriptor::EndpointDescriptor, host::ControlSetup};
pub use crate::{descriptor::EndpointType, transfer::Direction};

/// USB endpoint address byte combining the endpoint number and direction bit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EndpointAddress(u8);

impl EndpointAddress {
    /// Default control endpoint address (endpoint zero, raw value `0`).
    pub const CONTROL: Self = Self(0);

    /// Wraps a raw `bEndpointAddress` byte without validating its reserved bits.
    pub const fn new(raw: u8) -> Self {
        Self(raw)
    }

    /// Returns the raw `bEndpointAddress` byte.
    pub const fn raw(self) -> u8 {
        self.0
    }

    /// Returns the direction encoded in bit 7 of the endpoint address.
    pub fn direction(self) -> Direction {
        Direction::from_address(self.0)
    }
}

impl From<u8> for EndpointAddress {
    fn from(value: u8) -> Self {
        Self::new(value)
    }
}

impl From<EndpointAddress> for u8 {
    fn from(value: EndpointAddress) -> Self {
        value.raw()
    }
}

/// Opaque identifier assigned by the host controller to a submitted transfer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RequestId(u64);

impl RequestId {
    /// Wraps a backend-specific raw request identifier.
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    /// Returns the backend-specific raw request identifier.
    pub const fn raw(self) -> u64 {
        self.0
    }
}

/// Descriptor-derived configuration of a USB endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EndpointInfo {
    /// Endpoint address, including the endpoint number and direction bit.
    pub address: EndpointAddress,
    /// Transfer scheduling type (control, bulk, interrupt, or isochronous).
    pub transfer_type: EndpointType,
    /// Direction of data movement on this endpoint.
    pub direction: Direction,
    /// Maximum packet payload size in bytes for one packet.
    pub max_packet_size: u16,
    /// Number of packets transferred per microframe (`1`, `2`, or `3`).
    pub packets_per_microframe: usize,
    /// Polling interval from `bInterval`; units depend on endpoint speed and type.
    pub interval: u8,
}

impl EndpointInfo {
    /// Returns the default endpoint-zero control configuration.
    ///
    /// The default uses a 64-byte maximum packet, one packet per microframe,
    /// and an OUT direction marker, matching the endpoint-zero convention.
    pub const fn control() -> Self {
        Self {
            address: EndpointAddress::CONTROL,
            transfer_type: EndpointType::Control,
            direction: Direction::Out,
            max_packet_size: 64,
            packets_per_microframe: 1,
            interval: 0,
        }
    }
}

impl From<&EndpointDescriptor> for EndpointInfo {
    fn from(desc: &EndpointDescriptor) -> Self {
        Self {
            address: EndpointAddress::new(desc.address),
            transfer_type: desc.transfer_type,
            direction: desc.direction,
            max_packet_size: desc.max_packet_size,
            packets_per_microframe: desc.packets_per_microframe,
            interval: desc.interval,
        }
    }
}

/// Raw pointer and byte length describing a caller-owned transfer buffer.
///
/// # Safety
///
/// The pointed-to memory must remain valid for the complete transfer lifetime.
/// `len` bytes must be readable for OUT transfers and writable for IN
/// transfers, and the backing allocation must not be mutated concurrently.
#[derive(Clone, Copy)]
pub struct TransferBuffer {
    /// Non-null pointer to the first byte of the transfer buffer.
    pub ptr: NonNull<u8>,
    /// Buffer length in bytes.
    pub len: usize,
}

unsafe impl Send for TransferBuffer {}
unsafe impl Sync for TransferBuffer {}

impl TransferBuffer {
    /// Creates a writable transfer buffer descriptor from a mutable byte slice.
    ///
    /// Returns `None` only if the slice pointer is null. The caller must keep
    /// the slice alive and exclusively borrowed until the transfer completes.
    pub fn from_mut_slice(slice: &mut [u8]) -> Option<Self> {
        NonNull::new(slice.as_mut_ptr()).map(|ptr| Self {
            ptr,
            len: slice.len(),
        })
    }

    /// Creates a transfer buffer descriptor from a byte slice.
    ///
    /// Returns `None` only if the slice pointer is null. The caller must keep
    /// the slice alive until the transfer completes and must only use this
    /// constructor for data that the host controller will not write.
    pub fn from_slice(slice: &[u8]) -> Option<Self> {
        NonNull::new(slice.as_ptr() as *mut u8).map(|ptr| Self {
            ptr,
            len: slice.len(),
        })
    }
}

/// Transfer scheduling class used by an endpoint request.
#[derive(Clone)]
pub enum TransferKind {
    /// Control transfer governed by a USB SETUP packet.
    Control(#[doc = "Decoded SETUP packet fields for the control transfer."] ControlSetup),
    /// Bulk transfer using error-checked, non-periodic packets.
    Bulk,
    /// Interrupt transfer polled at the endpoint interval.
    Interrupt,
    /// Periodic isochronous transfer split into packets of the requested sizes.
    Isochronous {
        /// Requested byte length of each isochronous packet, in transfer order.
        packet_lengths: Vec<usize>,
    },
}

impl TransferKind {
    /// Returns the control SETUP fields when this is a control transfer.
    pub fn get_control(&self) -> Option<&ControlSetup> {
        match self {
            TransferKind::Control(setup) => Some(setup),
            _ => None,
        }
    }

    /// Returns the per-packet byte lengths when this is an isochronous transfer.
    pub fn iso_packet_lengths(&self) -> Option<&[usize]> {
        match self {
            TransferKind::Isochronous { packet_lengths } => Some(packet_lengths),
            _ => None,
        }
    }
}

/// Requested size of one packet in an isochronous transfer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IsoPacketRequest {
    /// Packet payload length in bytes.
    pub length: usize,
}

/// Complete transfer request submitted to an endpoint.
#[derive(Clone)]
pub enum TransferRequest {
    /// Control transfer with a SETUP header, data direction, and optional buffer.
    Control {
        /// Decoded fields of the eight-byte SETUP packet.
        setup: ControlSetup,
        /// Direction of the transfer's optional data stage.
        direction: Direction,
        /// Optional data-stage buffer; `None` denotes a no-data control transfer.
        buffer: Option<TransferBuffer>,
    },
    /// Bulk transfer with a direction and optional data buffer.
    Bulk {
        /// Direction of data movement.
        direction: Direction,
        /// Buffer for the bulk payload, when the request carries data.
        buffer: Option<TransferBuffer>,
    },
    /// Interrupt transfer with a direction and optional data buffer.
    Interrupt {
        /// Direction of data movement.
        direction: Direction,
        /// Buffer for the interrupt payload, when the request carries data.
        buffer: Option<TransferBuffer>,
    },
    /// Isochronous transfer split into per-packet requests.
    Isochronous {
        /// Direction of data movement.
        direction: Direction,
        /// Optional buffer containing the packet payloads contiguously.
        buffer: Option<TransferBuffer>,
        /// Requested size of each isochronous packet.
        packets: Vec<IsoPacketRequest>,
    },
}

impl TransferRequest {
    /// Constructs a control IN request that writes received data into `buffer`.
    pub fn control_in(setup: ControlSetup, buffer: &mut [u8]) -> Self {
        Self::Control {
            setup,
            direction: Direction::In,
            buffer: TransferBuffer::from_mut_slice(buffer),
        }
    }

    /// Constructs a control OUT request that sends data from `buffer`.
    pub fn control_out(setup: ControlSetup, buffer: &[u8]) -> Self {
        Self::Control {
            setup,
            direction: Direction::Out,
            buffer: TransferBuffer::from_slice(buffer),
        }
    }

    /// Constructs a bulk IN request that writes received data into `buffer`.
    pub fn bulk_in(buffer: &mut [u8]) -> Self {
        Self::Bulk {
            direction: Direction::In,
            buffer: TransferBuffer::from_mut_slice(buffer),
        }
    }

    /// Constructs a bulk OUT request that sends data from `buffer`.
    pub fn bulk_out(buffer: &[u8]) -> Self {
        Self::Bulk {
            direction: Direction::Out,
            buffer: TransferBuffer::from_slice(buffer),
        }
    }

    /// Constructs an interrupt IN request that writes received data into `buffer`.
    pub fn interrupt_in(buffer: &mut [u8]) -> Self {
        Self::Interrupt {
            direction: Direction::In,
            buffer: TransferBuffer::from_mut_slice(buffer),
        }
    }

    /// Constructs an interrupt OUT request that sends data from `buffer`.
    pub fn interrupt_out(buffer: &[u8]) -> Self {
        Self::Interrupt {
            direction: Direction::Out,
            buffer: TransferBuffer::from_slice(buffer),
        }
    }

    /// Constructs an isochronous IN request using the supplied packet lengths.
    pub fn iso_in(buffer: &mut [u8], packet_lengths: &[usize]) -> Self {
        Self::Isochronous {
            direction: Direction::In,
            buffer: TransferBuffer::from_mut_slice(buffer),
            packets: packet_lengths
                .iter()
                .copied()
                .map(|length| IsoPacketRequest { length })
                .collect(),
        }
    }

    /// Constructs an isochronous OUT request using the supplied packet lengths.
    pub fn iso_out(buffer: &[u8], packet_lengths: &[usize]) -> Self {
        Self::Isochronous {
            direction: Direction::Out,
            buffer: TransferBuffer::from_slice(buffer),
            packets: packet_lengths
                .iter()
                .copied()
                .map(|length| IsoPacketRequest { length })
                .collect(),
        }
    }

    /// Returns the data-stage direction of this request.
    pub fn direction(&self) -> Direction {
        match self {
            Self::Control { direction, .. }
            | Self::Bulk { direction, .. }
            | Self::Interrupt { direction, .. }
            | Self::Isochronous { direction, .. } => *direction,
        }
    }

    /// Returns the raw data buffer carried by this request, if any.
    pub fn buffer(&self) -> Option<TransferBuffer> {
        match self {
            Self::Control { buffer, .. }
            | Self::Bulk { buffer, .. }
            | Self::Interrupt { buffer, .. }
            | Self::Isochronous { buffer, .. } => *buffer,
        }
    }

    /// Returns the isochronous packet requests, or an empty slice for other kinds.
    pub fn iso_packets(&self) -> &[IsoPacketRequest] {
        match self {
            Self::Isochronous { packets, .. } => packets,
            _ => &[],
        }
    }
}

impl From<TransferRequest> for (TransferKind, Direction, Option<TransferBuffer>) {
    fn from(request: TransferRequest) -> Self {
        match request {
            TransferRequest::Control {
                setup,
                direction,
                buffer,
            } => (TransferKind::Control(setup), direction, buffer),
            TransferRequest::Bulk { direction, buffer } => (TransferKind::Bulk, direction, buffer),
            TransferRequest::Interrupt { direction, buffer } => {
                (TransferKind::Interrupt, direction, buffer)
            }
            TransferRequest::Isochronous {
                direction,
                buffer,
                packets,
            } => (
                TransferKind::Isochronous {
                    packet_lengths: packets.into_iter().map(|packet| packet.length).collect(),
                },
                direction,
                buffer,
            ),
        }
    }
}

impl From<(TransferKind, Direction, Option<TransferBuffer>)> for TransferRequest {
    fn from((kind, direction, buffer): (TransferKind, Direction, Option<TransferBuffer>)) -> Self {
        match kind {
            TransferKind::Control(setup) => Self::Control {
                setup,
                direction,
                buffer,
            },
            TransferKind::Bulk => Self::Bulk { direction, buffer },
            TransferKind::Interrupt => Self::Interrupt { direction, buffer },
            TransferKind::Isochronous { packet_lengths } => Self::Isochronous {
                direction,
                buffer,
                packets: packet_lengths
                    .into_iter()
                    .map(|length| IsoPacketRequest { length })
                    .collect(),
            },
        }
    }
}

/// Final status of a submitted USB transfer or isochronous packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferStatus {
    /// The transfer completed successfully.
    Completed,
    /// The endpoint returned STALL.
    Stalled,
    /// The transfer was cancelled before completion.
    Cancelled,
    /// The host controller reported a bus or transaction error.
    Error,
    /// The packet was not fully serviced; actual_length may include partial data.
    MissedService,
    /// The device or controller overran the packet buffer.
    Overflow,
    /// The USB transaction did not complete successfully.
    ProtocolError,
}

/// Completion information for one isochronous packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IsoPacketResult {
    /// Packet length requested when the transfer was submitted, in bytes.
    pub requested_length: usize,
    /// Number of bytes actually transferred for this packet.
    pub actual_length: usize,
    /// Final status reported for this packet.
    pub status: TransferStatus,
}

/// Completion result for a submitted transfer request.
#[derive(Clone, Debug)]
pub struct TransferCompletion {
    /// Identifier assigned to the request when it was submitted.
    pub request_id: RequestId,
    /// Overall completion status of the transfer.
    pub status: TransferStatus,
    /// Total number of bytes actually transferred.
    pub actual_length: usize,
    /// Per-packet results for an isochronous transfer; empty otherwise.
    pub iso_packets: Vec<IsoPacketResult>,
}
