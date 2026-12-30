use core::ops::Range;

use thiserror::Error;

use crate::IVSHMEM_MESSAGE_CHANNEL_SIZE;

/// AXIV PCI capability feature bit selecting per-peer Message V1 lanes.
pub const IVSHMEM_PCI_FEATURE_MESSAGE_LANES: u32 = 1 << 1;

/// Byte offset of the payload window within each ivshmem Message V1 lane.
///
/// The channel control window is exactly two 4 KiB pages, so a 16 KiB lane
/// stride leaves an 8 KiB payload window and a page-multiple stride never
/// leaves an unused hole between the channel and its payload.
pub const IVSHMEM_LANE_PAYLOAD_OFFSET: usize = 8 * 1024;

/// Maximum number of ivshmem peers with IDs in `0..IVSHMEM_LANE_MAX_PEERS`.
pub const IVSHMEM_LANE_MAX_PEERS: u32 = 100;

const IVSHMEM_LANE_ALIGNMENT: usize = 4 * 1024;
const IVSHMEM_LANE_MIN_PEERS: u32 = 3;

const _: () = {
    assert!(IVSHMEM_LANE_ALIGNMENT.is_power_of_two());
    // Zero-hole layout: the channel occupies exactly the bytes before the
    // payload window, so a lane stride may not leave an unused gap between the
    // two and a payload window may not start inside the channel.
    assert!(IVSHMEM_LANE_PAYLOAD_OFFSET == IVSHMEM_MESSAGE_CHANNEL_SIZE);
    assert!(IVSHMEM_LANE_PAYLOAD_OFFSET.is_multiple_of(IVSHMEM_LANE_ALIGNMENT));
    assert!(IVSHMEM_LANE_MAX_PEERS >= IVSHMEM_LANE_MIN_PEERS);
};

/// Error returned when ivshmem per-peer lane geometry is invalid.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum IvshmemLaneError {
    /// Per-peer lanes require an explicit profile with 3 through 100 peers.
    #[error("ivshmem lanes require {min}-{max} peers, got {max_peers}")]
    UnsupportedPeerCount {
        /// Peer count supplied to the layout.
        max_peers: u32,
        /// Smallest supported peer count.
        min: u32,
        /// Largest supported peer count.
        max: u32,
    },
    /// The owner output size cannot be divided into whole-page lanes.
    #[error("ivshmem output size {output_size} is not a multiple of {alignment}")]
    OutputSizeNotAligned {
        /// Owner output size supplied to the layout.
        output_size: usize,
        /// Required byte alignment.
        alignment: usize,
    },
    /// The owner output leaves less than the required lane payload offset.
    #[error("ivshmem lane stride {lane_stride} is below the {minimum}-byte minimum")]
    LaneStrideTooSmall {
        /// Calculated lane stride.
        lane_stride: usize,
        /// Minimum stride required before a lane payload may begin.
        minimum: usize,
    },
    /// A lane owner is outside the configured peer range.
    #[error("ivshmem lane owner {owner} is outside 0..{max_peers}")]
    InvalidOwner {
        /// Invalid owner peer ID.
        owner: u32,
        /// Configured peer count.
        max_peers: u32,
    },
    /// A lane target is outside the configured peer range.
    #[error("ivshmem lane target {target} is outside 0..{max_peers}")]
    InvalidTarget {
        /// Invalid target peer ID.
        target: u32,
        /// Configured peer count.
        max_peers: u32,
    },
    /// A peer cannot address its own output as a remote lane.
    #[error("peer {peer} cannot address its own owner output as a remote lane")]
    SamePeer {
        /// Peer selected as both owner and target.
        peer: u32,
    },
    /// A checked geometry or offset calculation overflowed.
    #[error("ivshmem lane geometry arithmetic overflowed")]
    ArithmeticOverflow,
}

/// Checked geometry for per-peer Message V1 lanes in one owner output.
///
/// Each owner output is divided into one lane for every other configured peer.
/// A lane starts with the 8192-byte message channel, leaves its payload window
/// at byte 8192, and ends at [`Self::lane_stride`]. Any rounded-down tail beyond
/// the lanes remains outside this layout.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IvshmemLaneLayout {
    max_peers: u32,
    output_size: usize,
    lane_stride: usize,
}

impl IvshmemLaneLayout {
    /// Validates one multi-peer owner-output geometry.
    ///
    /// `max_peers` must be in `3..=100`, and `output_size` must be page aligned.
    /// The stride is the largest whole 4 KiB multiple no greater than an equal
    /// share of the output across the `max_peers - 1` remote peers. Every lane
    /// must reach the 8192-byte payload offset; its payload window may be
    /// empty.
    pub fn new(max_peers: u32, output_size: usize) -> Result<Self, IvshmemLaneError> {
        if !(IVSHMEM_LANE_MIN_PEERS..=IVSHMEM_LANE_MAX_PEERS).contains(&max_peers) {
            return Err(IvshmemLaneError::UnsupportedPeerCount {
                max_peers,
                min: IVSHMEM_LANE_MIN_PEERS,
                max: IVSHMEM_LANE_MAX_PEERS,
            });
        }
        if output_size == 0 {
            return Err(IvshmemLaneError::LaneStrideTooSmall {
                lane_stride: 0,
                minimum: IVSHMEM_LANE_PAYLOAD_OFFSET,
            });
        }
        if !output_size.is_multiple_of(IVSHMEM_LANE_ALIGNMENT) {
            return Err(IvshmemLaneError::OutputSizeNotAligned {
                output_size,
                alignment: IVSHMEM_LANE_ALIGNMENT,
            });
        }

        let remote_peers = max_peers - 1;
        let remote_peers =
            usize::try_from(remote_peers).map_err(|_| IvshmemLaneError::ArithmeticOverflow)?;
        let lane_stride = output_size
            .checked_div(remote_peers)
            .and_then(|bytes| bytes.checked_div(IVSHMEM_LANE_ALIGNMENT))
            .and_then(|pages| pages.checked_mul(IVSHMEM_LANE_ALIGNMENT))
            .ok_or(IvshmemLaneError::ArithmeticOverflow)?;
        if lane_stride < IVSHMEM_LANE_PAYLOAD_OFFSET {
            return Err(IvshmemLaneError::LaneStrideTooSmall {
                lane_stride,
                minimum: IVSHMEM_LANE_PAYLOAD_OFFSET,
            });
        }

        lane_stride
            .checked_mul(remote_peers)
            .filter(|lanes_size| *lanes_size <= output_size)
            .ok_or(IvshmemLaneError::ArithmeticOverflow)?;

        Ok(Self {
            max_peers,
            output_size,
            lane_stride,
        })
    }

    /// Returns the byte length of one per-peer lane.
    pub const fn lane_stride(self) -> usize {
        self.lane_stride
    }

    /// Returns the full lane reserved for `target` in `owner`'s output.
    ///
    /// The returned offset is relative to the start of the owner output. The
    /// target is converted to a dense peer ordinal by skipping the owner.
    pub fn lane_range(&self, owner: u32, target: u32) -> Result<Range<usize>, IvshmemLaneError> {
        let start = self.lane_start(owner, target)?;
        let end = start
            .checked_add(self.lane_stride)
            .ok_or(IvshmemLaneError::ArithmeticOverflow)?;
        if end > self.output_size {
            return Err(IvshmemLaneError::ArithmeticOverflow);
        }
        Ok(start..end)
    }

    /// Returns the payload window reserved for `target` in `owner`'s output.
    ///
    /// The returned offset is relative to the start of the owner output and
    /// spans from [`IVSHMEM_LANE_PAYLOAD_OFFSET`] to the end of the lane. The
    /// window is empty when the lane stride is exactly the payload offset.
    pub fn payload_range(&self, owner: u32, target: u32) -> Result<Range<usize>, IvshmemLaneError> {
        let lane = self.lane_range(owner, target)?;
        let start = lane
            .start
            .checked_add(IVSHMEM_LANE_PAYLOAD_OFFSET)
            .ok_or(IvshmemLaneError::ArithmeticOverflow)?;
        Ok(start..lane.end)
    }

    fn lane_start(&self, owner: u32, target: u32) -> Result<usize, IvshmemLaneError> {
        if owner >= self.max_peers {
            return Err(IvshmemLaneError::InvalidOwner {
                owner,
                max_peers: self.max_peers,
            });
        }
        if target >= self.max_peers {
            return Err(IvshmemLaneError::InvalidTarget {
                target,
                max_peers: self.max_peers,
            });
        }
        if owner == target {
            return Err(IvshmemLaneError::SamePeer { peer: owner });
        }

        let mut ordinal = target;
        if target > owner {
            ordinal -= 1;
        }
        usize::try_from(ordinal)
            .ok()
            .and_then(|ordinal| ordinal.checked_mul(self.lane_stride))
            .ok_or(IvshmemLaneError::ArithmeticOverflow)
    }
}

#[cfg(test)]
mod tests {
    use std::vec::Vec;

    use super::{
        IVSHMEM_LANE_PAYLOAD_OFFSET, IVSHMEM_PCI_FEATURE_MESSAGE_LANES, IvshmemLaneError,
        IvshmemLaneLayout,
    };

    #[test]
    fn every_receiver_gets_disjoint_bounded_lanes_for_all_peers() {
        const MAX_PEERS: u32 = super::IVSHMEM_LANE_MAX_PEERS;
        const OUTPUT_SIZE: usize = 0x190_000;
        const STRIDE: usize = 0x4000;

        assert_eq!(IVSHMEM_PCI_FEATURE_MESSAGE_LANES, 0b10);
        let layout = IvshmemLaneLayout::new(MAX_PEERS, OUTPUT_SIZE).unwrap();
        assert_eq!(layout.lane_stride(), STRIDE);
        assert_eq!(
            layout.lane_range(0, MAX_PEERS - 1).unwrap(),
            (MAX_PEERS as usize - 2) * STRIDE..(MAX_PEERS as usize - 1) * STRIDE
        );
        assert_eq!(layout.lane_range(MAX_PEERS - 1, 0).unwrap(), 0..STRIDE);

        for owner in 0..MAX_PEERS {
            let mut lanes = Vec::new();
            for target in (0..MAX_PEERS).filter(|target| *target != owner) {
                let ordinal = target - u32::from(target > owner);
                let lane = layout.lane_range(owner, target).unwrap();
                assert_eq!(
                    lane,
                    ordinal as usize * STRIDE..(ordinal as usize + 1) * STRIDE
                );
                assert_eq!(lane.len(), STRIDE);

                let payload = layout.payload_range(owner, target).unwrap();
                assert_eq!(payload.start, lane.start + IVSHMEM_LANE_PAYLOAD_OFFSET);
                assert_eq!(payload.end, lane.end);
                assert_eq!(payload.len(), STRIDE - IVSHMEM_LANE_PAYLOAD_OFFSET);

                let receiver_local = layout.lane_range(target, owner).unwrap();
                assert!(receiver_local.end <= OUTPUT_SIZE);
                assert!(
                    (target as usize * OUTPUT_SIZE + receiver_local.start)
                        < ((target + 1) as usize * OUTPUT_SIZE)
                );
                assert!(
                    (owner as usize * OUTPUT_SIZE + lane.start)
                        < ((owner + 1) as usize * OUTPUT_SIZE)
                );
                lanes.push(lane);
            }

            assert_eq!(lanes.len(), MAX_PEERS as usize - 1);
            assert!(lanes.windows(2).all(|pair| pair[0].end <= pair[1].start));
            assert!(lanes.last().unwrap().end <= OUTPUT_SIZE);
            assert!(OUTPUT_SIZE - lanes.last().unwrap().end == 0x4000);
        }
    }

    #[test]
    fn invalid_peer_geometry_and_local_lane_are_rejected() {
        let layout = IvshmemLaneLayout::new(3, 0x4000).unwrap();
        assert_eq!(layout.lane_stride(), IVSHMEM_LANE_PAYLOAD_OFFSET);
        assert_eq!(
            layout.payload_range(0, 1),
            Ok(IVSHMEM_LANE_PAYLOAD_OFFSET..IVSHMEM_LANE_PAYLOAD_OFFSET)
        );

        assert_eq!(
            layout.lane_range(1, 1),
            Err(IvshmemLaneError::SamePeer { peer: 1 })
        );
        assert!(matches!(
            layout.lane_range(3, 0),
            Err(IvshmemLaneError::InvalidOwner { owner: 3, .. })
        ));
        assert!(matches!(
            layout.lane_range(0, 3),
            Err(IvshmemLaneError::InvalidTarget { target: 3, .. })
        ));
        assert!(matches!(
            IvshmemLaneLayout::new(2, 0x9000),
            Err(IvshmemLaneError::UnsupportedPeerCount { max_peers: 2, .. })
        ));
        assert!(matches!(
            IvshmemLaneLayout::new(101, 0x1a0_000),
            Err(IvshmemLaneError::UnsupportedPeerCount { max_peers: 101, .. })
        ));
        assert!(matches!(
            IvshmemLaneLayout::new(3, 0x9001),
            Err(IvshmemLaneError::OutputSizeNotAligned { .. })
        ));
        assert!(matches!(
            IvshmemLaneLayout::new(3, 0x3000),
            Err(IvshmemLaneError::LaneStrideTooSmall { .. })
        ));
        assert!(matches!(
            IvshmemLaneLayout::new(3, 0),
            Err(IvshmemLaneError::LaneStrideTooSmall { lane_stride: 0, .. })
        ));
    }
}
