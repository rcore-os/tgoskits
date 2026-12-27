use alloc::vec::Vec;

use crab_usb::EndpointHandle;
use log::debug;
use usb_if::{descriptor::EndpointDescriptor, endpoint::TransferRequest, err::USBError};

use crate::{
    VideoFormat,
    frame::{FrameEvent, FrameParser},
};

/// Active isochronous UVC input stream backed by a USB endpoint.
///
/// The type is marked `Send` so it can be moved between async tasks, but it
/// provides no interior synchronization; mutable access must remain exclusive.
pub struct VideoStream {
    ep: EndpointHandle,
    frame_parser: FrameParser,
    /// Video format used to size transfers and assemble received frames.
    pub vedio_format: VideoFormat,
    packets_per_transfer: usize,
    packet_size: usize,
    buffer: Vec<u8>,
}

/// # Safety
///
/// Ownership must remain exclusive when a stream is moved between executors.
/// The endpoint handle and buffered parser state are owned by this value, and
/// no transfer may be in flight while ownership is transferred.
unsafe impl Send for VideoStream {}

impl VideoStream {
    /// Creates a stream for an isochronous IN endpoint.
    ///
    /// The number of packets per transfer is derived from
    /// `vfmt.frame_bytes()` and `desc.max_packet_size`, then capped at 32. A
    /// reusable transfer buffer is allocated immediately; no USB transfer is
    /// issued until [`VideoStream::recv`] is called.
    pub fn new(ep: EndpointHandle, desc: EndpointDescriptor, vfmt: VideoFormat) -> Self {
        let max_packet_size = desc.max_packet_size;
        // 参考libusb计算逻辑:
        // packets_per_transfer = (dwMaxVideoFrameSize + endpoint_bytes_per_packet - 1) / endpoint_bytes_per_packet
        // 但保持合理的限制(最多32个包)
        let packets_per_transfer =
            core::cmp::min(vfmt.frame_bytes().div_ceil(max_packet_size as _), 32);
        let buffer = vec![0u8; (max_packet_size as usize) * packets_per_transfer];
        debug!(
            "VideoStream created: max_packet_size={}, packets_per_transfer={}, buffer_size={}",
            max_packet_size,
            packets_per_transfer,
            buffer.len()
        );
        VideoStream {
            ep,

            frame_parser: FrameParser::new(vfmt.frame_bytes()),
            vedio_format: vfmt,
            packets_per_transfer,
            buffer,
            packet_size: max_packet_size as usize,
        }
    }

    /// Performs one isochronous IN transfer and returns any frames completed by
    /// its packets.
    ///
    /// The transfer buffer is zeroed first, and all-zero packets are skipped.
    /// Each remaining packet is passed to the frame parser; a single transfer
    /// may complete zero or more frames. Endpoint failures are returned as
    /// [`USBError`], while packets that do not finish a frame are ignored.
    pub async fn recv(&mut self) -> Result<Vec<FrameEvent>, USBError> {
        self.buffer.fill(0);

        let packet_lengths = alloc::vec![self.packet_size; self.packets_per_transfer];
        self.ep
            .wait(TransferRequest::iso_in(&mut self.buffer, &packet_lengths))
            .await?;

        let mut events = Vec::new();

        for data in self.buffer.chunks(self.packet_size) {
            if data.iter().all(|&b| b == 0) {
                // 空包，跳过
                continue;
            }
            if let Ok(Some(one)) = self.frame_parser.push_packet(data) {
                events.push(one);
            }
        }

        Ok(events)
    }

    /// 获取错误包统计信息
    pub fn error_packet_count(&self) -> u32 {
        self.frame_parser.error_packet_count()
    }

    /// 重置错误包统计
    pub fn reset_error_count(&mut self) {
        self.frame_parser.reset_error_count();
    }
}
