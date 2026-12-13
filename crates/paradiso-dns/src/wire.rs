// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! DNS messages (RFC 1035), as multicast DNS uses them (RFC 6762) and as
//! an ordinary DNS server does, for finding services with DNS-SD
//! (RFC 6763): questions, and the pointer, service, text and address
//! records.
//!
//! This is the interface `paradiso-proto` has always offered (it
//! re-exports this module as `paradiso_proto::dns`), kept as it was. It
//! reads and writes through the crate's [`Message`](crate::Message),
//! which keeps the sections apart, keeps every record's data and reads
//! more types; new code should use that.
//!
//! Since moving onto it, reading here is stricter in three ways: a
//! compression pointer must lead back to an earlier name (RFC 1035
//! §4.1.4 says "a prior occurance"), a name of 256 bytes is refused (255
//! is the limit, RFC 1035 §2.3.4), and a name inside a PTR or SRV record
//! must end where the record's data do.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;
use core::net::Ipv4Addr;

use crate::message;
use crate::name::Labels;
pub use crate::name::Name;

/// The UDP port multicast DNS uses.
pub const PORT: u16 = 5353;
/// The port an ordinary DNS server listens on, UDP and TCP.
pub const SERVER_PORT: u16 = 53;
/// The group multicast DNS uses.
pub const MULTICAST: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);

pub const TYPE_A: u16 = message::TYPE_A;
pub const TYPE_PTR: u16 = message::TYPE_PTR;
pub const TYPE_TXT: u16 = message::TYPE_TXT;
pub const TYPE_SRV: u16 = message::TYPE_SRV;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DnsError {
    Truncated,
    /// A name that points at itself, or is longer than names may be.
    BadName,
}

impl fmt::Display for DnsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DnsError::Truncated => write!(f, "DNS message truncated"),
            DnsError::BadName => write!(f, "DNS message holds a malformed name"),
        }
    }
}

impl core::error::Error for DnsError {}

impl From<message::Error> for DnsError {
    fn from(error: message::Error) -> Self {
        match error {
            message::Error::Truncated | message::Error::BadRdata => DnsError::Truncated,
            _ => DnsError::BadName,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    pub name: Name,
    pub record_type: u16,
    /// Ask for the answer to be sent to the asker alone rather than to
    /// the group.
    pub unicast_response: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordData {
    A(Ipv4Addr),
    /// For DNS-SD: an instance of the service the record is named for.
    Ptr(Name),
    /// Where a service instance is reached.
    Srv {
        priority: u16,
        weight: u16,
        port: u16,
        target: Name,
    },
    /// The strings of a text record, usually `key=value`. Empty strings
    /// are left out, and bytes that are not UTF-8 read as U+FFFD.
    Txt(Vec<String>),
    /// A record of a type not handled here (AAAA and NSEC among them).
    /// Written with no data.
    Other(u16),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub name: Name,
    /// Seconds the record may be kept. Zero withdraws it.
    pub ttl: u32,
    /// The record replaces any held under its name, rather than adding
    /// to them.
    pub cache_flush: bool,
    pub data: RecordData,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Message {
    pub id: u16,
    pub response: bool,
    /// The answer did not fit and has been cut short. Ask again over TCP.
    pub truncated: bool,
    /// Asks a DNS server to find the answer if it does not hold it.
    /// Multicast DNS leaves this off.
    pub recursion_desired: bool,
    /// The largest UDP message the sender will accept, when it says.
    /// Without this a DNS server keeps its answers to 512 bytes.
    pub udp_payload_size: Option<u16>,
    pub questions: Vec<Question>,
    /// Every record in the message. Multicast DNS puts records a reader
    /// will want next in the "additional" section, so the sections are
    /// read as one.
    pub records: Vec<Record>,
}

impl From<message::Record> for Record {
    fn from(record: message::Record) -> Self {
        let record_type = record.record_type();
        let data = match record.data {
            message::RecordData::A(address) => RecordData::A(address),
            message::RecordData::Ptr(name) => RecordData::Ptr(name),
            message::RecordData::Srv {
                priority,
                weight,
                port,
                target,
            } => RecordData::Srv {
                priority,
                weight,
                port,
                target,
            },
            message::RecordData::Txt(txt) => RecordData::Txt(
                txt.into_strings()
                    .into_iter()
                    .filter(|text| !text.is_empty())
                    .map(|text| String::from_utf8_lossy(&text).into_owned())
                    .collect(),
            ),
            _ => RecordData::Other(record_type),
        };
        Record {
            name: record.name,
            ttl: record.ttl,
            cache_flush: record.cache_flush,
            data,
        }
    }
}

impl From<&Record> for message::Record {
    fn from(record: &Record) -> Self {
        let data = match &record.data {
            RecordData::A(address) => message::RecordData::A(*address),
            RecordData::Ptr(name) => message::RecordData::Ptr(name.clone()),
            RecordData::Srv {
                priority,
                weight,
                port,
                target,
            } => message::RecordData::Srv {
                priority: *priority,
                weight: *weight,
                port: *port,
                target: target.clone(),
            },
            RecordData::Txt(strings) => message::RecordData::Txt(message::Txt::new(
                strings
                    .iter()
                    .map(|text| text.as_bytes().to_vec())
                    .collect(),
            )),
            RecordData::Other(record_type) => message::RecordData::Other {
                record_type: *record_type,
                data: Vec::new(),
            },
        };
        message::Record {
            cache_flush: record.cache_flush,
            ..message::Record::new(record.name.clone(), record.ttl, data)
        }
    }
}

impl Message {
    /// A query for each of the names and record types given.
    pub fn query(questions: &[(&Name, u16)]) -> Self {
        Message {
            questions: questions
                .iter()
                .map(|(name, record_type)| Question {
                    name: (*name).clone(),
                    record_type: *record_type,
                    unicast_response: false,
                })
                .collect(),
            ..Message::default()
        }
    }

    pub fn parse(buf: &[u8]) -> Result<Self, DnsError> {
        let message = message::Message::parse_with(buf, Labels::Lossy)?;
        Ok(Message {
            id: message.id,
            response: message.response,
            truncated: message.truncated,
            recursion_desired: message.recursion_desired,
            udp_payload_size: message.udp_payload_size,
            questions: message
                .questions
                .into_iter()
                .map(|question| Question {
                    name: question.name,
                    record_type: question.record_type,
                    unicast_response: question.unicast_response,
                })
                .collect(),
            records: message
                .answers
                .into_iter()
                .chain(message.authorities)
                .chain(message.additionals)
                .map(Record::from)
                .collect(),
        })
    }

    /// The message as bytes, or `None` if a name in it is longer than
    /// DNS allows. Records all go in the answer section, and names are
    /// written in full.
    pub fn write(&self) -> Option<Vec<u8>> {
        message::Message {
            id: self.id,
            response: self.response,
            authoritative: self.response,
            truncated: self.truncated,
            recursion_desired: self.recursion_desired,
            udp_payload_size: self.udp_payload_size,
            questions: self
                .questions
                .iter()
                .map(|question| message::Question {
                    unicast_response: question.unicast_response,
                    ..message::Question::new(question.name.clone(), question.record_type)
                })
                .collect(),
            answers: self.records.iter().map(message::Record::from).collect(),
            ..message::Message::default()
        }
        .write_with(false)
        .ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(name: Name, data: RecordData) -> Record {
        Record {
            name,
            ttl: 4500,
            cache_flush: false,
            data,
        }
    }

    #[test]
    fn a_message_round_trips() {
        let service = Name::new("_ravenna_session._sub._rtsp._tcp.local");
        let instance = Name::instance("Stage Left. Mix 1", &Name::new("_rtsp._tcp.local"));
        let host = Name::new("console.local");
        let message = Message {
            id: 7,
            response: true,
            questions: vec![Question {
                name: service.clone(),
                record_type: TYPE_PTR,
                unicast_response: true,
            }],
            records: vec![
                record(service, RecordData::Ptr(instance.clone())),
                Record {
                    cache_flush: true,
                    ttl: 120,
                    ..record(
                        instance.clone(),
                        RecordData::Srv {
                            priority: 0,
                            weight: 0,
                            port: 8554,
                            target: host.clone(),
                        },
                    )
                },
                record(
                    instance.clone(),
                    RecordData::Txt(vec!["txtvers=1".into(), "kind=mix".into()]),
                ),
                record(host, RecordData::A(Ipv4Addr::new(10, 0, 0, 9))),
                record(instance.clone(), RecordData::Txt(vec![])),
            ],
            ..Message::default()
        };
        let bytes = message.write().unwrap();
        assert_eq!(Message::parse(&bytes).unwrap(), message);
        // The instance's first label keeps its dot and its spaces.
        assert_eq!(instance.0[0], "Stage Left. Mix 1");
        assert_eq!(instance.0.len(), 4);
    }

    /// As an ordinary DNS server expects to be asked.
    #[test]
    fn a_query_to_a_server_states_its_limits() {
        let name = Name::new("_rtsp._tcp.example.com");
        let query = Message {
            id: 0x1234,
            recursion_desired: true,
            udp_payload_size: Some(4096),
            ..Message::query(&[(&name, TYPE_PTR)])
        };
        let bytes = query.write().unwrap();
        assert_eq!(bytes[..12], [0x12, 0x34, 1, 0, 0, 1, 0, 0, 0, 0, 0, 1]);
        assert_eq!(
            bytes[bytes.len() - 11..],
            [0, 0, 41, 0x10, 0, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(Message::parse(&bytes).unwrap(), query);

        let cut_short = Message {
            response: true,
            truncated: true,
            ..query
        };
        let parsed = Message::parse(&cut_short.write().unwrap()).unwrap();
        assert!(parsed.truncated && parsed.response);
    }

    #[test]
    fn a_query_asks_the_group() {
        let name = Name::new("_rtsp._tcp.local");
        let bytes = Message::query(&[(&name, TYPE_PTR)]).write().unwrap();
        assert_eq!(
            bytes,
            [
                &[0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0][..],
                b"\x05_rtsp\x04_tcp\x05local\x00",
                &[0, 12, 0, 1],
            ]
            .concat()
        );
        let parsed = Message::parse(&bytes).unwrap();
        assert!(!parsed.response && !parsed.questions[0].unicast_response);
    }

    /// As a responder writes it: names shortened by pointing back at
    /// earlier ones, and records spread over the sections.
    #[test]
    fn reads_compressed_names_from_every_section() {
        let mut bytes = vec![0, 0, 0x84, 0, 0, 0, 0, 1, 0, 0, 0, 2];
        // Answer: _rtsp._tcp.local PTR Mix._rtsp._tcp.local
        let service_at = bytes.len() as u8;
        bytes.extend_from_slice(b"\x05_rtsp\x04_tcp\x05local\x00");
        bytes.extend_from_slice(&[0, 12, 0, 1, 0, 0, 0x11, 0x94, 0, 6]);
        let instance_at = bytes.len() as u8;
        bytes.extend_from_slice(&[3, b'M', b'i', b'x', 0xc0, service_at]);
        // Additional: Mix._rtsp._tcp.local SRV 0 0 554 desk.local
        bytes.extend_from_slice(&[0xc0, instance_at, 0, 33, 0x80, 1, 0, 0, 0, 120, 0, 13]);
        bytes.extend_from_slice(&[0, 0, 0, 0, 2, 42]);
        let host_at = bytes.len() as u8;
        bytes.extend_from_slice(&[4, b'd', b'e', b's', b'k', 0xc0, service_at + 11]);
        // Additional: desk.local A 192.0.2.20
        bytes.extend_from_slice(&[0xc0, host_at, 0, 1, 0x80, 1, 0, 0, 0, 120, 0, 4]);
        bytes.extend_from_slice(&[192, 0, 2, 20]);

        let message = Message::parse(&bytes).unwrap();
        assert!(message.response);
        let instance = Name::new("Mix._rtsp._tcp.local");
        assert_eq!(message.records.len(), 3);
        assert_eq!(message.records[0].data, RecordData::Ptr(instance.clone()));
        assert_eq!(message.records[0].ttl, 4500);
        assert!(!message.records[0].cache_flush);
        assert_eq!(message.records[1].name, instance);
        assert!(message.records[1].cache_flush);
        assert_eq!(
            message.records[1].data,
            RecordData::Srv {
                priority: 0,
                weight: 0,
                port: 554,
                target: Name::new("desk.local"),
            }
        );
        assert_eq!(
            message.records[2].data,
            RecordData::A(Ipv4Addr::new(192, 0, 2, 20))
        );
    }

    #[test]
    fn names_compare_without_case_and_know_their_parent() {
        let service = Name::new("_rtsp._tcp.local");
        assert_eq!(service, Name::new("_RTSP._tcp.LOCAL."));
        assert_ne!(service, Name::new("_http._tcp.local"));
        let instance = Name::instance("A.B", &service);
        assert!(instance.is_instance_of(&service));
        assert!(!service.is_instance_of(&service));
        assert!(!Name::new("A.B._rtsp._tcp.local").is_instance_of(&service));
        assert_eq!(instance.to_string(), "A.B._rtsp._tcp.local");
    }

    #[test]
    fn malformed_messages_are_refused() {
        assert_eq!(Message::parse(&[0; 5]), Err(DnsError::Truncated));
        // A name that points at itself.
        let mut looping = vec![0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        looping.extend_from_slice(&[0xc0, 12, 0, 12, 0, 1]);
        assert_eq!(Message::parse(&looping), Err(DnsError::BadName));
        // A record whose data runs off the end.
        let mut short = vec![0, 0, 0x84, 0, 0, 0, 0, 1, 0, 0, 0, 0];
        short.extend_from_slice(&[1, b'a', 0, 0, 1, 0, 1, 0, 0, 0, 9, 0, 4, 10, 0]);
        assert_eq!(Message::parse(&short), Err(DnsError::Truncated));
        // Names too long to write.
        let long = Name(vec!["x".repeat(64)]);
        assert_eq!(Message::query(&[(&long, TYPE_A)]).write(), None);
    }
}
