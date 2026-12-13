// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Whole messages (RFC 1035 §4), with their four sections kept apart,
//! and the records multicast DNS and DNS-SD use (RFC 6762, RFC 6763).

use alloc::vec::Vec;
use core::cmp::Ordering;
use core::fmt;
use core::net::{Ipv4Addr, Ipv6Addr};

use crate::name::{self, Compression, Name};

/// A host's IPv4 address (RFC 1035 §3.4.1).
pub const TYPE_A: u16 = 1;
/// A pointer to another name; in DNS-SD, from a service to an instance
/// (RFC 1035 §3.3.12, RFC 6763 §4.1).
pub const TYPE_PTR: u16 = 12;
/// Text strings; in DNS-SD, an instance's `key=value` pairs (RFC 6763 §6).
pub const TYPE_TXT: u16 = 16;
/// A host's IPv6 address (RFC 3596).
pub const TYPE_AAAA: u16 = 28;
/// Where a service instance is reached: host and port (RFC 2782).
pub const TYPE_SRV: u16 = 33;
/// Not a real record: it carries the sender's limits (RFC 6891). Read
/// into [`Message::edns`], never into a [`Record`].
pub const TYPE_OPT: u16 = 41;
/// Which types a name has, and so which it has not (RFC 4034 §4,
/// RFC 6762 §6.1).
pub const TYPE_NSEC: u16 = 47;
/// In a question only: every type the name has (RFC 1035 §3.2.3, "*").
pub const TYPE_ANY: u16 = 255;

/// The Internet class, the only one multicast DNS uses.
pub const CLASS_IN: u16 = 1;
/// In a question only: every class (RFC 1035 §3.2.5).
pub const CLASS_ANY: u16 = 255;

/// The longest message read: what a DNS message's length can say over
/// TCP (RFC 1035 §4.2.2) and the most a UDP datagram can carry. Longer
/// input is refused unread with [`Error::TooLarge`].
pub const MAX_MESSAGE_LEN: usize = 65_535;

/// The most questions and records, together, one message may hold to be
/// read. A multicast DNS message is at most 9000 bytes (RFC 6762 §17),
/// which leaves room for at most 818 records of 11 bytes; 1024 also
/// covers what a DNS server sends over TCP for one DNS-SD question.
/// More is refused with [`Error::TooLarge`] before anything is read.
pub const MAX_ENTRIES: usize = 1024;

/// With half the message's length, the most labels the names of one
/// message may hold, counted as they are read, after pointers are
/// followed. A label written out takes at least two bytes, so a message
/// without compression never comes near it; compression lets a two-byte
/// pointer stand for a whole name, and this is what stops a small
/// message from standing for a great many long names. A message past it
/// is refused with [`Error::TooLarge`].
///
/// For scale: a DNS-SD answer in the usual shape (a PTR whose owner and
/// target point back at earlier names) reads about 7 labels from 14 to
/// 20 bytes, about 0.35 to 0.5 per byte.
pub const LABEL_ALLOWANCE: usize = 128;

/// The types whose data may hold compressed names in multicast DNS
/// (RFC 6762 §18.14): NS, CNAME, SOA, PTR, MX, RP, AFSDB, RT, PX, SRV,
/// KX, DNAME, NSEC.
const NAMES_INSIDE: [u16; 13] = [2, 5, 6, 12, 15, 17, 18, 21, 26, 33, 36, 39, 47];

/// In a question: answer me directly. In a record: this replaces what you
/// held. Either way it shares the class field (RFC 6762 §5.4, §10.2).
const CLASS_TOP_BIT: u16 = 0x8000;
const FLAG_RESPONSE: u16 = 0x8000;
const FLAG_AUTHORITATIVE: u16 = 0x0400;
const FLAG_TRUNCATED: u16 = 0x0200;
const FLAG_RECURSION_DESIRED: u16 = 0x0100;
const HEADER: usize = 12;
/// The fewest bytes a question can take: the root name, type and class.
const MIN_QUESTION: usize = 1 + 4;
/// The fewest bytes a record can take: the root name, type, class, TTL
/// and data length, with no data.
const MIN_RECORD: usize = 1 + 10;

/// Why a message could not be read, or written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// The message ends before what it says it holds.
    Truncated,
    /// A label of a type RFC 1035 reserves (a length byte of 64 to 191);
    /// or, to make a name, an empty label, one longer than 63 bytes, or
    /// text with a bad escape.
    BadLabel,
    /// A name longer than 255 bytes.
    NameTooLong,
    /// A compression pointer that leads anywhere but back to an earlier
    /// name: to itself, forward, past the end, into the header, or round
    /// a loop.
    BadPointer,
    /// A record's data does not hold together: a name in it runs past
    /// its end, or a text string overruns it. Only a record's own reading
    /// fails with this; the message skips the record
    /// ([`Message::skipped`]).
    BadRdata,
    /// An OPT record (RFC 6891 §6.1.1) outside the additional section,
    /// a second one, or one whose owner is not the root.
    BadOpt,
    /// More than the limits allow: to read, a message past
    /// [`MAX_MESSAGE_LEN`], [`MAX_ENTRIES`] or [`LABEL_ALLOWANCE`]; to
    /// write, more than 65535 questions or records in a section, data
    /// longer than 65535 bytes, a text string longer than 255, or an
    /// opcode or response code past 15.
    TooLarge,
    /// To write: a question or record with the top bit of its class set
    /// (that bit is `unicast_response` or `cache_flush`), or an
    /// [`RecordData::Other`] of type OPT (which goes in
    /// [`Message::edns`]) or of a type whose data may hold compressed
    /// names.
    Unwritable,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Error::Truncated => "DNS message truncated",
            Error::BadLabel => "DNS message holds a malformed label",
            Error::NameTooLong => "DNS name longer than 255 bytes",
            Error::BadPointer => "DNS name compression pointer leads nowhere earlier",
            Error::BadRdata => "DNS record data malformed",
            Error::BadOpt => "DNS message holds a misplaced or second OPT record",
            Error::TooLarge => "DNS message past the limits",
            Error::Unwritable => "DNS question or record cannot be written as given",
        })
    }
}

impl core::error::Error for Error {}

/// A question: which records of a name are wanted.
///
/// Non-exhaustive, so that fields can be added without breaking callers:
/// make one with [`Question::new`] and set fields after.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Question {
    /// The name asked about.
    pub name: Name,
    /// A record type, or [`TYPE_ANY`].
    pub record_type: u16,
    /// [`CLASS_IN`], or [`CLASS_ANY`]; without the top bit, which is
    /// `unicast_response` (writing refuses a class with it set).
    pub class: u16,
    /// Ask for the answer to be sent to the asker alone rather than to
    /// the group (the QU bit, RFC 6762 §5.4).
    pub unicast_response: bool,
}

impl Question {
    /// A question of class IN, answered to the group.
    pub fn new(name: Name, record_type: u16) -> Self {
        Question {
            name,
            record_type,
            class: CLASS_IN,
            unicast_response: false,
        }
    }

    /// Whether `record` answers this question: the same name, without
    /// regard to ASCII case, and the same type and class, either of which
    /// the question may leave open with "any".
    pub fn answered_by(&self, record: &Record) -> bool {
        (self.record_type == TYPE_ANY || self.record_type == record.record_type())
            && (self.class == CLASS_ANY || self.class == record.class)
            && self.name == record.name
    }
}

/// The strings of a text record, in order, as bytes: DNS-SD's
/// `key=value` pairs (RFC 6763 §6), which need not be UTF-8. Held as the
/// record's data, in one buffer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Txt {
    /// Each string as its length byte and its bytes.
    data: Vec<u8>,
}

impl Txt {
    /// A text record holding these strings, or [`Error::TooLarge`] if
    /// one is longer than 255 bytes.
    pub fn new<I, S>(strings: I) -> Result<Self, Error>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<[u8]>,
    {
        let mut txt = Txt::default();
        for string in strings {
            txt.push_bytes(string.as_ref())?;
        }
        Ok(txt)
    }

    /// The strings, in order.
    pub fn strings(&self) -> impl Iterator<Item = &[u8]> + '_ {
        let mut rest = &self.data[..];
        core::iter::from_fn(move || {
            let (&size, tail) = rest.split_first()?;
            let (string, after) = tail.split_at(size as usize);
            rest = after;
            Some(string)
        })
    }

    /// Whether it holds no strings at all (written as one empty string).
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// Adds `key=value`, or `key` alone for an attribute with no value;
    /// [`Error::TooLarge`] if that comes to more than 255 bytes.
    pub fn push(&mut self, key: &str, value: Option<&[u8]>) -> Result<(), Error> {
        let mut string = Vec::from(key.as_bytes());
        if let Some(value) = value {
            string.push(b'=');
            string.extend_from_slice(value);
        }
        self.push_bytes(&string)
    }

    fn push_bytes(&mut self, string: &[u8]) -> Result<(), Error> {
        let size = u8::try_from(string.len()).map_err(|_| Error::TooLarge)?;
        self.data.push(size);
        self.data.extend_from_slice(string);
        Ok(())
    }

    /// The value given for `key`: `None` if absent, `Some(None)` if the
    /// key stands alone, `Some(Some(value))` otherwise (an empty value is
    /// `Some(Some(b""))`). Keys match without regard to ASCII case, and
    /// only the first string with a key counts; a string with no key
    /// (starting with `=`) is passed over (RFC 6763 §6.4).
    pub fn get(&self, key: &str) -> Option<Option<&[u8]>> {
        self.strings().find_map(|string| {
            let (found, value) = match string.iter().position(|&b| b == b'=') {
                Some(0) => return None,
                Some(at) => (&string[..at], Some(&string[at + 1..])),
                None => (string, None),
            };
            (!found.is_empty() && found.eq_ignore_ascii_case(key.as_bytes())).then_some(value)
        })
    }

    /// The record's data: no strings is written as one empty string,
    /// since a text record may not be empty (RFC 6763 §6.1).
    fn rdata(&self) -> &[u8] {
        if self.data.is_empty() {
            &[0]
        } else {
            &self.data
        }
    }
}

/// What a record says.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RecordData {
    /// An IPv4 address.
    A(Ipv4Addr),
    /// An IPv6 address.
    Aaaa(Ipv6Addr),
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
    /// Read as the strings it holds, each byte kept; data of no bytes are
    /// read as one empty string (RFC 6763 §6.1).
    Txt(Txt),
    /// Which types the name has, and so which it has not.
    /// An NSEC record that cannot be read (a malformed type bitmap, a bad
    /// next name) is left out and counted in [`Message::skipped`]: RFC
    /// 6762 §6.1 lets a reader ignore the record but not the message.
    Nsec {
        /// For multicast DNS, the record's own name (RFC 6762 §6.1).
        next: Name,
        /// In ascending order with no repeats when read; put in that
        /// order to be written.
        types: Vec<u16>,
    },
    /// A record of a type not read here, or of one that is but whose data
    /// are not the length that type has (an A record of other than 4
    /// bytes, an SRV of fewer than 7): its data as they were.
    ///
    /// **Not to be relayed.** For the types whose data may hold
    /// compressed names (RFC 6762 §18.14: NS, CNAME, PTR, DNAME, SOA, MX,
    /// AFSDB, RT, KX, RP, PX, SRV, NSEC), those names may be pointers
    /// into the message the record came from, and mean nothing in
    /// another. Writing refuses an `Other` of those types
    /// ([`Error::Unwritable`]). Multicast DNS-SD reads its own (PTR, SRV,
    /// NSEC) and does not use the rest.
    Other {
        /// The record's type. Writing refuses [`TYPE_OPT`] and the types
        /// with compressed names inside.
        record_type: u16,
        /// The data, byte for byte.
        data: Vec<u8>,
    },
}

/// A resource record.
///
/// Non-exhaustive, so that fields can be added without breaking callers:
/// make one with [`Record::new`] and set fields after.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Record {
    /// The name the record is for.
    pub name: Name,
    /// Without the top bit, which is `cache_flush` (writing refuses a
    /// class with it set).
    pub class: u16,
    /// Seconds the record may be kept. Zero withdraws it.
    pub ttl: u32,
    /// The record replaces any held under its name, type and class,
    /// rather than adding to them (RFC 6762 §10.2).
    pub cache_flush: bool,
    /// What it says.
    pub data: RecordData,
}

impl Record {
    /// A record of class IN, without the cache-flush bit.
    pub fn new(name: Name, ttl: u32, data: RecordData) -> Self {
        Record {
            name,
            class: CLASS_IN,
            ttl,
            cache_flush: false,
            data,
        }
    }

    /// The record's type, from its data.
    pub fn record_type(&self) -> u16 {
        match &self.data {
            RecordData::A(_) => TYPE_A,
            RecordData::Aaaa(_) => TYPE_AAAA,
            RecordData::Ptr(_) => TYPE_PTR,
            RecordData::Srv { .. } => TYPE_SRV,
            RecordData::Txt(_) => TYPE_TXT,
            RecordData::Nsec { .. } => TYPE_NSEC,
            RecordData::Other { record_type, .. } => *record_type,
        }
    }

    /// The record's data as bytes, every name written in full: the form
    /// records are compared in.
    pub fn rdata(&self) -> Vec<u8> {
        let mut out = Vec::new();
        write_rdata(&mut out, &self.data, None);
        out
    }

    /// The order multicast DNS settles simultaneous probes by
    /// (RFC 6762 §8.2): class (without the cache-flush bit, whatever the
    /// field holds), then type, then the data byte by byte with names in
    /// full, a shorter run of bytes that is the start of a longer one
    /// coming first. `Greater` means `self` is "lexicographically later".
    /// The name, TTL and cache-flush bit do not count.
    ///
    /// RFC 6762 §8.2 compares "the binary content of the rdata without
    /// regard for meaning or structure", with names "uncompressed before
    /// comparison": so names inside are their bytes, case as given, not
    /// lowered as DNSSEC's canonical form would (RFC 4034 §6.2).
    pub fn canonical_cmp(&self, other: &Record) -> Ordering {
        self.sort_key().cmp(&other.sort_key())
    }

    fn sort_key(&self) -> (u16, u16, Vec<u8>) {
        (
            self.class & !CLASS_TOP_BIT,
            self.record_type(),
            self.rdata(),
        )
    }
}

/// Settles a simultaneous probe (RFC 6762 §8.2): each side's records for
/// the name, sorted by [`Record::canonical_cmp`], compared in pairs until
/// one differs; if every pair is the same, the side with records left
/// over is later. `Greater` means `ours` is later and the probe goes on;
/// `Less` means ours is earlier and must wait (§8.2 says one second) and
/// probe again; `Equal` means both sides hold the same records.
///
/// The rule for sets of records is RFC 6762 §8.2.1's.
pub fn tiebreak(ours: &[Record], theirs: &[Record]) -> Ordering {
    let sorted = |records: &[Record]| {
        let mut sorted: Vec<_> = records.iter().map(Record::sort_key).collect();
        sorted.sort();
        sorted
    };
    let (ours, theirs) = (sorted(ours), sorted(theirs));
    ours.iter()
        .zip(&theirs)
        .map(|(a, b)| a.cmp(b))
        .find(|order| order.is_ne())
        .unwrap_or_else(|| ours.len().cmp(&theirs.len()))
}

/// What an OPT record says (RFC 6891 §6.1): the sender's limits and its
/// extension of the header.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Edns {
    /// The largest UDP message the sender will accept. Without an OPT
    /// record a DNS server keeps its answers to 512 bytes.
    pub udp_payload_size: u16,
    /// The upper eight bits of the twelve-bit response code.
    pub extended_rcode: u8,
    /// The version of EDNS: 0.
    pub version: u8,
    /// The flags: the top bit is DO (DNSSEC answers wanted, RFC 3225);
    /// the rest are zero.
    pub flags: u16,
    /// The options, as they were: each a code, a length and its data.
    pub options: Vec<u8>,
}

impl Edns {
    /// Version 0, no flags, no options.
    pub fn new(udp_payload_size: u16) -> Self {
        Edns {
            udp_payload_size,
            extended_rcode: 0,
            version: 0,
            flags: 0,
            options: Vec::new(),
        }
    }
}

/// A DNS message.
///
/// Non-exhaustive, so that fields can be added without breaking callers:
/// make one with [`Message::query`], [`Message::response`] or
/// `Message::default()` and set fields after.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct Message {
    /// Zero in multicast DNS, except in a reply to a legacy unicast
    /// question (RFC 6762 §18.1).
    pub id: u16,
    /// A response, rather than a query.
    pub response: bool,
    /// The kind of query (RFC 1035 §4.1.1): 0, a standard query, is the
    /// only one multicast DNS takes; a message with another is to be
    /// ignored (RFC 6762 §18.3). Four bits.
    pub opcode: u8,
    /// Set in every multicast DNS response (RFC 6762 §18.4).
    pub authoritative: bool,
    /// The answer did not fit and has been cut short. From a DNS server:
    /// ask again over TCP. In a multicast DNS query: more known answers
    /// follow (RFC 6762 §7.2).
    pub truncated: bool,
    /// Asks a DNS server to find the answer if it does not hold it.
    /// Multicast DNS leaves this off.
    pub recursion_desired: bool,
    /// The response code; four bits. A multicast DNS message with one
    /// other than 0 is to be ignored (RFC 6762 §18.11).
    pub rcode: u8,
    /// The message's OPT record, if it has one: read from the additional
    /// section (only there, and only one, RFC 6891 §6.1.1) and written
    /// last in it.
    pub edns: Option<Edns>,
    /// The questions.
    pub questions: Vec<Question>,
    /// The answer section.
    pub answers: Vec<Record>,
    /// The authority section: in a multicast DNS query, the records a
    /// probe proposes (RFC 6762 §8.2).
    pub authorities: Vec<Record>,
    /// The additional section: records the reader will want next
    /// (RFC 6763 §12).
    pub additionals: Vec<Record>,
    /// When read: the records left out because their owner name or data
    /// could not be read, though where they ended could. Not written.
    pub skipped: usize,
}

fn u16_at(buf: &[u8], at: usize) -> Result<u16, Error> {
    let bytes = buf.get(at..at + 2).ok_or(Error::Truncated)?;
    Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
}

fn u32_at(buf: &[u8], at: usize) -> Result<u32, Error> {
    Ok((u16_at(buf, at)? as u32) << 16 | u16_at(buf, at + 2)? as u32)
}

/// A record found, and how its reading went.
enum Read {
    Record(Record),
    Opt(Edns),
    /// Its extent was found but its name or data could not be read.
    Skipped,
}

impl Message {
    /// A standard query holding `questions`.
    pub fn query(questions: Vec<Question>) -> Self {
        Message {
            questions,
            ..Message::default()
        }
    }

    /// An empty response as multicast DNS sends one: id 0, authoritative
    /// (RFC 6762 §18.4).
    pub fn response() -> Self {
        Message {
            response: true,
            authoritative: true,
            ..Message::default()
        }
    }

    /// Reads a message. Every length, count and pointer is checked
    /// against the bytes there are; nothing recurses.
    ///
    /// The message fails as a whole if its header or a question cannot be
    /// read, if where a record ends cannot be found, if an OPT record is
    /// misplaced, or if it passes the limits that bound what reading sets
    /// aside: [`MAX_MESSAGE_LEN`] bytes, [`MAX_ENTRIES`] questions and
    /// records, and [`LABEL_ALLOWANCE`] plus one per two bytes of labels
    /// read. A record whose owner name or data cannot be read, though
    /// where it ends can, is left out and counted in [`Message::skipped`].
    /// Bytes after the last record are not read.
    ///
    /// What is set aside: one buffer per name (at most 255 bytes) and per
    /// record's data (at most the record's length), for at most 1024
    /// questions and records.
    pub fn parse(buf: &[u8]) -> Result<Self, Error> {
        if buf.len() > MAX_MESSAGE_LEN {
            return Err(Error::TooLarge);
        }
        if buf.len() < HEADER {
            return Err(Error::Truncated);
        }
        let flags = u16_at(buf, 2)?;
        let counts = [
            u16_at(buf, 4)? as usize,
            u16_at(buf, 6)? as usize,
            u16_at(buf, 8)? as usize,
            u16_at(buf, 10)? as usize,
        ];
        if counts.iter().sum::<usize>() > MAX_ENTRIES {
            return Err(Error::TooLarge);
        }
        let least = counts[0] * MIN_QUESTION + (counts[1] + counts[2] + counts[3]) * MIN_RECORD;
        if least > buf.len() - HEADER {
            return Err(Error::Truncated);
        }
        let mut labels_left = LABEL_ALLOWANCE + buf.len() / 2;

        let mut message = Message {
            id: u16_at(buf, 0)?,
            response: flags & FLAG_RESPONSE != 0,
            opcode: (flags >> 11 & 0xf) as u8,
            authoritative: flags & FLAG_AUTHORITATIVE != 0,
            truncated: flags & FLAG_TRUNCATED != 0,
            recursion_desired: flags & FLAG_RECURSION_DESIRED != 0,
            rcode: (flags & 0xf) as u8,
            questions: Vec::with_capacity(counts[0]),
            answers: Vec::with_capacity(counts[1]),
            authorities: Vec::with_capacity(counts[2]),
            additionals: Vec::with_capacity(counts[3]),
            ..Message::default()
        };
        let mut at = HEADER;
        for _ in 0..counts[0] {
            let (name, next) = name::read(buf, at, &mut labels_left)?;
            let class = u16_at(buf, next + 2)?;
            message.questions.push(Question {
                name,
                record_type: u16_at(buf, next)?,
                class: class & !CLASS_TOP_BIT,
                unicast_response: class & CLASS_TOP_BIT != 0,
            });
            at = next + 4;
        }
        for (section, &count) in counts.iter().enumerate().skip(1) {
            for _ in 0..count {
                let (read, next) = read_record(buf, at, &mut labels_left)?;
                at = next;
                match (read, section) {
                    (Read::Record(record), 1) => message.answers.push(record),
                    (Read::Record(record), 2) => message.authorities.push(record),
                    (Read::Record(record), _) => message.additionals.push(record),
                    (Read::Opt(edns), 3) if message.edns.is_none() => message.edns = Some(edns),
                    (Read::Opt(_), _) => return Err(Error::BadOpt),
                    (Read::Skipped, _) => message.skipped += 1,
                }
            }
        }
        Ok(message)
    }

    /// The message as bytes, each name compressed against those before
    /// it (RFC 1035 §4.1.4): owner names, and the names inside PTR, SRV
    /// and NSEC records, as RFC 6762 §18.14 asks of multicast DNS. (In
    /// unicast DNS, RFC 2782 and RFC 4034 forbid compressing the last
    /// two; this crate sends unicast DNS servers only questions.)
    pub fn write(&self) -> Result<Vec<u8>, Error> {
        self.write_with(true)
    }

    pub(crate) fn write_with(&self, compress: bool) -> Result<Vec<u8>, Error> {
        if self.opcode > 0xf || self.rcode > 0xf {
            return Err(Error::TooLarge);
        }
        let count = |n: usize| u16::try_from(n).map_err(|_| Error::TooLarge);
        let additional = count(self.additionals.len() + self.edns.is_some() as usize)?;
        let mut flags = (self.opcode as u16) << 11 | self.rcode as u16;
        for (set, flag) in [
            (self.response, FLAG_RESPONSE),
            (self.authoritative, FLAG_AUTHORITATIVE),
            (self.truncated, FLAG_TRUNCATED),
            (self.recursion_desired, FLAG_RECURSION_DESIRED),
        ] {
            if set {
                flags |= flag;
            }
        }
        let mut out = Vec::with_capacity(512);
        out.extend_from_slice(&self.id.to_be_bytes());
        out.extend_from_slice(&flags.to_be_bytes());
        for n in [
            count(self.questions.len())?,
            count(self.answers.len())?,
            count(self.authorities.len())?,
            additional,
        ] {
            out.extend_from_slice(&n.to_be_bytes());
        }

        let mut table = Compression::default();
        let mut table = compress.then_some(&mut table);
        for question in &self.questions {
            if question.class & CLASS_TOP_BIT != 0 {
                return Err(Error::Unwritable);
            }
            name::write(&mut out, &question.name, table.as_deref_mut());
            out.extend_from_slice(&question.record_type.to_be_bytes());
            let top = if question.unicast_response {
                CLASS_TOP_BIT
            } else {
                0
            };
            out.extend_from_slice(&(question.class | top).to_be_bytes());
        }
        for record in self
            .answers
            .iter()
            .chain(&self.authorities)
            .chain(&self.additionals)
        {
            write_record(&mut out, record, table.as_deref_mut())?;
        }
        if let Some(edns) = &self.edns {
            out.push(0);
            out.extend_from_slice(&TYPE_OPT.to_be_bytes());
            out.extend_from_slice(&edns.udp_payload_size.to_be_bytes());
            out.extend_from_slice(&[edns.extended_rcode, edns.version]);
            out.extend_from_slice(&edns.flags.to_be_bytes());
            let length = u16::try_from(edns.options.len()).map_err(|_| Error::TooLarge)?;
            out.extend_from_slice(&length.to_be_bytes());
            out.extend_from_slice(&edns.options);
        }
        Ok(out)
    }
}

/// One record at `at`, and where the next begins. Fails only when where
/// the record ends cannot be found, or a limit is passed.
fn read_record(buf: &[u8], at: usize, labels_left: &mut usize) -> Result<(Read, usize), Error> {
    let next = name::extent(buf, at)?;
    let record_type = u16_at(buf, next)?;
    let class = u16_at(buf, next + 2)?;
    let ttl = u32_at(buf, next + 4)?;
    let length = u16_at(buf, next + 8)? as usize;
    let start = next + 10;
    let end = start + length;
    let data = buf.get(start..end).ok_or(Error::Truncated)?;
    if record_type == TYPE_OPT {
        // RFC 6891 §6.1.2: the owner "MUST be 0 (root domain)".
        if next != at + 1 {
            return Err(Error::BadOpt);
        }
        let edns = Edns {
            udp_payload_size: class,
            extended_rcode: (ttl >> 24) as u8,
            version: (ttl >> 16) as u8,
            flags: ttl as u16,
            options: data.to_vec(),
        };
        return Ok((Read::Opt(edns), end));
    }
    // From here on, what cannot be read costs only this record, unless it
    // is a limit.
    let skip_unless_limit = |error: Error| match error {
        Error::TooLarge => Err(Error::TooLarge),
        _ => Ok((Read::Skipped, end)),
    };
    let name = match name::read(buf, at, labels_left) {
        Ok((name, _)) => name,
        Err(error) => return skip_unless_limit(error),
    };
    let data = match read_rdata(buf, record_type, start, end, labels_left) {
        Ok(data) => data,
        Err(error) => return skip_unless_limit(error),
    };
    let record = Record {
        name,
        class: class & !CLASS_TOP_BIT,
        ttl,
        cache_flush: class & CLASS_TOP_BIT != 0,
        data,
    };
    Ok((Read::Record(record), end))
}

fn read_rdata(
    buf: &[u8],
    record_type: u16,
    start: usize,
    end: usize,
    labels_left: &mut usize,
) -> Result<RecordData, Error> {
    let data = &buf[start..end];
    // A name inside the data may point anywhere earlier in the message,
    // but may not run past the data's end. Bytes left over after it are
    // passed over, as the reader before this crate did (no RFC asks a
    // reader to refuse them).
    let name_within = |from: usize, labels_left: &mut usize| -> Result<Name, Error> {
        let (name, after) = name::read(buf, from, labels_left)?;
        if after > end {
            return Err(Error::BadRdata);
        }
        Ok(name)
    };
    let other = || RecordData::Other {
        record_type,
        data: data.to_vec(),
    };
    Ok(match record_type {
        TYPE_A => match <[u8; 4]>::try_from(data) {
            Ok(octets) => RecordData::A(Ipv4Addr::from(octets)),
            Err(_) => other(),
        },
        TYPE_AAAA => match <[u8; 16]>::try_from(data) {
            Ok(octets) => RecordData::Aaaa(Ipv6Addr::from(octets)),
            Err(_) => other(),
        },
        TYPE_PTR => RecordData::Ptr(name_within(start, labels_left)?),
        // Priority, weight and port, and at least the root name.
        TYPE_SRV if data.len() >= 7 => RecordData::Srv {
            priority: u16_at(buf, start)?,
            weight: u16_at(buf, start + 2)?,
            port: u16_at(buf, start + 4)?,
            target: name_within(start + 6, labels_left)?,
        },
        TYPE_SRV => other(),
        TYPE_TXT => RecordData::Txt(read_txt(data)?),
        // In multicast DNS the next name may be compressed (RFC 6762
        // §18.14 lists NSEC among the types whose names "SHOULD also be
        // compressed"), though DNSSEC forbids it (RFC 4034 §4.1.1).
        TYPE_NSEC => match read_nsec(buf, start, end, labels_left) {
            Ok(Some((next, types))) => RecordData::Nsec { next, types },
            // RFC 6762 §6.1: such a record "MAY" be ignored, the
            // message not. Kept as bytes it could hold pointers into
            // this message, so it is left out.
            Ok(None) => return Err(Error::BadRdata),
            Err(error) => return Err(error),
        },
        _ => other(),
    })
}

/// `None` if it cannot be read; an error only for a limit passed.
fn read_nsec(
    buf: &[u8],
    start: usize,
    end: usize,
    labels_left: &mut usize,
) -> Result<Option<(Name, Vec<u16>)>, Error> {
    let (next, after) = match name::read(buf, start, labels_left) {
        Ok(read) => read,
        Err(Error::TooLarge) => return Err(Error::TooLarge),
        Err(_) => return Ok(None),
    };
    if after > end {
        return Ok(None);
    }
    Ok(read_type_bitmap(&buf[after..end]).map(|types| (next, types)))
}

fn read_txt(data: &[u8]) -> Result<Txt, Error> {
    // An empty record is not allowed, but "should be interpreted as the
    // same as a single empty string" (RFC 6763 §6.1).
    if data.is_empty() {
        return Ok(Txt { data: [0].into() });
    }
    let mut rest = data;
    while let Some((&size, tail)) = rest.split_first() {
        rest = tail.get(size as usize..).ok_or(Error::BadRdata)?;
    }
    Ok(Txt {
        data: data.to_vec(),
    })
}

/// RFC 4034 §4.1.2: windows in ascending order, each with its number, a
/// length of 1 to 32 and that many bytes of bits, the first bit of the
/// first byte standing for type 0 of the window. `None` if malformed.
fn read_type_bitmap(mut rest: &[u8]) -> Option<Vec<u16>> {
    let mut types = Vec::new();
    let mut last_window = None;
    while !rest.is_empty() {
        let [window, length, ..] = *rest else {
            return None;
        };
        let length = length as usize;
        if length == 0 || length > 32 || last_window.is_some_and(|last| last >= window) {
            return None;
        }
        let bits = rest.get(2..2 + length)?;
        for (index, byte) in bits.iter().enumerate() {
            for bit in 0..8 {
                if byte & (0x80 >> bit) != 0 {
                    types.push((window as u16) << 8 | (index * 8 + bit) as u16);
                }
            }
        }
        last_window = Some(window);
        rest = &rest[2 + length..];
    }
    Some(types)
}

fn write_type_bitmap(out: &mut Vec<u8>, types: &[u16]) {
    let mut types = types.to_vec();
    types.sort_unstable();
    types.dedup();
    let mut rest = types.as_slice();
    while let Some(&first) = rest.first() {
        let window = (first >> 8) as u8;
        let count = rest
            .iter()
            .take_while(|&&t| (t >> 8) as u8 == window)
            .count();
        let (these, after) = rest.split_at(count);
        let mut bits = [0u8; 32];
        let mut length = 0;
        for &t in these {
            let low = (t & 0xff) as usize;
            bits[low / 8] |= 0x80 >> (low % 8);
            length = low / 8 + 1;
        }
        out.push(window);
        out.push(length as u8);
        out.extend_from_slice(&bits[..length]);
        rest = after;
    }
}

fn write_record<'a>(
    out: &mut Vec<u8>,
    record: &'a Record,
    mut table: Option<&mut Compression<'a>>,
) -> Result<(), Error> {
    if record.class & CLASS_TOP_BIT != 0 {
        return Err(Error::Unwritable);
    }
    if let RecordData::Other { record_type, .. } = record.data {
        if record_type == TYPE_OPT || NAMES_INSIDE.contains(&record_type) {
            return Err(Error::Unwritable);
        }
    }
    name::write(out, &record.name, table.as_deref_mut());
    out.extend_from_slice(&record.record_type().to_be_bytes());
    let top = if record.cache_flush { CLASS_TOP_BIT } else { 0 };
    out.extend_from_slice(&(record.class | top).to_be_bytes());
    out.extend_from_slice(&record.ttl.to_be_bytes());
    let length_at = out.len();
    out.extend_from_slice(&[0, 0]);
    write_rdata(out, &record.data, table);
    let length = u16::try_from(out.len() - length_at - 2).map_err(|_| Error::TooLarge)?;
    out[length_at..length_at + 2].copy_from_slice(&length.to_be_bytes());
    Ok(())
}

/// The data of a record, at the end of `out`, names compressed when
/// there is a table.
fn write_rdata<'a>(out: &mut Vec<u8>, data: &'a RecordData, table: Option<&mut Compression<'a>>) {
    match data {
        RecordData::A(address) => out.extend_from_slice(&address.octets()),
        RecordData::Aaaa(address) => out.extend_from_slice(&address.octets()),
        RecordData::Ptr(name) => name::write(out, name, table),
        RecordData::Srv {
            priority,
            weight,
            port,
            target,
        } => {
            for field in [priority, weight, port] {
                out.extend_from_slice(&field.to_be_bytes());
            }
            name::write(out, target, table);
        }
        RecordData::Txt(txt) => out.extend_from_slice(txt.rdata()),
        RecordData::Nsec { next, types } => {
            name::write(out, next, table);
            write_type_bitmap(out, types);
        }
        RecordData::Other { data, .. } => out.extend_from_slice(data),
    }
}

#[cfg(test)]
// Written as a caller outside the crate must, the types being
// non-exhaustive: made by a constructor, then field by field.
#[allow(clippy::field_reassign_with_default)]
mod tests {
    use super::*;
    use alloc::vec;

    fn name(text: &str) -> Name {
        Name::new(text).unwrap()
    }

    fn a(owner: &str, octets: [u8; 4]) -> Record {
        Record::new(name(owner), 120, RecordData::A(Ipv4Addr::from(octets)))
    }

    fn flushing(mut record: Record) -> Record {
        record.cache_flush = true;
        record
    }

    fn txt(strings: &[&[u8]]) -> Txt {
        Txt::new(strings).unwrap()
    }

    /// A response as a DNS-SD responder sends one: the instance in the
    /// answers, the rest in the additionals, plus a probe's authority.
    fn service_response() -> Message {
        let instance = Name::instance("Mix 1", &name("_oca._tcp.local")).unwrap();
        let host = name("example.local");
        let mut text = Txt::default();
        text.push("txtvers", Some(b"1")).unwrap();
        text.push("protovers", Some(b"1")).unwrap();
        let mut message = Message::response();
        message.questions = vec![Question::new(name("_oca._tcp.local"), TYPE_PTR)];
        message.answers = vec![Record::new(
            name("_oca._tcp.local"),
            4500,
            RecordData::Ptr(instance.clone()),
        )];
        message.authorities = vec![Record::new(
            instance.clone(),
            120,
            RecordData::Other {
                record_type: 65280,
                data: vec![1, 2, 3],
            },
        )];
        message.additionals = vec![
            flushing(Record::new(
                instance.clone(),
                120,
                RecordData::Srv {
                    priority: 0,
                    weight: 0,
                    port: 65000,
                    target: host.clone(),
                },
            )),
            Record::new(instance.clone(), 4500, RecordData::Txt(text)),
            flushing(a("example.local", [192, 0, 2, 7])),
            Record::new(
                host.clone(),
                120,
                RecordData::Aaaa(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 7)),
            ),
            Record::new(
                host.clone(),
                120,
                RecordData::Nsec {
                    next: host,
                    types: vec![TYPE_A, TYPE_AAAA],
                },
            ),
        ];
        message.edns = Some(Edns::new(1440));
        message
    }

    /// Counts the names that end in a pointer, walking the message as
    /// the reader does: each question's name, each record's owner, and
    /// the names inside PTR, SRV and NSEC data.
    fn pointers(bytes: &[u8]) -> usize {
        let ends_in_pointer = |at: usize| {
            let end = name::extent(bytes, at).unwrap();
            (bytes[end - 2] & 0xc0 == 0xc0 && end - at >= 2 && {
                // Walk the labels in place to be sure the last two bytes
                // are a pointer and not the end of a label.
                let mut pos = at;
                while bytes[pos] & 0xc0 == 0 && bytes[pos] != 0 {
                    pos += 1 + bytes[pos] as usize;
                }
                bytes[pos] & 0xc0 == 0xc0
            }) as usize
        };
        let count = |at: usize| u16::from_be_bytes([bytes[at], bytes[at + 1]]) as usize;
        let mut found = 0;
        let mut at = 12;
        for _ in 0..count(4) {
            found += ends_in_pointer(at);
            at = name::extent(bytes, at).unwrap() + 4;
        }
        for _ in 0..count(6) + count(8) + count(10) {
            found += ends_in_pointer(at);
            let next = name::extent(bytes, at).unwrap();
            let start = next + 10;
            match count(next) as u16 {
                TYPE_PTR | TYPE_NSEC => found += ends_in_pointer(start),
                TYPE_SRV => found += ends_in_pointer(start + 6),
                _ => {}
            }
            at = start + count(next + 8);
        }
        found
    }

    #[test]
    fn sections_round_trip() {
        let message = service_response();
        let bytes = message.write().unwrap();
        // One question, one answer, one authority, five additionals and
        // the OPT record.
        assert_eq!(bytes[..12], [0, 0, 0x84, 0, 0, 1, 0, 1, 0, 1, 0, 6]);
        assert_eq!(Message::parse(&bytes).unwrap(), message);

        // The header's other fields.
        let mut odd = Message::default();
        odd.id = 0xbeef;
        odd.opcode = 5;
        odd.rcode = 3;
        odd.truncated = true;
        odd.recursion_desired = true;
        let bytes = odd.write().unwrap();
        assert_eq!(bytes[2..4], [0x2b, 0x03]);
        assert_eq!(Message::parse(&bytes).unwrap(), odd);
        odd.opcode = 16;
        assert_eq!(odd.write(), Err(Error::TooLarge));
    }

    #[test]
    fn unknown_rdata_kept() {
        let mut bytes = vec![0, 0, 0x84, 0, 0, 0, 0, 2, 0, 0, 0, 0];
        // example.local TYPE65280 IN 120 [1, 2, 3]
        bytes.extend_from_slice(b"\x07example\x05local\x00");
        bytes.extend_from_slice(&[0xff, 0, 0, 1, 0, 0, 0, 120, 0, 3, 1, 2, 3]);
        // example.local A with five bytes: kept, not read as an address.
        bytes.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 120, 0, 5, 192, 0, 2, 1, 9]);
        let message = Message::parse(&bytes).unwrap();
        assert_eq!(
            message.answers[0].data,
            RecordData::Other {
                record_type: 65280,
                data: vec![1, 2, 3]
            }
        );
        assert_eq!(
            message.answers[1].data,
            RecordData::Other {
                record_type: TYPE_A,
                data: vec![192, 0, 2, 1, 9]
            }
        );
        // Written back byte for byte (the second owner name compressed as
        // it was).
        assert_eq!(message.write().unwrap(), bytes);
    }

    #[test]
    fn compressed_reparses_smaller() {
        let message = service_response();
        let full = message.write_with(false).unwrap();
        let compressed = message.write().unwrap();
        assert!(
            compressed.len() < full.len() * 3 / 4,
            "{} bytes against {}",
            compressed.len(),
            full.len()
        );
        assert_eq!(Message::parse(&compressed).unwrap(), message);
        assert_eq!(Message::parse(&full).unwrap(), message);
        // Written in full, no name ends in a pointer (the address
        // 192.0.2.7 has a byte of 0xc0 in it, which is not one).
        assert_eq!(pointers(&full), 0);
        assert!(full.contains(&0xc0));
        // Compressed: every name but the first (the question's) points
        // back: 7 owners, the PTR's instance, the SRV's target and the
        // NSEC's next name.
        assert_eq!(pointers(&compressed), 10);
    }

    #[test]
    fn nsec_round_trips() {
        // RFC 6762 §6.1's restricted form: the record's own name, window
        // 0 only. A and AAAA: bits 1 and 28, so four bytes of bitmap.
        let mut message = Message::response();
        message.answers = vec![Record::new(
            name("example.local"),
            120,
            RecordData::Nsec {
                next: name("example.local"),
                types: vec![TYPE_AAAA, TYPE_A],
            },
        )];
        let bytes = message.write().unwrap();
        let rdata = &bytes[bytes.len() - 8..];
        assert_eq!(rdata, [0xc0, 12, 0, 4, 0x40, 0, 0, 0x08]);
        let parsed = Message::parse(&bytes).unwrap();
        let RecordData::Nsec { next, types } = &parsed.answers[0].data else {
            panic!("{:?}", parsed.answers[0].data);
        };
        assert_eq!(
            (next, types.as_slice()),
            (&name("example.local"), &[1, 28][..])
        );

        // The full form: several windows, and repeated types folded.
        let full = Record::new(
            name("example.local"),
            120,
            RecordData::Nsec {
                next: name("next.example.local"),
                types: vec![TYPE_SRV, 0x0101, TYPE_TXT, 0xffff, TYPE_SRV],
            },
        );
        let rdata = full.rdata();
        let bitmap = &rdata[name("next.example.local").wire_len()..];
        // 16 is byte 2 bit 0; 33 byte 4 bit 1.
        assert_eq!(bitmap[..7], [0, 5, 0, 0, 0x80, 0, 0x40]);
        assert_eq!(bitmap[7..10], [1, 1, 0x40]);
        assert_eq!(bitmap[10..12], [0xff, 32]);
        assert_eq!(bitmap.len(), 12 + 32);
        let mut message = Message::default();
        message.answers = vec![full];
        let parsed = Message::parse(&message.write().unwrap()).unwrap();
        let RecordData::Nsec { types, .. } = &parsed.answers[0].data else {
            panic!();
        };
        assert_eq!(types, &[16, 33, 0x0101, 0xffff]);

        // A bitmap that cannot be read (window length 33): the record is
        // left out, and the rest of the message still read (RFC 6762
        // §6.1).
        let mut bytes = vec![0, 0, 0x84, 0, 0, 0, 0, 2, 0, 0, 0, 0];
        bytes.extend_from_slice(b"\x07example\x05local\x00");
        bytes.extend_from_slice(&[0, 47, 0, 1, 0, 0, 0, 120, 0, 37, 0xc0, 12, 0, 33]);
        bytes.extend_from_slice(&[0; 33]);
        bytes.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 120, 0, 4, 192, 0, 2, 1]);
        let parsed = Message::parse(&bytes).unwrap();
        assert_eq!(parsed.skipped, 1);
        assert_eq!(parsed.answers, [a("example.local", [192, 0, 2, 1])]);
    }

    #[test]
    fn binary_txt_kept() {
        let strings: [&[u8]; 6] = [
            b"key=\xff\x00bin",
            b"",
            b"=no key",
            b"Flag",
            b"empty=",
            b"KEY=second",
        ];
        let mut message = Message::default();
        message.answers = vec![Record::new(
            name("x._oca._tcp.local"),
            4500,
            RecordData::Txt(txt(&strings)),
        )];
        let parsed = Message::parse(&message.write().unwrap()).unwrap();
        let RecordData::Txt(read) = &parsed.answers[0].data else {
            panic!();
        };
        assert!(read.strings().eq(strings.iter().copied()));
        // RFC 6763 §6.4: case ignored, the first wins, no key passed over.
        assert_eq!(read.get("Key"), Some(Some(&b"\xff\x00bin"[..])));
        assert_eq!(read.get("flag"), Some(None));
        assert_eq!(read.get("empty"), Some(Some(&b""[..])));
        assert_eq!(read.get(""), None);
        assert_eq!(read.get("absent"), None);

        // No strings at all is written as one empty string (RFC 6763
        // §6.1), and read back as that.
        let mut empty = Message::default();
        empty.answers = vec![Record::new(
            name("x.local"),
            1,
            RecordData::Txt(Txt::default()),
        )];
        let bytes = empty.write().unwrap();
        assert_eq!(bytes[bytes.len() - 3..], [0, 1, 0]);
        let parsed = Message::parse(&bytes).unwrap();
        assert_eq!(parsed.answers[0].data, RecordData::Txt(txt(&[b""])));
        // Data of no bytes are read as that one empty string too.
        let mut zero = bytes.clone();
        zero.truncate(zero.len() - 3);
        zero.extend_from_slice(&[0, 0]);
        let parsed = Message::parse(&zero).unwrap();
        assert_eq!(parsed.answers[0].data, RecordData::Txt(txt(&[b""])));
        // A string of 256 bytes cannot be made.
        assert_eq!(Txt::new([[b'a'; 256]]), Err(Error::TooLarge));
        let mut long = Txt::default();
        assert_eq!(long.push("k", Some(&[b'v'; 254])), Err(Error::TooLarge));
        assert!(long.is_empty());
    }

    #[test]
    fn tiebreak_per_8_2() {
        // RFC 6762 §8.2's example: the third byte, 200 against 99.
        let earlier = a("MyPrinter.local", [169, 254, 99, 200]);
        let later = a("MyPrinter.local", [169, 254, 200, 50]);
        assert_eq!(later.canonical_cmp(&earlier), Ordering::Greater);
        assert_eq!(
            tiebreak(
                core::slice::from_ref(&earlier),
                core::slice::from_ref(&later)
            ),
            Ordering::Less
        );
        // The name, TTL and cache-flush bit do not count, nor a top bit
        // of the class field.
        let mut same = later.clone();
        same.name = name("other.local");
        same.ttl = 1;
        same.cache_flush = true;
        same.class |= 0x8000;
        assert_eq!(same.canonical_cmp(&later), Ordering::Equal);
        // Class first, then type, then data.
        let mut class_2 = earlier.clone();
        class_2.class = 2;
        assert_eq!(class_2.canonical_cmp(&later), Ordering::Greater);
        let text = Record::new(name("p.local"), 1, RecordData::Txt(txt(&[b"\xff"])));
        let srv = Record::new(
            name("p.local"),
            1,
            RecordData::Srv {
                priority: 0,
                weight: 0,
                port: 1,
                target: name("a.local"),
            },
        );
        assert_eq!(srv.canonical_cmp(&text), Ordering::Greater);
        // A run of bytes that starts a longer one comes first.
        let short = Record::new(name("p.local"), 1, RecordData::Txt(txt(&[b"ab"])));
        let long = Record::new(name("p.local"), 1, RecordData::Txt(txt(&[b"ab", b""])));
        assert_eq!(short.canonical_cmp(&long), Ordering::Less);
        // Names inside the data compare in full, as given: a record read
        // from a compressed message equals the one written, and case
        // counts.
        let mut message = Message::default();
        message.answers = vec![srv.clone(), a("a.local", [192, 0, 2, 1])];
        let bytes = message.write().unwrap();
        let read = Message::parse(&bytes).unwrap().answers.remove(0);
        assert_eq!(read.canonical_cmp(&srv), Ordering::Equal);
        let mut upper = srv.clone();
        upper.data = RecordData::Srv {
            priority: 0,
            weight: 0,
            port: 1,
            target: name("A.local"),
        };
        assert_eq!(upper.canonical_cmp(&srv), Ordering::Less);

        // Sets (§8.2.1): sorted first, so order given does not matter...
        assert_eq!(
            tiebreak(&[srv.clone(), text.clone()], &[text.clone(), srv.clone()]),
            Ordering::Equal
        );
        // ...the first pair to differ decides...
        let mut srv_later = srv.clone();
        srv_later.data = RecordData::Srv {
            priority: 0,
            weight: 0,
            port: 2,
            target: name("a.local"),
        };
        assert_eq!(
            tiebreak(&[text.clone(), srv_later], &[srv.clone(), text.clone()]),
            Ordering::Greater
        );
        // ...and with every pair the same, records left over win.
        assert_eq!(
            tiebreak(core::slice::from_ref(&text), &[text.clone(), srv.clone()]),
            Ordering::Less
        );
        assert_eq!(tiebreak(&[text.clone(), srv], &[text]), Ordering::Greater);
    }

    #[test]
    fn any_question_and_aaaa() {
        let host = a("Example.local", [192, 0, 2, 1]);
        assert!(Question::new(name("example.LOCAL"), TYPE_ANY).answered_by(&host));
        assert!(Question::new(name("example.local"), TYPE_A).answered_by(&host));
        assert!(!Question::new(name("example.local"), TYPE_AAAA).answered_by(&host));
        let mut any_class = Question::new(name("example.local"), TYPE_A);
        any_class.class = CLASS_ANY;
        let mut chaos = host.clone();
        chaos.class = 3;
        assert!(any_class.answered_by(&chaos));
        assert!(!Question::new(name("example.local"), TYPE_A).answered_by(&chaos));

        let mut question = Question::new(name("example.local"), TYPE_ANY);
        question.unicast_response = true;
        let query = Message::query(vec![question]);
        let bytes = query.write().unwrap();
        assert_eq!(bytes[bytes.len() - 4..], [0, 255, 0x80, 1]);
        assert_eq!(Message::parse(&bytes).unwrap(), query);

        // An AAAA of other than 16 bytes is kept as bytes.
        let mut bytes = vec![0, 0, 0x84, 0, 0, 0, 0, 1, 0, 0, 0, 0];
        bytes.extend_from_slice(
            b"\x01x\x00\x00\x1c\x00\x01\x00\x00\x00\x78\x00\x04\x20\x01\x0d\xb8",
        );
        assert!(matches!(
            Message::parse(&bytes).unwrap().answers[0].data,
            RecordData::Other {
                record_type: TYPE_AAAA,
                ..
            }
        ));
    }

    #[test]
    fn what_cannot_be_written_is_refused() {
        let with = |record: Record| {
            let mut message = Message::default();
            message.answers = vec![record];
            message.write()
        };
        let big = RecordData::Other {
            record_type: 65280,
            data: vec![0; 65536],
        };
        assert_eq!(
            with(Record::new(name("p.local"), 1, big)),
            Err(Error::TooLarge)
        );
        // OPT goes only through `edns`.
        let opt = RecordData::Other {
            record_type: TYPE_OPT,
            data: vec![],
        };
        assert_eq!(
            with(Record::new(Name::root(), 1, opt)),
            Err(Error::Unwritable)
        );
        // Data that may hold pointers into another message.
        for record_type in [5, TYPE_SRV, TYPE_NSEC] {
            let raw = RecordData::Other {
                record_type,
                data: vec![0xc0, 12],
            };
            assert_eq!(
                with(Record::new(name("p.local"), 1, raw)),
                Err(Error::Unwritable)
            );
        }
        // A class with its top bit set: refused, not masked, for records
        // and questions alike.
        let mut flagged = a("p.local", [192, 0, 2, 1]);
        flagged.class |= 0x8000;
        assert_eq!(with(flagged), Err(Error::Unwritable));
        let mut question = Question::new(name("p.local"), TYPE_A);
        question.class = 0x8001;
        assert_eq!(
            Message::query(vec![question]).write(),
            Err(Error::Unwritable)
        );
    }

    #[test]
    fn opt_is_one_in_the_additionals_and_owned_by_the_root() {
        let mut message = Message::default();
        let mut edns = Edns::new(4096);
        edns.extended_rcode = 1;
        edns.version = 0;
        edns.flags = 0x8000;
        edns.options = vec![0, 10, 0, 2, 0xab, 0xcd];
        message.edns = Some(edns);
        let bytes = message.write().unwrap();
        assert_eq!(
            bytes[12..],
            [0, 0, 41, 0x10, 0, 1, 0, 0x80, 0, 0, 6, 0, 10, 0, 2, 0xab, 0xcd]
        );
        assert_eq!(Message::parse(&bytes).unwrap(), message);

        let opt: [u8; 11] = [0, 0, 41, 2, 0, 0, 0, 0, 0, 0, 0];
        let with = |counts: [u8; 3], records: &[&[u8]]| {
            let mut bytes = vec![0, 0, 0, 0, 0, 0, 0, counts[0], 0, counts[1], 0, counts[2]];
            for record in records {
                bytes.extend_from_slice(record);
            }
            Message::parse(&bytes)
        };
        // In the additionals: read.
        assert_eq!(with([0, 0, 1], &[&opt]).unwrap().edns, Some(Edns::new(512)));
        // In the answers or the authorities: refused.
        assert_eq!(with([1, 0, 0], &[&opt]), Err(Error::BadOpt));
        assert_eq!(with([0, 1, 0], &[&opt]), Err(Error::BadOpt));
        // Two: refused (RFC 6891 §6.1.1).
        assert_eq!(with([0, 0, 2], &[&opt, &opt]), Err(Error::BadOpt));
        // Owned by another name than the root: refused.
        let owned: &[u8] = &[1, b'a', 0, 0, 41, 2, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(with([0, 0, 1], &[owned]), Err(Error::BadOpt));
    }

    #[test]
    fn records_that_cannot_be_read_are_skipped_and_counted() {
        let mut bytes = vec![0, 0, 0x84, 0, 0, 0, 0, 4, 0, 0, 0, 0];
        // A pointer forward, from an owner name.
        bytes.extend_from_slice(&[0xc0, 0xff, 0, 1, 0, 1, 0, 0, 0, 9, 0, 4, 192, 0, 2, 1]);
        // A PTR whose name runs past its data.
        bytes.extend_from_slice(&[1, b'a', 0, 0, 12, 0, 1, 0, 0, 0, 9, 0, 2, 1, b'b']);
        // A TXT string overrunning its data.
        bytes.extend_from_slice(&[0, 0, 16, 0, 1, 0, 0, 0, 9, 0, 2, 5, b'x']);
        // And a good one.
        bytes.extend_from_slice(&[1, b'c', 0, 0, 1, 0, 1, 0, 0, 0, 9, 0, 4, 192, 0, 2, 2]);
        let message = Message::parse(&bytes).unwrap();
        assert_eq!(message.skipped, 3);
        assert_eq!(
            message.answers,
            [a("c", [192, 0, 2, 2])].map(|mut r| {
                r.ttl = 9;
                r
            })
        );
        // Where a record ends cannot be found: the message fails.
        let mut bytes = vec![0, 0, 0x84, 0, 0, 0, 0, 1, 0, 0, 0, 0];
        bytes.extend_from_slice(&[64, 0, 0, 1, 0, 1, 0, 0, 0, 9, 0, 0]);
        assert_eq!(Message::parse(&bytes), Err(Error::BadLabel));
    }

    #[test]
    fn the_limits_are_enforced() {
        // Longer than a DNS message can be.
        let mut long = vec![0; MAX_MESSAGE_LEN + 1];
        long[2] = 0x84;
        assert_eq!(Message::parse(&long), Err(Error::TooLarge));
        assert!(Message::parse(&long[..MAX_MESSAGE_LEN]).is_ok());
        // More entries than allowed, though the bytes would hold them.
        let mut many = vec![0, 0, 0x84, 0, 0x04, 0x01, 0, 0, 0, 0, 0, 0];
        many.extend_from_slice(&[0, 0, 1, 0, 1].repeat(1025));
        assert_eq!(Message::parse(&many), Err(Error::TooLarge));
        many[5] = 0x00;
        assert_eq!(Message::parse(&many).unwrap().questions.len(), 1024);
        // Labels: one name of 127 labels, then questions pointing at it.
        let mut bytes = vec![0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        for _ in 0..127 {
            bytes.extend_from_slice(&[1, b'x']);
        }
        bytes.extend_from_slice(&[0, 0, 1, 0, 1]);
        let questions = |bytes: &mut Vec<u8>, n: u16| {
            bytes[4..6].copy_from_slice(&n.to_be_bytes());
        };
        // 271 bytes: 128 + 135 labels allowed; the name takes 127, one
        // pointer to it 127 more, a second would pass.
        bytes.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1]);
        questions(&mut bytes, 2);
        assert!(Message::parse(&bytes).is_ok());
        bytes.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1]);
        questions(&mut bytes, 3);
        assert_eq!(Message::parse(&bytes), Err(Error::TooLarge));
    }
}
