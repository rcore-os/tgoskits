//! Acknowledgements retire ranges of retained payload. Shared writes retain
//! packet segments through retransmission. Small borrowed writes coalesce.
use ax_net_buffer::Packet;

use super::*;

enum Chunk {
    Shared(Packet),
    Owned(Vec<u8>),
}

impl Chunk {
    fn len(&self) -> usize {
        match self {
            Self::Shared(packet) => packet.len(),
            Self::Owned(data) => data.len(),
        }
    }
}

#[derive(Default)]
pub(super) struct SendQueue {
    chunks: VecDeque<Chunk>,
    offset: usize,
    bytes: usize,
}

impl SendQueue {
    pub fn len(&self) -> usize {
        self.bytes
    }

    pub fn append(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        if let Some(Chunk::Owned(back)) = self.chunks.back_mut()
            && back.len() + data.len() <= 16384
        {
            back.extend(data);
        } else {
            self.chunks.push_back(Chunk::Owned(data.to_vec()));
        }
        self.bytes += data.len();
    }

    pub fn retire(&mut self, n: usize) {
        self.offset += n;
        self.bytes -= n;
        while let Some(first) = self.chunks.front() {
            if first.len() > self.offset {
                break;
            }
            self.offset -= first.len();
            self.chunks.pop_front();
        }
    }

    pub fn copy_to(&self, start: usize, len: usize, out: &mut Vec<u8>) {
        let mut skip = self.offset + start;
        let mut remaining = len;
        for chunk in &self.chunks {
            if skip >= chunk.len() {
                skip -= chunk.len();
                continue;
            }
            match chunk {
                Chunk::Owned(data) => {
                    let n = remaining.min(data.len() - skip);
                    out.extend(&data[skip..skip + n]);
                    remaining -= n;
                    skip = 0;
                }
                Chunk::Shared(packet) => {
                    for data in packet.chunks() {
                        if skip >= data.len() {
                            skip -= data.len();
                            continue;
                        }
                        let n = remaining.min(data.len() - skip);
                        out.extend(&data[skip..skip + n]);
                        remaining -= n;
                        skip = 0;
                        if remaining == 0 {
                            break;
                        }
                    }
                }
            }
            if remaining == 0 {
                break;
            }
        }
    }
}

impl Stack {
    /// TCP retains accepted ranges, including their backing allocations,
    /// until acknowledgement. Datagram output is copied into IP packets.
    pub fn send_packet(
        &mut self,
        id: SocketId,
        packet: &Packet,
        src: IpAddr,
        dst: Option<SocketAddr>,
    ) -> R<usize> {
        let s = self.get_mut(id)?;
        if s.kind != Kind::Tcp {
            if packet.len() > 65535 {
                return Err(Error::MessageTooLong);
            }
            if let Some(data) = packet.chunks().next().filter(|b| b.len() == packet.len()) {
                return self.send(id, data, src, dst);
            }
            let mut data = Vec::with_capacity(packet.len());
            for chunk in packet.chunks() {
                data.extend(chunk)
            }
            return self.send(id, &data, src, dst);
        }
        if let Some(e) = s.error {
            return Err(e);
        }
        if s.write_closed {
            return Err(Error::Closed);
        }
        if !s.tcp.active() {
            return Err(Error::NotConnected);
        }
        if packet.is_empty() {
            return Ok(0);
        }
        let tx = &mut s.tcp.tx;
        let n = packet.len().min(s.opts.send_buf.saturating_sub(tx.bytes));
        if n == 0 {
            return Err(Error::WouldBlock);
        }
        if n < 256 || tx.chunks.len() >= 1024 {
            let mut left = n;
            for data in packet.chunks() {
                let count = left.min(data.len());
                tx.append(&data[..count]);
                left -= count;
                if left == 0 {
                    break;
                }
            }
        } else {
            let accepted = packet.slice(0..n).ok_or(Error::Invalid)?;
            tx.chunks.push_back(Chunk::Shared(accepted));
            tx.bytes += n;
        }
        self.pump(id);
        self.schedule(id);
        Ok(n)
    }
}
