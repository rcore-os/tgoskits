//! DNS wire queries. Transport, retry deadlines and server selection belong
//! to the caller. Responses must match both the ID and the original question.
use domain::{
    base::{Message, MessageBuilder, Name, Rtype, iana::Rcode},
    rdata::{A, Aaaa},
};

use super::*;

pub struct Query {
    bytes: Vec<u8>,
}

impl Query {
    pub fn new(name: &str, id: u16, ipv6: bool) -> R<Self> {
        let qname = Name::vec_from_str(name).map_err(|_| Error::Invalid)?;
        let mut builder = MessageBuilder::new_vec();
        builder.header_mut().set_id(id);
        builder.header_mut().set_rd(true);
        let mut builder = builder.question();
        builder
            .push((&qname, if ipv6 { Rtype::AAAA } else { Rtype::A }))
            .map_err(|_| Error::Invalid)?;
        Ok(Self {
            bytes: builder.finish(),
        })
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn decode(&self, bytes: &[u8]) -> R<Vec<IpAddr>> {
        let query = Message::from_octets(&self.bytes[..]).map_err(|_| Error::Invalid)?;
        let question = query.first_question().ok_or(Error::Invalid)?;
        let answer = Message::from_octets(bytes).map_err(|_| Error::Invalid)?;
        if answer.header().id() != query.header().id()
            || !answer.header().qr()
            || answer.header().opcode() != query.header().opcode()
            || answer.header_counts().qdcount() != 1
            || answer.first_question().as_ref() != Some(&question)
        {
            return Err(Error::Invalid);
        }
        if answer.header().tc() {
            return Err(Error::MessageTooLong);
        }
        match answer.header().rcode() {
            Rcode::NOERROR => {}
            Rcode::NXDOMAIN => return Ok(Vec::new()),
            _ => return Err(Error::Refused),
        }
        let canonical = answer.canonical_name().ok_or(Error::Invalid)?;
        let records = answer.answer().map_err(|_| Error::Invalid)?;
        let mut addresses = Vec::new();
        if question.qtype() == Rtype::A {
            for record in records.limit_to::<A>() {
                let record = record.map_err(|_| Error::Invalid)?;
                if record.owner() == &canonical && record.class() == question.qclass() {
                    addresses.push(IpAddr::V4(record.data().addr()));
                }
            }
        } else {
            for record in records.limit_to::<Aaaa>() {
                let record = record.map_err(|_| Error::Invalid)?;
                if record.owner() == &canonical && record.class() == question.qclass() {
                    addresses.push(IpAddr::V6(record.data().addr()));
                }
            }
        }
        Ok(addresses)
    }
}
