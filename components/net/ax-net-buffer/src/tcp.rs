//! Bounded, reversible TCP aggregation for plain IPv4 and IPv6 headers.
//! Every constituent packet must validate before it can share a header.
use alloc::vec::Vec;

use crate::Checksum;

fn word(p: &[u8]) -> u16 {
    u16::from_be_bytes([p[0], p[1]])
}

fn checksum(p: &[u8], ip: usize) -> u16 {
    let mut sum = Checksum::default();
    sum.update(if ip == 20 { &p[12..20] } else { &p[8..40] });
    sum.update(&((p.len() - ip) as u32).to_be_bytes());
    sum.update(&[0, 0, 0, 6]);
    sum.update(&p[ip..]);
    sum.finish()
}

fn parse(p: &[u8]) -> Option<(usize, usize)> {
    let ip = match *p.first()? {
        0x45 if p.len() >= 40
            && p[9] == 6
            && usize::from(word(&p[2..])) == p.len()
            && word(&p[6..]) & !0x4000 == 0 =>
        {
            let mut sum = Checksum::default();
            sum.update(&p[..20]);
            if sum.finish() != 0 {
                return None;
            }
            20
        }
        0x60..=0x6f if p.len() >= 60 && p[6] == 6 && usize::from(word(&p[4..])) + 40 == p.len() => {
            40
        }
        _ => return None,
    };
    let tcp = &p[ip..];
    let end = ip + usize::from(tcp[12] >> 4) * 4;
    if end < ip + 20
        || end >= p.len()
        || !matches!(tcp[13], 0x10 | 0x18)
        || tcp[12] & 15 != 0
        || checksum(p, ip) != 0
    {
        return None;
    }
    // Authentication and unknown options may bind the original wire image.
    let mut options = &p[ip + 20..end];
    while let Some(&kind) = options.first() {
        options = match kind {
            0 => break,
            1 => &options[1..],
            8 if options.get(1) == Some(&10) => options.get(10..)?,
            _ => return None,
        };
    }
    Some((ip, end))
}

/// A prefix of packets that can be represented by one TCP header and MSS.
#[derive(Clone, Copy, Debug)]
pub struct Batch {
    /// Number of original packets in the prefix.
    pub count: usize,
    /// Length of the combined IP packet.
    pub bytes: usize,
    /// Offset of the first payload byte.
    pub header: usize,
    /// Offset of the TCP header.
    pub tcp: usize,
}

/// Finds at most sixteen consecutive packets with identical flow, ACK,
/// window and options. Only the last may carry PSH or a short payload.
pub fn batch(packets: &[&[u8]], limit: usize) -> Option<Batch> {
    let first = *packets.first()?;
    let (ip, header) = parse(first)?;
    let tcp = &first[ip..];
    if tcp[13] != 0x10 {
        return None;
    }
    let seq = u32::from_be_bytes(tcp[4..8].try_into().ok()?);
    let mut bytes = first.len();
    let mut count = 1;
    for &p in packets.iter().skip(1).take(15) {
        if p.len() <= header || p.len() > first.len() || bytes + p.len() - header > limit.min(65535)
        {
            break;
        }
        let same_ip = if ip == 20 {
            p[..2] == first[..2]
                && p[6..10] == first[6..10]
                && p[12..20] == first[12..20]
                && word(&p[4..]) == word(&first[4..]).wrapping_add(count as u16)
        } else {
            p[..4] == first[..4] && p[6..40] == first[6..40]
        };
        let next = &p[ip..];
        if !same_ip
            || next[..4] != tcp[..4]
            || next[4..8] != seq.wrapping_add((bytes - header) as u32).to_be_bytes()
            || next[8..13] != tcp[8..13]
            || next[14..16] != tcp[14..16]
            || next[18..header - ip] != tcp[18..header - ip]
            || parse(p) != Some((ip, header))
        {
            break;
        }
        bytes += p.len() - header;
        count += 1;
        if p.len() < first.len() || next[13] != 0x10 {
            break;
        }
    }
    (count > 1).then_some(Batch {
        count,
        bytes,
        header,
        tcp: ip,
    })
}

/// Combines a verified TCP prefix and repairs both IP and TCP checksums.
/// The caller must apply per-packet policy before requesting aggregation.
pub fn coalesce(packets: &[&[u8]], limit: usize) -> Option<(usize, Vec<u8>)> {
    let Batch {
        count,
        bytes,
        header,
        tcp,
    } = batch(packets, limit)?;
    let mut packet = Vec::with_capacity(bytes);
    packet.extend_from_slice(packets[0]);
    for p in &packets[1..count] {
        packet.extend_from_slice(&p[header..]);
    }
    packet[tcp + 13] = packets[count - 1][tcp + 13];
    if tcp == 20 {
        packet[2..4].copy_from_slice(&(bytes as u16).to_be_bytes());
        packet[10..12].fill(0);
        let mut sum = Checksum::default();
        sum.update(&packet[..20]);
        packet[10..12].copy_from_slice(&sum.finish().to_be_bytes());
    } else {
        packet[4..6].copy_from_slice(&((bytes - 40) as u16).to_be_bytes());
    }
    packet[tcp + 16..tcp + 18].fill(0);
    let sum = checksum(&packet, tcp);
    packet[tcp + 16..tcp + 18].copy_from_slice(&sum.to_be_bytes());
    Some((count, packet))
}
