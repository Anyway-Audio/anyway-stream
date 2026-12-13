// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Whole messages (RFC 1035 §4), with their four sections kept apart,
//! and the records multicast DNS and DNS-SD use (RFC 6762, RFC 6763).

use alloc::vec;
use alloc::vec::Vec;
use core::cmp::Ordering;
use core::fmt;
use core::net::{Ipv4Addr, Ipv6Addr};

use crate::name::{self, Compression, Labels, Name};

pub const TYPE_A: u16 = 1;
pub const TYPE_PTR: u16 = 12;
pub const TYPE_TXT: u16 = 16;
pub const TYPE_AAAA: u16 = 28;
pub const TYPE_SRV: u16 = 33;
/// Not a real record: it carries the sender's limits (RFC 6891).
pub(crate) const TYPE_OPT: u16 = 41;
pub const TYPE_NSEC: u16 = 47;
/// In a question only: every type the name has (RFC 1035 §3.2.3, "*").
pub const TYPE_ANY: u16 = 255;

pub const CLASS_IN: u16 = 1;
/// In a question only: every class.
pub const CLASS_ANY: u16 = 255;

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
    /// A label of a type RFC 1035 reserves (a length byte of 64 to 191),
    /// or one that is not UTF-8; or, to write, an empty label or one
    /// longer than 63 bytes.
    BadLabel,
    /// A name longer than 255 bytes.
    NameTooLong,
    /// A compression pointer that leads anywhere but back to an earlier
    /// name: to itself, forward, past the end, into the header, or round
    /// a loop.
    BadPointer,
    /// A record's data does not hold together: a name in it runs past
    /// its end or stops short of it, or a text string overruns it.
    BadRdata,
    /// To write: more than 65535 questions or records in a section, data
    /// longer than 65535 bytes, a text string longer than 255, or an
    /// opcode or response code past 15.
    TooLarge,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Error::Truncated => "DNS message truncated",
            Error::BadLabel => "DNS message holds a malformed label",
            Error::NameTooLong => "DNS name longer than 255 bytes",
            Error::BadPointer => "DNS name compression pointer leads nowhere earlier",
            Error::BadRdata => "DNS record data malformed",
            Error::TooLarge => "DNS message too large to write",
        })
    }
}

impl core::error::Error for Error {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    pub name: Name,
    /// A record type, or [`TYPE_ANY`].
    pub record_type: u16,
    /// [`CLASS_IN`], or [`CLASS_ANY`]; without the top bit, which is
    /// `unicast_response`.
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
/// `key=value` pairs (RFC 6763 §6), which need not be UTF-8.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Txt(Vec<Vec<u8>>);

impl Txt {
    pub fn new(strings: Vec<Vec<u8>>) -> Self {
        Txt(strings)
    }

    pub fn strings(&self) -> &[Vec<u8>] {
        &self.0
    }

    pub fn into_strings(self) -> Vec<Vec<u8>> {
        self.0
    }

    /// Adds `key=value`, or `key` alone for an attribute with no value.
    pub fn push(&mut self, key: &str, value: Option<&[u8]>) {
        let mut string = key.as_bytes().to_vec();
        if let Some(value) = value {
            string.push(b'=');
            string.extend_from_slice(value);
        }
        self.0.push(string);
    }

    /// The value given for `key`: `None` if absent, `Some(None)` if the
    /// key stands alone, `Some(Some(value))` otherwise (an empty value is
    /// `Some(Some(b""))`). Keys match without regard to ASCII case, and
    /// only the first string with a key counts; a string with no key
    /// (starting with `=`) is passed over (RFC 6763 §6.4).
    pub fn get(&self, key: &str) -> Option<Option<&[u8]>> {
        self.0.iter().find_map(|string| {
            let (found, value) = match string.iter().position(|&b| b == b'=') {
                Some(0) => return None,
                Some(at) => (&string[..at], Some(&string[at + 1..])),
                None => (&string[..], None),
            };
            (!found.is_empty() && found.eq_ignore_ascii_case(key.as_bytes())).then_some(value)
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RecordData {
    A(Ipv4Addr),
    Aaaa(Ipv6Addr),
    /// For DNS-SD: an instance of the service the record is named for.
    Ptr(Name),
    /// Where a service instance is reached.
    Srv {
        priority: u16,
        weight: u16,
        port: u16,
        target: Name,
    },
    /// Read as the strings it holds, each byte kept. A text record may
    /// not be empty (RFC 6763 §6.1), so an empty list is written as one
    /// empty string, and data of no bytes are read as one empty string.
    Txt(Txt),
    /// Which types the name has, and so which it has not (RFC 4034 §4;
    /// multicast DNS's use, RFC 6762 §6.1). `types` is in ascending order
    /// with no repeats when read; it is put in that order to be written.
    /// An NSEC record that cannot be read (a malformed type bitmap, a bad
    /// next name) is kept as [`RecordData::Other`]: RFC 6762 §6.1 says a
    /// message must not be ignored for one.
    Nsec {
        next: Name,
        types: Vec<u16>,
    },
    /// A record of a type not read here, or of one that is but whose data
    /// is not the length that type has (an A record of other than 4
    /// bytes) or, for NSEC, cannot be read: its data as they were.
    ///
    /// For the types RFC 1035 defined with names inside (NS, CNAME, SOA,
    /// MX and others), those names may be compressed and point into the
    /// message the record came from, so such data are not portable to
    /// another message. Multicast DNS-SD does not use those types.
    Other {
        record_type: u16,
        data: Vec<u8>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub name: Name,
    /// Without the top bit, which is `cache_flush`.
    pub class: u16,
    /// Seconds the record may be kept. Zero withdraws it.
    pub ttl: u32,
    /// The record replaces any held under its name, type and class,
    /// rather than adding to them (RFC 6762 §10.2).
    pub cache_flush: bool,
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
    /// (RFC 6762 §8.2): class (without the cache-flush bit), then type,
    /// then the data byte by byte with names in full, a shorter run of
    /// bytes that is the start of a longer one coming first. `Greater`
    /// means `self` is "lexicographically later". The name, TTL and
    /// cache-flush bit do not count.
    ///
    /// RFC 6762 §8.2 compares "the binary content of the rdata without
    /// regard for meaning or structure", with names "uncompressed before
    /// comparison": so names inside are their bytes, case as given, not
    /// lowered as DNSSEC's canonical form would (RFC 4034 §6.2).
    pub fn canonical_cmp(&self, other: &Record) -> Ordering {
        self.class
            .cmp(&other.class)
            .then(self.record_type().cmp(&other.record_type()))
            .then_with(|| self.rdata().cmp(&other.rdata()))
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
        let mut sorted: Vec<(u16, u16, Vec<u8>)> = records
            .iter()
            .map(|r| (r.class, r.record_type(), r.rdata()))
            .collect();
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

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Message {
    pub id: u16,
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
    /// The largest UDP message the sender will accept, when it says (an
    /// OPT record, RFC 6891, which is read into this from any section and
    /// written last in the additional one). Without this a DNS server
    /// keeps its answers to 512 bytes. The rest of the OPT record is not
    /// kept.
    pub udp_payload_size: Option<u16>,
    pub questions: Vec<Question>,
    pub answers: Vec<Record>,
    /// In a multicast DNS query, the records a probe proposes
    /// (RFC 6762 §8.2).
    pub authorities: Vec<Record>,
    /// Records the reader will want next (RFC 6763 §12).
    pub additionals: Vec<Record>,
}

fn u16_at(buf: &[u8], at: usize) -> Result<u16, Error> {
    let bytes = buf.get(at..at + 2).ok_or(Error::Truncated)?;
    Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
}

fn u32_at(buf: &[u8], at: usize) -> Result<u32, Error> {
    Ok((u16_at(buf, at)? as u32) << 16 | u16_at(buf, at + 2)? as u32)
}

impl Message {
    /// A standard query holding `questions`.
    pub fn query(questions: Vec<Question>) -> Self {
        Message {
            questions,
            ..Message::default()
        }
    }

    /// Reads a message. Every length, count and pointer is checked
    /// against the bytes there are: a message that claims more than it
    /// holds is refused before room is made for it, a name is at most
    /// 255 bytes however it is pointed together, and nothing recurses. A
    /// label that is not UTF-8 is refused. Bytes after the last record
    /// are not read.
    ///
    /// What is set aside is bounded by the message's length: at most one
    /// question per 5 bytes and one record per 11, each with a name of at
    /// most 255 bytes and 127 labels (compression lets many records share
    /// one name's bytes, so the names read may total about 23 times the
    /// message's length, plus a `String` per label).
    pub fn parse(buf: &[u8]) -> Result<Self, Error> {
        Self::parse_with(buf, Labels::Strict)
    }

    pub(crate) fn parse_with(buf: &[u8], labels: Labels) -> Result<Self, Error> {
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
        let least = counts[0] * MIN_QUESTION + (counts[1] + counts[2] + counts[3]) * MIN_RECORD;
        if least > buf.len() - HEADER {
            return Err(Error::Truncated);
        }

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
            let (name, next) = name::read(buf, at, labels)?;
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
                let (record, next) = read_record(buf, at, labels, &mut message.udp_payload_size)?;
                at = next;
                let Some(record) = record else { continue };
                match section {
                    1 => message.answers.push(record),
                    2 => message.authorities.push(record),
                    _ => message.additionals.push(record),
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
        let additional = count(self.additionals.len() + self.udp_payload_size.is_some() as usize)?;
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
            question.name.check()?;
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
        if let Some(size) = self.udp_payload_size {
            // The root name, the type, the size where a class would be,
            // then no extended code or flags and no options.
            out.push(0);
            out.extend_from_slice(&TYPE_OPT.to_be_bytes());
            out.extend_from_slice(&size.to_be_bytes());
            out.extend_from_slice(&[0; 6]);
        }
        Ok(out)
    }
}

/// One record at `at`, and where the next begins. An OPT record is read
/// into `udp_payload_size` and gives no record.
fn read_record(
    buf: &[u8],
    at: usize,
    labels: Labels,
    udp_payload_size: &mut Option<u16>,
) -> Result<(Option<Record>, usize), Error> {
    let (name, next) = name::read(buf, at, labels)?;
    let record_type = u16_at(buf, next)?;
    let class = u16_at(buf, next + 2)?;
    let ttl = u32_at(buf, next + 4)?;
    let length = u16_at(buf, next + 8)? as usize;
    let start = next + 10;
    let end = start + length;
    let data = buf.get(start..end).ok_or(Error::Truncated)?;
    if record_type == TYPE_OPT {
        *udp_payload_size = Some(class);
        return Ok((None, end));
    }
    // A name inside the data may point anywhere earlier in the message,
    // but must end where the data do.
    let name_filling = |from: usize| -> Result<Name, Error> {
        let (name, after) = name::read(buf, from, labels)?;
        if after != end {
            return Err(Error::BadRdata);
        }
        Ok(name)
    };
    let other = || RecordData::Other {
        record_type,
        data: data.to_vec(),
    };
    let data = match record_type {
        TYPE_A => match <[u8; 4]>::try_from(data) {
            Ok(octets) => RecordData::A(Ipv4Addr::from(octets)),
            Err(_) => other(),
        },
        TYPE_AAAA => match <[u8; 16]>::try_from(data) {
            Ok(octets) => RecordData::Aaaa(Ipv6Addr::from(octets)),
            Err(_) => other(),
        },
        TYPE_PTR => RecordData::Ptr(name_filling(start)?),
        // Priority, weight and port, and at least the root name.
        TYPE_SRV if length >= 7 => RecordData::Srv {
            priority: u16_at(buf, start)?,
            weight: u16_at(buf, start + 2)?,
            port: u16_at(buf, start + 4)?,
            target: name_filling(start + 6)?,
        },
        TYPE_SRV => other(),
        TYPE_TXT => RecordData::Txt(read_txt(data)?),
        // In multicast DNS the next name may be compressed (RFC 6762
        // §18.14 lists NSEC among the types whose names "SHOULD also be
        // compressed"), though DNSSEC forbids it (RFC 4034 §4.1.1).
        TYPE_NSEC => match read_nsec(buf, start, end, labels) {
            Some((next, types)) => RecordData::Nsec { next, types },
            None => other(),
        },
        _ => other(),
    };
    let record = Record {
        name,
        class: class & !CLASS_TOP_BIT,
        ttl,
        cache_flush: class & CLASS_TOP_BIT != 0,
        data,
    };
    Ok((Some(record), end))
}

fn read_nsec(buf: &[u8], start: usize, end: usize, labels: Labels) -> Option<(Name, Vec<u16>)> {
    let (next, after) = name::read(buf, start, labels).ok()?;
    if after > end {
        return None;
    }
    Some((next, read_type_bitmap(&buf[after..end]).ok()?))
}

fn read_txt(data: &[u8]) -> Result<Txt, Error> {
    // An empty record is not allowed, but "should be interpreted as the
    // same as a single empty string" (RFC 6763 §6.1).
    if data.is_empty() {
        return Ok(Txt(vec![Vec::new()]));
    }
    let mut strings = Vec::new();
    let mut rest = data;
    while let Some((&size, tail)) = rest.split_first() {
        let string = tail.get(..size as usize).ok_or(Error::BadRdata)?;
        strings.push(string.to_vec());
        rest = &tail[size as usize..];
    }
    Ok(Txt(strings))
}

/// RFC 4034 §4.1.2: windows in ascending order, each with its number, a
/// length of 1 to 32 and that many bytes of bits, the first bit of the
/// first byte standing for type 0 of the window.
fn read_type_bitmap(mut rest: &[u8]) -> Result<Vec<u16>, Error> {
    let mut types = Vec::new();
    let mut last_window = None;
    while !rest.is_empty() {
        let [window, length, ..] = *rest else {
            return Err(Error::BadRdata);
        };
        let length = length as usize;
        if length == 0 || length > 32 || last_window.is_some_and(|last| last >= window) {
            return Err(Error::BadRdata);
        }
        let bits = rest.get(2..2 + length).ok_or(Error::BadRdata)?;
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
    Ok(types)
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
    record.name.check()?;
    match &record.data {
        RecordData::Ptr(target) | RecordData::Srv { target, .. } => target.check()?,
        RecordData::Nsec { next, .. } => next.check()?,
        RecordData::Txt(txt) if txt.0.iter().any(|s| s.len() > 255) => {
            return Err(Error::TooLarge);
        }
        _ => {}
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

/// The data of a record, at the end of `out`. Names are compressed when
/// there is a table, and written unchecked when there is not (for
/// comparing, or after [`write_record`] has checked them).
fn write_rdata<'a>(out: &mut Vec<u8>, data: &'a RecordData, table: Option<&mut Compression<'a>>) {
    let name_out =
        |out: &mut Vec<u8>, name: &'a Name, table: Option<&mut Compression<'a>>| match table {
            Some(table) => name::write(out, name, Some(table)),
            None => name::write_unchecked(out, name),
        };
    match data {
        RecordData::A(address) => out.extend_from_slice(&address.octets()),
        RecordData::Aaaa(address) => out.extend_from_slice(&address.octets()),
        RecordData::Ptr(name) => name_out(out, name, table),
        RecordData::Srv {
            priority,
            weight,
            port,
            target,
        } => {
            for field in [priority, weight, port] {
                out.extend_from_slice(&field.to_be_bytes());
            }
            name_out(out, target, table);
        }
        RecordData::Txt(txt) => {
            for string in &txt.0 {
                out.push(string.len().min(255) as u8);
                out.extend_from_slice(string);
            }
            if txt.0.is_empty() {
                out.push(0);
            }
        }
        RecordData::Nsec { next, types } => {
            name_out(out, next, table);
            write_type_bitmap(out, types);
        }
        RecordData::Other { data, .. } => out.extend_from_slice(data),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(text: &str) -> Name {
        Name::new(text)
    }

    fn a(owner: &str, octets: [u8; 4]) -> Record {
        Record::new(name(owner), 120, RecordData::A(Ipv4Addr::from(octets)))
    }

    /// A response as a DNS-SD responder sends one: the instance in the
    /// answers, the rest in the additionals, plus a probe's authority.
    fn service_response() -> Message {
        let instance = Name::instance("Mix 1", &name("_oca._tcp.local"));
        let host = name("example.local");
        let mut txt = Txt::default();
        txt.push("txtvers", Some(b"1"));
        txt.push("protovers", Some(b"1"));
        Message {
            id: 0,
            response: true,
            authoritative: true,
            questions: vec![Question::new(name("_oca._tcp.local"), TYPE_PTR)],
            answers: vec![Record::new(
                name("_oca._tcp.local"),
                4500,
                RecordData::Ptr(instance.clone()),
            )],
            authorities: vec![Record::new(
                instance.clone(),
                120,
                RecordData::Other {
                    record_type: 65280,
                    data: vec![1, 2, 3],
                },
            )],
            additionals: vec![
                Record {
                    cache_flush: true,
                    ..Record::new(
                        instance.clone(),
                        120,
                        RecordData::Srv {
                            priority: 0,
                            weight: 0,
                            port: 65000,
                            target: host.clone(),
                        },
                    )
                },
                Record::new(instance.clone(), 4500, RecordData::Txt(txt)),
                Record {
                    cache_flush: true,
                    ..a("example.local", [192, 0, 2, 7])
                },
                Record::new(
                    host.clone(),
                    120,
                    RecordData::Aaaa(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 7)),
                ),
                Record::new(
                    host,
                    120,
                    RecordData::Nsec {
                        next: name("example.local"),
                        types: vec![TYPE_A, TYPE_AAAA],
                    },
                ),
            ],
            udp_payload_size: Some(1440),
            ..Message::default()
        }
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
        let odd = Message {
            id: 0xbeef,
            opcode: 5,
            rcode: 3,
            truncated: true,
            recursion_desired: true,
            ..Message::default()
        };
        let bytes = odd.write().unwrap();
        assert_eq!(bytes[2..4], [0x2b, 0x03]);
        assert_eq!(Message::parse(&bytes).unwrap(), odd);
        let too_big = Message {
            opcode: 16,
            ..Message::default()
        };
        assert_eq!(too_big.write(), Err(Error::TooLarge));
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
        // The PTR's instance, the SRV's target and the NSEC's next name
        // are all pointers into earlier names.
        let ptr_data = &compressed[compressed.len() - 200..];
        assert!(ptr_data.windows(2).filter(|w| w[0] & 0xc0 == 0xc0).count() > 5);
    }

    #[test]
    fn nsec_round_trips() {
        // RFC 6762 §6.1's restricted form: the record's own name, window
        // 0 only. A and AAAA: bits 1 and 28, so four bytes of bitmap.
        let record = Record::new(
            name("example.local"),
            120,
            RecordData::Nsec {
                next: name("example.local"),
                types: vec![TYPE_AAAA, TYPE_A],
            },
        );
        let message = Message {
            response: true,
            answers: vec![record],
            ..Message::default()
        };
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
        let bitmap = &rdata[Name::wire_len(&name("next.example.local"))..];
        assert_eq!(
            bitmap[..7],
            [0, 5, 0, 0, 0x80, 0, 0x40] // 16 is byte 2 bit 0; 33 byte 4 bit 1
        );
        assert_eq!(bitmap[7..10], [1, 1, 0x40]);
        assert_eq!(bitmap[10..12], [0xff, 32]);
        assert_eq!(bitmap.len(), 12 + 32);
        let message = Message {
            answers: vec![full],
            ..Message::default()
        };
        let parsed = Message::parse(&message.write().unwrap()).unwrap();
        let RecordData::Nsec { types, .. } = &parsed.answers[0].data else {
            panic!();
        };
        assert_eq!(types, &[16, 33, 0x0101, 0xffff]);

        // A bitmap that cannot be read (window length 33) is kept as
        // bytes, and the rest of the message still read (RFC 6762 §6.1).
        let mut bytes = vec![0, 0, 0x84, 0, 0, 0, 0, 2, 0, 0, 0, 0];
        bytes.extend_from_slice(b"\x07example\x05local\x00");
        bytes.extend_from_slice(&[0, 47, 0, 1, 0, 0, 0, 120, 0, 37, 0xc0, 12, 0, 33]);
        bytes.extend_from_slice(&[0; 33]);
        bytes.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 120, 0, 4, 192, 0, 2, 1]);
        let parsed = Message::parse(&bytes).unwrap();
        assert!(matches!(
            parsed.answers[0].data,
            RecordData::Other {
                record_type: TYPE_NSEC,
                ..
            }
        ));
        assert_eq!(parsed.answers[1], a("example.local", [192, 0, 2, 1]));
    }

    #[test]
    fn binary_txt_kept() {
        let strings = vec![
            b"key=\xff\x00bin".to_vec(),
            Vec::new(),
            b"=no key".to_vec(),
            b"Flag".to_vec(),
            b"empty=".to_vec(),
            b"KEY=second".to_vec(),
        ];
        let record = Record::new(
            name("x._oca._tcp.local"),
            4500,
            RecordData::Txt(Txt::new(strings.clone())),
        );
        let message = Message {
            answers: vec![record],
            ..Message::default()
        };
        let parsed = Message::parse(&message.write().unwrap()).unwrap();
        let RecordData::Txt(txt) = &parsed.answers[0].data else {
            panic!();
        };
        assert_eq!(txt.strings(), strings.as_slice());
        // RFC 6763 §6.4: case ignored, the first wins, no key passed over.
        assert_eq!(txt.get("Key"), Some(Some(&b"\xff\x00bin"[..])));
        assert_eq!(txt.get("flag"), Some(None));
        assert_eq!(txt.get("empty"), Some(Some(&b""[..])));
        assert_eq!(txt.get(""), None);
        assert_eq!(txt.get("absent"), None);

        // No strings at all is written as one empty string (RFC 6763
        // §6.1), and read back as what is there.
        let empty = Message {
            answers: vec![Record::new(
                name("x.local"),
                1,
                RecordData::Txt(Txt::default()),
            )],
            ..Message::default()
        };
        let bytes = empty.write().unwrap();
        assert_eq!(bytes[bytes.len() - 3..], [0, 1, 0]);
        let parsed = Message::parse(&bytes).unwrap();
        assert_eq!(
            parsed.answers[0].data,
            RecordData::Txt(Txt::new(vec![vec![]]))
        );
        // Data of no bytes are read as that one empty string too.
        let mut zero = bytes.clone();
        zero.truncate(zero.len() - 3);
        zero.extend_from_slice(&[0, 0]);
        let parsed = Message::parse(&zero).unwrap();
        assert_eq!(
            parsed.answers[0].data,
            RecordData::Txt(Txt::new(vec![vec![]]))
        );
        // A string of 256 bytes cannot be written.
        let long = Message {
            answers: vec![Record::new(
                name("x.local"),
                1,
                RecordData::Txt(Txt::new(vec![vec![b'a'; 256]])),
            )],
            ..Message::default()
        };
        assert_eq!(long.write(), Err(Error::TooLarge));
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
        // The name, TTL and cache-flush bit do not count.
        let same = Record {
            name: name("other.local"),
            ttl: 1,
            cache_flush: true,
            ..later.clone()
        };
        assert_eq!(same.canonical_cmp(&later), Ordering::Equal);
        // Class first, then type, then data.
        let class_2 = Record {
            class: 2,
            ..earlier.clone()
        };
        assert_eq!(class_2.canonical_cmp(&later), Ordering::Greater);
        let txt = Record::new(
            name("p.local"),
            1,
            RecordData::Txt(Txt::new(vec![vec![0xff]])),
        );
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
        assert_eq!(srv.canonical_cmp(&txt), Ordering::Greater);
        // A run of bytes that starts a longer one comes first.
        let short = Record::new(
            name("p.local"),
            1,
            RecordData::Txt(Txt::new(vec![b"ab".to_vec()])),
        );
        let long = Record::new(
            name("p.local"),
            1,
            RecordData::Txt(Txt::new(vec![b"ab".to_vec(), Vec::new()])),
        );
        assert_eq!(short.canonical_cmp(&long), Ordering::Less);
        // Names inside the data compare in full, as given: a record read
        // from a compressed message equals the one written, and case
        // counts.
        let message = Message {
            answers: vec![srv.clone(), a("a.local", [192, 0, 2, 1])],
            ..Message::default()
        };
        let bytes = message.write().unwrap();
        let read = Message::parse(&bytes).unwrap().answers.remove(0);
        assert_eq!(read.canonical_cmp(&srv), Ordering::Equal);
        let upper = Record {
            data: RecordData::Srv {
                priority: 0,
                weight: 0,
                port: 1,
                target: name("A.local"),
            },
            ..srv.clone()
        };
        assert_eq!(upper.canonical_cmp(&srv), Ordering::Less);

        // Sets (§8.2.1): sorted first, so order given does not matter...
        assert_eq!(
            tiebreak(&[srv.clone(), txt.clone()], &[txt.clone(), srv.clone()]),
            Ordering::Equal
        );
        // ...the first pair to differ decides...
        let srv_later = Record {
            data: RecordData::Srv {
                priority: 0,
                weight: 0,
                port: 2,
                target: name("a.local"),
            },
            ..srv.clone()
        };
        assert_eq!(
            tiebreak(&[txt.clone(), srv_later], &[srv.clone(), txt.clone()]),
            Ordering::Greater
        );
        // ...and with every pair the same, records left over win.
        assert_eq!(
            tiebreak(core::slice::from_ref(&txt), &[txt.clone(), srv.clone()]),
            Ordering::Less
        );
        assert_eq!(tiebreak(&[txt.clone(), srv], &[txt]), Ordering::Greater);
    }

    #[test]
    fn any_question_and_aaaa() {
        let host = a("Example.local", [192, 0, 2, 1]);
        assert!(Question::new(name("example.LOCAL"), TYPE_ANY).answered_by(&host));
        assert!(Question::new(name("example.local"), TYPE_A).answered_by(&host));
        assert!(!Question::new(name("example.local"), TYPE_AAAA).answered_by(&host));
        let any_class = Question {
            class: CLASS_ANY,
            ..Question::new(name("example.local"), TYPE_A)
        };
        assert!(any_class.answered_by(&Record {
            class: 3,
            ..host.clone()
        }));
        assert!(
            !Question::new(name("example.local"), TYPE_A).answered_by(&Record { class: 3, ..host })
        );

        let query = Message::query(vec![Question {
            unicast_response: true,
            ..Question::new(name("example.local"), TYPE_ANY)
        }]);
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
        let with = |record: Record| Message {
            answers: vec![record],
            ..Message::default()
        };
        let long_label = Name(vec!["x".repeat(64)]);
        assert_eq!(
            with(Record::new(
                long_label.clone(),
                1,
                RecordData::A(Ipv4Addr::LOCALHOST)
            ))
            .write(),
            Err(Error::BadLabel)
        );
        assert_eq!(
            with(Record::new(name("p.local"), 1, RecordData::Ptr(long_label))).write(),
            Err(Error::BadLabel)
        );
        let long_name = Name(vec!["x".repeat(63); 4]);
        assert_eq!(
            with(Record::new(name("p.local"), 1, RecordData::Ptr(long_name))).write(),
            Err(Error::NameTooLong)
        );
        let big = RecordData::Other {
            record_type: 65280,
            data: vec![0; 65536],
        };
        assert_eq!(
            with(Record::new(name("p.local"), 1, big)).write(),
            Err(Error::TooLarge)
        );
    }
}
