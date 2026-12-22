// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Measures AES67 and SMPTE ST 2110-30/-31 audio streams, and the PTP
//! beside them, from packets: a capture file's, or ones a program hands
//! over as they come. No I/O: no sockets, no files, no clock but the
//! times given with the packets.
//!
//! An [`Analyzer`] takes frames ([`Analyzer::frame`]) or UDP datagrams
//! ([`Analyzer::datagram`]) in the order they were seen, and session
//! descriptions ([`Analyzer::describe`]; SAP announcements among the
//! packets are read too). [`Analyzer::report`] gives a [`Report`] at any
//! point: plain types that serialise with serde, and print as text
//! (`Display`). Every check is a [`Verdict`] that names its clause;
//! `docs/design/analyzer.md` in the repository lists them.
//!
//! With the `pcap` feature (on by default), `analyze_capture` reads a
//! whole pcap or pcapng file's bytes.
//!
//! ```
//! use anyway_analyzer::{Analyzer, Options};
//!
//! let mut analyzer = Analyzer::new(Options::default());
//! // analyzer.frame(link_type, time_ns, &frame) for each captured frame
//! let report = analyzer.report();
//! assert!(report.streams.is_empty());
//! println!("{report}");
//! ```
//!
//! What it measures of a stream: packet time and the intervals between
//! arrivals with a histogram, loss, reordering and duplicates, the
//! time-stamped delay factor (EBU Tech 3337) and the sender timing class
//! of AES67-2023 clause 7.5, the RTP timestamps against PTP time, DSCP,
//! TTL and datagram size, the description against the wire, and the skew
//! between the two legs of an ST 2022-7 pair. Of PTP: each domain's
//! leader and its clock quality, a guess at the profile, message
//! intervals, changes of leader, steps of its time, the path delay, and
//! the checks Anyway Route's PTP alarms make.

#![no_std]
#![deny(missing_docs)]

extern crate alloc;
#[cfg(feature = "std")]
extern crate std;

use alloc::collections::{BTreeMap, VecDeque};
#[allow(unused_imports)]
use alloc::{
    boxed::Box,
    format,
    string::{String, ToString},
    vec,
    vec::Vec,
};
use core::net::IpAddr;

use anyway_stream_proto::rtp::RtpPacket;
use anyway_stream_proto::sap::{self, SapPacket};
use anyway_stream_proto::sdp::{Sdp, SdpError};
use anyway_stream_proto::{ptp as wire_ptp, sdp};

#[cfg(feature = "pcap")]
mod capture;
mod checks;
mod frame;
pub mod ptp;
mod redundant;
mod report;
mod sequence;
mod stats;
mod stream;
mod verdict;

#[cfg(feature = "pcap")]
pub use capture::{analyze_capture, read_capture, CaptureError};
pub use checks::{
    st2110_30_levels, AES67_MAX_PAYLOAD, DSCP_MEDIA, LATENCY_AHEAD_NS, LATENCY_BEHIND_NS,
};
pub use frame::{Datagram, FrameBuilder, LinkType};
pub use ptp::PtpDomainReport;
pub use report::{
    CaptureReport, DescriptionReport, FormatGuess, Leg, RedundantReport, ReferenceKind, Report,
    SenderTiming, StreamReport, TimeReference, SCHEMA,
};
pub use sequence::SequenceReport;
pub use stats::{Counted, Histogram, Spread, INTERVAL_EDGES_NS};
pub use stream::{Measures, RateFrom, TsDfReport, BACKWARD_NS, BREAK_NS, KNOWN_RATES};
pub use verdict::{worst, Level, Verdict, OWN_BOUNDS};

use checks::Described;
use frame::Skipped;
use redundant::Pair;
use stream::{Key, Stream};

/// Flows followed at once, streams and flows not yet shown to be streams.
///
/// With [`PAIRS_MAX`], [`PENDING_TOTAL`] and [`DESCRIPTIONS_MAX`] this
/// bounds the memory an [`Analyzer`] takes whatever it is given: a
/// stream takes about 9 kB once it has run for ten minutes, a leg of a
/// pair 131 kB more, so about 110 MB at the very most (4096 streams,
/// 256 pairs), and a few megabytes for a capture of a few streams.
pub const FLOWS_MAX: usize = 4096;
/// The latest time a packet is taken to have been seen at (2^62 ns, the
/// year 2116); a later one, or one before 0, is taken as the bound, so
/// that no difference of two times overflows.
pub const TIME_MAX_NS: i64 = 1 << 62;
/// How often, in its own packets, a stream that is not a leg of a pair
/// is held against the other streams with its synchronisation source.
const PAIR_EVERY: u64 = 64;
/// Redundant pairs followed: each leg of one keeps 4096 packets' times
/// (131 kB) to match the other leg's against.
pub const PAIRS_MAX: usize = 256;
/// Packets that may wait, over all streams together, for their stream's
/// rate to be named from the wire (16 bytes each).
pub const PENDING_TOTAL: usize = 1 << 16;
/// Session descriptions kept.
pub const DESCRIPTIONS_MAX: usize = 4096;

/// What the capture's timestamps are, when no PTP in the capture says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum CaptureClock {
    /// Not known: RTP timestamps are held against PTP time only when
    /// the capture holds a leader's Syncs.
    #[default]
    Unknown,
    /// UTC, as a system clock set by NTP or by PTP gives a capture: PTP
    /// time is ahead of it by [`Options::utc_offset_s`].
    Utc,
    /// PTP time itself (a capture stamped by a PTP hardware clock).
    Ptp,
}

/// How to analyze.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Options {
    /// What the capture's timestamps are.
    pub capture_clock: CaptureClock,
    /// PTP time less UTC, in seconds, for [`CaptureClock::Utc`]: 37
    /// since 2017.
    pub utc_offset_s: i16,
    /// The PTP domain to hold RTP timestamps against, for streams whose
    /// description names none: by default the domain with the most Syncs.
    pub ptp_domain: Option<u8>,
    /// The packets a flow with no description must show, nearly all in
    /// order, to be reported as a stream.
    pub least_packets: u32,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            capture_clock: CaptureClock::Unknown,
            utc_offset_s: 37,
            ptp_domain: None,
            least_packets: 8,
        }
    }
}

/// Takes packets and gives a [`Report`].
#[derive(Debug, Clone)]
pub struct Analyzer {
    options: Options,
    capture: CaptureReport,
    streams: BTreeMap<Key, Stream>,
    /// The streams' keys in the order first seen.
    order: Vec<Key>,
    descriptions: Vec<Described>,
    /// Which description is for a destination address and port.
    described: BTreeMap<(IpAddr, u16), usize>,
    ptp: ptp::Ptp,
    pairs: Vec<Pair>,
    /// The flows not yet shown to be streams, the oldest first: the
    /// first of them makes room when the table is full.
    unconfirmed: VecDeque<Key>,
    /// Packets of the flows dropped to make room.
    evicted_packets: u64,
    /// How many more packets may wait, over all streams, for their
    /// stream's rate to be named ([`PENDING_TOTAL`]).
    pending_left: usize,
}

impl Analyzer {
    /// An analyzer that has seen nothing.
    pub fn new(options: Options) -> Analyzer {
        Analyzer {
            options,
            capture: CaptureReport::default(),
            streams: BTreeMap::new(),
            order: Vec::new(),
            descriptions: Vec::new(),
            described: BTreeMap::new(),
            ptp: ptp::Ptp::default(),
            pairs: Vec::new(),
            unconfirmed: VecDeque::new(),
            evicted_packets: 0,
            pending_left: PENDING_TOTAL,
        }
    }

    /// Drops the oldest flow that has not shown itself to be a stream,
    /// if there is one: junk must not keep a stream out of the table.
    fn make_room(&mut self) -> bool {
        while let Some(key) = self.unconfirmed.pop_front() {
            if self.streams.get(&key).is_some_and(|s| !s.confirmed) {
                let dropped = self.streams.remove(&key).expect("just found");
                self.pending_left += dropped.pending_len();
                self.evicted_packets += dropped.packets;
                self.capture.flows_evicted += 1;
                return true;
            }
        }
        false
    }

    fn seen(&mut self, time_ns: i64) {
        if self.capture.frames == 0 {
            self.capture.first_ns = time_ns;
        }
        self.capture.frames += 1;
        self.capture.last_ns = time_ns;
    }

    /// Takes one captured frame of link type `link`, seen at `time_ns`
    /// (nanoseconds on the capture's clock). Frames are to be given in
    /// the order they were seen.
    pub fn frame(&mut self, link: LinkType, time_ns: i64, frame: &[u8]) {
        let time_ns = time_ns.clamp(0, TIME_MAX_NS);
        match frame::decode(link, time_ns, frame) {
            Ok(datagram) => self.datagram(&datagram),
            Err(skipped) => {
                self.seen(time_ns);
                match skipped {
                    Skipped::NotIp => self.capture.not_ip += 1,
                    Skipped::NotUdp => self.capture.not_udp += 1,
                    Skipped::Fragment => self.capture.fragments += 1,
                    Skipped::Truncated => self.capture.truncated += 1,
                }
            }
        }
    }

    /// Counts a frame whose link type is not one of [`LinkType`]'s.
    pub fn unknown_link(&mut self, time_ns: i64) {
        self.seen(time_ns.clamp(0, TIME_MAX_NS));
        self.capture.unknown_link += 1;
    }

    /// Notes that the capture the frames came from broke off part way:
    /// the report says so ([`CaptureReport::cut_short`]).
    pub fn cut_short(&mut self) {
        self.capture.cut_short = true;
    }

    /// How many frames have been given.
    pub fn frames(&self) -> u64 {
        self.capture.frames
    }

    /// Takes one UDP datagram: what a program that receives the traffic
    /// itself has, with no capture.
    pub fn datagram(&mut self, datagram: &Datagram<'_>) {
        let datagram = &Datagram {
            time_ns: datagram.time_ns.clamp(0, TIME_MAX_NS),
            ..*datagram
        };
        self.seen(datagram.time_ns);
        self.capture.datagrams += 1;
        self.capture.ipv6 += u64::from(datagram.destination.is_ipv6());
        let port = datagram.destination_port;
        if port == wire_ptp::EVENT_PORT || port == wire_ptp::GENERAL_PORT {
            self.ptp.datagram(datagram);
            return;
        }
        if port == sap::PORT {
            if let Ok(packet) = SapPacket::parse(datagram.payload) {
                self.capture.sap += 1;
                let is_sdp = packet.payload_type.is_none_or(|t| t == "application/sdp");
                if !packet.deletion && is_sdp {
                    // An announcement that does not read is not a stream's
                    // description; nothing is held against it, and it
                    // is counted.
                    let _ = self.describe_from(packet.payload, "sap");
                }
            } else {
                self.capture.other_udp += 1;
            }
            return;
        }
        self.rtp(datagram);
    }

    fn rtp(&mut self, datagram: &Datagram<'_>) {
        let described = self
            .described
            .get(&(datagram.destination, datagram.destination_port))
            .map(|i| self.descriptions[*i].info.sample_rate);
        let packet = match RtpPacket::parse(datagram.payload) {
            // 72 to 76 with the marker bit are RTCP's packet types 200
            // to 204 (RFC 5761 clause 4).
            Ok(p) if described.is_some() || !(72..=76).contains(&p.header.payload_type) => p,
            _ => {
                self.capture.other_udp += 1;
                return;
            }
        };
        let key = Key {
            destination: datagram.destination,
            port: datagram.destination_port,
            source: datagram.source,
            ssrc: packet.header.ssrc,
        };
        if !self.streams.contains_key(&key) {
            if self.streams.len() >= FLOWS_MAX && !self.make_room() {
                self.capture.flows_not_followed += 1;
                return;
            }
            self.streams.insert(key, Stream::new(key, datagram));
            self.unconfirmed.push_back(key);
        }
        let stream = self.streams.get_mut(&key).expect("just entered");
        let taken = stream.packet(
            datagram,
            &packet.header,
            packet.payload.len(),
            described,
            stream::payload_hash(packet.payload),
            &mut self.pending_left,
        );
        match stream.pair {
            Some(pair) => self.pairs[pair].packet(&mut self.streams, key, &taken, datagram.time_ns),
            None => stream.keep(&taken, datagram.time_ns),
        }
        let newly = {
            let stream = &self.streams[&key];
            !stream.confirmed
                && (described.is_some() || stream.is_stream(u64::from(self.options.least_packets)))
        };
        if newly {
            self.streams.get_mut(&key).expect("just entered").confirmed = true;
            self.order.push(key);
        }
        // A stream that is not yet a leg is held against the others
        // when it is confirmed and every PAIR_EVERY packets after: its
        // twin may be confirmed later, or come further behind than the
        // packets kept of a stream alone.
        let stream = &self.streams[&key];
        if stream.confirmed
            && stream.pair.is_none()
            && (newly || stream.packets.is_multiple_of(PAIR_EVERY))
        {
            self.pair(key);
        }
    }

    /// Makes `key` a leg of a redundant pair if another stream carries
    /// the same packets to another address, port or from another source
    /// (ST 2022-7 clause 6: the RTP headers and payloads are the same).
    /// The synchronisation source alone does not say so: a device may
    /// give all its streams one.
    fn pair(&mut self, key: Key) {
        let mine = &self.streams[&key];
        let other = self.order.iter().copied().find(|k| {
            *k != key && k.ssrc == key.ssrc && {
                let s = &self.streams[k];
                s.confirmed && s.pair.is_none() && mine.same_packets(s)
            }
        });
        if let Some(other) = other.filter(|_| self.pairs.len() < PAIRS_MAX) {
            let index = self.pairs.len();
            for k in [other, key] {
                let s = self.streams.get_mut(&k).expect("a followed stream");
                s.pair = Some(index);
                s.widen();
            }
            self.pairs.push(Pair::new(other, key, &mut self.streams));
        }
    }

    /// Takes a session description (SDP text): its streams are held
    /// against the packets sent to their addresses and ports. Returns
    /// how many audio streams it describes.
    pub fn describe(&mut self, sdp_text: &str) -> Result<usize, SdpError> {
        self.describe_from(sdp_text, "given")
    }

    fn describe_from(&mut self, sdp_text: &str, from: &'static str) -> Result<usize, SdpError> {
        let parsed = Sdp::parse(sdp_text).inspect_err(|_| self.capture.descriptions_unread += 1)?;
        let streams: Vec<sdp::StreamInfo> = parsed.streams();
        for info in &streams {
            let described = Described {
                media_clock: parsed.attribute_of(info, "mediaclk").map(str::to_string),
                max_udp: parsed.format_parameters(info).max_udp_or_default(),
                info: info.clone(),
                from,
            };
            let at = (IpAddr::V4(info.destination), info.port);
            match self.described.get(&at) {
                // A description given by hand is not replaced by an
                // announcement; otherwise the newest stands.
                Some(i) if self.descriptions[*i].from == "given" && from == "sap" => {}
                Some(i) => self.descriptions[*i] = described,
                None if self.descriptions.len() < DESCRIPTIONS_MAX => {
                    self.described.insert(at, self.descriptions.len());
                    self.descriptions.push(described);
                }
                None => self.capture.descriptions_dropped += 1,
            }
        }
        Ok(streams.len())
    }

    /// What has been measured so far.
    pub fn report(&self) -> Report {
        let mut capture = self.capture;
        let mut streams = Vec::new();
        let mut matched = vec![false; self.descriptions.len()];
        let followed: u64 =
            self.evicted_packets + self.streams.values().map(|s| s.packets).sum::<u64>();
        for key in &self.order {
            let stream = &self.streams[key];
            capture.rtp += stream.packets;
            let described = self.described.get(&(key.destination, key.port)).map(|i| {
                matched[*i] = true;
                &self.descriptions[*i]
            });
            streams.push(checks::stream_report(
                stream.measures(),
                described,
                &self.ptp,
                &self.options,
            ));
        }
        capture.other_udp += followed - capture.rtp;
        let ptp = self.ptp.reports();
        capture.ptp = ptp
            .iter()
            .map(|d| {
                let m = &d.messages;
                m.announce
                    + m.sync
                    + m.follow_up
                    + m.delay_req
                    + m.delay_resp
                    + m.pdelay_req
                    + m.pdelay_resp
                    + m.pdelay_resp_follow_up
                    + m.signaling
                    + m.management
                    + m.other
            })
            .sum();
        capture.ptp_unreadable = self.ptp.unreadable;
        Report {
            schema: SCHEMA,
            worst: Level::NotMeasured,
            capture,
            streams,
            redundant: self.pairs.iter().map(Pair::report).collect(),
            ptp,
            descriptions_unmatched: self
                .descriptions
                .iter()
                .zip(&matched)
                .filter(|(_, m)| !**m)
                .map(|(d, _)| d.info.name.clone())
                .collect(),
        }
        .finish()
    }
}
