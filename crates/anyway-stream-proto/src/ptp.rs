// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! IEEE 1588-2008 (PTPv2) messages over UDP/IPv4.
//!
//! Covers the messages an ordinary clock exchanges: Announce, Sync,
//! Follow_Up, Delay_Req and Delay_Resp (the delay request-response
//! mechanism), and Pdelay_Req, Pdelay_Resp and Pdelay_Resp_Follow_Up (the
//! peer-to-peer delay mechanism, IEEE 1588-2008 11.4; 1588-2019 11.4).
//! Other message types parse to
//! [`Message::Other`]; PTP management messages (IEEE 1588-2019 clause 15)
//! are read and written by [`management`]. Times are nanoseconds on the PTP timescale (TAI) held
//! in an `i64`, which is good until the year 2262.

use alloc::vec::Vec;
use core::fmt;
use core::net::Ipv4Addr;

/// Port for event messages (Sync, Delay_Req), which are timestamped.
pub const EVENT_PORT: u16 = 319;
/// Port for general messages (Announce, Follow_Up, Delay_Resp).
pub const GENERAL_PORT: u16 = 320;
/// The primary PTP multicast group: every message but the peer delay
/// mechanism's.
pub const MULTICAST: Ipv4Addr = Ipv4Addr::new(224, 0, 1, 129);
/// The group of the peer delay mechanism's messages (Pdelay_Req,
/// Pdelay_Resp, Pdelay_Resp_Follow_Up) over UDP/IPv4 (IEEE 1588-2008
/// Annex D, Table D.2; 1588-2019 Annex C): link-local, never routed.
pub const PDELAY_MULTICAST: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 107);

/// Length of the PTP common header, in bytes.
pub const HEADER_LEN: usize = 34;
/// Flag: the Sync's precise time follows in a Follow_Up.
pub const FLAG_TWO_STEP: u16 = 0x0200;

/// `messageType` of a Sync message.
pub const SYNC: u8 = 0x0;
/// `messageType` of a Delay_Req message.
pub const DELAY_REQ: u8 = 0x1;
/// `messageType` of a Pdelay_Req message (an event message).
pub const PDELAY_REQ: u8 = 0x2;
/// `messageType` of a Pdelay_Resp message (an event message).
pub const PDELAY_RESP: u8 = 0x3;
/// `messageType` of a Follow_Up message.
pub const FOLLOW_UP: u8 = 0x8;
/// `messageType` of a Delay_Resp message.
pub const DELAY_RESP: u8 = 0x9;
/// `messageType` of a Pdelay_Resp_Follow_Up message (a general message).
pub const PDELAY_RESP_FOLLOW_UP: u8 = 0xa;
/// `messageType` of an Announce message.
pub const ANNOUNCE: u8 = 0xb;
/// `messageType` of a PTP management message (see [`management`]).
pub const MANAGEMENT: u8 = 0xd;

pub mod management;
pub mod quality;

/// Why a PTP message could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PtpError {
    /// Shorter than its header, or than the body its type needs.
    Truncated,
    /// Not PTP version 2. Dante's native clock is PTPv1 on the same group, so
    /// this is routine on mixed networks.
    UnsupportedVersion(u8),
    /// A timestamp that is used, past the year 2262, which an `i64` of
    /// nanoseconds cannot hold, or with a nanoseconds field of a second or
    /// more.
    TimestampOutOfRange,
}

/// The most seconds a timestamp may carry: more would not fit an `i64` of
/// nanoseconds (about the year 2262).
pub const MAX_SECONDS: u64 = (i64::MAX / 1_000_000_000) as u64 - 1;

impl fmt::Display for PtpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PtpError::Truncated => write!(f, "PTP message truncated"),
            PtpError::UnsupportedVersion(v) => write!(f, "PTP version {v}, expected 2"),
            PtpError::TimestampOutOfRange => write!(f, "PTP timestamp out of range"),
        }
    }
}

impl core::error::Error for PtpError {}

/// An EUI-64 clock identity, shown as `00-1D-C1-FF-FE-12-34-56`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct ClockIdentity(pub [u8; 8]);

impl ClockIdentity {
    /// Parses eight hex bytes separated by `-` or `:`.
    pub fn parse(text: &str) -> Option<Self> {
        let mut id = [0u8; 8];
        let mut parts = text.split(['-', ':']);
        for byte in &mut id {
            let part = parts.next()?;
            if part.len() != 2 {
                return None;
            }
            *byte = u8::from_str_radix(part, 16).ok()?;
        }
        parts.next().is_none().then_some(ClockIdentity(id))
    }

    /// The identity a device with this hardware (MAC) address has: the
    /// address with `FF-FE` set in the middle.
    pub fn from_mac(mac: [u8; 6]) -> Self {
        ClockIdentity([mac[0], mac[1], mac[2], 0xff, 0xfe, mac[3], mac[4], mac[5]])
    }
}

impl fmt::Display for ClockIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, byte) in self.0.iter().enumerate() {
            if i > 0 {
                write!(f, "-")?;
            }
            write!(f, "{byte:02X}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for ClockIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// A PTP port: a clock and the port's number on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PortIdentity {
    /// The clock the port belongs to.
    pub clock: ClockIdentity,
    /// The port's number on that clock.
    pub port: u16,
}

impl PortIdentity {
    /// Every bit set: "all ports" as a management message's target
    /// (IEEE 1588-2019 15.4.1.3, Table 55).
    pub const ALL: PortIdentity = PortIdentity {
        clock: ClockIdentity([0xff; 8]),
        port: 0xffff,
    };

    pub(crate) fn read(b: &[u8]) -> Self {
        let mut clock = [0u8; 8];
        clock.copy_from_slice(&b[..8]);
        PortIdentity {
            clock: ClockIdentity(clock),
            port: u16::from_be_bytes([b[8], b[9]]),
        }
    }

    pub(crate) fn write(&self, out: &mut [u8]) {
        out[..8].copy_from_slice(&self.clock.0);
        out[8..10].copy_from_slice(&self.port.to_be_bytes());
    }
}

fn read_timestamp_ns(b: &[u8]) -> Result<i64, PtpError> {
    let seconds = u64::from_be_bytes([0, 0, b[0], b[1], b[2], b[3], b[4], b[5]]);
    let nanos = u32::from_be_bytes([b[6], b[7], b[8], b[9]]);
    if seconds > MAX_SECONDS || nanos >= 1_000_000_000 {
        return Err(PtpError::TimestampOutOfRange);
    }
    Ok(seconds as i64 * 1_000_000_000 + nanos as i64)
}

/// A timestamp no receiver acts on (an Announce's or Delay_Req's origin, a
/// two-step Sync's own): out of range, it reads as 0 rather than hide the
/// rest of the message.
fn unused_timestamp_ns(b: &[u8]) -> i64 {
    read_timestamp_ns(b).unwrap_or(0)
}

fn write_timestamp_ns(ns: i64, out: &mut [u8]) {
    let ns = ns.max(0);
    let seconds = (ns / 1_000_000_000) as u64;
    let nanos = (ns % 1_000_000_000) as u32;
    out[..6].copy_from_slice(&seconds.to_be_bytes()[2..]);
    out[6..10].copy_from_slice(&nanos.to_be_bytes());
}

/// The common header of a PTP message (IEEE 1588-2008, 13.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    /// The `messageType` nibble: one of [`SYNC`], [`DELAY_REQ`],
    /// [`PDELAY_REQ`], [`PDELAY_RESP`], [`FOLLOW_UP`], [`DELAY_RESP`],
    /// [`PDELAY_RESP_FOLLOW_UP`], [`ANNOUNCE`], or another.
    pub message_type: u8,
    /// The PTP domain number.
    pub domain: u8,
    /// The `flagField`, as sent.
    pub flags: u16,
    /// Correction field as sent: nanoseconds scaled by 2^16.
    pub correction: i64,
    /// The port that sent the message.
    pub source: PortIdentity,
    /// The `sequenceId` of the message.
    pub sequence_id: u16,
    /// Log2 of the message interval in seconds; 0x7f when not applicable.
    pub log_interval: i8,
}

impl Header {
    /// The correction field in whole nanoseconds (rounded down).
    pub fn correction_ns(&self) -> i64 {
        self.correction >> 16
    }

    /// Whether the Sync's precise time follows in a Follow_Up ([`FLAG_TWO_STEP`] is set).
    pub fn two_step(&self) -> bool {
        self.flags & FLAG_TWO_STEP != 0
    }
}

/// The grandmaster description carried in an Announce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Announce {
    /// The Announce's `originTimestamp`, in nanoseconds since the PTP epoch.
    pub origin_ns: i64,
    /// `currentUtcOffset`, in seconds.
    pub utc_offset: i16,
    /// `grandmasterPriority1`.
    pub priority1: u8,
    /// `grandmasterClockClass`.
    pub clock_class: u8,
    /// `grandmasterClockAccuracy`.
    pub clock_accuracy: u8,
    /// `grandmasterClockVariance` (`offsetScaledLogVariance`).
    pub variance: u16,
    /// `grandmasterPriority2`.
    pub priority2: u8,
    /// The grandmaster's clock identity.
    pub grandmaster: ClockIdentity,
    /// `stepsRemoved`: the hops between the sender and the grandmaster.
    pub steps_removed: u16,
    /// `timeSource`.
    pub time_source: u8,
}

/// What [`Announce::rank`] gives, compared as a tuple: lower is better.
/// priority1, clockClass, clockAccuracy, offsetScaledLogVariance,
/// priority2, grandmaster identity.
pub type Rank = (u8, u8, u8, u16, u8, ClockIdentity);

impl Announce {
    /// Ordering key for the best master clock comparison: lower is better.
    ///
    /// This is the comparison of two different grandmasters only. Not
    /// implemented: the topology comparison for two Announces naming the
    /// same grandmaster (stepsRemoved, then the identities of sender and
    /// receiver; 1588-2008 9.3.4, Figures 27 and 28; TO VERIFY), and the
    /// rule that an Announce with stepsRemoved of 255 or more is not
    /// considered at all (9.3.2.5; TO VERIFY), which callers apply
    /// themselves.
    pub fn rank(&self) -> Rank {
        (
            self.priority1,
            self.clock_class,
            self.clock_accuracy,
            self.variance,
            self.priority2,
            self.grandmaster,
        )
    }
}

/// A PTP message, read as far as Anyway Stream uses it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Message {
    /// A Sync.
    Sync {
        /// The Sync's `originTimestamp` in nanoseconds (not to be used for a two-step Sync, whose precise time is in its Follow_Up).
        origin_ns: i64,
    },
    /// A Delay_Req.
    DelayReq {
        /// The Delay_Req's `originTimestamp` in nanoseconds.
        origin_ns: i64,
    },
    /// A Follow_Up.
    FollowUp {
        /// The precise origin time of the Sync it follows, in nanoseconds.
        precise_origin_ns: i64,
    },
    /// A Delay_Resp.
    DelayResp {
        /// When the master received the Delay_Req, in nanoseconds.
        receive_ns: i64,
        /// The port whose Delay_Req this answers.
        requesting: PortIdentity,
    },
    /// An Announce.
    Announce(Announce),
    /// A Pdelay_Req (IEEE 1588-2008 13.9; 1588-2019 13.9).
    PdelayReq {
        /// Its `originTimestamp`: 0 or an estimate of its departure,
        /// which no receiver acts on (11.4.3 a; 2019 11.4.2 a).
        origin_ns: i64,
    },
    /// A Pdelay_Resp (13.10).
    PdelayResp {
        /// `requestReceiptTimestamp`: when the responder received the
        /// Pdelay_Req (t2), or 0 when the responder gives only the
        /// turnaround in the correction field.
        request_receipt_ns: i64,
        /// The port whose Pdelay_Req this answers.
        requesting: PortIdentity,
    },
    /// A Pdelay_Resp_Follow_Up (13.11).
    PdelayRespFollowUp {
        /// `responseOriginTimestamp`: when the Pdelay_Resp left the
        /// responder (t3), or 0 as for [`Message::PdelayResp`].
        response_origin_ns: i64,
        /// The port whose Pdelay_Req this answers.
        requesting: PortIdentity,
    },
    /// Any other message type, which is not read further.
    Other,
}

/// Reads the common header (IEEE 1588-2019 13.3), with the message's
/// length as its `messageLength` states it, checked against `buf`.
pub(crate) fn parse_header(buf: &[u8]) -> Result<(Header, usize), PtpError> {
    if buf.len() < HEADER_LEN {
        return Err(PtpError::Truncated);
    }
    let version = buf[1] & 0x0f;
    if version != 2 {
        return Err(PtpError::UnsupportedVersion(version));
    }
    let length = u16::from_be_bytes([buf[2], buf[3]]) as usize;
    if length < HEADER_LEN || length > buf.len() {
        return Err(PtpError::Truncated);
    }
    let header = Header {
        message_type: buf[0] & 0x0f,
        domain: buf[4],
        flags: u16::from_be_bytes([buf[6], buf[7]]),
        correction: i64::from_be_bytes([
            buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
        ]),
        source: PortIdentity::read(&buf[20..30]),
        sequence_id: u16::from_be_bytes([buf[30], buf[31]]),
        log_interval: buf[33] as i8,
    };
    Ok((header, length))
}

/// Parses one PTPv2 message. Fails when it is shorter than its header or
/// its stated length needs, is not version 2, or carries a timestamp out
/// of range ([`PtpError::TimestampOutOfRange`]) that a receiver uses: a
/// one-step Sync's, a Follow_Up's, a Delay_Resp's, a Pdelay_Resp's or a
/// Pdelay_Resp_Follow_Up's. An unused one out of range (an Announce's,
/// Delay_Req's or Pdelay_Req's origin, a two-step Sync's) reads as 0.
/// The three peer delay messages are 54 octets each (Tables 29 to 31; the
/// Pdelay_Req's last 10 reserved, so that it is as long as the answer);
/// a shorter one is [`PtpError::Truncated`].
pub fn parse(buf: &[u8]) -> Result<(Header, Message), PtpError> {
    let (header, length) = parse_header(buf)?;
    let body = &buf[HEADER_LEN..length];
    let need = |n: usize| {
        if body.len() < n {
            Err(PtpError::Truncated)
        } else {
            Ok(())
        }
    };

    let message = match header.message_type {
        SYNC => {
            need(10)?;
            Message::Sync {
                origin_ns: if header.two_step() {
                    unused_timestamp_ns(body)
                } else {
                    read_timestamp_ns(body)?
                },
            }
        }
        DELAY_REQ => {
            need(10)?;
            Message::DelayReq {
                origin_ns: unused_timestamp_ns(body),
            }
        }
        FOLLOW_UP => {
            need(10)?;
            Message::FollowUp {
                precise_origin_ns: read_timestamp_ns(body)?,
            }
        }
        DELAY_RESP => {
            need(20)?;
            Message::DelayResp {
                receive_ns: read_timestamp_ns(body)?,
                requesting: PortIdentity::read(&body[10..20]),
            }
        }
        PDELAY_REQ => {
            need(20)?;
            Message::PdelayReq {
                origin_ns: unused_timestamp_ns(body),
            }
        }
        PDELAY_RESP => {
            need(20)?;
            Message::PdelayResp {
                request_receipt_ns: read_timestamp_ns(body)?,
                requesting: PortIdentity::read(&body[10..20]),
            }
        }
        PDELAY_RESP_FOLLOW_UP => {
            need(20)?;
            Message::PdelayRespFollowUp {
                response_origin_ns: read_timestamp_ns(body)?,
                requesting: PortIdentity::read(&body[10..20]),
            }
        }
        ANNOUNCE => {
            need(30)?;
            let mut grandmaster = [0u8; 8];
            grandmaster.copy_from_slice(&body[19..27]);
            Message::Announce(Announce {
                origin_ns: unused_timestamp_ns(body),
                utc_offset: i16::from_be_bytes([body[10], body[11]]),
                priority1: body[13],
                clock_class: body[14],
                clock_accuracy: body[15],
                variance: u16::from_be_bytes([body[16], body[17]]),
                priority2: body[18],
                grandmaster: ClockIdentity(grandmaster),
                steps_removed: u16::from_be_bytes([body[27], body[28]]),
                time_source: body[29],
            })
        }
        _ => Message::Other,
    };
    Ok((header, message))
}

/// Serialises a message. `header.message_type` is taken from `message`.
/// controlField is written as IEEE 1588-2008 Table 23 has it (5, "all
/// others", for the peer delay messages).
///
/// Returns `None` for [`Message::Other`], which has no defined body.
pub fn write(header: &Header, message: &Message) -> Option<Vec<u8>> {
    let (message_type, control, body_len) = match message {
        Message::Sync { .. } => (SYNC, 0, 10),
        Message::DelayReq { .. } => (DELAY_REQ, 1, 10),
        Message::FollowUp { .. } => (FOLLOW_UP, 2, 10),
        Message::DelayResp { .. } => (DELAY_RESP, 3, 20),
        Message::Announce(_) => (ANNOUNCE, 5, 30),
        Message::PdelayReq { .. } => (PDELAY_REQ, 5, 20),
        Message::PdelayResp { .. } => (PDELAY_RESP, 5, 20),
        Message::PdelayRespFollowUp { .. } => (PDELAY_RESP_FOLLOW_UP, 5, 20),
        Message::Other => return None,
    };
    let length = HEADER_LEN + body_len;
    let mut out = vec![0u8; length];
    out[0] = message_type;
    out[1] = 2;
    out[2..4].copy_from_slice(&(length as u16).to_be_bytes());
    out[4] = header.domain;
    out[6..8].copy_from_slice(&header.flags.to_be_bytes());
    out[8..16].copy_from_slice(&header.correction.to_be_bytes());
    header.source.write(&mut out[20..30]);
    out[30..32].copy_from_slice(&header.sequence_id.to_be_bytes());
    out[32] = control;
    out[33] = header.log_interval as u8;

    let body = &mut out[HEADER_LEN..];
    match message {
        Message::Sync { origin_ns }
        | Message::DelayReq { origin_ns }
        | Message::PdelayReq { origin_ns } => write_timestamp_ns(*origin_ns, body),
        Message::PdelayResp {
            request_receipt_ns: ns,
            requesting,
        }
        | Message::PdelayRespFollowUp {
            response_origin_ns: ns,
            requesting,
        } => {
            write_timestamp_ns(*ns, body);
            requesting.write(&mut body[10..20]);
        }
        Message::FollowUp { precise_origin_ns } => write_timestamp_ns(*precise_origin_ns, body),
        Message::DelayResp {
            receive_ns,
            requesting,
        } => {
            write_timestamp_ns(*receive_ns, body);
            requesting.write(&mut body[10..20]);
        }
        Message::Announce(a) => {
            write_timestamp_ns(a.origin_ns, body);
            body[10..12].copy_from_slice(&a.utc_offset.to_be_bytes());
            body[13] = a.priority1;
            body[14] = a.clock_class;
            body[15] = a.clock_accuracy;
            body[16..18].copy_from_slice(&a.variance.to_be_bytes());
            body[18] = a.priority2;
            body[19..27].copy_from_slice(&a.grandmaster.0);
            body[27..29].copy_from_slice(&a.steps_removed.to_be_bytes());
            body[29] = a.time_source;
        }
        Message::Other => unreachable!(),
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(message_type: u8) -> Header {
        Header {
            message_type,
            domain: 0,
            flags: FLAG_TWO_STEP,
            correction: 1234 << 16,
            source: PortIdentity {
                clock: ClockIdentity([0x00, 0x1d, 0xc1, 0xff, 0xfe, 0x12, 0x34, 0x56]),
                port: 1,
            },
            sequence_id: 0xbeef,
            log_interval: -3,
        }
    }

    const NOW_NS: i64 = 1_797_000_000_123_456_789;

    #[test]
    fn absurd_timestamps_are_rejected() {
        let header = header(FOLLOW_UP);
        let bytes = write(
            &header,
            &Message::FollowUp {
                precise_origin_ns: 0,
            },
        )
        .unwrap();
        // The largest time that fits an i64 of nanoseconds is accepted.
        let mut largest = bytes.clone();
        largest[34..40].copy_from_slice(&MAX_SECONDS.to_be_bytes()[2..]);
        largest[40..44].copy_from_slice(&999_999_999u32.to_be_bytes());
        assert_eq!(
            parse(&largest).unwrap().1,
            Message::FollowUp {
                precise_origin_ns: MAX_SECONDS as i64 * 1_000_000_000 + 999_999_999
            }
        );
        // Past it, or nanoseconds of a second or more, is not.
        let mut seconds = bytes.clone();
        seconds[34..40].copy_from_slice(&[0xff; 6]);
        assert_eq!(parse(&seconds), Err(PtpError::TimestampOutOfRange));
        let mut nanos = bytes;
        nanos[40..44].copy_from_slice(&1_000_000_000u32.to_be_bytes());
        assert_eq!(parse(&nanos), Err(PtpError::TimestampOutOfRange));
    }

    #[test]
    fn an_unused_timestamp_out_of_range_does_not_hide_the_message() {
        let announce = Announce {
            origin_ns: 0,
            utc_offset: 37,
            priority1: 100,
            clock_class: 248,
            clock_accuracy: 0xfe,
            variance: 0xffff,
            priority2: 128,
            grandmaster: ClockIdentity([1; 8]),
            steps_removed: 0,
            time_source: 0xa0,
        };
        let cases = [
            (header(ANNOUNCE), Message::Announce(announce)),
            (header(DELAY_REQ), Message::DelayReq { origin_ns: 0 }),
            // A two-step Sync's own timestamp is not used either.
            (header(SYNC), Message::Sync { origin_ns: 0 }),
        ];
        for (header, message) in cases {
            let mut bytes = write(&header, &message).unwrap();
            bytes[34..40].copy_from_slice(&[0xff; 6]);
            assert_eq!(parse(&bytes), Ok((header, message)), "{message:?}");
        }
        // A one-step Sync's timestamp is its time: out of range, rejected.
        let mut one_step = header(SYNC);
        one_step.flags = 0;
        let mut bytes = write(&one_step, &Message::Sync { origin_ns: 0 }).unwrap();
        bytes[34..40].copy_from_slice(&[0xff; 6]);
        assert_eq!(parse(&bytes), Err(PtpError::TimestampOutOfRange));
    }

    #[test]
    fn a_clock_identity_comes_from_a_hardware_address() {
        let identity = ClockIdentity::from_mac([0x00, 0x1d, 0xc1, 0x12, 0x34, 0x56]);
        assert_eq!(identity.to_string(), "00-1D-C1-FF-FE-12-34-56");
        assert_eq!(
            ClockIdentity::parse("00:1d:c1:ff:fe:12:34:56"),
            Some(identity)
        );
    }

    #[test]
    fn every_message_round_trips() {
        let announce = Announce {
            origin_ns: 0,
            utc_offset: 37,
            priority1: 127,
            clock_class: 248,
            clock_accuracy: 0xfe,
            variance: 0xffff,
            priority2: 128,
            grandmaster: ClockIdentity([1, 2, 3, 4, 5, 6, 7, 8]),
            steps_removed: 1,
            time_source: 0xa0,
        };
        let cases = [
            (SYNC, Message::Sync { origin_ns: NOW_NS }),
            (DELAY_REQ, Message::DelayReq { origin_ns: 0 }),
            (
                FOLLOW_UP,
                Message::FollowUp {
                    precise_origin_ns: NOW_NS,
                },
            ),
            (
                DELAY_RESP,
                Message::DelayResp {
                    receive_ns: NOW_NS,
                    requesting: header(0).source,
                },
            ),
            (ANNOUNCE, Message::Announce(announce)),
            (PDELAY_REQ, Message::PdelayReq { origin_ns: NOW_NS }),
            (
                PDELAY_RESP,
                Message::PdelayResp {
                    request_receipt_ns: NOW_NS,
                    requesting: header(0).source,
                },
            ),
            (
                PDELAY_RESP_FOLLOW_UP,
                Message::PdelayRespFollowUp {
                    response_origin_ns: NOW_NS + 1,
                    requesting: header(0).source,
                },
            ),
        ];
        for (message_type, message) in cases {
            let bytes = write(&header(message_type), &message).unwrap();
            let (h, m) = parse(&bytes).unwrap();
            assert_eq!(h, header(message_type));
            assert_eq!(m, message);
            assert_eq!(h.correction_ns(), 1234);
            assert!(h.two_step());
        }
    }

    #[test]
    fn sync_layout_matches_the_standard() {
        let bytes = write(
            &header(SYNC),
            &Message::Sync {
                origin_ns: 5_000_000_007,
            },
        )
        .unwrap();
        assert_eq!(bytes.len(), 44);
        assert_eq!(
            &bytes[..8],
            &[0x00, 0x02, 0x00, 0x2c, 0x00, 0x00, 0x02, 0x00]
        );
        assert_eq!(
            &bytes[20..30],
            &[0x00, 0x1d, 0xc1, 0xff, 0xfe, 0x12, 0x34, 0x56, 0, 1]
        );
        assert_eq!(&bytes[30..34], &[0xbe, 0xef, 0x00, 0xfd]);
        assert_eq!(&bytes[34..], &[0, 0, 0, 0, 0, 5, 0, 0, 0, 7]);
    }

    /// IEEE 1588-2008 Tables 29 to 31 (13.9 to 13.11): each peer delay
    /// message is 54 octets, controlField 5 (Table 23), the timestamp at
    /// 34 and the requesting port at 44 (the Pdelay_Req's 10 there
    /// reserved, zero).
    #[test]
    fn peer_delay_layouts_match_the_standard() {
        let requester = PortIdentity {
            clock: ClockIdentity([0x02, 0, 0, 0xff, 0xfe, 0x12, 0x34, 0x56]),
            port: 7,
        };
        let cases = [
            (
                Message::PdelayReq {
                    origin_ns: 5_000_000_007,
                },
                0x02,
                [0u8; 10],
            ),
            (
                Message::PdelayResp {
                    request_receipt_ns: 5_000_000_007,
                    requesting: requester,
                },
                0x03,
                [0x02, 0, 0, 0xff, 0xfe, 0x12, 0x34, 0x56, 0, 7],
            ),
            (
                Message::PdelayRespFollowUp {
                    response_origin_ns: 5_000_000_007,
                    requesting: requester,
                },
                0x0a,
                [0x02, 0, 0, 0xff, 0xfe, 0x12, 0x34, 0x56, 0, 7],
            ),
        ];
        for (message, kind, tail) in cases {
            let bytes = write(&header(kind), &message).unwrap();
            assert_eq!(bytes.len(), 54, "{message:?}");
            assert_eq!(bytes[0], kind);
            assert_eq!(&bytes[2..4], &[0, 54]);
            assert_eq!(bytes[32], 5, "controlField");
            assert_eq!(&bytes[34..44], &[0, 0, 0, 0, 0, 5, 0, 0, 0, 7]);
            assert_eq!(&bytes[44..54], &tail);
            assert_eq!(parse(&bytes), Ok((header(kind), message)));
            // 44 octets (no requesting port, or no reserved field) is short.
            let mut short = bytes[..44].to_vec();
            short[2..4].copy_from_slice(&44u16.to_be_bytes());
            assert_eq!(parse(&short), Err(PtpError::Truncated), "{message:?}");
        }
        // The answers' timestamps are used: out of range, refused. The
        // request's is not: it reads as 0.
        for kind in [PDELAY_RESP, PDELAY_RESP_FOLLOW_UP] {
            let message = match kind {
                PDELAY_RESP => Message::PdelayResp {
                    request_receipt_ns: 0,
                    requesting: requester,
                },
                _ => Message::PdelayRespFollowUp {
                    response_origin_ns: 0,
                    requesting: requester,
                },
            };
            let mut bytes = write(&header(kind), &message).unwrap();
            bytes[40..44].copy_from_slice(&1_000_000_000u32.to_be_bytes());
            assert_eq!(parse(&bytes), Err(PtpError::TimestampOutOfRange));
        }
        let mut bytes = write(&header(PDELAY_REQ), &Message::PdelayReq { origin_ns: 0 }).unwrap();
        bytes[34..40].copy_from_slice(&[0xff; 6]);
        assert_eq!(
            parse(&bytes).unwrap().1,
            Message::PdelayReq { origin_ns: 0 }
        );
    }

    #[test]
    fn rejects_version_one_and_short_input() {
        let mut bytes = write(&header(SYNC), &Message::Sync { origin_ns: 0 }).unwrap();
        assert_eq!(parse(&bytes[..43]), Err(PtpError::Truncated));
        assert_eq!(parse(&bytes[..20]), Err(PtpError::Truncated));
        bytes[1] = 1;
        assert_eq!(parse(&bytes), Err(PtpError::UnsupportedVersion(1)));
    }

    #[test]
    fn any_minor_version_of_version_two_is_read() {
        // Octet 1 holds minorVersionPTP in its high four bits (reserved
        // in IEEE 1588-2008, 1 in 1588-2019): any value reads as version 2.
        let bytes = write(&header(SYNC), &Message::Sync { origin_ns: 0 }).unwrap();
        assert_eq!(bytes[1], 0x02);
        for minor in 0..16u8 {
            let mut with_minor = bytes.clone();
            with_minor[1] = minor << 4 | 2;
            assert_eq!(parse(&with_minor), parse(&bytes), "minor {minor}");
        }
        // Another versionPTP is not, whatever the minor.
        for octet in [0x01, 0x11, 0x03, 0x13, 0x00] {
            let mut other = bytes.clone();
            other[1] = octet;
            assert_eq!(
                parse(&other),
                Err(PtpError::UnsupportedVersion(octet & 0x0f))
            );
        }
    }

    #[test]
    fn unknown_types_parse_as_other() {
        let mut bytes = write(&header(SYNC), &Message::Sync { origin_ns: 0 }).unwrap();
        bytes[0] = 0x0c; // signalling
        assert_eq!(parse(&bytes).unwrap().1, Message::Other);
    }

    #[test]
    fn clock_identity_text() {
        let id = ClockIdentity([0x00, 0x1d, 0xc1, 0xff, 0xfe, 0x12, 0x34, 0x56]);
        assert_eq!(id.to_string(), "00-1D-C1-FF-FE-12-34-56");
        assert_eq!(ClockIdentity::parse("00-1d-c1-ff-fe-12-34-56"), Some(id));
        assert_eq!(ClockIdentity::parse("00-1D-C1-FF-FE-12-34"), None);
        assert_eq!(ClockIdentity::parse("00-1D-C1-FF-FE-12-34-56-78"), None);
    }
}
