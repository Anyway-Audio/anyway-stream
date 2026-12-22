// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! One RTP audio stream's measurements, taken packet by packet.

use std::net::Ipv4Addr;

use anyway_stream_proto::rtp::RtpHeader;
use anyway_stream_proto::ts_df::TsDf;
use serde::{Deserialize, Serialize};

use crate::frame::Datagram;
use crate::sequence::{Arrival, Sequence, SequenceReport};
use crate::stats::{Acc, Counted, Histogram, Spread, Tally};

/// The sampling rates a stream's rate is taken to be one of when no
/// description gives it: the measured rate within 2 % of one names it.
pub const KNOWN_RATES: [u32; 13] = [
    8_000, 11_025, 16_000, 22_050, 32_000, 44_100, 48_000, 88_200, 96_000, 176_400, 192_000,
    352_800, 384_000,
];

/// Before a rate is named from the wire: this long a span and this many
/// packets, so that jitter at the ends does not decide it.
const RATE_MIN_SPAN_NS: i64 = 200_000_000;
const RATE_MIN_PACKETS: usize = 16;
/// Packets held while the rate is not known; with no rate by then, the
/// measures that need one are not made.
const PENDING_MAX: usize = 8192;
/// TS-DF periods kept one by one (an hour); the summary covers them all.
const SERIES_MAX: usize = 3600;
/// How many of a leg's newest packets are kept to match the other leg's
/// (ST 2022-7): 4096 packets is 512 ms at 125 µs, over the 450 ms of the
/// widest class (clause 7, Table 1).
pub(crate) const RECENT: usize = 4096;
/// How many are kept before a stream is known to be a leg: enough for
/// the pair to be made with the packets both legs showed first.
const RECENT_ALONE: usize = 64;

/// What tells one stream from another on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct Key {
    pub(crate) destination: Ipv4Addr,
    pub(crate) port: u16,
    pub(crate) source: Ipv4Addr,
    pub(crate) ssrc: u32,
}

/// Where a stream's sampling rate came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum RateFrom {
    /// Its session description.
    Description,
    /// The advance of its RTP timestamps against the capture's clock,
    /// taken as the nearest of [`KNOWN_RATES`].
    Measured,
    /// Not known: no description, and the measured rate is near none.
    Unknown,
}

/// The time-stamped delay factor of a stream (EBU Tech 3337 clause 3.1).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct TsDfReport {
    /// Whole 1-second periods measured.
    pub periods: u64,
    /// The largest TS-DF, the unfinished last period's among them.
    pub max_ns: u64,
    /// The mean over the whole periods (the unfinished one's when there
    /// is no whole period).
    pub mean_ns: f64,
    /// The unfinished last period's TS-DF so far.
    pub partial_ns: u64,
    /// Each whole period's TS-DF in order, the first 3600 of them.
    pub series_ns: Vec<u64>,
}

#[derive(Debug, Clone)]
struct Timing {
    rate: u32,
    from: RateFrom,
    ts_df: TsDf,
    ts_df_acc: Acc,
    series: Vec<u64>,
    /// Arrival less RTP timestamp, on the capture's clock with a media
    /// clock offset of 0, kept continuous from the first packet's.
    latency: Acc,
    latency_first: Option<i128>,
    jitter: f64,
    jitter_max: f64,
    previous: Option<(i64, u32)>,
}

impl Timing {
    fn new(rate: u32, from: RateFrom) -> Timing {
        Timing {
            rate,
            from,
            ts_df: TsDf::new(rate),
            ts_df_acc: Acc::default(),
            series: Vec::new(),
            latency: Acc::default(),
            latency_first: None,
            jitter: 0.0,
            jitter_max: 0.0,
            previous: None,
        }
    }

    /// The length of the RTP timestamp's cycle (2^32 sampling periods),
    /// in nanoseconds × rate.
    const CYCLE: i128 = (1i128 << 32) * 1_000_000_000;

    fn wrap(v: i128) -> i128 {
        let half = Self::CYCLE / 2;
        (v + half).rem_euclid(Self::CYCLE) - half
    }

    fn arrival(&mut self, arrival_ns: i64, timestamp: u32) {
        let rate = i128::from(self.rate);
        if let Some(period) = self.ts_df.arrival(arrival_ns, timestamp) {
            self.ts_df_acc.add(period.ts_df_ns as i64);
            if self.series.len() < SERIES_MAX {
                self.series.push(period.ts_df_ns);
            }
        }
        // Arrival less timestamp, in nanoseconds × rate, modulo the cycle.
        let raw = i128::from(arrival_ns) * rate - i128::from(timestamp) * 1_000_000_000;
        let scaled = match self.latency_first {
            None => {
                let first = Self::wrap(raw);
                self.latency_first = Some(first);
                first
            }
            Some(first) => first + Self::wrap(raw - first),
        };
        self.latency.add((scaled / rate) as i64);
        if let Some((a0, t0)) = self.previous {
            // RFC 3550 6.4.1 and A.8, in nanoseconds.
            let sent = i64::from(timestamp.wrapping_sub(t0) as i32) as f64 * 1e9 / self.rate as f64;
            let d = ((arrival_ns - a0) as f64 - sent).abs();
            self.jitter += (d - self.jitter) / 16.0;
            self.jitter_max = self.jitter_max.max(self.jitter);
        }
        self.previous = Some((arrival_ns, timestamp));
    }

    fn restart(&mut self) {
        self.ts_df.restart();
        self.previous = None;
    }
}

/// A packet of a leg, kept to match the other leg's (ST 2022-7).
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Kept {
    pub(crate) valid: bool,
    pub(crate) matched: bool,
    pub(crate) sequence: u16,
    pub(crate) timestamp: u32,
    pub(crate) arrival_ns: i64,
}

#[derive(Debug, Clone)]
pub(crate) struct Stream {
    pub(crate) key: Key,
    pub(crate) source_port: u16,
    pub(crate) first_ns: i64,
    pub(crate) last_ns: i64,
    pub(crate) packets: u64,
    payload_bytes: u64,
    pub(crate) payload_types: Tally,
    pub(crate) payload_lengths: Tally,
    timestamp_steps: Tally,
    pub(crate) dscp: Tally,
    pub(crate) ttl: Tally,
    vlan: Tally,
    markers: u64,
    udp_size_max: u32,
    /// Shown to be an RTP stream ([`Stream::is_stream`]) or described.
    pub(crate) confirmed: bool,
    /// The redundant pair this stream is a leg of.
    pub(crate) pair: Option<usize>,
    sequence: Sequence,
    /// Packets that were the next in order after the one before: what
    /// makes a flow of UDP an RTP stream.
    pub(crate) in_order: u64,
    previous: Option<(i64, u16, u32)>,
    intervals: Acc,
    histogram: Histogram,
    /// How far the RTP timestamp has advanced from the first packet's.
    advanced: i64,
    pending: Vec<(i64, u32)>,
    timing: Option<Timing>,
    /// The newest packets by sequence number: a few, and [`RECENT`] once
    /// the stream is a leg of a redundant pair.
    pub(crate) recent: Box<[Kept]>,
}

/// What [`Stream::packet`] tells its caller about the packet.
pub(crate) struct Taken {
    pub(crate) sequence: u16,
    pub(crate) timestamp: u32,
    pub(crate) duplicate: bool,
}

impl Stream {
    pub(crate) fn new(key: Key, datagram: &Datagram<'_>) -> Stream {
        Stream {
            key,
            source_port: datagram.source_port,
            first_ns: datagram.time_ns,
            last_ns: datagram.time_ns,
            packets: 0,
            payload_bytes: 0,
            payload_types: Tally::default(),
            payload_lengths: Tally::default(),
            timestamp_steps: Tally::default(),
            dscp: Tally::default(),
            ttl: Tally::default(),
            vlan: Tally::default(),
            markers: 0,
            udp_size_max: 0,
            confirmed: false,
            pair: None,
            sequence: Sequence::default(),
            in_order: 0,
            previous: None,
            intervals: Acc::default(),
            histogram: Histogram::intervals(),
            advanced: 0,
            pending: Vec::new(),
            timing: None,
            recent: vec![Kept::default(); RECENT_ALONE].into_boxed_slice(),
        }
    }

    /// Takes one packet. `described_rate` is the rate of the stream's
    /// description, once one is known.
    pub(crate) fn packet(
        &mut self,
        datagram: &Datagram<'_>,
        header: &RtpHeader,
        payload_len: usize,
        described_rate: Option<u32>,
    ) -> Taken {
        let now = datagram.time_ns;
        self.packets += 1;
        self.payload_bytes += payload_len as u64;
        self.payload_types.add(u32::from(header.payload_type));
        self.payload_lengths.add(payload_len as u32);
        if let Some(v) = datagram.dscp {
            self.dscp.add(u32::from(v));
        }
        if let Some(v) = datagram.ttl {
            self.ttl.add(u32::from(v));
        }
        if let Some(v) = datagram.vlan {
            self.vlan.add(u32::from(v));
        }
        self.markers += u64::from(header.marker);
        self.udp_size_max = self.udp_size_max.max(datagram.payload.len() as u32 + 8);
        let arrival = self.sequence.packet(header.sequence);
        if let Some((a0, s0, t0)) = self.previous {
            let interval = now - a0;
            self.intervals.add(interval);
            self.histogram.add(interval);
            let step = header.timestamp.wrapping_sub(t0);
            if header.sequence == s0.wrapping_add(1) {
                self.in_order += 1;
                self.timestamp_steps.add(step);
            }
            if arrival != Arrival::Restart {
                self.advanced += i64::from(step as i32);
            }
        }
        self.previous = Some((now, header.sequence, header.timestamp));
        self.last_ns = now;
        if arrival == Arrival::Restart {
            if let Some(timing) = &mut self.timing {
                timing.restart();
            }
        }
        if arrival != Arrival::Duplicate {
            self.time(now, header.timestamp, described_rate);
        }
        Taken {
            sequence: header.sequence,
            timestamp: header.timestamp,
            duplicate: arrival == Arrival::Duplicate,
        }
    }

    /// The rate the timestamps advance at against the capture's clock.
    fn measured_rate(&self) -> Option<f64> {
        let span = self.last_ns - self.first_ns;
        (span > 0 && self.advanced > 0).then(|| self.advanced as f64 * 1e9 / span as f64)
    }

    fn time(&mut self, now: i64, timestamp: u32, described_rate: Option<u32>) {
        if self.timing.is_none() {
            let named = match described_rate {
                Some(rate) if rate > 0 => Some((rate, RateFrom::Description)),
                _ => {
                    let ready = self.pending.len() >= RATE_MIN_PACKETS
                        && now - self.first_ns >= RATE_MIN_SPAN_NS;
                    ready
                        .then(|| self.measured_rate().and_then(nearest_rate))
                        .flatten()
                        .map(|rate| (rate, RateFrom::Measured))
                }
            };
            match named {
                Some((rate, from)) => {
                    let mut timing = Timing::new(rate, from);
                    for (a, t) in self.pending.drain(..) {
                        timing.arrival(a, t);
                    }
                    self.pending.shrink_to_fit();
                    self.timing = Some(timing);
                }
                None => {
                    if self.pending.len() < PENDING_MAX {
                        self.pending.push((now, timestamp));
                    }
                    return;
                }
            }
        }
        if let Some(timing) = &mut self.timing {
            timing.arrival(now, timestamp);
        }
    }

    /// Whether this flow has shown itself to be an RTP stream: enough
    /// packets, nearly all each the next in order.
    pub(crate) fn is_stream(&self, least: u64) -> bool {
        self.packets >= least && self.in_order * 4 >= (self.packets - 1) * 3
    }

    pub(crate) fn keep(&mut self, taken: &Taken, arrival_ns: i64) {
        if taken.duplicate {
            return;
        }
        let slots = self.recent.len();
        self.recent[usize::from(taken.sequence) % slots] = Kept {
            valid: true,
            matched: false,
            sequence: taken.sequence,
            timestamp: taken.timestamp,
            arrival_ns,
        };
    }

    /// Makes room for a leg's packets ([`RECENT`]), those kept so far
    /// carried over.
    pub(crate) fn widen(&mut self) {
        let wide = vec![Kept::default(); RECENT].into_boxed_slice();
        let few = std::mem::replace(&mut self.recent, wide);
        for kept in few.iter().filter(|k| k.valid) {
            self.recent[usize::from(kept.sequence) % RECENT] = *kept;
        }
    }

    pub(crate) fn measures(&self) -> Measures {
        let frames = self
            .timestamp_steps
            .mode()
            .filter(|f| *f > 0 && *f < 1 << 20);
        let (rate, rate_from) = match &self.timing {
            Some(t) => (Some(t.rate), t.from),
            None => (None, RateFrom::Unknown),
        };
        let ts_df = self.timing.as_ref().map(|t| {
            let partial = t.ts_df.so_far().map_or(0, |p| p.ts_df_ns);
            let whole = t.ts_df_acc.spread();
            TsDfReport {
                periods: whole.count,
                max_ns: (whole.max_ns.max(0) as u64).max(partial),
                mean_ns: if whole.count > 0 {
                    whole.mean_ns
                } else {
                    partial as f64
                },
                partial_ns: partial,
                series_ns: t.series.clone(),
            }
        });
        Measures {
            source: self.key.source,
            source_port: self.source_port,
            destination: self.key.destination,
            port: self.key.port,
            ssrc: self.key.ssrc,
            first_ns: self.first_ns,
            last_ns: self.last_ns,
            packets: self.packets,
            payload_bytes: self.payload_bytes,
            payload_types: self.payload_types.counts(),
            payload_lengths: self.payload_lengths.counts(),
            timestamp_steps: self.timestamp_steps.counts(),
            dscp: self.dscp.counts(),
            ttl: self.ttl.counts(),
            vlan: self.vlan.counts(),
            markers: self.markers,
            udp_size_max: self.udp_size_max,
            frames_per_packet: frames,
            sample_rate: rate,
            sample_rate_from: rate_from,
            measured_rate_hz: self.measured_rate(),
            packet_time_ns: match (frames, rate) {
                (Some(f), Some(r)) => Some(u64::from(f) * 1_000_000_000 / u64::from(r)),
                _ => None,
            },
            sequence: self.sequence.report(),
            intervals: self.intervals.spread(),
            interval_histogram: self.histogram.clone(),
            jitter_ns: self.timing.as_ref().map(|t| t.jitter),
            jitter_max_ns: self.timing.as_ref().map(|t| t.jitter_max),
            ts_df,
            capture_latency: self
                .timing
                .as_ref()
                .filter(|t| t.latency.count() > 0)
                .map(|t| t.latency.spread()),
        }
    }
}

/// The nearest of [`KNOWN_RATES`] within 2 % of `measured`.
pub(crate) fn nearest_rate(measured: f64) -> Option<u32> {
    KNOWN_RATES
        .iter()
        .copied()
        .find(|r| (measured - f64::from(*r)).abs() <= f64::from(*r) * 0.02)
}

/// What was measured of one stream, before anything is held against a
/// description or a clause.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Measures {
    /// The IP source address.
    pub source: Ipv4Addr,
    /// The UDP source port of the first packet.
    pub source_port: u16,
    /// The IP destination address.
    pub destination: Ipv4Addr,
    /// The UDP destination port.
    pub port: u16,
    /// The RTP synchronisation source.
    pub ssrc: u32,
    /// When the first packet was seen, in nanoseconds on the capture's clock.
    pub first_ns: i64,
    /// When the last packet was seen.
    pub last_ns: i64,
    /// Packets seen, duplicates included.
    pub packets: u64,
    /// The RTP payload bytes of them all.
    pub payload_bytes: u64,
    /// The RTP payload types seen.
    pub payload_types: Vec<Counted>,
    /// The RTP payload lengths seen, in bytes.
    pub payload_lengths: Vec<Counted>,
    /// The RTP timestamp's advance from each packet to the next in
    /// order: the audio frames in a packet.
    pub timestamp_steps: Vec<Counted>,
    /// The DSCPs seen.
    pub dscp: Vec<Counted>,
    /// The IP times to live seen, as they were at the capture point.
    pub ttl: Vec<Counted>,
    /// The VLAN ids seen (none when the capture kept no tags).
    pub vlan: Vec<Counted>,
    /// Packets with the RTP marker bit set.
    pub markers: u64,
    /// The largest UDP datagram (its header and payload), in octets.
    pub udp_size_max: u32,
    /// Audio frames in a packet: the most seen timestamp step.
    pub frames_per_packet: Option<u32>,
    /// The sampling rate the time measures were made with.
    pub sample_rate: Option<u32>,
    /// Where that rate came from.
    pub sample_rate_from: RateFrom,
    /// The rate the RTP timestamps advanced at against the capture's
    /// clock, in hertz.
    pub measured_rate_hz: Option<f64>,
    /// The packet time: frames in a packet over the sampling rate.
    pub packet_time_ns: Option<u64>,
    /// Loss, reordering and duplicates.
    pub sequence: SequenceReport,
    /// The time from each packet's arrival to the next's (the packet
    /// interval time of SMPTE RP 2110-25 clause 4.11.2).
    pub intervals: Spread,
    /// Those intervals, counted in buckets.
    pub interval_histogram: Histogram,
    /// The interarrival jitter of RFC 3550 clause 6.4.1 at the last
    /// packet, in nanoseconds.
    pub jitter_ns: Option<f64>,
    /// The largest that jitter was.
    pub jitter_max_ns: Option<f64>,
    /// The time-stamped delay factor.
    pub ts_df: Option<TsDfReport>,
    /// Each packet's arrival on the capture's clock less its RTP
    /// timestamp read with a media clock offset of 0, in the half cycle
    /// (2^31 sampling periods) either side of 0. The report's
    /// `timestamp_latency` is this moved to the time reference.
    pub capture_latency: Option<Spread>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn datagram(time_ns: i64) -> Datagram<'static> {
        Datagram {
            time_ns,
            source: Ipv4Addr::new(192, 0, 2, 1),
            destination: Ipv4Addr::new(239, 1, 1, 1),
            source_port: 5004,
            destination_port: 5004,
            dscp: Some(34),
            ttl: Some(16),
            vlan: None,
            payload: &[],
        }
    }

    fn stream(first_ns: i64) -> Stream {
        let d = datagram(first_ns);
        Stream::new(
            Key {
                destination: d.destination,
                port: 5004,
                source: d.source,
                ssrc: 7,
            },
            &d,
        )
    }

    fn header(sequence: u16, timestamp: u32) -> RtpHeader {
        RtpHeader {
            marker: false,
            payload_type: 97,
            sequence,
            timestamp,
            ssrc: 7,
        }
    }

    #[test]
    fn the_rate_is_named_from_the_wire_when_nothing_describes_it() {
        let mut s = stream(0);
        for i in 0..400u32 {
            s.packet(
                &datagram(i64::from(i) * 1_000_000),
                &header(i as u16, i * 48),
                288,
                None,
            );
        }
        let m = s.measures();
        assert_eq!(m.sample_rate, Some(48_000));
        assert_eq!(m.sample_rate_from, RateFrom::Measured);
        assert_eq!(m.frames_per_packet, Some(48));
        assert_eq!(m.packet_time_ns, Some(1_000_000));
        // Every packet was timed, those held before the rate was named too.
        assert_eq!(m.capture_latency.unwrap().count, 400);
        assert_eq!(m.ts_df.unwrap().max_ns, 0);
    }

    #[test]
    fn a_rate_near_none_is_left_unknown() {
        let mut s = stream(0);
        for i in 0..400u32 {
            s.packet(
                &datagram(i64::from(i) * 1_000_000),
                &header(i as u16, i * 60),
                288,
                None,
            );
        }
        let m = s.measures();
        assert_eq!(
            (m.sample_rate, m.sample_rate_from),
            (None, RateFrom::Unknown)
        );
        assert!((m.measured_rate_hz.unwrap() - 60_000.0).abs() < 200.0);
        assert!(m.ts_df.is_none());
    }

    #[test]
    fn latency_is_arrival_less_timestamp_and_survives_the_timestamp_wrap() {
        // The timestamp is the arrival time less 3 ms, at 48 kHz, and
        // wraps 100 packets in.
        let mut s = stream(0);
        let start_ns: i64 = ((1i64 << 32) - 100 * 48) * 1_000_000_000 / 48_000 + 3_000_000;
        for i in 0..300i64 {
            let now = start_ns + i * 1_000_000;
            let ts = (((now - 3_000_000) as i128 * 48_000 / 1_000_000_000) & 0xffff_ffff) as u32;
            s.packet(&datagram(now), &header(i as u16, ts), 288, Some(48_000));
        }
        let l = s.measures().capture_latency.unwrap();
        assert_eq!(l.count, 300);
        assert!((l.min_ns - 3_000_000).abs() < 21_000, "{l:?}");
        assert!((l.max_ns - 3_000_000).abs() < 21_000, "{l:?}");
    }

    #[test]
    fn jitter_of_a_late_packet_shows_in_the_delay_factor() {
        let mut s = stream(0);
        for i in 0..1500u32 {
            let late = if i == 700 { 2_500_000 } else { 0 };
            s.packet(
                &datagram(i64::from(i) * 1_000_000 + late),
                &header(i as u16, i * 48),
                288,
                Some(48_000),
            );
        }
        let t = s.measures().ts_df.unwrap();
        assert_eq!(t.periods, 1);
        assert_eq!(t.max_ns, 2_500_000);
        assert_eq!(t.series_ns, vec![2_500_000]);
    }
}
