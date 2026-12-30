//! VirtIO network header layouts and checksum/segmentation metadata.
use rd_net::{NetError, TxNetworkProtocol, TxSubmitOptions, TxTransportProtocol};
use virtio_spec::net::{Hdr, HdrF, HdrGso};
use zerocopy::IntoBytes;

use super::{BUFFER_SIZE, Features};

/// Bytes of the `virtio_net_hdr` prefix both layouts share.
pub(super) const HEADER_PREFIX: usize = core::mem::offset_of!(Hdr, num_buffers);

/// Bytes of the modern `virtio_net_hdr`.
///
/// VirtIO 1.2 section 5.1.6.1 defines the structure with `num_buffers`, and
/// section 5.1.6.3 only makes the field's value meaningful when
/// `VIRTIO_NET_F_MRG_RXBUF` is negotiated. The field therefore keeps its place in
/// the modern header even for the single-frame delivery this driver uses, which
/// is why a modern device reads one frame at byte twelve.
const HEADER_LEN_MODERN: usize = size_of::<Hdr>();

/// Bytes of the legacy `virtio_net_hdr`, which carries no `num_buffers`.
const HEADER_LEN_LEGACY: usize = HEADER_PREFIX;

/// Widest header this driver allocates, whichever layout it ends up using.
pub(super) const HEADER_LEN_MAX: usize = HEADER_LEN_MODERN;

/// Bytes of the frame one receive completion carries, when it carries one.
///
/// The reported length has to cover this layout's header and stay inside the
/// buffer the device was given, and, with no offload feature negotiated, the
/// header prefix has to be the all-zero one this driver expects: a device that
/// asks for a partial checksum or a segmentation this driver never accepted
/// cannot have produced a complete frame, so the completion is not a packet.
pub(super) fn received_frame_len(
    prefix: &[u8],
    reported: u32,
    capacity: usize,
    header_len: usize,
) -> Option<usize> {
    if prefix.iter().any(|byte| *byte != 0) {
        return None;
    }
    let reported = reported as usize;
    let limit = capacity.min(BUFFER_SIZE);
    if reported <= header_len || reported > limit {
        return None;
    }
    Some(reported - header_len)
}

/// Bytes of the `virtio_net_hdr` the negotiated features require.
///
/// `VIRTIO_F_VERSION_1` is what selects the modern layout, and it is negotiated
/// exactly when the transport is not legacy.
pub(super) fn negotiated_header_len(features: Features) -> usize {
    if !features.contains(Features::VERSION_1) {
        HEADER_LEN_LEGACY
    } else {
        HEADER_LEN_MODERN
    }
}

// VirtIO NEEDS_CSUM consumes a partial pseudo-header checksum. The
// portable contract instead supplies a zero checksum field. Reconstruct
// the seed from the packet before handing ownership back to the device.
pub(super) fn prepare_tx_header(
    features: Features,
    options: TxSubmitOptions,
    frame: &mut [u8],
    fields: &mut [u8; HEADER_LEN_MAX],
) -> Result<(), NetError> {
    let c = options.checksum.ok_or(NetError::NotSupported)?;
    if !features.contains(Features::CSUM) {
        return Err(NetError::NotSupported);
    }
    let start = usize::from(c.transport_offset);
    let (field, protocol, min_len) = match c.transport {
        TxTransportProtocol::Tcp => (16u16, 6u32, 20),
        TxTransportProtocol::Udp => (6u16, 17u32, 8),
    };
    if start + min_len > frame.len() {
        return Err(NetError::InvalidParts);
    }
    let ip_len = match c.network {
        TxNetworkProtocol::Ipv4 => 20,
        TxNetworkProtocol::Ipv6 => 40,
    };
    let ip = start
        .checked_sub(ip_len)
        .filter(|&i| i >= 14)
        .ok_or(NetError::InvalidParts)?;
    let (addresses, length) = match c.network {
        TxNetworkProtocol::Ipv4 if frame[ip] == 0x45 && u32::from(frame[ip + 9]) == protocol => (
            &frame[ip + 12..start],
            usize::from(u16::from_be_bytes([frame[ip + 2], frame[ip + 3]]))
                .checked_sub(20)
                .ok_or(NetError::InvalidParts)?,
        ),
        TxNetworkProtocol::Ipv6 if frame[ip] >> 4 == 6 && u32::from(frame[ip + 6]) == protocol => (
            &frame[ip + 8..start],
            usize::from(u16::from_be_bytes([frame[ip + 4], frame[ip + 5]])),
        ),
        _ => return Err(NetError::NotSupported),
    };
    // VirtIO checksums to the end of the descriptor, including any padding.
    if start + length != frame.len() {
        return Err(NetError::NotSupported);
    }
    let fold = |bytes: &[u8], initial: u32| {
        let mut sum = bytes.as_chunks::<2>().0.iter().fold(initial, |sum, &word| {
            sum + u32::from(u16::from_be_bytes(word))
        });
        while sum > 0xffff {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        sum as u16
    };
    let seed = fold(addresses, protocol + length as u32);
    let mut header = Hdr {
        flags: HdrF::NEEDS_CSUM,
        csum_start: c.transport_offset.into(),
        csum_offset: field.into(),
        ..Default::default()
    };
    if let Some(mss) = options.tso_mss {
        if c.transport != TxTransportProtocol::Tcp {
            return Err(NetError::NotSupported);
        }
        let hdr_len = start + usize::from(frame[start + 12] >> 4) * 4;
        let (feature, gso_type) = match c.network {
            TxNetworkProtocol::Ipv4 => (Features::HOST_TSO4, HdrGso::Tcpv4),
            TxNetworkProtocol::Ipv6 => (Features::HOST_TSO6, HdrGso::Tcpv6),
        };
        if !features.contains(feature) || mss == 0 || hdr_len < start + 20 || hdr_len >= frame.len()
        {
            return Err(NetError::NotSupported);
        }
        header.gso_type = gso_type.into();
        header.hdr_len = (hdr_len as u16).into();
        header.gso_size = mss.into();
    }
    fields.copy_from_slice(header.as_bytes());
    let index = start + usize::from(field);
    frame[index..index + 2].copy_from_slice(&seed.to_be_bytes());
    if c.network == TxNetworkProtocol::Ipv4 {
        frame[ip + 10..ip + 12].fill(0);
        let sum = !fold(&frame[ip..start], 0);
        frame[ip + 10..ip + 12].copy_from_slice(&sum.to_be_bytes());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tcpv6_segmentation_requires_its_own_feature_and_partial_checksum() {
        let mut frame = [0_u8; 14 + 40 + 20 + 131];
        frame[14] = 0x60;
        frame[18..20].copy_from_slice(&151u16.to_be_bytes());
        frame[20] = 6;
        frame[37] = 1;
        frame[53] = 2;
        frame[66] = 0x50;
        let mut options = TxSubmitOptions::deferred(Some(rd_net::TxChecksumOffload {
            network: TxNetworkProtocol::Ipv6,
            transport: TxTransportProtocol::Tcp,
            transport_offset: 54,
        }));
        options.tso_mss = Some(128);
        let mut fields = [0; HEADER_LEN_MAX];
        assert!(
            prepare_tx_header(
                Features::CSUM | Features::HOST_TSO4,
                options,
                &mut frame,
                &mut fields
            )
            .is_err()
        );
        prepare_tx_header(
            Features::CSUM | Features::HOST_TSO6,
            options,
            &mut frame,
            &mut fields,
        )
        .unwrap();
        // NEEDS_CSUM, TCPv6, 74-byte headers, 128-byte MSS, checksum at 54+16.
        assert_eq!(&fields[..10], &[1, 4, 74, 0, 128, 0, 54, 0, 16, 0]);
        assert_eq!(frame[70..72], 160u16.to_be_bytes());
    }

    /// A header the device writes when it offers no offload to the driver.
    const ZERO_HEADER: [u8; HEADER_PREFIX] = [0; HEADER_PREFIX];

    #[test]
    fn a_completion_is_a_frame_only_when_it_covers_the_header_inside_the_buffer() {
        assert_eq!(
            received_frame_len(&ZERO_HEADER, 24, BUFFER_SIZE, HEADER_LEN_LEGACY),
            Some(14)
        );
        // The modern layout reserves `num_buffers`, so the same completion
        // carries a frame two bytes shorter.
        assert_eq!(
            received_frame_len(&ZERO_HEADER, 24, BUFFER_SIZE, HEADER_LEN_MODERN),
            Some(12)
        );
        // The header alone carries no frame.
        assert_eq!(
            received_frame_len(&ZERO_HEADER, 12, BUFFER_SIZE, HEADER_LEN_MODERN),
            None
        );
        // A report that does not cover the header cannot describe one.
        assert_eq!(
            received_frame_len(&ZERO_HEADER, 4, BUFFER_SIZE, HEADER_LEN_LEGACY),
            None
        );
        // A report past the published buffer is not inside the space the device
        // was given, even when the pool would have room for it.
        assert_eq!(
            received_frame_len(
                &ZERO_HEADER,
                (BUFFER_SIZE + 1) as u32,
                BUFFER_SIZE,
                HEADER_LEN_LEGACY
            ),
            None
        );
        assert_eq!(
            received_frame_len(&ZERO_HEADER, 24, HEADER_LEN_LEGACY + 13, HEADER_LEN_LEGACY),
            None
        );
    }

    #[test]
    fn a_header_that_asks_for_an_unnegotiated_offload_is_not_a_packet() {
        // `VIRTIO_NET_HDR_F_NEEDS_CSUM` is a partial-checksum request this driver
        // never accepted, whatever the reported length says.
        let mut needs_csum = ZERO_HEADER;
        needs_csum[0] = 1;
        assert_eq!(
            received_frame_len(&needs_csum, 64, BUFFER_SIZE, HEADER_LEN_MODERN),
            None
        );

        // A GSO type without any segmentation feature is the same kind of claim.
        let mut segmented = ZERO_HEADER;
        segmented[1] = 1;
        assert_eq!(
            received_frame_len(&segmented, 64, BUFFER_SIZE, HEADER_LEN_MODERN),
            None
        );
    }
}
