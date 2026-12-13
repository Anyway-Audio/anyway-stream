// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Domain names: reading them, compressed or not, from a message, and
//! writing them with or without compression (RFC 1035 §3.1, §4.1.4).

use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;
use core::hash::{Hash, Hasher};

use crate::message::Error;

pub(crate) const MAX_LABEL: usize = 63;
/// Counting every length byte and the root's zero (RFC 1035 §2.3.4).
pub(crate) const MAX_NAME: usize = 255;
/// A name of at most 255 bytes has at most 127 labels, so it needs at
/// most 127 pointers. More than that is a chain of pointers to pointers.
const MAX_JUMPS: usize = MAX_NAME / 2;
/// The first byte after the header: a name cannot start before it.
const HEADER: usize = 12;
/// The largest offset a pointer can hold.
const MAX_POINTER: usize = 0x3fff;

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
        self.0.len() == parent.0.len() + 1
            && self.0[1..]
                .iter()
                .zip(&parent.0)
                .all(|(a, b)| a.eq_ignore_ascii_case(b))
    }

    /// The bytes the name takes written out in full: each label with its
    /// length byte, and the root's zero.
    pub fn wire_len(&self) -> usize {
        self.0.iter().map(|label| label.len() + 1).sum::<usize>() + 1
    }

    /// Whether the name can be written: no label empty or longer than
    /// 63 bytes, and at most 255 bytes in all.
    pub(crate) fn check(&self) -> Result<(), Error> {
        if self
            .0
            .iter()
            .any(|label| label.is_empty() || label.len() > MAX_LABEL)
        {
            return Err(Error::BadLabel);
        }
        if self.wire_len() > MAX_NAME {
            return Err(Error::NameTooLong);
        }
        Ok(())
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

/// Consistent with equality: ASCII case does not count.
impl Hash for Name {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_usize(self.0.len());
        for label in &self.0 {
            state.write_usize(label.len());
            for byte in label.bytes() {
                state.write_u8(byte.to_ascii_lowercase());
            }
        }
    }
}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0.join("."))
    }
}

/// How a label that is not UTF-8 is read.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Labels {
    /// Refused: names in multicast DNS are UTF-8 (RFC 6762 §16), and a
    /// name read is then written back as the same bytes.
    Strict,
    /// Read with U+FFFD in place of what is not UTF-8, as `wire` always has.
    Lossy,
}

/// Reads the name at `at`, returning it and where reading carries on
/// after it. A pointer may only lead to a name that began before the
/// labels it ends, and never into the header, so each jump lands earlier
/// than the last and no chain of pointers can loop; past 127 jumps, or
/// 255 bytes of name, it is refused anyway.
pub(crate) fn read(message: &[u8], at: usize, labels_as: Labels) -> Result<(Name, usize), Error> {
    let mut labels = Vec::new();
    let mut pos = at;
    // Where the current run of labels began: a pointer must lead before it.
    let mut run_start = at;
    // Where reading carries on after the name: past its first pointer.
    let mut after = None;
    let mut length = 1;
    let mut jumps = 0;
    loop {
        let first = *message.get(pos).ok_or(Error::Truncated)?;
        match first & 0xc0 {
            0 if first == 0 => return Ok((Name(labels), after.unwrap_or(pos + 1))),
            0 => {
                let size = first as usize;
                length += size + 1;
                if length > MAX_NAME {
                    return Err(Error::NameTooLong);
                }
                let bytes = message
                    .get(pos + 1..pos + 1 + size)
                    .ok_or(Error::Truncated)?;
                let label = match labels_as {
                    Labels::Strict => core::str::from_utf8(bytes)
                        .map_err(|_| Error::BadLabel)?
                        .to_string(),
                    Labels::Lossy => String::from_utf8_lossy(bytes).into_owned(),
                };
                labels.push(label);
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
/// each run of labels and the offset in the message where it starts.
#[derive(Default)]
pub(crate) struct Compression<'a> {
    suffixes: Vec<(&'a [String], u16)>,
}

/// Writes `name`, which must have passed [`Name::check`]. With a table,
/// the longest suffix already in the message is replaced by a pointer to
/// it, and the suffixes written here become available to later names.
/// Labels match only byte for byte, so the case each name was given is
/// kept.
pub(crate) fn write<'a>(out: &mut Vec<u8>, name: &'a Name, table: Option<&mut Compression<'a>>) {
    let labels = name.0.as_slice();
    let Some(table) = table else {
        write_labels(out, labels);
        out.push(0);
        return;
    };
    let found = (0..labels.len()).find_map(|from| {
        let suffix = &labels[from..];
        table
            .suffixes
            .iter()
            .find(|(held, _)| *held == suffix)
            .map(|&(_, offset)| (from, offset))
    });
    let written = found.map_or(labels.len(), |(from, _)| from);
    for from in 0..written {
        if out.len() <= MAX_POINTER {
            table.suffixes.push((&labels[from..], out.len() as u16));
        }
        write_labels(out, &labels[from..from + 1]);
    }
    match found {
        Some((_, offset)) => out.extend_from_slice(&(0xc000 | offset).to_be_bytes()),
        None => out.push(0),
    }
}

/// Each label with its length byte. Unchecked: a label too long has its
/// length byte cut to 255, which only [`crate::Record::canonical_cmp`]
/// may see (writing a message checks first).
pub(crate) fn write_labels(out: &mut Vec<u8>, labels: &[String]) {
    for label in labels {
        out.push(label.len().min(255) as u8);
        out.extend_from_slice(label.as_bytes());
    }
}

/// Written in full, without checks: for comparing records.
pub(crate) fn write_unchecked(out: &mut Vec<u8>, name: &Name) {
    write_labels(out, &name.0);
    out.push(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header() -> Vec<u8> {
        vec![0; HEADER]
    }

    #[test]
    fn a_pointer_must_lead_back() {
        // "a" then a pointer back to the start of its own run: a loop.
        let mut bytes = header();
        bytes.extend_from_slice(&[1, b'a', 0xc0, 12]);
        assert_eq!(read(&bytes, 12, Labels::Strict), Err(Error::BadPointer));
        // A pointer to itself.
        let mut bytes = header();
        bytes.extend_from_slice(&[0xc0, 12]);
        assert_eq!(read(&bytes, 12, Labels::Strict), Err(Error::BadPointer));
        // Forward, to a name that is there.
        let mut bytes = header();
        bytes.extend_from_slice(&[0xc0, 14, 1, b'a', 0]);
        assert_eq!(read(&bytes, 12, Labels::Strict), Err(Error::BadPointer));
        // Past the end.
        let mut bytes = header();
        bytes.extend_from_slice(&[0xc0, 200]);
        assert_eq!(read(&bytes, 12, Labels::Strict), Err(Error::BadPointer));
        // Into the header.
        let mut bytes = header();
        bytes.extend_from_slice(&[0xc0, 3]);
        assert_eq!(read(&bytes, 12, Labels::Strict), Err(Error::BadPointer));
        // Two names that point at each other: the second jump would land
        // after the first.
        let mut bytes = header();
        bytes.extend_from_slice(&[1, b'a', 0xc0, 16, 1, b'b', 0xc0, 12]);
        assert_eq!(read(&bytes, 16, Labels::Strict), Err(Error::BadPointer));
        // Backwards, as a writer does: fine.
        let mut bytes = header();
        bytes.extend_from_slice(&[1, b'a', 0, 1, b'b', 0xc0, 12]);
        let (name, next) = read(&bytes, 15, Labels::Strict).unwrap();
        assert_eq!(name, Name::new("b.a"));
        assert_eq!(next, bytes.len());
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
        assert_eq!(read(&bytes, last, Labels::Strict), Err(Error::BadPointer));
        let short = 13 + 2 * 100;
        assert_eq!(read(&bytes, short, Labels::Strict).unwrap().0, Name(vec![]));
    }

    #[test]
    fn names_are_held_to_255_bytes_and_labels_to_63() {
        // 63, 63, 63 and 61 bytes: 255 with the length bytes and the root.
        let mut name = Name(vec![
            "a".repeat(63),
            "b".repeat(63),
            "c".repeat(63),
            "d".repeat(61),
        ]);
        assert_eq!(name.wire_len(), 255);
        assert_eq!(name.check(), Ok(()));
        let mut bytes = header();
        write(&mut bytes, &name, None);
        assert_eq!(read(&bytes, 12, Labels::Strict).unwrap().0, name);
        // One byte more.
        name.0[3].push('d');
        assert_eq!(name.check(), Err(Error::NameTooLong));
        let mut bytes = header();
        write(&mut bytes, &name, None);
        assert_eq!(read(&bytes, 12, Labels::Strict), Err(Error::NameTooLong));
        // A length byte of 64 is not a label of 64 bytes but a reserved
        // label type.
        let mut bytes = header();
        bytes.push(64);
        bytes.extend_from_slice(&[b'x'; 64]);
        bytes.push(0);
        assert_eq!(read(&bytes, 12, Labels::Strict), Err(Error::BadLabel));
        assert_eq!(Name(vec!["x".repeat(64)]).check(), Err(Error::BadLabel));
        assert_eq!(Name(vec![String::new()]).check(), Err(Error::BadLabel));
    }

    #[test]
    fn labels_that_are_not_utf8_are_refused_or_replaced() {
        let mut bytes = header();
        bytes.extend_from_slice(&[2, 0xff, b'a', 0]);
        assert_eq!(read(&bytes, 12, Labels::Strict), Err(Error::BadLabel));
        let (name, _) = read(&bytes, 12, Labels::Lossy).unwrap();
        assert_eq!(name.0, ["\u{fffd}a"]);
    }

    #[test]
    fn compression_points_at_the_longest_suffix_and_keeps_case() {
        let mut out = header();
        let mut table = Compression::default();
        let first = Name::new("Mix._rtsp._tcp.local");
        let second = Name::new("desk.local");
        let third = Name::new("Mix._rtsp._tcp.local");
        let other_case = Name::new("MIX._rtsp._tcp.local");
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
        for (at, name) in [(12, &first), (after_first, &second), (after_second, &third)] {
            let (read_back, _) = read(&out, at, Labels::Strict).unwrap();
            assert_eq!(read_back.0, name.0);
        }
        assert_eq!(
            read(&out, after_third, Labels::Strict).unwrap().0 .0,
            other_case.0
        );
    }

    #[test]
    fn names_hash_as_they_compare() {
        use core::hash::BuildHasher;
        let hasher = std::collections::hash_map::RandomState::new();
        assert_eq!(
            hasher.hash_one(Name::new("Desk.LOCAL")),
            hasher.hash_one(Name::new("desk.local"))
        );
    }
}
