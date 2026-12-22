// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A stream's measures held against its description and the clauses.

#[allow(unused_imports)]
use alloc::{
    boxed::Box,
    format,
    string::{String, ToString},
    vec,
    vec::Vec,
};
use anyway_stream_proto::pcm::Encoding;
use anyway_stream_proto::ptp::quality;
use anyway_stream_proto::sdp::{RefClock, StreamInfo};

use crate::ptp::{ms, Ptp};
use crate::report::{
    DescriptionReport, FormatGuess, ReferenceKind, SenderTiming, StreamReport, TimeReference,
};
use crate::stats::{Counted, Spread};
use crate::stream::{Measures, RateFrom};
use crate::verdict::{Level, Verdict};
use crate::{CaptureClock, Options};

/// AES67's default DSCP for media (AES67-2023 clause 6.2, Table 1): AF41.
pub const DSCP_MEDIA: u32 = 34;
/// The largest RTP payload AES67 allows (AES67-2023 clause 6.3).
pub const AES67_MAX_PAYLOAD: u32 = 1440;
/// A stream whose packets arrive, on average, more than this before the
/// time their RTP timestamps name is said to be ahead of the reference;
/// one more than [`LATENCY_BEHIND_NS`] after it is said not to be taken
/// from the reference. This tool's own bounds: no clause gives one.
pub const LATENCY_AHEAD_NS: f64 = -1_000_000.0;
/// See [`LATENCY_AHEAD_NS`].
pub const LATENCY_BEHIND_NS: f64 = 1_000_000_000.0;

/// A session description of one stream, and what of it [`StreamInfo`]
/// does not hold.
#[derive(Debug, Clone)]
pub(crate) struct Described {
    pub(crate) info: StreamInfo,
    pub(crate) from: &'static str,
    pub(crate) media_clock: Option<String>,
    pub(crate) max_udp: u16,
}

fn mode(values: &[Counted]) -> Option<u32> {
    values.first().map(|c| c.value)
}

fn reference(described: Option<&Described>, ptp: &Ptp, options: &Options) -> Option<TimeReference> {
    let named = described.and_then(|d| match d.info.ref_clock {
        RefClock::Ptp { domain, .. } => Some(domain),
        _ => None,
    });
    // The domain the description names, and no other: another domain's
    // time is another time. With none named, the one the caller gave,
    // or else the one with the most Syncs, and the reference says it
    // was taken, not named.
    let (domain, assumed) = match (named, options.ptp_domain) {
        (Some(domain), _) => (Some(domain), false),
        (None, Some(domain)) => (Some(domain), false),
        (None, None) => (
            ptp.domains().into_iter().find(|d| ptp.offset(*d).is_some()),
            true,
        ),
    };
    if let Some(domain) = domain.filter(|d| ptp.offset(*d).is_some()) {
        let (offset, method) = ptp.offset(domain)?;
        return Some(TimeReference {
            kind: ReferenceKind::PtpInCapture,
            domain_assumed: assumed,
            domain: Some(domain),
            grandmaster: ptp.leader(domain).map(|l| l.grandmaster.to_string()),
            capture_minus_reference_ns: offset,
            method: Some(method),
        });
    }
    let (kind, offset) = match options.capture_clock {
        CaptureClock::Unknown => return None,
        // PTP time is ahead of UTC by the offset.
        CaptureClock::Utc => (
            ReferenceKind::CaptureClockUtc,
            -i64::from(options.utc_offset_s) * 1_000_000_000,
        ),
        CaptureClock::Ptp => (ReferenceKind::CaptureClockPtp, 0),
    };
    Some(TimeReference {
        kind,
        domain_assumed: false,
        domain: None,
        grandmaster: None,
        capture_minus_reference_ns: offset,
        method: None,
    })
}

/// The ST 2110-30 sender levels (clause 7, Table 2) that hold a stream.
pub fn st2110_30_levels(rate: u32, packet_time_ns: u64, channels: u32) -> Vec<String> {
    const TABLE: [(&str, u32, u64, u32, u32); 6] = [
        ("A", 48_000, 1_000_000, 1, 8),
        ("AX", 96_000, 1_000_000, 1, 4),
        ("B", 48_000, 125_000, 1, 8),
        ("BX", 96_000, 125_000, 1, 8),
        ("C", 48_000, 125_000, 9, 64),
        ("CX", 96_000, 125_000, 9, 32),
    ];
    TABLE
        .iter()
        .filter(|(_, r, p, low, high)| {
            *r == rate && *p == packet_time_ns && (*low..=*high).contains(&channels)
        })
        .map(|(name, ..)| name.to_string())
        .collect()
}

pub(crate) fn stream_report(
    measures: Measures,
    described: Option<&Described>,
    ptp: &Ptp,
    options: &Options,
) -> StreamReport {
    let m = &measures;
    let mut v = Vec::new();
    let frames = m.frames_per_packet;
    let payload = mode(&m.payload_lengths);

    // The format: the description's, or what the payload length could hold.
    let mut channels_wire: Option<u32> = None;
    let mut guesses = Vec::new();
    match (described, frames, payload) {
        (Some(d), Some(f), Some(len)) => {
            let per_frame = d.info.encoding.bytes_per_sample() as u32 * f;
            if d.info.encoding != Encoding::L20 && per_frame > 0 && len % per_frame == 0 {
                channels_wire = Some(len / per_frame);
            }
        }
        (None, Some(f), Some(len)) => {
            for encoding in [Encoding::L16, Encoding::L24, Encoding::Am824] {
                let per_frame = encoding.bytes_per_sample() as u32 * f;
                if len > 0 && len % per_frame == 0 {
                    guesses.push(FormatGuess {
                        encoding: encoding.name().to_string(),
                        channels: len / per_frame,
                    });
                }
            }
        }
        _ => {}
    }

    // Loss, reordering, duplicates.
    let q = &m.sequence;
    v.push(Verdict::new(
        "sequence",
        if q.lost > 0 {
            Level::Fail
        } else if q.reordered + q.duplicates + q.restarts > 0 {
            Level::Warn
        } else {
            Level::Pass
        },
        &["RFC 3550 A.3", "RFC 3550 A.1"],
        format!(
            "{} of {} packets lost, {} reordered, {} duplicate, {} restart(s) of the numbering. Any loss fails: that bound is this tool's own, no standard sets one.",
            q.lost, q.expected, q.reordered, q.duplicates, q.restarts
        ),
    ));

    // Where the timing broke, and so what the figures were measured in.
    v.push(if m.discontinuities == 0 {
        Verdict::new(
            "continuity",
            Level::Pass,
            &["RFC 3550 5.1"],
            "The stream ran without a break: one run of packets.".into(),
        )
    } else {
        Verdict::new(
            "continuity",
            Level::Warn,
            &["RFC 3550 5.1"],
            format!(
                "The stream's timing broke {} time(s): the numbering began again, or the capture's clock and the RTP timestamps parted by more than {} between two packets (the sender paused or began again, or the clock stepped), or the capture's clock went backwards. Intervals, rate, jitter and the delay factor are measured within the runs between, not across the breaks. The bound is this tool's own.",
                m.discontinuities,
                ms(crate::stream::BREAK_NS as f64)
            ),
        )
    });

    // Packet time.
    let steps_off = m
        .timestamp_steps
        .iter()
        .skip(1)
        .map(|c| c.packets)
        .sum::<u64>();
    v.push(match (frames, m.packet_time_ns, m.sample_rate) {
        (Some(f), Some(pt), Some(rate)) => {
            // By the samples in a packet at the rate, as 7.2.1 and
            // Table 2 give them: at 44.1 kHz the "1 millisecond" packet
            // is 48 samples, about 1.088 ms.
            let kind = match (f, rate) {
                (48, 48_000 | 44_100) | (96, 96_000) => {
                    "the \"1 millisecond\" packet time every AES67 device supports (7.2.1)"
                }
                (6 | 12 | 16 | 192, 48_000 | 44_100) | (12 | 24 | 32, 96_000) => {
                    "one of AES67's recommended packet times (7.2.2, Table 2)"
                }
                _ => "not one of AES67's required or recommended packet times",
            };
            Verdict::new(
                "packet_time",
                if steps_off > 0 { Level::Warn } else { Level::Info },
                &["AES67-2023 7.2", "SMPTE RP 2110-25:2023 4.11.2"],
                format!(
                    "{f} frames a packet at {rate} Hz: {}, {kind}; packets arrive {} apart on average{}.",
                    ms(pt as f64),
                    ms(m.intervals.mean_ns),
                    if steps_off > 0 {
                        format!("; {steps_off} packet(s) in order advanced the timestamp by another amount")
                    } else {
                        String::new()
                    }
                ),
            )
        }
        _ => Verdict::new(
            "packet_time",
            Level::NotMeasured,
            &["AES67-2023 7.2"],
            "The sampling rate is not known: no description, and the timestamps advance at a rate near none of the usual ones.".into(),
        ),
    });

    // Sender timing: AES67's two bounds, measured as TS-DF.
    let mut sender_timing = None;
    let mut timing_clauses = vec![
        "AES67-2023 7.5",
        "EBU Tech 3337 3.1",
        "SMPTE RP 2110-25:2023 4.11.1",
    ];
    if described.is_some_and(|d| d.info.encoding == Encoding::Am824) {
        // AM824 senders are held to the same clause by ST 2110-31.
        timing_clauses.push("SMPTE ST 2110-31:2022 5.6");
    }
    v.push(match (&m.ts_df, m.packet_time_ns) {
        (Some(t), Some(pt)) if pt > 0 && m.packets >= 2 => {
            let loose = (17 * pt).min(17_000_000);
            let (class, level, words) = if t.max_ns <= pt && t.periods == 0 {
                // Nothing wrong in what was seen, and too little seen
                // to say the sender keeps it.
                (
                    SenderTiming::Strict,
                    Level::Info,
                    "within 1 packet time, but over less than one whole period, which is too short to pass on",
                )
            } else if t.max_ns <= pt {
                (SenderTiming::Strict, Level::Pass, "within 1 packet time, as a sender should be")
            } else if t.max_ns <= loose {
                (
                    SenderTiming::Loose,
                    Level::Warn,
                    "over the 1 packet time a sender should keep, within the bound it shall keep",
                )
            } else {
                (SenderTiming::Beyond, Level::Fail, "beyond the bound a sender shall keep")
            };
            sender_timing = Some(class);
            Verdict::new(
                "sender_timing",
                level,
                &timing_clauses,
                format!(
                    "TS-DF at most {} ({:.2} packet times) over {} whole period(s) of 1 s: {words} ({}, the smaller of 17 packet times and 17 ms). Measured at the capture point: the network's jitter up to there is in it.",
                    ms(t.max_ns as f64),
                    t.max_ns as f64 / pt as f64,
                    t.periods,
                    ms(loose as f64),
                ),
            )
        }
        _ => Verdict::new(
            "sender_timing",
            Level::NotMeasured,
            &timing_clauses,
            "Needs the sampling rate and the packet time.".into(),
        ),
    });

    // The RTP timestamps against the reference clock.
    let time_reference = reference(described, ptp, options);
    let mut timestamp_latency = None;
    let latency_clauses = [
        "SMPTE ST 2110-10:2022 7.3",
        "SMPTE ST 2110-10:2022 7.5",
        "SMPTE ST 2110-10:2022 7.8",
        "SMPTE RP 2110-25:2023 4.11.3",
    ];
    v.push(match (&time_reference, &m.capture_latency, m.sample_rate) {
        (Some(reference), Some(raw), Some(rate)) => {
            let offset = described.and_then(|d| d.info.media_clock_offset);
            let cycle = (1u64 << 32) as f64 * 1e9 / f64::from(rate);
            let shift = -(reference.capture_minus_reference_ns as f64)
                + f64::from(offset.unwrap_or(0)) * 1e9 / f64::from(rate);
            let turns = crate::stats::round((raw.mean_ns + shift) / cycle) * cycle;
            let moved = shift - turns;
            let latency = Spread {
                min_ns: raw.min_ns + moved as i64,
                mean_ns: raw.mean_ns + moved,
                max_ns: raw.max_ns + moved as i64,
                ..*raw
            };
            timestamp_latency = Some(latency);
            let against = match reference.kind {
                ReferenceKind::PtpInCapture => format!(
                    "PTP domain {} in the capture{}{}",
                    reference.domain.unwrap_or(0),
                    if reference.domain_assumed {
                        " (no description names a domain: the domain with the most Syncs is taken)"
                    } else {
                        ""
                    },
                    match reference.method {
                        Some(crate::ptp::OffsetMethod::SyncOnly) =>
                            " (from Syncs alone: the figure is short by the path delay from the leader)",
                        _ => "",
                    }
                ),
                ReferenceKind::CaptureClockUtc => "the capture's clock taken as UTC".into(),
                ReferenceKind::CaptureClockPtp => "the capture's clock taken as PTP time".into(),
            };
            let level = if latency.mean_ns < LATENCY_AHEAD_NS || latency.mean_ns > LATENCY_BEHIND_NS
            {
                Level::Warn
            } else if described.is_none() {
                Level::Info
            } else {
                Level::Pass
            };
            Verdict::new(
                "rtp_timestamp",
                level,
                &latency_clauses,
                format!(
                    "Packets arrive {} after the time their RTP timestamps name (min {}, max {}: the least link offset a receiver at this point could keep) against {against}, with a media clock offset of {}{}.",
                    ms(latency.mean_ns),
                    ms(latency.min_ns as f64),
                    ms(latency.max_ns as f64),
                    offset.unwrap_or(0),
                    match (level, offset) {
                        (Level::Warn, _) if latency.mean_ns < 0.0 =>
                            ": ahead of the reference by more than 1 ms (this tool's bound), so not a sampling instant on it",
                        (Level::Warn, _) =>
                            ": more than 1 s (this tool's bound), so the timestamps are not taken from this reference with this offset",
                        (_, None) => " (none described: 0 taken)",
                        _ => "",
                    }
                ),
            )
        }
        _ => Verdict::new(
            "rtp_timestamp",
            Level::NotMeasured,
            &latency_clauses,
            match described.map(|d| &d.info.ref_clock) {
                Some(RefClock::Ptp { domain, .. }) if time_reference.is_none() => format!(
                    "The description names PTP domain {domain}, and the capture holds no Sync of that domain's leader: the timestamps are not held against another domain's time. Capture that domain's PTP, or say what the capture clock is."
                ),
                _ => "Needs the sampling rate and a time reference: PTP Syncs in the capture, or the capture clock said to be UTC or PTP time.".into(),
            },
        ),
    });

    // DSCP, TTL, datagram size.
    v.push(match mode(&m.dscp) {
        None => Verdict::new(
            "dscp",
            Level::NotMeasured,
            &["AES67-2023 6.2"],
            "The IP header was not given.".into(),
        ),
        Some(most) => {
            let level = if most == DSCP_MEDIA && m.dscp.len() == 1 {
                Level::Pass
            } else {
                Level::Warn
            };
            Verdict::new(
                "dscp",
                level,
                &["AES67-2023 6.2"],
                format!(
                    "DSCP {most}{}; AES67's default for media is 34 (AF41), which a sender should use unless configured otherwise.",
                    if m.dscp.len() > 1 { " and others" } else { "" }
                ),
            )
        }
    });
    if let Some(most) = mode(&m.ttl) {
        v.push(Verdict::new(
            "ttl",
            if m.ttl.len() > 1 { Level::Warn } else { Level::Info },
            &[],
            format!(
                "TTL {most} at the capture point{}.",
                if m.ttl.len() > 1 {
                    " and others: the path changed, or more than one host sends this stream (no clause bounds it; the warning is this tool's own)"
                } else {
                    ""
                }
            ),
        ));
    }
    let payload_max = m.payload_lengths.iter().map(|c| c.value).max().unwrap_or(0);
    let udp_limit = u32::from(described.map_or(1460, |d| d.max_udp));
    v.push(Verdict::new(
        "datagram_size",
        // Both are "shall": the UDP size limit of ST 2110-10 and the
        // largest RTP payload of AES67.
        if m.udp_size_max > udp_limit || payload_max > AES67_MAX_PAYLOAD {
            Level::Fail
        } else {
            Level::Pass
        },
        &[
            "SMPTE ST 2110-10:2022 6.3",
            "SMPTE ST 2110-10:2022 8.6",
            "AES67-2023 6.3",
        ],
        format!(
            "Largest UDP datagram {} octets (limit {udp_limit}: the Standard UDP Size Limit, or the description's MAXUDP); largest RTP payload {payload_max} bytes (AES67 allows 1440, less any CSRC entries and header extension).",
            m.udp_size_max
        ),
    ));
    if m.payload_types.len() > 1 {
        v.push(Verdict::new(
            "payload_type_constant",
            Level::Info,
            &["RFC 3550 5.1", "AES67-2023 8.1"],
            format!(
                "{} payload types in one stream. RTP lets a sender change payload type during a session; an AES67 description gives each stream one, so a receiver that follows the description plays only that one.",
                m.payload_types.len()
            ),
        ));
    }

    // The description against the wire.
    let mut levels = Vec::new();
    let description = described.map(|d| {
        let i = &d.info;
        let wire_pt = mode(&m.payload_types).unwrap_or(0);
        v.push(Verdict::new(
            "sdp_payload_type",
            if wire_pt == u32::from(i.payload_type) {
                Level::Pass
            } else {
                Level::Fail
            },
            &["AES67-2023 8.4", "RFC 8866 6.6"],
            format!("Described payload type {}; on the wire {wire_pt}.", i.payload_type),
        ));
        v.push(match frames {
            Some(f) => Verdict::new(
                "sdp_packet_time",
                if f == i.frames_per_packet {
                    Level::Pass
                } else {
                    Level::Fail
                },
                &["AES67-2023 8.1"],
                format!(
                    "Described {} frames a packet ({}); on the wire {f}.",
                    i.frames_per_packet,
                    ms(i.frames_per_packet as f64 * 1e9 / f64::from(i.sample_rate.max(1)))
                ),
            ),
            None => Verdict::new(
                "sdp_packet_time",
                Level::NotMeasured,
                &["AES67-2023 8.1"],
                "No two packets in order were seen.".into(),
            ),
        });
        v.push(match m.measured_rate_hz {
            Some(hz) if m.packets >= 16 && m.measured_span_ns >= 200_000_000 => {
                let off = (hz - f64::from(i.sample_rate)).abs() / f64::from(i.sample_rate.max(1));
                Verdict::new(
                    "sdp_sample_rate",
                    if off <= 0.02 { Level::Pass } else { Level::Fail },
                    &["AES67-2023 7.1", "SMPTE ST 2110-10:2022 7.4", "RFC 8866 6.6"],
                    format!(
                        "Described {} Hz; the RTP timestamps advance at {hz:.1} Hz against the capture's clock (within 2 % passes: this tool's own bound, wide enough for a capture clock that drifts).",
                        i.sample_rate
                    ),
                )
            }
            _ => Verdict::new(
                "sdp_sample_rate",
                Level::NotMeasured,
                &["AES67-2023 7.1"],
                "Needs 16 packets over 200 ms.".into(),
            ),
        });
        v.push(match (channels_wire, payload) {
            (Some(c), _) => Verdict::new(
                "sdp_channels",
                if c == u32::from(i.channels) {
                    Level::Pass
                } else {
                    Level::Fail
                },
                &["AES67-2023 7.1", "RFC 3551 4.1"],
                format!(
                    "Described {} channel(s) of {}; the payload length holds {c}.",
                    i.channels,
                    i.encoding.name()
                ),
            ),
            (None, Some(len)) if i.encoding != Encoding::L20 && frames.is_some() => Verdict::new(
                "sdp_channels",
                Level::Fail,
                &["AES67-2023 7.1", "RFC 3551 4.1"],
                format!(
                    "A payload of {len} bytes is not a whole number of {} samples for {} frames.",
                    i.encoding.name(),
                    frames.unwrap_or(0)
                ),
            ),
            _ => Verdict::new(
                "sdp_channels",
                Level::NotMeasured,
                &["AES67-2023 7.1"],
                "The frames in a packet are not known, or the encoding's samples do not fill whole bytes.".into(),
            ),
        });

        let refclk_clauses = ["AES67-2023 8.2", "SMPTE ST 2110-10:2022 8.2", "RFC 7273 4"];
        v.push(match &i.ref_clock {
            RefClock::Unknown => Verdict::new(
                "sdp_ts_refclk",
                Level::Fail,
                &refclk_clauses,
                "The description has no ts-refclk.".into(),
            ),
            RefClock::Ptp { grandmaster, domain } => match ptp.leader(*domain) {
                Some(leader) if leader.grandmaster == *grandmaster => Verdict::new(
                    "sdp_ts_refclk",
                    Level::Pass,
                    &refclk_clauses,
                    format!("Names grandmaster {grandmaster} in domain {domain}, which the capture's domain {domain} announces."),
                ),
                Some(leader) => Verdict::new(
                    "sdp_ts_refclk",
                    Level::Warn,
                    &refclk_clauses,
                    format!(
                        "Names grandmaster {grandmaster} in domain {domain}; the capture's domain {domain} announces {}.",
                        leader.grandmaster
                    ),
                ),
                None => Verdict::new(
                    "sdp_ts_refclk",
                    Level::NotMeasured,
                    &refclk_clauses,
                    format!("Names grandmaster {grandmaster} in domain {domain}; no leader's Announce in that domain is in the capture."),
                ),
            },
            RefClock::PtpTraceable => {
                let seen = ptp.domains().into_iter().find_map(|d| ptp.leader(d));
                match seen {
                    Some(l) => {
                        let good = l.ptp_timescale
                            && l.time_traceable
                            && quality::accuracy_bound_ns(l.clock_accuracy)
                                .is_some_and(|b| b <= 250.0);
                        Verdict::new(
                            "sdp_ts_refclk",
                            if good { Level::Pass } else { Level::Warn },
                            &refclk_clauses,
                            format!(
                                "Says traceable; the capture's leader has the {} timescale, time {}traceable, accuracy {} (traceable is said with the PTP timescale, traceable time and accuracy within 250 ns).",
                                if l.ptp_timescale { "PTP" } else { "arbitrary" },
                                if l.time_traceable { "" } else { "not " },
                                quality::accuracy_text(l.clock_accuracy)
                            ),
                        )
                    }
                    None => Verdict::new(
                        "sdp_ts_refclk",
                        Level::NotMeasured,
                        &refclk_clauses,
                        "Says traceable; no leader's Announce is in the capture.".into(),
                    ),
                }
            }
            other => Verdict::new(
                "sdp_ts_refclk",
                Level::Info,
                &refclk_clauses,
                format!("Not a PTP reference: {other}."),
            ),
        });

        let mediaclk_clauses = [
            "AES67-2023 8.3",
            "SMPTE ST 2110-10:2022 8.3",
            "SMPTE ST 2110-10:2022 7.3",
        ];
        v.push(match (&d.media_clock, i.media_clock_offset) {
            (None, _) => Verdict::new(
                "sdp_mediaclk",
                Level::Fail,
                &mediaclk_clauses,
                "The description has no mediaclk.".into(),
            ),
            (Some(_), Some(0)) => Verdict::new(
                "sdp_mediaclk",
                Level::Pass,
                &mediaclk_clauses,
                "mediaclk:direct=0.".into(),
            ),
            (Some(_), Some(offset)) => Verdict::new(
                "sdp_mediaclk",
                Level::Info,
                &mediaclk_clauses,
                format!("mediaclk:direct={offset}: AES67 allows an offset; ST 2110-10 requires 0."),
            ),
            (Some(text), None) => Verdict::new(
                "sdp_mediaclk",
                Level::Info,
                &mediaclk_clauses,
                format!(
                    "mediaclk is not direct ({}): the timestamps are not tied to the reference clock.",
                    text.chars().filter(|c| !c.is_control()).take(40).collect::<String>()
                ),
            ),
        });

        if let Some(source) = i.source {
            v.push(Verdict::new(
                "sdp_source",
                if source == m.source { Level::Pass } else { Level::Warn },
                &["SMPTE ST 2110-10:2022 8.4", "RFC 4570 3"],
                format!("The source filter names {source}; the packets come from {}.", m.source),
            ));
        }
        if let (Some(ttl), true) = (
            m.ttl.iter().map(|c| c.value).max(),
            i.destination.is_multicast(),
        ) {
            v.push(Verdict::new(
                "sdp_ttl",
                if ttl <= u32::from(i.ttl) { Level::Pass } else { Level::Warn },
                &["RFC 8866 5.7"],
                format!("Described TTL {}; on the wire at most {ttl}.", i.ttl),
            ));
        }
        if let (Some(pt), Some(c)) = (m.packet_time_ns, channels_wire) {
            levels = st2110_30_levels(m.sample_rate.unwrap_or(0), pt, c);
            let pcm = matches!(i.encoding, Encoding::L16 | Encoding::L24);
            let (name, clause) = if i.encoding == Encoding::Am824 {
                ("ST 2110-31", "SMPTE ST 2110-31:2022 7")
            } else {
                ("ST 2110-30", "SMPTE ST 2110-30:2025 7")
            };
            v.push(Verdict::new(
                "st2110_level",
                Level::Info,
                &[clause],
                if levels.is_empty() || !(pcm || i.encoding == Encoding::Am824) {
                    format!("Outside the sender conformance levels of {name} (rate, packet time, channels or encoding).")
                } else {
                    format!(
                        "Rate, packet time and channels are those of {name} sender level {} (ST 2110-30 Table 2).",
                        levels.join(", ")
                    )
                },
            ));
        }
        DescriptionReport {
            name: i.name.clone(),
            from: d.from.to_string(),
            payload_type: i.payload_type,
            encoding: i.encoding.name().to_string(),
            sample_rate: i.sample_rate,
            channels: i.channels,
            frames_per_packet: i.frames_per_packet,
            reference_clock: i.ref_clock.to_string(),
            media_clock: d.media_clock.clone(),
        }
    });
    if described.is_none() && m.sample_rate_from == RateFrom::Measured {
        v.push(Verdict::new(
            "sdp_missing",
            Level::Info,
            &[],
            "No session description for this destination was in the capture or given: the rate is the nearest usual one to what the timestamps show, and nothing could be held against a description.".into(),
        ));
    }

    StreamReport {
        measures,
        description,
        format_guesses: guesses,
        sender_timing,
        st2110_30_levels: levels,
        time_reference,
        timestamp_latency,
        verdicts: crate::verdict::mark_own(v),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_levels_of_table_2_are_named() {
        assert_eq!(st2110_30_levels(48_000, 1_000_000, 2), vec!["A"]);
        assert_eq!(st2110_30_levels(48_000, 125_000, 8), vec!["B"]);
        assert_eq!(st2110_30_levels(48_000, 125_000, 64), vec!["C"]);
        assert_eq!(st2110_30_levels(96_000, 1_000_000, 4), vec!["AX"]);
        assert!(st2110_30_levels(96_000, 1_000_000, 8).is_empty());
        assert!(st2110_30_levels(44_100, 1_000_000, 2).is_empty());
    }
}
