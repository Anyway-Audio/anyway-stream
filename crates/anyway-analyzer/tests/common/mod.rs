// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Builds captures for the tests: frames with times, written as a pcap
//! or pcapng file's bytes. Addresses are documentation addresses (RFC
//! 5737) and groups of 239/8; PTP is in domain 110.

#![allow(dead_code)]

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use anyway_analyzer::FrameBuilder;
use anyway_stream_proto::pcm::Encoding;
use anyway_stream_proto::ptp::{
    self, Announce, ClockIdentity, Header, Message, PortIdentity, FLAG_TWO_STEP,
};
use anyway_stream_proto::rtp::RtpHeader;
use anyway_stream_proto::sap;
use anyway_stream_proto::sdp::{RefClock, StreamInfo};

pub const DOMAIN: u8 = 110;
pub const SENDER: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 10);
pub const GROUP: Ipv4Addr = Ipv4Addr::new(239, 69, 1, 1);
pub const LEADER_ADDRESS: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);
pub const FOLLOWER_ADDRESS: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 20);
pub const MS: i64 = 1_000_000;
pub const SECOND: i64 = 1_000_000_000;
/// The capture begins here on its own clock: 2026-12-22 00:00:00 UTC.
pub const START: i64 = 1_797_897_600 * SECOND;

pub const FLAG_UTC_OFFSET_VALID: u16 = 0x0004;
pub const FLAG_PTP_TIMESCALE: u16 = 0x0008;
pub const FLAG_TIME_TRACEABLE: u16 = 0x0010;
pub const FLAG_FREQUENCY_TRACEABLE: u16 = 0x0020;

pub fn clock(last: u8) -> ClockIdentity {
    ClockIdentity([0x02, 0, 0, 0xff, 0xfe, 0, 0, last])
}

pub fn port(last: u8) -> PortIdentity {
    PortIdentity {
        clock: clock(last),
        port: 1,
    }
}

/// Frames with the times they were seen.
#[derive(Default, Clone)]
pub struct Capture {
    pub frames: Vec<(i64, Vec<u8>)>,
    /// Write the frames in the order they were put, not by their times:
    /// for a capture whose clock stepped back.
    pub as_put: bool,
}

impl Capture {
    pub fn udp(
        &mut self,
        time_ns: i64,
        source: impl Into<IpAddr>,
        destination: impl Into<IpAddr>,
        port: u16,
        dscp: u8,
        payload: &[u8],
    ) {
        let frame = FrameBuilder {
            source: source.into(),
            destination: destination.into(),
            source_port: port,
            destination_port: port,
            dscp,
            ttl: 16,
            vlan: None,
        }
        .ethernet(payload);
        self.frames.push((time_ns, frame));
    }

    fn sorted(&self) -> Vec<(i64, Vec<u8>)> {
        let mut frames = self.frames.clone();
        if !self.as_put {
            frames.sort_by_key(|(t, _)| *t);
        }
        frames
    }

    /// A pcap file with nanosecond times, little-endian, Ethernet.
    pub fn pcap(&self) -> Vec<u8> {
        self.pcap_with(0xa1b2_3c4d, 1)
    }

    /// A pcap file with the magic (microseconds: 0xa1b2c3d4) and link type given.
    pub fn pcap_with(&self, magic: u32, link: u32) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&magic.to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&4u16.to_le_bytes());
        out.extend_from_slice(&[0; 8]);
        out.extend_from_slice(&262_144u32.to_le_bytes());
        out.extend_from_slice(&link.to_le_bytes());
        let per_second = if magic == 0xa1b2_3c4d { 1 } else { 1000 };
        for (time, frame) in self.sorted() {
            out.extend_from_slice(&((time / SECOND) as u32).to_le_bytes());
            out.extend_from_slice(&((time % SECOND / per_second) as u32).to_le_bytes());
            out.extend_from_slice(&(frame.len() as u32).to_le_bytes());
            out.extend_from_slice(&(frame.len() as u32).to_le_bytes());
            out.extend_from_slice(&frame);
        }
        out
    }

    /// A pcapng file: one section, one Ethernet interface with
    /// nanosecond times, an enhanced packet block for each frame.
    pub fn pcapng(&self) -> Vec<u8> {
        fn block(out: &mut Vec<u8>, kind: u32, body: &[u8]) {
            let padded = body.len().div_ceil(4) * 4;
            let total = (12 + padded) as u32;
            out.extend_from_slice(&kind.to_le_bytes());
            out.extend_from_slice(&total.to_le_bytes());
            out.extend_from_slice(body);
            out.resize(out.len() + padded - body.len(), 0);
            out.extend_from_slice(&total.to_le_bytes());
        }
        let mut out = Vec::new();
        let mut section = Vec::new();
        section.extend_from_slice(&0x1a2b_3c4du32.to_le_bytes());
        section.extend_from_slice(&1u16.to_le_bytes());
        section.extend_from_slice(&0u16.to_le_bytes());
        section.extend_from_slice(&u64::MAX.to_le_bytes());
        block(&mut out, 0x0a0d_0d0a, &section);
        let mut interface = Vec::new();
        interface.extend_from_slice(&1u16.to_le_bytes());
        interface.extend_from_slice(&0u16.to_le_bytes());
        interface.extend_from_slice(&0u32.to_le_bytes());
        // if_tsresol (option 9): 10^-9.
        interface.extend_from_slice(&9u16.to_le_bytes());
        interface.extend_from_slice(&1u16.to_le_bytes());
        interface.extend_from_slice(&[9, 0, 0, 0]);
        interface.extend_from_slice(&[0; 4]);
        block(&mut out, 1, &interface);
        for (time, frame) in self.sorted() {
            let mut packet = Vec::new();
            packet.extend_from_slice(&0u32.to_le_bytes());
            packet.extend_from_slice(&((time as u64 >> 32) as u32).to_le_bytes());
            packet.extend_from_slice(&(time as u32).to_le_bytes());
            packet.extend_from_slice(&(frame.len() as u32).to_le_bytes());
            packet.extend_from_slice(&(frame.len() as u32).to_le_bytes());
            packet.extend_from_slice(&frame);
            block(&mut out, 6, &packet);
        }
        out
    }
}

/// The IPv4 address `address` is: a description names no other kind.
pub fn v4(address: IpAddr) -> Ipv4Addr {
    match address {
        IpAddr::V4(a) => a,
        IpAddr::V6(_) => panic!("a description names IPv4 addresses only"),
    }
}

/// An RTP audio stream to put in a capture.
#[derive(Clone)]
pub struct Rtp {
    pub source: IpAddr,
    pub destination: IpAddr,
    pub port: u16,
    pub ssrc: u32,
    pub payload_type: u8,
    pub rate: u32,
    pub frames: u32,
    pub channels: u32,
    pub bytes_per_sample: u32,
    pub dscp: u8,
    /// The sequence number and the RTP timestamp of packet 0.
    pub first_sequence: u16,
    pub first_timestamp: u32,
    /// The byte every sample is made of.
    pub fill: u8,
}

impl Default for Rtp {
    fn default() -> Self {
        Rtp {
            source: SENDER.into(),
            destination: GROUP.into(),
            port: 5004,
            ssrc: 0x1234_5678,
            payload_type: 97,
            rate: 48_000,
            frames: 48,
            channels: 2,
            bytes_per_sample: 3,
            dscp: 34,
            first_sequence: 65_000,
            first_timestamp: 0,
            fill: 0,
        }
    }
}

impl Rtp {
    pub fn packet_time_ns(&self) -> i64 {
        i64::from(self.frames) * SECOND / i64::from(self.rate)
    }

    /// The bytes of packet `n`.
    pub fn bytes(&self, n: u32) -> Vec<u8> {
        let len = (self.frames * self.channels * self.bytes_per_sample) as usize;
        let mut out = vec![self.fill; 12 + len];
        RtpHeader {
            marker: false,
            payload_type: self.payload_type,
            sequence: self.first_sequence.wrapping_add(n as u16),
            timestamp: self
                .first_timestamp
                .wrapping_add(n.wrapping_mul(self.frames)),
            ssrc: self.ssrc,
        }
        .write(&mut out);
        out
    }

    /// Puts packet `n` in `capture`, seen at `time_ns`.
    pub fn put(&self, capture: &mut Capture, n: u32, time_ns: i64) {
        capture.udp(
            time_ns,
            self.source,
            self.destination,
            self.port,
            self.dscp,
            &self.bytes(n),
        );
    }

    /// Puts `count` packets, one each packet time from `start_ns`, each
    /// seen `late(n)` nanoseconds after its time; `None` leaves one out.
    pub fn run(
        &self,
        capture: &mut Capture,
        start_ns: i64,
        count: u32,
        late: impl Fn(u32) -> Option<i64>,
    ) {
        for n in 0..count {
            if let Some(late) = late(n) {
                self.put(
                    capture,
                    n,
                    start_ns + i64::from(n) * self.packet_time_ns() + late,
                );
            }
        }
    }

    /// The RTP timestamp of the PTP time `ptp_ns`, with no media clock
    /// offset.
    pub fn timestamp_at(&self, ptp_ns: i64) -> u32 {
        ((i128::from(ptp_ns) * i128::from(self.rate) / 1_000_000_000) & 0xffff_ffff) as u32
    }

    /// What a description of this stream says.
    pub fn info(&self) -> StreamInfo {
        StreamInfo {
            name: "Test stream".into(),
            origin: v4(self.source),
            session_id: 1,
            session_version: 1,
            destination: v4(self.destination),
            port: self.port,
            ttl: 32,
            payload_type: self.payload_type,
            encoding: match self.bytes_per_sample {
                2 => Encoding::L16,
                _ => Encoding::L24,
            },
            sample_rate: self.rate,
            channels: self.channels as u16,
            frames_per_packet: self.frames,
            ref_clock: RefClock::Ptp {
                grandmaster: clock(1),
                domain: DOMAIN,
            },
            media_clock_offset: Some(0),
            source: Some(v4(self.source)),
        }
    }
}

/// Puts a SAP announcement of `sdp` in `capture`.
pub fn announce(capture: &mut Capture, time_ns: i64, origin: impl Into<IpAddr>, sdp: &str) {
    let origin = v4(origin.into());
    let packet = sap::write(false, sap::id_hash(sdp), origin, sdp);
    capture.udp(time_ns, origin, sap::MULTICAST, sap::PORT, 0, &packet);
}

/// A follower's address over IPv6 (the documentation prefix, RFC 3849).
pub const FOLLOWER_ADDRESS_V6: Ipv6Addr = Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0x20);

/// The PTP primary multicast group of `sender`'s address family: for
/// IPv6, FF0E::181 (IEEE 1588-2019 Annex D; global scope).
pub fn ptp_group(sender: IpAddr) -> IpAddr {
    match sender {
        IpAddr::V4(_) => ptp::MULTICAST.into(),
        IpAddr::V6(_) => Ipv6Addr::new(0xff0e, 0, 0, 0, 0, 0, 0, 0x181).into(),
    }
}

/// A PTP leader to put in a capture.
#[derive(Clone)]
pub struct Leader {
    pub port: PortIdentity,
    pub address: IpAddr,
    pub domain: u8,
    pub log_announce: i8,
    pub log_sync: i8,
    pub grandmaster: ClockIdentity,
    pub clock_class: u8,
    pub clock_accuracy: u8,
    pub flags: u16,
    /// The capture clock less this leader's time.
    pub capture_minus_ptp_ns: i64,
    /// The delay from the leader to the capture point and back.
    pub path_ns: i64,
    pub dscp: u8,
}

impl Default for Leader {
    fn default() -> Self {
        Leader {
            port: port(1),
            address: LEADER_ADDRESS.into(),
            domain: DOMAIN,
            log_announce: 1,
            log_sync: -3,
            grandmaster: clock(1),
            clock_class: 6,
            clock_accuracy: 0x21,
            flags: FLAG_UTC_OFFSET_VALID
                | FLAG_PTP_TIMESCALE
                | FLAG_TIME_TRACEABLE
                | FLAG_FREQUENCY_TRACEABLE,
            capture_minus_ptp_ns: 0,
            path_ns: 100_000,
            dscp: 46,
        }
    }
}

impl Leader {
    fn header(&self, flags: u16, sequence_id: u16, log_interval: i8) -> Header {
        Header {
            message_type: 0,
            domain: self.domain,
            flags,
            correction: 0,
            source: self.port,
            sequence_id,
            log_interval,
        }
    }

    fn send(&self, capture: &mut Capture, time_ns: i64, event: bool, header: &Header, m: &Message) {
        let (port, dscp) = if event {
            (ptp::EVENT_PORT, self.dscp)
        } else {
            (ptp::GENERAL_PORT, self.dscp)
        };
        let bytes = ptp::write(header, m).expect("a message with a body");
        capture.udp(
            time_ns,
            self.address,
            ptp_group(self.address),
            port,
            dscp,
            &bytes,
        );
    }

    pub fn announce(&self, capture: &mut Capture, capture_ns: i64, sequence_id: u16) {
        let message = Message::Announce(Announce {
            origin_ns: 0,
            utc_offset: 37,
            priority1: 128,
            clock_class: self.clock_class,
            clock_accuracy: self.clock_accuracy,
            variance: 0x4e5d,
            priority2: 128,
            grandmaster: self.grandmaster,
            steps_removed: 0,
            time_source: 0x20,
        });
        let header = self.header(self.flags, sequence_id, self.log_announce);
        self.send(capture, capture_ns, false, &header, &message);
    }

    /// A two-step Sync that left the leader at the capture time
    /// `sent_ns` and is seen one path delay later, with its Follow_Up.
    pub fn sync(&self, capture: &mut Capture, sent_ns: i64, sequence_id: u16) {
        let seen = sent_ns + self.path_ns;
        let header = self.header(FLAG_TWO_STEP, sequence_id, self.log_sync);
        self.send(
            capture,
            seen,
            true,
            &header,
            &Message::Sync { origin_ns: 0 },
        );
        let precise = Message::FollowUp {
            precise_origin_ns: sent_ns - self.capture_minus_ptp_ns,
        };
        let header = self.header(0, sequence_id, self.log_sync);
        self.send(capture, seen + 20_000, false, &header, &precise);
    }

    /// A Delay_Req of `follower` seen at the capture time `seen_ns`, and
    /// (when `answered`) the leader's Delay_Resp.
    pub fn delay(
        &self,
        capture: &mut Capture,
        seen_ns: i64,
        follower: PortIdentity,
        sequence_id: u16,
        answered: bool,
    ) {
        let request = Header {
            message_type: 0,
            domain: self.domain,
            flags: 0,
            correction: 0,
            source: follower,
            sequence_id,
            log_interval: 0x7f,
        };
        let bytes = ptp::write(&request, &Message::DelayReq { origin_ns: 0 }).expect("a body");
        let from: IpAddr = match self.address {
            IpAddr::V4(_) => FOLLOWER_ADDRESS.into(),
            IpAddr::V6(_) => FOLLOWER_ADDRESS_V6.into(),
        };
        capture.udp(
            seen_ns,
            from,
            ptp_group(self.address),
            ptp::EVENT_PORT,
            46,
            &bytes,
        );
        if answered {
            let response = Message::DelayResp {
                receive_ns: seen_ns + self.path_ns - self.capture_minus_ptp_ns,
                requesting: follower,
            };
            let header = self.header(0, sequence_id, 0);
            self.send(
                capture,
                seen_ns + 2 * self.path_ns,
                false,
                &header,
                &response,
            );
        }
    }

    /// Announces, Syncs and answered Delay_Reqs at this leader's stated
    /// intervals from `start_ns` for `duration_ns`.
    pub fn run(&self, capture: &mut Capture, start_ns: i64, duration_ns: i64) {
        self.run_numbered(capture, start_ns, duration_ns, 0);
    }

    /// As [`Leader::run`], the sequence numbers from `first`.
    pub fn run_numbered(&self, capture: &mut Capture, start_ns: i64, duration_ns: i64, first: u16) {
        let interval = |log: i8| (SECOND as f64 * 2f64.powi(i32::from(log))) as i64;
        let mut n = first;
        let mut t = start_ns;
        while t < start_ns + duration_ns {
            self.announce(capture, t, n);
            n = n.wrapping_add(1);
            t += interval(self.log_announce);
        }
        let mut n = first;
        let mut t = start_ns + 10 * MS;
        while t < start_ns + duration_ns {
            self.sync(capture, t, n);
            n = n.wrapping_add(1);
            t += interval(self.log_sync);
        }
        let mut n = first;
        let mut t = start_ns + 50 * MS;
        while t < start_ns + duration_ns {
            self.delay(capture, t, port(0x20), n, true);
            n = n.wrapping_add(1);
            t += SECOND;
        }
    }
}
