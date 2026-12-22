// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The RTCP a link uses: requests for lost packets (the generic NACK of RFC
//! 4585 section 6.2.1), and sender and receiver reports with a CNAME (RFC
//! 3550 sections 6.4 and 6.5).
//!
//! A request is sent alone, without a report in front of it, as RFC 5506
//! allows. The reports are for tools that watch RTP (Wireshark): the link
//! itself goes by [`crate::wire::State`], which carries more.

const SENDER_REPORT: u8 = 200;
const RECEIVER_REPORT: u8 = 201;
const SOURCE_DESCRIPTION: u8 = 202;
const TRANSPORT_FEEDBACK: u8 = 205;
const GENERIC_NACK: u8 = 1;
/// Bytes of a request before its items.
const NACK_HEADER: usize = 12;
/// The most items in one request: each asks for up to 17 packets.
pub const MAX_ITEMS: usize = 64;
/// Room enough for the largest request, and for a report with its CNAME.
pub const MAX_BYTES: usize = NACK_HEADER + 4 * MAX_ITEMS;

fn put(out: &mut [u8], at: usize, bytes: &[u8]) -> usize {
    out[at..at + bytes.len()].copy_from_slice(bytes);
    at + bytes.len()
}

fn header(out: &mut [u8], at: usize, count: u8, kind: u8, bytes: usize) {
    out[at] = 0x80 | count;
    out[at + 1] = kind;
    let words = (bytes / 4 - 1) as u16;
    out[at + 2..at + 4].copy_from_slice(&words.to_be_bytes());
}

/// Writes a request for the packets of `sequences` (in order, oldest first)
/// of the stream `media`, sent by `from`. Returns its length, and how many
/// of the sequence numbers it holds (all, unless they need more than
/// [`MAX_ITEMS`] items); length 0 when there are none.
///
/// # Panics
///
/// If `out` is shorter than [`MAX_BYTES`].
pub fn write_nack(from: u32, media: u32, sequences: &[u16], out: &mut [u8]) -> (usize, usize) {
    let mut at = NACK_HEADER;
    let mut items = 0;
    let mut taken = 0;
    while let Some(&first) = sequences.get(taken)
        && items < MAX_ITEMS
    {
        taken += 1;
        let mut mask = 0u16;
        while let Some(&next) = sequences.get(taken) {
            let ahead = next.wrapping_sub(first);
            if !(1..=16).contains(&ahead) {
                break;
            }
            mask |= 1 << (ahead - 1);
            taken += 1;
        }
        at = put(out, at, &first.to_be_bytes());
        at = put(out, at, &mask.to_be_bytes());
        items += 1;
    }
    if items == 0 {
        return (0, 0);
    }
    header(out, 0, GENERIC_NACK, TRANSPORT_FEEDBACK, at);
    put(out, 4, &from.to_be_bytes());
    put(out, 8, &media.to_be_bytes());
    (at, taken)
}

/// Calls `asked` with each sequence number a datagram asks for, if it is
/// from `from` about the stream `media`. Returns whether it held such a
/// request. Anything else in the datagram is passed over; a packet whose
/// length does not fit ends the reading.
pub fn read_nacks(datagram: &[u8], from: u32, media: u32, mut asked: impl FnMut(u16)) -> bool {
    let mut rest = datagram;
    let mut found = false;
    while rest.len() >= 4 && rest[0] >> 6 == 2 {
        let length = 4 * (u16::from_be_bytes([rest[2], rest[3]]) as usize + 1);
        let Some(packet) = rest.get(..length) else {
            break;
        };
        rest = &rest[length..];
        let is_nack = packet[0] & 0x1f == GENERIC_NACK && packet[1] == TRANSPORT_FEEDBACK;
        if !is_nack
            || packet.len() < NACK_HEADER
            || packet[4..8] != from.to_be_bytes()
            || packet[8..12] != media.to_be_bytes()
        {
            continue;
        }
        found = true;
        for item in packet[NACK_HEADER..]
            .as_chunks::<4>()
            .0
            .iter()
            .take(MAX_ITEMS)
        {
            let first = u16::from_be_bytes([item[0], item[1]]);
            let mask = u16::from_be_bytes([item[2], item[3]]);
            asked(first);
            for bit in 0..16 {
                if mask & (1 << bit) != 0 {
                    asked(first.wrapping_add(bit + 1));
                }
            }
        }
    }
    found
}

/// What a sender report says of the stream sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Sent {
    /// The wall clock as NTP has it: seconds since 1900 in the upper half,
    /// the fraction in the lower.
    pub ntp: u64,
    /// The RTP timestamp at that time.
    pub timestamp: u32,
    /// Packets sent.
    pub packets: u32,
    /// Bytes of audio sent.
    pub bytes: u32,
}

impl Sent {
    /// These figures.
    pub fn new(ntp: u64, timestamp: u32, packets: u32, bytes: u32) -> Sent {
        Sent {
            ntp,
            timestamp,
            packets,
            bytes,
        }
    }
}

/// What a report says of the stream received.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Heard {
    /// The stream's source.
    pub source: u32,
    /// The share of packets lost since the last report, in 256ths.
    pub fraction_lost: u8,
    /// Packets lost since the start.
    pub lost: u32,
    /// The highest sequence number received, with its count of wraps above.
    pub highest: u32,
    /// The arrival jitter, in timestamp units.
    pub jitter: u32,
}

impl Heard {
    /// These figures.
    pub fn new(source: u32, fraction_lost: u8, lost: u32, highest: u32, jitter: u32) -> Heard {
        Heard {
            source,
            fraction_lost,
            lost,
            highest,
            jitter,
        }
    }
}

/// Writes a sender report (`sent` given) or receiver report, with `cname`
/// (cut to 32 bytes). Returns its length.
///
/// # Panics
///
/// If `out` is shorter than [`MAX_BYTES`].
pub fn write_report(
    from: u32,
    sent: Option<&Sent>,
    heard: Option<&Heard>,
    cname: &[u8],
    out: &mut [u8],
) -> usize {
    let mut at = put(out, 4, &from.to_be_bytes());
    if let Some(sent) = sent {
        at = put(out, at, &sent.ntp.to_be_bytes());
        for word in [sent.timestamp, sent.packets, sent.bytes] {
            at = put(out, at, &word.to_be_bytes());
        }
    }
    if let Some(heard) = heard {
        at = put(out, at, &heard.source.to_be_bytes());
        let lost = heard.lost.min(0x7f_ffff);
        at = put(
            out,
            at,
            &((heard.fraction_lost as u32) << 24 | lost).to_be_bytes(),
        );
        // No LSR and DLSR: the link measures the round trip itself.
        for word in [heard.highest, heard.jitter, 0, 0] {
            at = put(out, at, &word.to_be_bytes());
        }
    }
    let kind = match sent {
        Some(_) => SENDER_REPORT,
        None => RECEIVER_REPORT,
    };
    header(out, 0, heard.is_some() as u8, kind, at);

    let start = at;
    let cname = &cname[..cname.len().min(32)];
    at = put(out, start + 4, &from.to_be_bytes());
    at = put(out, at, &[1, cname.len() as u8]);
    at = put(out, at, cname);
    // One to four zeros end the list and fill the word.
    let end = start + (at - start) / 4 * 4 + 4;
    out[at..end].fill(0);
    header(out, start, 1, SOURCE_DESCRIPTION, end - start);
    end
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    fn asked(datagram: &[u8]) -> Vec<u16> {
        let mut all = Vec::new();
        read_nacks(datagram, 1, 2, |sequence| all.push(sequence));
        all
    }

    #[test]
    fn a_request_is_read_as_written_across_the_wrap() {
        let wanted = [65_530, 65_531, 65_535, 0, 10, 11, 200];
        let mut out = [0; MAX_BYTES];
        let (length, taken) = write_nack(1, 2, &wanted, &mut out);
        assert_eq!(taken, wanted.len());
        // Three items: 65530 and 16 on hold the first six.
        assert_eq!(length, 12 + 3 * 4);
        assert_eq!(asked(&out[..length]), wanted);
    }

    #[test]
    fn the_bytes_of_a_request_are_rfc_4585s() {
        let mut out = [0; MAX_BYTES];
        let (length, _) = write_nack(0x0102_0304, 0x0506_0708, &[1000, 1001, 1016], &mut out);
        assert_eq!(
            out[..length],
            [
                0x81, 205, 0, 3, 1, 2, 3, 4, 5, 6, 7, 8, 0x03, 0xe8, 0x80, 0x01
            ]
        );
    }

    #[test]
    fn a_burst_longer_than_one_request_is_taken_in_part() {
        let wanted: Vec<u16> = (0..2000).collect();
        let mut out = [0; MAX_BYTES];
        let (length, taken) = write_nack(1, 2, &wanted, &mut out);
        assert_eq!((length, taken), (MAX_BYTES, 17 * MAX_ITEMS));
        assert_eq!(asked(&out[..length]), wanted[..taken]);
        assert_eq!(write_nack(1, 2, &[], &mut out), (0, 0));
    }

    #[test]
    fn a_request_of_another_link_asks_for_nothing() {
        let mut out = [0; MAX_BYTES];
        for (from, media) in [(9, 2), (1, 9)] {
            let (length, _) = write_nack(from, media, &[5], &mut out);
            assert!(!read_nacks(&out[..length], 1, 2, |_| panic!()));
        }
    }

    #[test]
    fn a_request_behind_a_report_is_found() {
        let mut out = [0; 2 * MAX_BYTES];
        let heard = Heard {
            source: 2,
            fraction_lost: 3,
            lost: 4,
            highest: 5,
            jitter: 6,
        };
        let report = write_report(1, None, Some(&heard), b"abc", &mut out);
        assert_eq!(report % 4, 0);
        let (nack, _) = write_nack(1, 2, &[77], &mut out[report..]);
        assert_eq!(asked(&out[..report + nack]), [77]);
    }

    #[test]
    fn reports_have_rfc_3550s_shape() {
        let sent = Sent {
            ntp: 0x0102_0304_0506_0708,
            timestamp: 9,
            packets: 10,
            bytes: 11,
        };
        for cname in [&b""[..], b"a", b"ab", b"abc", b"abcd", &[b'x'; 100]] {
            let mut out = [0xff; MAX_BYTES];
            let length = write_report(1, Some(&sent), None, cname, &mut out);
            assert_eq!(out[..4], [0x80, 200, 0, 6]);
            let sdes = &out[28..length];
            assert_eq!(sdes[..2], [0x81, 202]);
            assert_eq!(
                4 * (u16::from_be_bytes([sdes[2], sdes[3]]) as usize + 1),
                sdes.len()
            );
            let held = cname.len().min(32);
            assert_eq!(sdes[9] as usize, held);
            assert_eq!(sdes[10..10 + held], cname[..held]);
            assert!(sdes[10 + held..].iter().all(|byte| *byte == 0));
            assert!((1..=4).contains(&(sdes.len() - 10 - held)));
        }
    }

    #[test]
    fn random_bytes_never_panic() {
        let mut seed = 3u64;
        for round in 0..100_000 {
            let mut bytes = [0u8; 64];
            for byte in &mut bytes {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                *byte = (seed >> 33) as u8;
            }
            bytes[0] = 0x81;
            bytes[1] = 205;
            bytes[2] = 0;
            bytes[3] %= 20;
            bytes[4..12].copy_from_slice(&[0, 0, 0, 1, 0, 0, 0, 2]);
            read_nacks(&bytes[..round % 65], 1, 2, |_| {});
        }
    }
}
