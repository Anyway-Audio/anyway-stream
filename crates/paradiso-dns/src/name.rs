// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Domain names: reading them, compressed or not, from a message, and
//! writing them with or without compression (RFC 1035 §3.1, §4.1.4).

use alloc::vec::Vec;
use core::fmt;
use core::hash::{Hash, Hasher};

use crate::message::Error;

/// The longest label, in bytes (RFC 1035 §2.3.4).
pub(crate) const MAX_LABEL: usize = 63;
/// The longest name, counting every length byte and the root's zero
/// (RFC 1035 §2.3.4).
pub(crate) const MAX_NAME: usize = 255;
/// A name of at most 255 bytes has at most 127 labels, so it needs at
/// most 127 pointers. More than that is a chain of pointers to pointers.
const MAX_JUMPS: usize = MAX_NAME / 2;
/// The first byte after the header: a name cannot start before it.
const HEADER: usize = 12;
/// The largest offset a pointer can hold.
const MAX_POINTER: usize = 0x3fff;

/// A domain name, such as `_oca._tcp.local`.
///
/// Held as it is written in a message without compression, in one
/// buffer: each label as a length byte and its bytes, then the root's
/// zero. A `Name` is always valid: no label empty or longer than 63
/// bytes, at most 255 bytes in all. Labels are bytes; multicast DNS asks
/// senders for UTF-8 (RFC 6762 §16), but a name that is not is still
/// read and kept as it was.
///
/// Names compare and hash without regard to ASCII case, as DNS requires
/// (RFC 1035 §2.3.3). They display with `.` and `\` inside a label
/// escaped as `\.` and `\\`, and with control characters, bidirectional
/// overrides and isolates ([`crate::text::is_hidden`]) and bytes that are
/// not UTF-8 as `\DDD` (decimal), so two different names never
/// display alike; [`Name::new`] reads that form back.
#[derive(Clone)]
pub struct Name {
    wire: Vec<u8>,
}

impl Default for Name {
    /// The root.
    fn default() -> Self {
        Name::root()
    }
}

impl Name {
    /// The root name, with no labels.
    pub fn root() -> Self {
        Name { wire: [0].into() }
    }

    /// Reads a name as it displays: labels split at each `.` that is
    /// not escaped, with `\.`, `\\` and `\DDD` read as the byte they
    /// stand for. Empty labels (a leading, trailing or doubled dot) are
    /// left out: `"a..b"` is `a.b`, `"local."` is `local`, and `""` or
    /// `"."` is the root. Kept lenient on purpose: it is how
    /// [`crate::wire::Name::new`] has always split text, so code moving
    /// from it reads the same names, and the trailing dot of a fully
    /// qualified name is common. A label cannot be empty on the wire, so
    /// nothing is lost. For a name whose first label is free text, use
    /// [`Name::instance`].
    pub fn new(text: &str) -> Result<Self, Error> {
        let mut labels: Vec<Vec<u8>> = Vec::new();
        let mut label = Vec::new();
        let mut bytes = text.bytes();
        while let Some(byte) = bytes.next() {
            match byte {
                b'.' => labels.push(core::mem::take(&mut label)),
                b'\\' => {
                    let next = bytes.next().ok_or(Error::BadLabel)?;
                    if next.is_ascii_digit() {
                        let mut value = (next - b'0') as u32;
                        for _ in 0..2 {
                            let digit = bytes
                                .next()
                                .filter(u8::is_ascii_digit)
                                .ok_or(Error::BadLabel)?;
                            value = value * 10 + (digit - b'0') as u32;
                        }
                        label.push(u8::try_from(value).map_err(|_| Error::BadLabel)?);
                    } else {
                        label.push(next);
                    }
                }
                _ => label.push(byte),
            }
        }
        labels.push(label);
        Name::from_labels(labels.iter().filter(|label| !label.is_empty()))
    }

    /// A name made of these labels, as bytes, with nothing escaped.
    pub fn from_labels<I, L>(labels: I) -> Result<Self, Error>
    where
        I: IntoIterator<Item = L>,
        L: AsRef<[u8]>,
    {
        let mut wire = Vec::new();
        for label in labels {
            let label = label.as_ref();
            if label.is_empty() || label.len() > MAX_LABEL {
                return Err(Error::BadLabel);
            }
            if wire.len() + 1 + label.len() + 1 > MAX_NAME {
                return Err(Error::NameTooLong);
            }
            wire.push(label.len() as u8);
            wire.extend_from_slice(label);
        }
        wire.push(0);
        Ok(Name { wire })
    }

    /// The name of an instance of a service: `instance` as one label,
    /// whatever it contains (dots and spaces included), in front of
    /// `service`.
    pub fn instance(instance: &str, service: &Name) -> Result<Self, Error> {
        Name::from_labels(core::iter::once(instance.as_bytes()).chain(service.labels()))
    }

    /// The labels, first to last, as bytes.
    pub fn labels(&self) -> impl Iterator<Item = &[u8]> + '_ {
        let mut rest = &self.wire[..];
        core::iter::from_fn(move || {
            let (&size, tail) = rest.split_first()?;
            if size == 0 {
                return None;
            }
            let (label, after) = tail.split_at(size as usize);
            rest = after;
            Some(label)
        })
    }

    /// The first label: for a service instance, its free-text name.
    pub fn first_label(&self) -> Option<&[u8]> {
        self.labels().next()
    }

    /// The name without its first label, or `None` for the root.
    pub fn parent(&self) -> Option<Name> {
        let size = *self.wire.first()? as usize;
        (size != 0).then(|| Name {
            wire: self.wire[1 + size..].to_vec(),
        })
    }

    /// How many labels the name has.
    pub fn label_count(&self) -> usize {
        self.labels().count()
    }

    /// Whether this is the root name.
    pub fn is_root(&self) -> bool {
        self.wire == [0]
    }

    /// Whether this name is `parent` with exactly one label in front.
    pub fn is_instance_of(&self, parent: &Name) -> bool {
        self.parent().is_some_and(|own| own == *parent)
    }

    /// The bytes the name takes written out in full: each label with its
    /// length byte, and the root's zero.
    pub fn wire_len(&self) -> usize {
        self.wire.len()
    }

    /// The name as it is written in full in a message.
    pub fn as_wire(&self) -> &[u8] {
        &self.wire
    }
}

impl PartialEq for Name {
    fn eq(&self, other: &Self) -> bool {
        // Length bytes are at most 63, below every ASCII letter, so they
        // are not changed by ignoring case.
        self.wire.eq_ignore_ascii_case(&other.wire)
    }
}

impl Eq for Name {}

/// Consistent with equality: ASCII case does not count.
impl Hash for Name {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_usize(self.wire.len());
        for byte in &self.wire {
            state.write_u8(byte.to_ascii_lowercase());
        }
    }
}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_root() {
            return f.write_str(".");
        }
        for (index, label) in self.labels().enumerate() {
            if index > 0 {
                f.write_str(".")?;
            }
            for chunk in label.utf8_chunks() {
                for ch in chunk.valid().chars() {
                    match ch {
                        '.' => f.write_str("\\.")?,
                        '\\' => f.write_str("\\\\")?,
                        ch if crate::text::is_hidden(ch) => {
                            let mut buf = [0; 4];
                            for byte in ch.encode_utf8(&mut buf).bytes() {
                                write!(f, "\\{byte:03}")?;
                            }
                        }
                        ch => write!(f, "{ch}")?,
                    }
                }
                for byte in chunk.invalid() {
                    write!(f, "\\{byte:03}")?;
                }
            }
        }
        Ok(())
    }
}

impl fmt::Debug for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Name(\"{self}\")")
    }
}

/// Where the name at `at` ends in place, without following pointers:
/// after its root's zero or after its first pointer. Fails only when
/// that cannot be found.
pub(crate) fn extent(message: &[u8], mut at: usize) -> Result<usize, Error> {
    let start = at;
    loop {
        let first = *message.get(at).ok_or(Error::Truncated)? as usize;
        match first & 0xc0 {
            0 if first == 0 => return Ok(at + 1),
            0 => at += 1 + first,
            0xc0 => {
                message.get(at + 1).ok_or(Error::Truncated)?;
                return Ok(at + 2);
            }
            _ => return Err(Error::BadLabel),
        }
        if at - start >= MAX_NAME {
            return Err(Error::NameTooLong);
        }
    }
}

/// Reads the name at `at`, returning it and where reading carries on
/// after it. A pointer may only lead to a name that began before the
/// labels it ends, and never into the header, so each jump lands earlier
/// than the last and no chain of pointers can loop; past 127 jumps, or
/// 255 bytes of name, it is refused anyway. What it sets aside is one
/// buffer of at most 255 bytes.
pub(crate) fn read(message: &[u8], at: usize) -> Result<(Name, usize), Error> {
    // Gathered here, then set aside once, at its length.
    let mut wire = [0u8; MAX_NAME];
    let mut length = 0;
    let mut pos = at;
    // Where the current run of labels began: a pointer must lead before it.
    let mut run_start = at;
    // Where reading carries on after the name: past its first pointer.
    let mut after = None;
    let mut jumps = 0;
    loop {
        let first = *message.get(pos).ok_or(Error::Truncated)?;
        match first & 0xc0 {
            0 if first == 0 => {
                // The root's zero is already there.
                let wire = wire[..length + 1].to_vec();
                return Ok((Name { wire }, after.unwrap_or(pos + 1)));
            }
            0 => {
                let size = first as usize;
                if length + 1 + size + 1 > MAX_NAME {
                    return Err(Error::NameTooLong);
                }
                let label = message.get(pos..pos + 1 + size).ok_or(Error::Truncated)?;
                wire[length..length + 1 + size].copy_from_slice(label);
                length += 1 + size;
                pos += 1 + size;
            }
            0xc0 => {
                let low = *message.get(pos + 1).ok_or(Error::Truncated)?;
                let target = ((first & 0x3f) as usize) << 8 | low as usize;
                jumps += 1;
                if target >= run_start || target < HEADER || jumps > MAX_JUMPS {
                    return Err(Error::BadPointer);
                }
                after.get_or_insert(pos + 2);
                pos = target;
                run_start = target;
            }
            // 0x40 and 0x80: label types RFC 1035 reserves (and RFC 6891
            // retired); a length byte of 64 to 191 is one of these.
            _ => return Err(Error::BadLabel),
        }
    }
}

/// The names written so far, as the suffixes a later name may point at:
/// each run of labels, written in full, and the offset in the message
/// where it starts.
#[derive(Default)]
pub(crate) struct Compression<'a> {
    suffixes: Vec<(&'a [u8], u16)>,
}

/// Writes `name`. With a table, the longest suffix already in the
/// message is replaced by a pointer to it, and the suffixes written here
/// become available to later names. Labels match only byte for byte, so
/// the case each name was given is kept.
pub(crate) fn write<'a>(out: &mut Vec<u8>, name: &'a Name, table: Option<&mut Compression<'a>>) {
    let wire = name.wire.as_slice();
    let Some(table) = table else {
        out.extend_from_slice(wire);
        return;
    };
    // The offset of each label within the name.
    let mut starts = Vec::new();
    let mut at = 0;
    while wire[at] != 0 {
        starts.push(at);
        at += 1 + wire[at] as usize;
    }
    let found = starts.iter().enumerate().find_map(|(index, &start)| {
        let suffix = &wire[start..];
        table
            .suffixes
            .iter()
            .find(|(held, _)| *held == suffix)
            .map(|&(_, offset)| (index, offset))
    });
    let written = found.map_or(starts.len(), |(index, _)| index);
    for &start in &starts[..written] {
        if out.len() <= MAX_POINTER {
            table.suffixes.push((&wire[start..], out.len() as u16));
        }
        out.extend_from_slice(&wire[start..start + 1 + wire[start] as usize]);
    }
    match found {
        Some((_, offset)) => out.extend_from_slice(&(0xc000 | offset).to_be_bytes()),
        None => out.push(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;
    use alloc::vec;

    fn header() -> Vec<u8> {
        vec![0; HEADER]
    }

    fn name(text: &str) -> Name {
        Name::new(text).unwrap()
    }

    fn read_all(bytes: &[u8], at: usize) -> Result<(Name, usize), Error> {
        read(bytes, at)
    }

    #[test]
    fn a_pointer_must_lead_back() {
        // "a" then a pointer back to the start of its own run: a loop.
        let mut bytes = header();
        bytes.extend_from_slice(&[1, b'a', 0xc0, 12]);
        assert_eq!(read_all(&bytes, 12), Err(Error::BadPointer));
        // A pointer to itself.
        let mut bytes = header();
        bytes.extend_from_slice(&[0xc0, 12]);
        assert_eq!(read_all(&bytes, 12), Err(Error::BadPointer));
        // Forward, to a name that is there.
        let mut bytes = header();
        bytes.extend_from_slice(&[0xc0, 14, 1, b'a', 0]);
        assert_eq!(read_all(&bytes, 12), Err(Error::BadPointer));
        // Past the end.
        let mut bytes = header();
        bytes.extend_from_slice(&[0xc0, 200]);
        assert_eq!(read_all(&bytes, 12), Err(Error::BadPointer));
        // Into the header.
        let mut bytes = header();
        bytes.extend_from_slice(&[0xc0, 3]);
        assert_eq!(read_all(&bytes, 12), Err(Error::BadPointer));
        // Two names that point at each other: the second jump would land
        // after the first.
        let mut bytes = header();
        bytes.extend_from_slice(&[1, b'a', 0xc0, 16, 1, b'b', 0xc0, 12]);
        assert_eq!(read_all(&bytes, 16), Err(Error::BadPointer));
        // Backwards, as a writer does: fine.
        let mut bytes = header();
        bytes.extend_from_slice(&[1, b'a', 0, 1, b'b', 0xc0, 12]);
        let (read_back, next) = read_all(&bytes, 15).unwrap();
        assert_eq!(read_back, name("b.a"));
        assert_eq!(next, bytes.len());
        assert_eq!(extent(&bytes, 15), Ok(bytes.len()));
    }

    #[test]
    fn a_chain_of_pointers_is_cut_off() {
        // 200 pointers, each to the one before: every jump goes back, but
        // no name needs more than 127.
        let mut bytes = header();
        bytes.push(0);
        for i in 0..200usize {
            let target = if i == 0 { 12 } else { 13 + 2 * (i - 1) };
            bytes.extend_from_slice(&(0xc000 | target as u16).to_be_bytes());
        }
        let last = bytes.len() - 2;
        assert_eq!(read_all(&bytes, last), Err(Error::BadPointer));
        let short = 13 + 2 * 100;
        assert_eq!(read_all(&bytes, short).unwrap().0, Name::root());
    }

    #[test]
    fn names_are_held_to_255_bytes_and_labels_to_63() {
        // 63, 63, 63 and 61 bytes: 255 with the length bytes and the root.
        let mut labels = vec![
            vec![b'a'; 63],
            vec![b'b'; 63],
            vec![b'c'; 63],
            vec![b'd'; 61],
        ];
        let full = Name::from_labels(&labels).unwrap();
        assert_eq!(full.wire_len(), 255);
        let mut bytes = header();
        write(&mut bytes, &full, None);
        assert_eq!(read_all(&bytes, 12).unwrap().0, full);
        // One byte more.
        labels[3].push(b'd');
        assert_eq!(Name::from_labels(&labels).unwrap_err(), Error::NameTooLong);
        let mut bytes = header();
        for label in &labels {
            bytes.push(label.len() as u8);
            bytes.extend_from_slice(label);
        }
        bytes.push(0);
        assert_eq!(read_all(&bytes, 12), Err(Error::NameTooLong));
        // A length byte of 64 is not a label of 64 bytes but a reserved
        // label type.
        let mut bytes = header();
        bytes.push(64);
        bytes.extend_from_slice(&[b'x'; 64]);
        bytes.push(0);
        assert_eq!(read_all(&bytes, 12), Err(Error::BadLabel));
        assert_eq!(extent(&bytes, 12), Err(Error::BadLabel));
        assert_eq!(
            Name::from_labels([[b'x'; 64]]).unwrap_err(),
            Error::BadLabel
        );
        assert_eq!(Name::from_labels([b""]).unwrap_err(), Error::BadLabel);
    }

    #[test]
    fn labels_that_are_not_utf8_are_kept() {
        let mut bytes = header();
        bytes.extend_from_slice(&[2, 0xff, b'a', 0]);
        let (read_back, _) = read_all(&bytes, 12).unwrap();
        assert_eq!(read_back.first_label(), Some(&[0xff, b'a'][..]));
        assert_eq!(read_back.to_string(), "\\255a");
    }

    #[test]
    fn names_with_escapes_or_bidi_overrides_display_escaped() {
        let service = name("_rtsp._tcp.local");
        for (label, shown) in [
            ("A\u{1b}[2J", r"A\027[2J"),
            ("B\u{9b}1m", r"B\194\1551m"),
            ("C\u{1b}]52;c;eA==\u{7}", r"C\027]52;c;eA==\007"),
            ("D\r\nE", r"D\013\010E"),
            ("F\u{202e}G", r"F\226\128\174G"),
            ("H\u{2066}I", r"H\226\129\166I"),
        ] {
            let each = Name::instance(label, &service).unwrap();
            let text = each.to_string();
            assert_eq!(
                text,
                alloc::format!("{shown}._rtsp._tcp.local"),
                "{label:?}"
            );
            assert!(!text.chars().any(crate::text::is_hidden), "{text:?}");
            assert_eq!(Name::new(&text).unwrap().as_wire(), each.as_wire());
        }
    }

    #[test]
    fn names_display_so_that_different_names_differ() {
        let service = name("_rtsp._tcp.local");
        let one_label = Name::instance("A.B", &service).unwrap();
        let two_labels = name("A.B._rtsp._tcp.local");
        assert_ne!(one_label, two_labels);
        assert_eq!(one_label.to_string(), "A\\.B._rtsp._tcp.local");
        assert_eq!(two_labels.to_string(), "A.B._rtsp._tcp.local");
        let odd =
            Name::from_labels([&b"back\\slash"[..], b"tab\there", "caf\u{e9}".as_bytes()]).unwrap();
        assert_eq!(odd.to_string(), "back\\\\slash.tab\\009here.caf\u{e9}");
        for each in [one_label, two_labels, odd, Name::root()] {
            assert_eq!(
                Name::new(&each.to_string()).unwrap().as_wire(),
                each.as_wire()
            );
        }
        assert_eq!(Name::root().to_string(), ".");
        assert_eq!(Name::new("\\256").unwrap_err(), Error::BadLabel);
        assert_eq!(Name::new("a\\").unwrap_err(), Error::BadLabel);
    }

    #[test]
    fn names_compare_without_case_and_know_their_parent() {
        let service = name("_rtsp._tcp.local");
        assert_eq!(service, name("_RTSP._tcp.LOCAL."));
        assert_ne!(service, name("_http._tcp.local"));
        let instance = Name::instance("A.B", &service).unwrap();
        assert!(instance.is_instance_of(&service));
        assert!(!service.is_instance_of(&service));
        assert!(!name("A.B._rtsp._tcp.local").is_instance_of(&service));
        assert_eq!(instance.parent(), Some(service.clone()));
        assert_eq!(instance.label_count(), 4);
        assert_eq!(Name::root().parent(), None);
        assert_eq!(Name::default(), Name::root());
    }

    #[test]
    fn compression_points_at_the_longest_suffix_and_keeps_case() {
        let mut out = header();
        let mut table = Compression::default();
        let first = name("Mix._rtsp._tcp.local");
        let second = name("desk.local");
        let third = name("Mix._rtsp._tcp.local");
        let other_case = name("MIX._rtsp._tcp.local");
        write(&mut out, &first, Some(&mut table));
        let after_first = out.len();
        write(&mut out, &second, Some(&mut table));
        // "desk" then a pointer to "local", which began at 12 + 4 + 6 + 5.
        assert_eq!(out[after_first..], [4, b'd', b'e', b's', b'k', 0xc0, 27]);
        let after_second = out.len();
        write(&mut out, &third, Some(&mut table));
        assert_eq!(out[after_second..], [0xc0, 12]);
        let after_third = out.len();
        write(&mut out, &other_case, Some(&mut table));
        assert_eq!(out[after_third..], [3, b'M', b'I', b'X', 0xc0, 16]);
        for (at, written) in [
            (12, &first),
            (after_first, &second),
            (after_second, &third),
            (after_third, &other_case),
        ] {
            let (read_back, _) = read_all(&out, at).unwrap();
            assert_eq!(read_back.as_wire(), written.as_wire());
        }
    }

    #[test]
    fn names_hash_as_they_compare() {
        use core::hash::BuildHasher;
        let hasher = std::collections::hash_map::RandomState::new();
        assert_eq!(
            hasher.hash_one(name("Desk.LOCAL")),
            hasher.hash_one(name("desk.local"))
        );
    }
}
