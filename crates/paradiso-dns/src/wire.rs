// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! **Legacy.** The interface `paradiso-proto` has always offered (it
//! re-exports this module as `paradiso_proto::dns`), kept as it was, for
//! the code that uses it. New code uses the crate's root:
//! [`Message`](crate::Message) keeps the sections apart, keeps every
//! record's data, reads more types and bounds what it sets aside.
//!
//! DNS messages (RFC 1035), as multicast DNS uses them (RFC 6762) and as
//! an ordinary DNS server does, for finding services with DNS-SD
//! (RFC 6763): questions, and the pointer, service, text and address
//! records.
//!
//! Reading goes through the root's reader, then each name becomes a
//! `Vec<String>`, a `String` per label. Against the reader before it:
//!
//! Refused now, read before:
//! - a compression pointer that does not lead back to an earlier name
//!   (RFC 1035 §4.1.4 says "a prior occurance"), or that leads into the
//!   header;
//! - a name of 256 bytes (255 is the limit, RFC 1035 §2.3.4);
//! - an OPT record outside the additional section, a second one, or one
//!   not owned by the root (RFC 6891 §6.1.1);
//! - a message past the root's limits
//!   ([`MAX_MESSAGE_LEN`](crate::MAX_MESSAGE_LEN),
//!   [`MAX_ENTRIES`](crate::MAX_ENTRIES)), or whose names and text
//!   strings would take more than 1 MiB as `String`s (24 bytes each plus
//!   its text); the most the tests' legitimate messages take is 0.65 MB.
//!
//! What reading sets aside is at most the more of two bounds, each a
//! constant plus k bytes per input byte: the root reader's while it reads
//! (604 160 bytes plus 16 per byte; see
//! [`Message::parse`](crate::Message::parse)), and then, with the data
//! this module does not keep dropped, 1.5 MB plus 1 per byte while it
//! makes them again. That is: the 1 MiB of `String`s above, each
//! `String` and each `Vec` of them made at exactly its length, so the
//! 1 MiB counts what is set aside; each takes at least what the root's
//! name or text it replaces took, which is let go as it is made, so the
//! two together stay within the 1 MiB but for one name; the EDNS options
//! the root read, at most 1 per byte; and the lists of records of both,
//! about 0.2 MB. For an input of 64 KiB, at most 1.65 MB. The most
//! measured is 1.26 MB, in the root reader; in making the `String`s,
//! 1.19 MB (998 PTRs whose owner and data point at a name of 21
//! one-byte labels, 14 031 bytes).
//!
//! Not safe to read and write back: AAAA, NSEC and every other type not
//! named in [`RecordData`] are read as `Other(type)`, which keeps only the
//! type. Written back, such a record has no data, and one of NSEC's type
//! (or another whose data may hold compressed names) makes
//! [`Message::write`] give `None`. It has always been so. To relay
//! records, use the crate's root. Five questions pointing at a name of 33 labels (107 bytes)
//! set aside 8.8 KB here.
//!
//! Left out now, where before the record was kept or the message
//! refused:
//! - a record whose owner name cannot be read, or a TXT string that
//!   overruns its data (the message was refused);
//! - a PTR or SRV whose name runs past its data (the record was kept,
//!   its name read on into the bytes after);
//! - an NSEC that cannot be read (kept as `Other(47)`);
//! - an A record of other than 4 bytes, an SRV of fewer than 7, and the
//!   types not read here whose data may hold compressed names: NS,
//!   CNAME, SOA, MX and the rest of RFC 6762 §18.14's list (kept as
//!   `Other`).
//!
//! Read now, refused before: an SRV with bytes after its target's end
//! was refused by the first version of the new reader, and is read again
//! as it always was.

use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;
use core::net::Ipv4Addr;

use crate::message;

/// The UDP port multicast DNS uses.
pub const PORT: u16 = 5353;
/// The port an ordinary DNS server listens on, UDP and TCP.
pub const SERVER_PORT: u16 = 53;
/// The group multicast DNS uses.
pub const MULTICAST: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);

/// A host's address.
pub const TYPE_A: u16 = message::TYPE_A;
/// A pointer to another name.
pub const TYPE_PTR: u16 = message::TYPE_PTR;
/// Text strings.
pub const TYPE_TXT: u16 = message::TYPE_TXT;
/// Where a service instance is reached.
pub const TYPE_SRV: u16 = message::TYPE_SRV;

/// Why a message could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DnsError {
    /// The message ends before what it says it holds.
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

/// The most the names and text strings of one message may take here:
/// 1 MiB, each label or string counted as a `String` (24 bytes) and its
/// bytes once read as UTF-8 (a run of bytes that are not becomes three).
/// The densest legitimate shape the tests build takes 0.65 MB (1023
/// PTRs whose owner and target point at names 12 labels deep).
const MAX_MADE: usize = 1 << 20;

/// The length of `text` made into a `String`: as
/// `String::from_utf8_lossy` makes it, each run of bytes that are not
/// UTF-8 becoming U+FFFD, three bytes.
fn made_len(text: &[u8]) -> usize {
    text.utf8_chunks()
        .map(|chunk| chunk.valid().len() + if chunk.invalid().is_empty() { 0 } else { 3 })
        .sum()
}

/// `text` made into a `String` holding exactly its length, so that what
/// is set aside is what [`text_cost`] counts.
fn made(text: &[u8]) -> String {
    let mut string = String::with_capacity(made_len(text));
    for chunk in text.utf8_chunks() {
        string.push_str(chunk.valid());
        if !chunk.invalid().is_empty() {
            string.push(char::REPLACEMENT_CHARACTER);
        }
    }
    string
}

/// What `text` takes made into a `String`, counted as [`MAX_MADE`] says:
/// its place in the `Vec` (made at exactly its length) and its bytes.
fn text_cost(text: &[u8]) -> usize {
    size_of::<String>() + made_len(text)
}

/// What `name` takes as a `Vec<String>`'s labels.
fn materialised(name: &crate::Name) -> usize {
    name.labels().map(text_cost).sum()
}

fn error(error: message::Error) -> DnsError {
    match error {
        message::Error::Truncated | message::Error::BadRdata => DnsError::Truncated,
        _ => DnsError::BadName,
    }
}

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

    fn to_root(&self) -> Option<crate::Name> {
        crate::Name::from_labels(&self.0).ok()
    }

    fn from_root(name: crate::Name) -> Self {
        let mut labels = Vec::with_capacity(name.label_count());
        labels.extend(name.labels().map(made));
        Name(labels)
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
    /// The labels joined by dots, with characters unsafe to show
    /// ([`crate::text::is_hidden`]) written as `\ddd`, one per byte.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, label) in self.0.iter().enumerate() {
            if index > 0 {
                f.write_str(".")?;
            }
            for ch in label.chars() {
                if crate::text::is_hidden(ch) {
                    let mut buf = [0; 4];
                    for byte in ch.encode_utf8(&mut buf).bytes() {
                        write!(f, "\\{byte:03}")?;
                    }
                } else {
                    write!(f, "{ch}")?;
                }
            }
        }
        Ok(())
    }
}

/// A question.
#[derive(Debug, Clone, PartialEq, Eq)]
// Not `#[non_exhaustive]`: this legacy module's queries are built by
// literal (paradiso's RAVENNA browser does).
pub struct Question {
    /// The name asked about.
    pub name: Name,
    /// The record type wanted.
    pub record_type: u16,
    /// Ask for the answer to be sent to the asker alone rather than to
    /// the group.
    pub unicast_response: bool,
}

/// What a record says.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RecordData {
    /// An address.
    A(Ipv4Addr),
    /// For DNS-SD: an instance of the service the record is named for.
    Ptr(Name),
    /// Where a service instance is reached.
    Srv {
        /// Lower is tried first.
        priority: u16,
        /// Among equal priorities, the share of choices.
        weight: u16,
        /// The port.
        port: u16,
        /// The host.
        target: Name,
    },
    /// The strings of a text record, usually `key=value`. Empty strings
    /// are left out, and bytes that are not UTF-8 read as U+FFFD.
    Txt(Vec<String>),
    /// A record of a type not handled here (AAAA and NSEC among them).
    /// Written with no data.
    Other(u16),
}

/// A record.
#[derive(Debug, Clone, PartialEq, Eq)]
// Not `#[non_exhaustive]`: this legacy module's queries are built by
// literal (paradiso's RAVENNA browser does).
pub struct Record {
    /// The name the record is for.
    pub name: Name,
    /// Seconds the record may be kept. Zero withdraws it.
    pub ttl: u32,
    /// The record replaces any held under its name, rather than adding
    /// to them.
    pub cache_flush: bool,
    /// What it says.
    pub data: RecordData,
}

/// A message.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
// Not `#[non_exhaustive]`: this legacy module's queries are built by
// literal (paradiso's RAVENNA browser does).
pub struct Message {
    /// The message's id.
    pub id: u16,
    /// A response, rather than a query.
    pub response: bool,
    /// The answer did not fit and has been cut short. Ask again over TCP.
    pub truncated: bool,
    /// Asks a DNS server to find the answer if it does not hold it.
    /// Multicast DNS leaves this off.
    pub recursion_desired: bool,
    /// The largest UDP message the sender will accept, when it says.
    /// Without this a DNS server keeps its answers to 512 bytes.
    pub udp_payload_size: Option<u16>,
    /// The questions.
    pub questions: Vec<Question>,
    /// Every record in the message. Multicast DNS puts records a reader
    /// will want next in the "additional" section, so the sections are
    /// read as one.
    pub records: Vec<Record>,
}

fn from_root(record: message::Record) -> Record {
    let record_type = record.record_type();
    let data = match record.data {
        message::RecordData::A(address) => RecordData::A(address),
        message::RecordData::Ptr(name) => RecordData::Ptr(Name::from_root(name)),
        message::RecordData::Srv {
            priority,
            weight,
            port,
            target,
        } => RecordData::Srv {
            priority,
            weight,
            port,
            target: Name::from_root(target),
        },
        message::RecordData::Txt(txt) => {
            let texts = || txt.strings().filter(|text| !text.is_empty());
            let mut strings = Vec::with_capacity(texts().count());
            strings.extend(texts().map(made));
            RecordData::Txt(strings)
        }
        _ => RecordData::Other(record_type),
    };
    Record {
        name: Name::from_root(record.name),
        ttl: record.ttl,
        cache_flush: record.cache_flush,
        data,
    }
}

fn to_root(record: &Record) -> Option<message::Record> {
    let data = match &record.data {
        RecordData::A(address) => message::RecordData::A(*address),
        RecordData::Ptr(name) => message::RecordData::Ptr(name.to_root()?),
        RecordData::Srv {
            priority,
            weight,
            port,
            target,
        } => message::RecordData::Srv {
            priority: *priority,
            weight: *weight,
            port: *port,
            target: target.to_root()?,
        },
        RecordData::Txt(strings) => message::RecordData::Txt(message::Txt::new(strings).ok()?),
        RecordData::Other(record_type) => message::RecordData::Other {
            record_type: *record_type,
            data: Vec::new(),
        },
    };
    let mut root = message::Record::new(record.name.to_root()?, record.ttl, data);
    root.cache_flush = record.cache_flush;
    Some(root)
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

    /// Reads a message; see the module's documentation for what it
    /// refuses. Records that cannot be read are left out without a word:
    /// to know whether any were, use [`Message::parse_counting_skipped`].
    pub fn parse(buf: &[u8]) -> Result<Self, DnsError> {
        Self::parse_counting_skipped(buf).map(|(message, _)| message)
    }

    /// As [`Message::parse`], also giving how many records were left out
    /// because they could not be read (see the module's documentation).
    /// A message with any left out is not all its sender said: an answer
    /// that is meant to be a whole list, for one, is not whole.
    ///
    /// A function and not a field of [`Message`], whose fields are all
    /// public, so that code that builds a `Message` field by field still
    /// builds.
    pub fn parse_counting_skipped(buf: &[u8]) -> Result<(Self, usize), DnsError> {
        let mut message = message::Message::parse(buf).map_err(error)?;
        let skipped = message.skipped;
        // Drop at once the data this module does not keep (an NSEC's
        // types, other types' bytes), so they are not held while the
        // names are made again as `String`s.
        for record in message
            .answers
            .iter_mut()
            .chain(&mut message.authorities)
            .chain(&mut message.additionals)
        {
            use message::RecordData::{Ptr, Srv, Txt, A};
            if !matches!(record.data, A(_) | Ptr(_) | Srv { .. } | Txt(_)) {
                record.data = message::RecordData::Other {
                    record_type: record.record_type(),
                    data: Vec::new(),
                };
            }
        }
        let names: usize = message
            .questions
            .iter()
            .map(|question| materialised(&question.name))
            .sum();
        let records: usize = message
            .answers
            .iter()
            .chain(&message.authorities)
            .chain(&message.additionals)
            .map(|record| {
                materialised(&record.name)
                    + match &record.data {
                        message::RecordData::Ptr(name) => materialised(name),
                        message::RecordData::Srv { target, .. } => materialised(target),
                        message::RecordData::Txt(txt) => txt
                            .strings()
                            .filter(|text| !text.is_empty())
                            .map(text_cost)
                            .sum(),
                        _ => 0,
                    }
            })
            .sum();
        if names + records > MAX_MADE {
            return Err(DnsError::BadName);
        }
        let message = Message {
            id: message.id,
            response: message.response,
            truncated: message.truncated,
            recursion_desired: message.recursion_desired,
            udp_payload_size: message.edns.map(|edns| edns.udp_payload_size),
            questions: message
                .questions
                .into_iter()
                .map(|question| Question {
                    name: Name::from_root(question.name),
                    record_type: question.record_type,
                    unicast_response: question.unicast_response,
                })
                .collect(),
            records: message
                .answers
                .into_iter()
                .chain(message.authorities)
                .chain(message.additionals)
                .map(from_root)
                .collect(),
        };
        Ok((message, skipped))
    }

    /// The message as bytes, or `None` if a name in it is longer than
    /// DNS allows. Records all go in the answer section, and names are
    /// written in full.
    pub fn write(&self) -> Option<Vec<u8>> {
        let mut root = message::Message {
            id: self.id,
            response: self.response,
            authoritative: self.response,
            truncated: self.truncated,
            recursion_desired: self.recursion_desired,
            edns: self.udp_payload_size.map(message::Edns::new),
            ..message::Message::default()
        };
        for question in &self.questions {
            let mut asked = message::Question::new(question.name.to_root()?, question.record_type);
            asked.unicast_response = question.unicast_response;
            root.questions.push(asked);
        }
        for record in &self.records {
            root.answers.push(to_root(record)?);
        }
        root.write_with(false).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_show_escapes_and_bidi_overrides_escaped() {
        let name = Name(vec![
            "Mix\u{1b}]52;c;eA==\u{7}\u{202e}".to_string(),
            "_rtsp".to_string(),
        ]);
        assert_eq!(name.to_string(), r"Mix\027]52;c;eA==\007\226\128\174._rtsp");
        assert_eq!(Name::new("_rtsp._tcp").to_string(), "_rtsp._tcp");
    }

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
                record(host, RecordData::A(Ipv4Addr::new(198, 51, 100, 9))),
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
