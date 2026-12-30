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
    pub(super) fn send_tcp_packet(&mut self, id: SocketId, packet: &Packet) -> R<usize> {
        let s = self.get_mut(id)?;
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
        // Bound metadata and retained page amplification for tiny splices.
        // Ordinary shared writes retain even a short accepted prefix.
        if tx.chunks.len() >= 1024 {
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
            let accepted = packet.slice(0..n).ok_or(Error::NoBuffer)?;
            tx.chunks.push_back(Chunk::Shared(accepted));
            tx.bytes += n;
        }
        self.pump(id);
        self.schedule(id);
        self.get(id)?.error.map_or(Ok(n), Err)
    }
}
