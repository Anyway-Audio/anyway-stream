// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! DNS messages (RFC 1035), as multicast DNS uses them (RFC 6762) and as
//! an ordinary DNS server does, for finding services with DNS-SD
//! (RFC 6763): questions, and the pointer, service, text and address
//! records.

use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;
use core::net::Ipv4Addr;

/// The UDP port multicast DNS uses.
pub const PORT: u16 = 5353;
/// The port an ordinary DNS server listens on, UDP and TCP.
pub const SERVER_PORT: u16 = 53;
/// The group multicast DNS uses.
pub const MULTICAST: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);

pub const TYPE_A: u16 = 1;
pub const TYPE_PTR: u16 = 12;
pub const TYPE_TXT: u16 = 16;
pub const TYPE_SRV: u16 = 33;
/// Not a real record: it carries the sender's limits (RFC 6891).
const TYPE_OPT: u16 = 41;

const CLASS_IN: u16 = 1;
/// In a question: answer me directly. In a record: this replaces what you
/// held. Either way it shares the class field.
const CLASS_TOP_BIT: u16 = 0x8000;
const FLAG_RESPONSE: u16 = 0x8000;
const FLAG_AUTHORITATIVE: u16 = 0x0400;
const FLAG_TRUNCATED: u16 = 0x0200;
const FLAG_RECURSION_DESIRED: u16 = 0x0100;
const MAX_LABEL: usize = 63;
const MAX_NAME: usize = 255;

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

/// A domain name as its labels, such as ["_rtsp", "_tcp", "local"]. A
/// service instance's first label is free text and may hold spaces and
/// dots. Names compare without regard to ASCII case, as DNS requires.
#[derive(Debug, Clone, Default)]
pub struct Name(pub Vec<String>);

impl Name {
    /// Splits text at its dots. For a name whose first label is free
    /// text, use [`Name::instance`].
    pub fn new(text: &str) -> Self {
        Name(
            text.split('.')
                .filter(|label| !label.is_empty())
                .map(str::to_string)
                .collect(),
        )
    }

    /// The name of an instance of a service: `instance` as one label,
    /// whatever it contains, in front of `service`.
    pub fn instance(instance: &str, service: &Name) -> Self {
        let mut labels = vec![instance.to_string()];
        labels.extend(service.0.iter().cloned());
        Name(labels)
    }

    /// Whether this name is `parent` with exactly one label in front.
    pub fn is_instance_of(&self, parent: &Name) -> bool {
        self.0.len() == parent.0.len() + 1 && Name(self.0[1..].to_vec()) == *parent
    }

    fn read(message: &[u8], mut at: usize) -> Result<(Name, usize), DnsError> {
        let mut labels = Vec::new();
        // Where reading carries on after the name: past its first pointer.
        let mut after = None;
        let (mut jumps, mut length) = (0, 0);
        loop {
            let first = *message.get(at).ok_or(DnsError::Truncated)? as usize;
            match first >> 6 {
                0 if first == 0 => return Ok((Name(labels), after.unwrap_or(at + 1))),
                0 => {
                    let label = message
                        .get(at + 1..at + 1 + first)
                        .ok_or(DnsError::Truncated)?;
                    length += first + 1;
                    if length > MAX_NAME {
                        return Err(DnsError::BadName);
                    }
                    labels.push(String::from_utf8_lossy(label).into_owned());
                    at += 1 + first;
                }
                3 => {
                    let low = *message.get(at + 1).ok_or(DnsError::Truncated)? as usize;
                    after.get_or_insert(at + 2);
                    jumps += 1;
                    if jumps > 32 {
                        return Err(DnsError::BadName);
                    }
                    at = (first & 0x3f) << 8 | low;
                }
                _ => return Err(DnsError::BadName),
            }
        }
    }

    fn write(&self, out: &mut Vec<u8>) -> Option<()> {
        let length: usize = self.0.iter().map(|label| label.len() + 1).sum();
        if length + 1 > MAX_NAME {
            return None;
        }
        for label in &self.0 {
            if label.is_empty() || label.len() > MAX_LABEL {
                return None;
            }
            out.push(label.len() as u8);
            out.extend_from_slice(label.as_bytes());
        }
        out.push(0);
        Some(())
    }
}

impl PartialEq for Name {
    fn eq(&self, other: &Self) -> bool {
        self.0.len() == other.0.len()
            && self
                .0
                .iter()
                .zip(&other.0)
                .all(|(a, b)| a.eq_ignore_ascii_case(b))
    }
}

impl Eq for Name {}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0.join("."))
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
    /// The strings of a text record, usually `key=value`.
    Txt(Vec<String>),
    /// A record of a type not handled here.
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

fn u16_at(buf: &[u8], at: usize) -> Result<u16, DnsError> {
    let bytes = buf.get(at..at + 2).ok_or(DnsError::Truncated)?;
    Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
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
        let flags = u16_at(buf, 2)?;
        let question_count = u16_at(buf, 4)? as usize;
        let record_count =
            u16_at(buf, 6)? as usize + u16_at(buf, 8)? as usize + u16_at(buf, 10)? as usize;
        let mut at = 12;

        let mut questions = Vec::new();
        for _ in 0..question_count {
            let (name, next) = Name::read(buf, at)?;
            let class = u16_at(buf, next + 2)?;
            questions.push(Question {
                name,
                record_type: u16_at(buf, next)?,
                unicast_response: class & CLASS_TOP_BIT != 0,
            });
            at = next + 4;
        }

        let mut records = Vec::new();
        let mut udp_payload_size = None;
        for _ in 0..record_count {
            let (name, next) = Name::read(buf, at)?;
            let record_type = u16_at(buf, next)?;
            let class = u16_at(buf, next + 2)?;
            let ttl = (u16_at(buf, next + 4)? as u32) << 16 | u16_at(buf, next + 6)? as u32;
            let length = u16_at(buf, next + 8)? as usize;
            let start = next + 10;
            let data = buf.get(start..start + length).ok_or(DnsError::Truncated)?;
            at = start + length;
            if record_type == TYPE_OPT {
                udp_payload_size = Some(class);
                continue;
            }
            let data = match record_type {
                TYPE_A if length == 4 => {
                    RecordData::A(Ipv4Addr::new(data[0], data[1], data[2], data[3]))
                }
                // Names inside a record may point anywhere in the message.
                TYPE_PTR => RecordData::Ptr(Name::read(buf, start)?.0),
                TYPE_SRV if length >= 7 => RecordData::Srv {
                    priority: u16_at(buf, start)?,
                    weight: u16_at(buf, start + 2)?,
                    port: u16_at(buf, start + 4)?,
                    target: Name::read(buf, start + 6)?.0,
                },
                TYPE_TXT => {
                    let mut strings = Vec::new();
                    let mut rest = data;
                    while let Some((&size, tail)) = rest.split_first() {
                        let text = tail.get(..size as usize).ok_or(DnsError::Truncated)?;
                        if !text.is_empty() {
                            strings.push(String::from_utf8_lossy(text).into_owned());
                        }
                        rest = &tail[size as usize..];
                    }
                    RecordData::Txt(strings)
                }
                other => RecordData::Other(other),
            };
            records.push(Record {
                name,
                ttl,
                cache_flush: class & CLASS_TOP_BIT != 0,
                data,
            });
        }

        Ok(Message {
            id: u16_at(buf, 0)?,
            response: flags & FLAG_RESPONSE != 0,
            truncated: flags & FLAG_TRUNCATED != 0,
            recursion_desired: flags & FLAG_RECURSION_DESIRED != 0,
            udp_payload_size,
            questions,
            records,
        })
    }

    /// The message as bytes, or `None` if a name in it is longer than
    /// DNS allows. Records all go in the answer section, and names are
    /// written in full.
    pub fn write(&self) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        out.extend_from_slice(&self.id.to_be_bytes());
        let mut flags = 0;
        for (set, flag) in [
            (self.response, FLAG_RESPONSE | FLAG_AUTHORITATIVE),
            (self.truncated, FLAG_TRUNCATED),
            (self.recursion_desired, FLAG_RECURSION_DESIRED),
        ] {
            if set {
                flags |= flag;
            }
        }
        out.extend_from_slice(&flags.to_be_bytes());
        out.extend_from_slice(&(self.questions.len() as u16).to_be_bytes());
        out.extend_from_slice(&(self.records.len() as u16).to_be_bytes());
        let additional = self.udp_payload_size.is_some() as u16;
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(&additional.to_be_bytes());

        for question in &self.questions {
            question.name.write(&mut out)?;
            out.extend_from_slice(&question.record_type.to_be_bytes());
            let class = CLASS_IN
                | if question.unicast_response {
                    CLASS_TOP_BIT
                } else {
                    0
                };
            out.extend_from_slice(&class.to_be_bytes());
        }
        for record in &self.records {
            record.name.write(&mut out)?;
            let mut data = Vec::new();
            let record_type = match &record.data {
                RecordData::A(address) => {
                    data.extend_from_slice(&address.octets());
                    TYPE_A
                }
                RecordData::Ptr(name) => {
                    name.write(&mut data)?;
                    TYPE_PTR
                }
                RecordData::Srv {
                    priority,
                    weight,
                    port,
                    target,
                } => {
                    for field in [priority, weight, port] {
                        data.extend_from_slice(&field.to_be_bytes());
                    }
                    target.write(&mut data)?;
                    TYPE_SRV
                }
                RecordData::Txt(strings) => {
                    for text in strings {
                        data.push(u8::try_from(text.len()).ok()?);
                        data.extend_from_slice(text.as_bytes());
                    }
                    if strings.is_empty() {
                        data.push(0);
                    }
                    TYPE_TXT
                }
                RecordData::Other(record_type) => *record_type,
            };
            out.extend_from_slice(&record_type.to_be_bytes());
            let class = CLASS_IN | if record.cache_flush { CLASS_TOP_BIT } else { 0 };
            out.extend_from_slice(&class.to_be_bytes());
            out.extend_from_slice(&record.ttl.to_be_bytes());
            out.extend_from_slice(&(data.len() as u16).to_be_bytes());
            out.extend_from_slice(&data);
        }
        if let Some(size) = self.udp_payload_size {
            // The root name, the type, the size where a class would be,
            // then no flags and no options.
            out.push(0);
            out.extend_from_slice(&TYPE_OPT.to_be_bytes());
            out.extend_from_slice(&size.to_be_bytes());
            out.extend_from_slice(&[0; 6]);
        }
        Some(out)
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
