// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The path trace of an Announce (IEEE 1588-2019 16.2, Table 115): the
//! clocks it has come through. A clock that finds itself in the list is
//! being offered its own time.
//!
//! To move to Anyway Base beside `ptp::parse`, which does not read what
//! follows an Announce.

// The leading port writes paths.
#![allow(dead_code)]

use crate::proto::ptp::{ClockIdentity, ANNOUNCE, HEADER_LEN};

/// tlvType PATH_TRACE (Table 52).
const PATH_TRACE: u16 = 0x0008;
/// An Announce without anything after it.
const ANNOUNCE_LEN: usize = HEADER_LEN + 30;
/// The most clocks read in a list. One of this library's leading ports gives
/// no time further than 8 steps from its grandmaster, so a longer list is of
/// no use to it, and it keeps what a forger can make it store small.
pub(crate) const MAX_PATH: usize = 32;

/// What an Announce says of its path.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Path(Vec<ClockIdentity>);

impl Path {
    /// The list of the Announce `message`, empty when it has none. `None`
    /// for a list longer than [`MAX_PATH`], or cut short.
    pub(crate) fn of(message: &[u8]) -> Option<Path> {
        let mut path = Vec::new();
        let kind = message.first().map(|octet| octet & 0x0f);
        if kind != Some(ANNOUNCE) {
            return Some(Path(path));
        }
        let length = usize::from(u16::from_be_bytes([*message.get(2)?, *message.get(3)?]));
        let mut rest = message.get(ANNOUNCE_LEN..length.min(message.len()))?;
        // Four octets are the least a TLV has; fewer are padding.
        while rest.len() >= 4 {
            let kind = u16::from_be_bytes([rest[0], rest[1]]);
            let length = usize::from(u16::from_be_bytes([rest[2], rest[3]]));
            let value = rest.get(4..4 + length)?;
            if kind == PATH_TRACE {
                let (clocks, rest) = value.as_chunks::<8>();
                if !rest.is_empty() || path.len() + clocks.len() > MAX_PATH {
                    return None;
                }
                path.extend(clocks.iter().copied().map(ClockIdentity));
            }
            rest = &rest[4 + length..];
        }
        Some(Path(path))
    }

    pub(crate) fn has(&self, clock: ClockIdentity) -> bool {
        self.0.contains(&clock)
    }

    pub(crate) fn clocks(&self) -> &[ClockIdentity] {
        &self.0
    }

    /// This path, and then `clock` (16.2.4).
    pub(crate) fn and(&self, clock: ClockIdentity) -> Path {
        let mut path = self.0.clone();
        path.push(clock);
        Path(path)
    }

    /// Appends the list to the Announce `message`, as written by
    /// `ptp::write`, and corrects its messageLength.
    pub(crate) fn append(&self, message: &mut Vec<u8>) {
        debug_assert_eq!(message.len(), ANNOUNCE_LEN);
        message.extend(PATH_TRACE.to_be_bytes());
        message.extend((8 * self.0.len() as u16).to_be_bytes());
        for clock in &self.0 {
            message.extend(clock.0);
        }
        let length = message.len() as u16;
        message[2..4].copy_from_slice(&length.to_be_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::ptp::{self, Announce, Header, Message, PortIdentity};

    fn id(last: u8) -> ClockIdentity {
        ClockIdentity([2, 0, 0, 0xff, 0xfe, 0, 0, last])
    }

    fn announce() -> Vec<u8> {
        let header = Header {
            message_type: ANNOUNCE,
            domain: 110,
            flags: 0,
            correction: 0,
            source: PortIdentity {
                clock: id(1),
                port: 1,
            },
            sequence_id: 7,
            log_interval: 0,
        };
        let announce = Announce {
            origin_ns: 0,
            utc_offset: 37,
            priority1: 128,
            clock_class: 6,
            clock_accuracy: 0x21,
            variance: 0x4e5d,
            priority2: 128,
            grandmaster: id(1),
            steps_removed: 0,
            time_source: 0x20,
        };
        ptp::write(&header, &Message::Announce(announce)).unwrap()
    }

    #[test]
    fn a_path_is_read_back_as_it_was_written_and_the_announce_stays_the_same() {
        let plain = announce();
        assert_eq!(Path::of(&plain), Some(Path::default()));
        let path = Path::default().and(id(1)).and(id(2));
        let mut message = plain.clone();
        path.append(&mut message);
        // Type 8, 16 octets, two identities (Table 115).
        assert_eq!(message[64..68], [0, 8, 0, 16]);
        assert_eq!(message.len(), 84);
        assert_eq!(Path::of(&message), Some(path.clone()));
        assert_eq!(ptp::parse(&message).unwrap(), {
            let mut plain = plain.clone();
            plain[2..4].copy_from_slice(&84u16.to_be_bytes());
            plain.resize(84, 0);
            ptp::parse(&plain).unwrap()
        });
        assert!(path.has(id(2)) && !path.has(id(3)));
    }

    #[test]
    fn what_others_put_after_an_announce_is_passed_over() {
        let mut message = announce();
        // An unknown TLV first, then the path, then padding of two octets.
        message.extend([0x20, 4, 0, 6, 1, 2, 3, 4, 5, 6]);
        message.extend([0, 8, 0, 8]);
        message.extend(id(9).0);
        message.extend([0, 0]);
        let length = message.len() as u16;
        message[2..4].copy_from_slice(&length.to_be_bytes());
        assert_eq!(Path::of(&message).unwrap().clocks(), [id(9)]);
        // Beyond messageLength nothing is read.
        message[2..4].copy_from_slice(&64u16.to_be_bytes());
        assert_eq!(Path::of(&message), Some(Path::default()));
    }

    #[test]
    fn a_path_that_is_cut_short_or_too_long_is_none() {
        let with = |octets: &[u8]| {
            let mut message = announce();
            message.extend(octets);
            let length = message.len() as u16;
            message[2..4].copy_from_slice(&length.to_be_bytes());
            message
        };
        assert_eq!(Path::of(&with(&[0, 8, 0, 16, 1, 2, 3, 4])), None);
        assert_eq!(Path::of(&with(&[0, 8, 0, 3, 1, 2, 3])), None);
        let mut long = Path::default();
        for n in 0..=MAX_PATH as u8 {
            long = long.and(id(n));
        }
        let mut message = announce();
        long.append(&mut message);
        assert_eq!(Path::of(&message), None);
        // Whatever comes, and however short, nothing panics.
        for cut in 0..message.len() {
            let _ = Path::of(&message[..cut]);
        }
        assert_eq!(Path::of(&[0; 64]), Some(Path::default()));
    }
}
