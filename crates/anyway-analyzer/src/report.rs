// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The report: plain types that serialise with serde, and their text.

#[allow(unused_imports)]
use alloc::{
    boxed::Box,
    format,
    string::{String, ToString},
    vec,
    vec::Vec,
};
use core::fmt;
use core::net::IpAddr;

use serde::{Deserialize, Serialize};

use crate::ptp::{ms, OffsetMethod, PtpDomainReport};
use crate::stats::{Counted, Spread};
use crate::stream::Measures;
use crate::verdict::{worst, Level, Verdict};

/// The version of the report's shape, raised when a field changes its
/// meaning or goes away (fields may be added without it).
pub const SCHEMA: u32 = 1;

/// What the frames given were.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct CaptureReport {
    /// Frames given ([`crate::Analyzer::frame`]) and datagrams given
    /// directly ([`crate::Analyzer::datagram`]).
    pub frames: u64,
    /// When the first was seen, in nanoseconds on the capture's clock.
    pub first_ns: i64,
    /// When the last was seen.
    pub last_ns: i64,
    /// UDP datagrams over IPv4 or IPv6 read from them.
    pub datagrams: u64,
    /// Of those datagrams, the ones over IPv6.
    #[serde(default)]
    pub ipv6: u64,
    /// Frames that were not IP.
    pub not_ip: u64,
    /// IP packets that were not UDP.
    pub not_udp: u64,
    /// Fragments of IP packets (not put back together).
    pub fragments: u64,
    /// Frames cut short or malformed.
    pub truncated: u64,
    /// Frames of a link type not read here.
    pub unknown_link: u64,
    /// RTP packets of the streams reported.
    pub rtp: u64,
    /// PTP messages read.
    pub ptp: u64,
    /// PTP messages on the PTP ports that could not be read.
    pub ptp_unreadable: u64,
    /// SAP announcements read.
    pub sap: u64,
    /// Other UDP datagrams, those of flows too short or too out of order
    /// to be taken as RTP streams among them.
    pub other_udp: u64,
    /// Datagrams of flows not followed because 4096 streams were
    /// already being followed.
    pub flows_not_followed: u64,
    /// Flows that had not shown themselves to be streams and were
    /// dropped to make room for newer ones (the table holds 4096): their
    /// datagrams are counted in `other_udp`.
    #[serde(default)]
    pub flows_evicted: u64,
    /// The capture file broke off part way (cut, or still being
    /// written): the report is of the frames before the break.
    #[serde(default)]
    pub cut_short: bool,
    /// Session descriptions, given or announced by SAP, that did not
    /// read as SDP: nothing is held against them.
    #[serde(default)]
    pub descriptions_unread: u64,
    /// Descriptions of streams left out because 4096 were already kept:
    /// a stream of one of these is reported as having no description.
    #[serde(default)]
    pub descriptions_dropped: u64,
}

/// What the RTP timestamps were held against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ReferenceKind {
    /// The time of a PTP leader whose Syncs are in the capture.
    PtpInCapture,
    /// The capture's own clock, taken as UTC ([`crate::CaptureClock::Utc`]).
    CaptureClockUtc,
    /// The capture's own clock, taken as PTP time
    /// ([`crate::CaptureClock::Ptp`]).
    CaptureClockPtp,
}

/// The clock a stream's RTP timestamps were held against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct TimeReference {
    /// Which clock.
    pub kind: ReferenceKind,
    /// The PTP domain, for [`ReferenceKind::PtpInCapture`].
    pub domain: Option<u8>,
    /// That domain was not named by the stream's description or by the
    /// caller: it is the one with the most Syncs in the capture.
    #[serde(default)]
    pub domain_assumed: bool,
    /// The grandmaster of that domain.
    pub grandmaster: Option<String>,
    /// The capture clock less the reference's time, in nanoseconds.
    pub capture_minus_reference_ns: i64,
    /// How that was found, for [`ReferenceKind::PtpInCapture`].
    pub method: Option<OffsetMethod>,
}

/// A stream's session description, as far as it was held against the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct DescriptionReport {
    /// The session's name.
    pub name: String,
    /// Where the description came from: `sap` (an announcement in the
    /// capture) or `given`.
    pub from: String,
    /// The RTP payload type.
    pub payload_type: u8,
    /// The encoding's `rtpmap` name.
    pub encoding: String,
    /// The sampling rate.
    pub sample_rate: u32,
    /// The channels.
    pub channels: u16,
    /// Audio frames in a packet, from `ptime`.
    pub frames_per_packet: u32,
    /// The `ts-refclk` read, as an SDP attribute value; empty for none.
    pub reference_clock: String,
    /// The `mediaclk` attribute's value, if there is one.
    pub media_clock: Option<String>,
}

/// One format a described-by-nothing stream's packets could hold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct FormatGuess {
    /// The encoding's `rtpmap` name.
    pub encoding: String,
    /// The channels that encoding gives the payload length.
    pub channels: u32,
}

/// How a sender's timing stands against AES67-2023 clause 7.5.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SenderTiming {
    /// Within 1 packet time: what a sender should do.
    Strict,
    /// Within 17 packet times or 17 ms, whichever is smaller: what a
    /// sender shall do.
    Loose,
    /// Beyond that.
    Beyond,
}

/// One audio stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct StreamReport {
    /// What was measured.
    #[serde(flatten)]
    pub measures: Measures,
    /// Its session description, if one was found for its destination
    /// address and port.
    pub description: Option<DescriptionReport>,
    /// With no description: the formats its payload length could hold.
    pub format_guesses: Vec<FormatGuess>,
    /// Its timing class.
    pub sender_timing: Option<SenderTiming>,
    /// The ST 2110-30 sender conformance levels (clause 7, Table 2) its
    /// rate, packet time and channels are within.
    pub st2110_30_levels: Vec<String>,
    /// What its RTP timestamps were held against.
    pub time_reference: Option<TimeReference>,
    /// Each packet's arrival less the time its RTP timestamp names on
    /// the reference (the audio latency of SMPTE RP 2110-25 clause
    /// 4.11.3, measured at the capture point).
    pub timestamp_latency: Option<Spread>,
    /// What was held against a clause.
    pub verdicts: Vec<Verdict>,
}

/// One leg of a redundant pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Leg {
    /// The IP source address.
    pub source: IpAddr,
    /// The IP destination address.
    pub destination: IpAddr,
    /// The UDP destination port.
    pub port: u16,
}

/// Two streams that carry the same packets (SMPTE ST 2022-7).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct RedundantReport {
    /// The RTP synchronisation source both legs carry.
    pub ssrc: u32,
    /// The two legs, the first seen first.
    pub legs: [Leg; 2],
    /// Packets seen on both legs.
    pub matched: u64,
    /// Packets seen on the first leg only, since both were seen.
    pub only_first: u64,
    /// Packets seen on the second leg only.
    pub only_second: u64,
    /// Sequence numbers that came on neither leg.
    pub lost_on_both: u64,
    /// The second leg's arrival less the first's, packet by packet.
    pub skew: Spread,
    /// The largest difference either way: the path differential PD of
    /// ST 2022-7 clause 7 as this capture point saw it.
    pub path_differential_ns: i64,
    /// The narrowest receiver class of ST 2022-7 Table 1 (low bit rate
    /// streams) that takes this path differential: `D`, `A`, `B` or
    /// `C`; none when it is beyond class C.
    pub receiver_class: Option<String>,
    /// What was held against a clause.
    pub verdicts: Vec<Verdict>,
}

/// Everything measured.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Report {
    /// The version of this shape ([`SCHEMA`]).
    pub schema: u32,
    /// The most serious level among every verdict.
    pub worst: Level,
    /// What the frames given were.
    pub capture: CaptureReport,
    /// The audio streams, in the order first seen.
    pub streams: Vec<StreamReport>,
    /// The redundant pairs among them.
    pub redundant: Vec<RedundantReport>,
    /// The PTP domains, by number.
    pub ptp: Vec<PtpDomainReport>,
    /// Session descriptions that no stream in the capture matched: their
    /// names.
    pub descriptions_unmatched: Vec<String>,
}

impl Report {
    /// Every verdict in the report, with what it is about.
    pub fn verdicts(&self) -> Vec<(String, &Verdict)> {
        let mut all = Vec::new();
        for s in &self.streams {
            let about = stream_title(s);
            all.extend(s.verdicts.iter().map(|v| (about.clone(), v)));
        }
        for r in &self.redundant {
            let about = format!("redundant pair, SSRC {:#010x}", r.ssrc);
            all.extend(r.verdicts.iter().map(|v| (about.clone(), v)));
        }
        for d in &self.ptp {
            let about = format!("PTP domain {}", d.domain);
            all.extend(d.verdicts.iter().map(|v| (about.clone(), v)));
        }
        all
    }

    pub(crate) fn finish(mut self) -> Report {
        self.worst = self
            .streams
            .iter()
            .map(|s| worst(&s.verdicts))
            .chain(self.redundant.iter().map(|r| worst(&r.verdicts)))
            .chain(self.ptp.iter().map(|d| worst(&d.verdicts)))
            .max()
            .unwrap_or(Level::NotMeasured);
        self
    }
}

fn stream_title(s: &StreamReport) -> String {
    let m = &s.measures;
    let name = s
        .description
        .as_ref()
        .map(|d| format!(" \"{}\"", shown(&d.name)))
        .unwrap_or_default();
    format!("stream {} -> {}:{}{name}", m.source, m.destination, m.port)
}

/// Text from the network, made safe to print: control characters shown
/// as `?`, and no more than 80 characters.
fn shown(text: &str) -> String {
    text.chars()
        .take(80)
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

fn counted(values: &[Counted]) -> String {
    if values.is_empty() {
        return "none seen".into();
    }
    values
        .iter()
        .map(|c| {
            if values.len() == 1 {
                c.value.to_string()
            } else {
                format!("{} ({} packets)", c.value, c.packets)
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn spread(s: &Spread) -> String {
    format!(
        "min {}, mean {}, max {}, deviation {}",
        ms(s.min_ns as f64),
        ms(s.mean_ns),
        ms(s.max_ns as f64),
        ms(s.stddev_ns)
    )
}

fn verdict_lines(f: &mut fmt::Formatter<'_>, verdicts: &[Verdict]) -> fmt::Result {
    for v in verdicts {
        writeln!(f, "  [{}] {}: {}", v.level.word(), v.check, v.text)?;
        match (v.clauses.is_empty(), v.own_bound) {
            (false, false) => writeln!(f, "         ({})", v.clauses.join("; "))?,
            (false, true) => writeln!(
                f,
                "         ({}; this tool's own bound)",
                v.clauses.join("; ")
            )?,
            (true, true) => writeln!(f, "         (this tool's own bound)")?,
            (true, false) => {}
        }
    }
    Ok(())
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let c = &self.capture;
        writeln!(
            f,
            "Capture: {} frames over {}; {} UDP datagrams ({} RTP, {} PTP, {} SAP, {} other)",
            c.frames,
            ms((c.last_ns - c.first_ns) as f64),
            c.datagrams,
            c.rtp,
            c.ptp,
            c.sap,
            c.other_udp
        )?;
        let skipped = c.not_ip + c.not_udp + c.fragments + c.truncated + c.unknown_link;
        if skipped > 0 {
            writeln!(
                f,
                "  not read: {} not IP, {} not UDP, {} fragments, {} cut short, {} of an unknown link type",
                c.not_ip, c.not_udp, c.fragments, c.truncated, c.unknown_link
            )?;
        }
        if c.flows_not_followed > 0 {
            writeln!(
                f,
                "  {} datagrams of flows not followed: 4096 streams were already being followed, and any stream among these is not reported",
                c.flows_not_followed
            )?;
        }
        if c.cut_short {
            writeln!(
                f,
                "  The capture file breaks off part way: this is the report of the frames before the break"
            )?;
        }
        if c.descriptions_unread > 0 {
            writeln!(
                f,
                "  {} session description(s) did not read as SDP and were left out",
                c.descriptions_unread
            )?;
        }
        if c.descriptions_dropped > 0 {
            writeln!(
                f,
                "  {} session description(s) were left out: 4096 are kept, and a stream of one left out is reported as having none",
                c.descriptions_dropped
            )?;
        }
        if c.flows_evicted > 0 {
            writeln!(
                f,
                "  {} flows that showed no stream were dropped to make room for newer ones (4096 are followed at once)",
                c.flows_evicted
            )?;
        }
        writeln!(f, "Worst verdict: {}", self.worst.word().trim())?;

        for s in &self.streams {
            let m = &s.measures;
            writeln!(f)?;
            writeln!(f, "{}", stream_title(s))?;
            writeln!(
                f,
                "  SSRC {:#010x}, {} packets over {}, payload type {}, payload {} bytes",
                m.ssrc,
                m.packets,
                ms((m.last_ns - m.first_ns) as f64),
                counted(&m.payload_types),
                counted(&m.payload_lengths),
            )?;
            match &s.description {
                Some(d) => writeln!(
                    f,
                    "  described ({}): {}/{}/{}, {} frames a packet, ts-refclk {}, mediaclk {}",
                    d.from,
                    d.encoding,
                    d.sample_rate,
                    d.channels,
                    d.frames_per_packet,
                    if d.reference_clock.is_empty() {
                        "none"
                    } else {
                        &d.reference_clock
                    },
                    d.media_clock.as_deref().map_or("none".into(), shown),
                )?,
                None => {
                    let guesses: Vec<String> = s
                        .format_guesses
                        .iter()
                        .map(|g| format!("{} with {} channel(s)", g.encoding, g.channels))
                        .collect();
                    writeln!(
                        f,
                        "  no description; the payload fits {}",
                        if guesses.is_empty() {
                            "no format known here".to_string()
                        } else {
                            guesses.join(", or ")
                        }
                    )?;
                }
            }
            writeln!(
                f,
                "  wire: {} frames a packet, rate {}, packet time {}",
                m.frames_per_packet
                    .map_or("unknown".into(), |v| v.to_string()),
                match (m.sample_rate, m.measured_rate_hz) {
                    (Some(r), Some(hz)) => format!("{r} Hz (timestamps advance at {hz:.1} Hz)"),
                    (Some(r), None) => format!("{r} Hz"),
                    (None, Some(hz)) => format!("unknown (timestamps advance at {hz:.1} Hz)"),
                    (None, None) => "unknown".into(),
                },
                m.packet_time_ns.map_or("unknown".into(), |v| ms(v as f64)),
            )?;
            let q = &m.sequence;
            writeln!(
                f,
                "  sequence: {} lost of {} expected, {} reordered, {} duplicate, {} gap(s), longest {}, {} restart(s)",
                q.lost, q.expected, q.reordered, q.duplicates, q.gaps, q.longest_gap, q.restarts
            )?;
            writeln!(f, "  packet interval: {}", spread(&m.intervals))?;
            if let Some(t) = &m.ts_df {
                writeln!(
                    f,
                    "  TS-DF: max {}, mean {} over {} period(s) of 1 s",
                    ms(t.max_ns as f64),
                    ms(t.mean_ns),
                    t.periods
                )?;
            }
            if let Some(j) = m.jitter_ns {
                writeln!(
                    f,
                    "  RFC 3550 jitter: {} at the end, {} at most",
                    ms(j),
                    ms(m.jitter_max_ns.unwrap_or(j))
                )?;
            }
            if let Some(l) = &s.timestamp_latency {
                writeln!(f, "  arrival less RTP timestamp: {}", spread(l))?;
            }
            writeln!(
                f,
                "  DSCP {}; TTL {}; VLAN {}; largest UDP datagram {} octets",
                counted(&m.dscp),
                counted(&m.ttl),
                counted(&m.vlan),
                m.udp_size_max
            )?;
            verdict_lines(f, &s.verdicts)?;
        }

        for r in &self.redundant {
            writeln!(f)?;
            writeln!(
                f,
                "redundant pair, SSRC {:#010x}: {} -> {}:{} and {} -> {}:{}",
                r.ssrc,
                r.legs[0].source,
                r.legs[0].destination,
                r.legs[0].port,
                r.legs[1].source,
                r.legs[1].destination,
                r.legs[1].port
            )?;
            writeln!(
                f,
                "  {} packets on both, {} on the first only, {} on the second only, {} on neither",
                r.matched, r.only_first, r.only_second, r.lost_on_both
            )?;
            writeln!(
                f,
                "  second leg's arrival less the first's: {}",
                spread(&r.skew)
            )?;
            verdict_lines(f, &r.verdicts)?;
        }

        for d in &self.ptp {
            writeln!(f)?;
            writeln!(
                f,
                "PTP domain {}: leader {}, grandmaster {}",
                d.domain,
                d.leader.as_deref().unwrap_or("none"),
                d.grandmaster.as_deref().unwrap_or("not announced")
            )?;
            let m = &d.messages;
            writeln!(
                f,
                "  messages: {} Announce, {} Sync, {} Follow_Up, {} Delay_Req, {} Delay_Resp, {} peer delay, {} signaling, {} management",
                m.announce,
                m.sync,
                m.follow_up,
                m.delay_req,
                m.delay_resp,
                m.pdelay_req + m.pdelay_resp + m.pdelay_resp_follow_up,
                m.signaling,
                m.management
            )?;
            for p in &d.ports {
                writeln!(
                    f,
                    "  port {} from {}: {} Announce (log interval {}), {} Sync (log interval {}, {})",
                    p.port,
                    p.addresses
                        .iter()
                        .map(|a| a.to_string())
                        .collect::<Vec<_>>()
                        .join(", "),
                    p.announces,
                    p.log_announce_interval.map_or("-".into(), |v| v.to_string()),
                    p.syncs,
                    p.log_sync_interval.map_or("-".into(), |v| v.to_string()),
                    if p.two_step { "two-step" } else { "one-step" },
                )?;
            }
            if let Some(offset) = d.capture_minus_ptp_ns {
                writeln!(
                    f,
                    "  capture clock less the leader's time: {} ({})",
                    ms(offset as f64),
                    match d.offset_method {
                        Some(OffsetMethod::SyncAndDelay) => "path delay taken out",
                        _ => "from Syncs alone: the path delay is in it",
                    }
                )?;
            }
            verdict_lines(f, &d.verdicts)?;
        }
        if !self.descriptions_unmatched.is_empty() {
            writeln!(f)?;
            writeln!(f, "Described, but not in the capture:")?;
            for name in &self.descriptions_unmatched {
                writeln!(f, "  {}", shown(name))?;
            }
        }
        Ok(())
    }
}
