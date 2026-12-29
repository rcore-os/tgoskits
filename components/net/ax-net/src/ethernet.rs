//! Ethernet II frames without FCS. VLAN tags retain PCP and DEI bits.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tag {
    pub protocol: u16,
    pub control: u16,
}

impl Tag {
    pub fn vid(self) -> u16 {
        self.control & 4095
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Frame<'a> {
    pub destination: [u8; 6],
    pub source: [u8; 6],
    pub tags: [Option<Tag>; 2],
    pub protocol: u16,
    pub payload: &'a [u8],
}

impl<'a> Frame<'a> {
    pub fn parse(bytes: &'a [u8]) -> R<Self> {
        let header = bytes.get(..14).ok_or(Error::Invalid)?;
        let mut protocol = word(&header[12..]);
        let mut payload = &bytes[14..];
        let mut tags = [None; 2];
        for slot in &mut tags {
            if !matches!(protocol, 0x8100 | 0x88a8) {
                break;
            }
            if !cfg!(feature = "vlan") {
                return Err(Error::Unsupported);
            }
            let tag = payload.get(..4).ok_or(Error::Invalid)?;
            let control = word(tag);
            if control & 4095 == 4095 {
                return Err(Error::Invalid);
            }
            *slot = Some(Tag { protocol, control });
            protocol = word(&tag[2..]);
            payload = &payload[4..];
        }
        if matches!(protocol, 0x8100 | 0x88a8) || protocol < 1536 {
            return Err(Error::Unsupported);
        }
        Ok(Self {
            destination: header[..6].try_into().unwrap(),
            source: header[6..12].try_into().unwrap(),
            tags,
            protocol,
            payload,
        })
    }

    pub fn encode(&self) -> R<Vec<u8>> {
        if self.protocol < 1536
            || matches!(self.protocol, 0x8100 | 0x88a8)
            || (self.tags[0].is_none() && self.tags[1].is_some())
        {
            return Err(Error::Invalid);
        }
        let mut bytes = Vec::with_capacity(22 + self.payload.len());
        bytes.extend(self.destination);
        bytes.extend(self.source);
        for tag in self.tags.iter().flatten() {
            if !cfg!(feature = "vlan") {
                return Err(Error::Unsupported);
            }
            if !matches!(tag.protocol, 0x8100 | 0x88a8) || tag.vid() == 4095 {
                return Err(Error::Invalid);
            }
            bytes.extend(tag.protocol.to_be_bytes());
            bytes.extend(tag.control.to_be_bytes());
        }
        bytes.extend(self.protocol.to_be_bytes());
        bytes.extend(self.payload);
        Ok(bytes)
    }
}
