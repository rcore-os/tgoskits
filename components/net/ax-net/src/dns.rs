//! DNS wire queries. Transport, retry deadlines and server selection belong
//! to the caller. Responses must match both the ID and the original question.
use domain::{
    base::{Message, MessageBuilder, Name, Rtype},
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
        let answer = Message::from_octets(bytes).map_err(|_| Error::Invalid)?;
        if answer.header().id() != query.header().id()
            || !answer.header().qr()
            || answer.header().tc()
            || answer.first_question() != query.first_question()
        {
            return Err(Error::Invalid);
        }
        let canonical = answer.canonical_name().ok_or(Error::Invalid)?;
        let records = answer.answer().map_err(|_| Error::Invalid)?;
        if query.first_question().unwrap().qtype() == Rtype::A {
            Ok(records
                .limit_to::<A>()
                .filter_map(Result::ok)
                .filter(|r| r.owner() == &canonical)
                .map(|r| IpAddr::V4(r.data().addr()))
                .collect())
        } else {
            Ok(records
                .limit_to::<Aaaa>()
                .filter_map(Result::ok)
                .filter(|r| r.owner() == &canonical)
                .map(|r| IpAddr::V6(r.data().addr()))
                .collect())
        }
    }
}
