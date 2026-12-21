// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The time-stamped delay factor (TS-DF) of an RTP stream, as EBU Tech 3337
//! clause 3.1 defines it and SMPTE RP 2110-25 clause 4.11.1 names it for
//! ST 2110-30 audio (its "audio delay variance", which that clause equates
//! with AES67's sender jitter of AES67 clause 7.5). No I/O.
//!
//! Arrivals are taken in periods of 1 second of arrival time. The first
//! packet of a period is its reference, with no delay variation; every
//! other packet `i` of the period has the relative transit time
//! `D(i, 0) = (R(i) − R(0)) − (S(i) − S(0))`, `R` its arrival time and `S`
//! its RTP timestamp, both in the same unit. When the period ends, its
//! TS-DF is the largest `D` less the smallest, the reference's 0 among
//! them: how much de-jitter buffer that second needed.
//!
//! As the method says: loss does not change it (packets that never come
//! have no `D`), nor does a drift between the sender's and the receiver's
//! clocks get taken out. Over one period, a rate difference of `p` parts
//! per million between the clock that stamps the arrivals and the
//! sender's media clock adds up to `p` µs; arrivals stamped on a clock
//! locked to the same PTP time as the sender add none.
//!
//! Computed exactly: `D` is held in nanoseconds times the sampling rate,
//! so no rounding builds up within a period; the figure handed out is
//! rounded to the nearest nanosecond once.

/// One period's length: 1 second (EBU Tech 3337 clause 3.1).
pub const PERIOD_NS: i64 = 1_000_000_000;

/// One completed period's figure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Period {
    /// Its TS-DF, `D(Max) − D(Min)`, in nanoseconds.
    pub ts_df_ns: u64,
    /// Packets measured in it, the reference included.
    pub packets: u32,
}

/// Gathers TS-DF periods from a stream's arrivals.
#[derive(Debug, Clone)]
pub struct TsDf {
    sample_rate: i64,
    /// The period's reference: its arrival time (ns) and RTP timestamp.
    reference: Option<(i64, u32)>,
    /// The smallest and largest `D` of the period, in ns × sample rate.
    low: i64,
    high: i64,
    packets: u32,
}

impl TsDf {
    /// For a stream whose RTP timestamps count `sample_rate` a second.
    /// A rate of 0 is taken as 1, so nothing divides by 0.
    pub fn new(sample_rate: u32) -> Self {
        TsDf {
            sample_rate: i64::from(sample_rate.max(1)),
            reference: None,
            low: 0,
            high: 0,
            packets: 0,
        }
    }

    /// Takes one packet that arrived at `arrival_ns` (any clock in
    /// nanoseconds) with RTP timestamp `timestamp`. Returns the period
    /// that this arrival ended, if it ended one: an arrival 1 second or
    /// more after the period's reference ends it and is the next period's
    /// reference.
    ///
    /// Timestamps are compared as a signed 32-bit difference, so a stream
    /// that wraps its timestamps is measured straight through; a jump in
    /// them (a sender's restart) is not delay variation, and the caller
    /// should call [`TsDf::restart`] for it.
    pub fn arrival(&mut self, arrival_ns: i64, timestamp: u32) -> Option<Period> {
        let Some((r0, s0)) = self.reference else {
            self.begin(arrival_ns, timestamp);
            return None;
        };
        let since = arrival_ns.wrapping_sub(r0);
        if since >= PERIOD_NS {
            let ended = self.period();
            self.begin(arrival_ns, timestamp);
            return Some(ended);
        }
        // Within the period `since` is under 1 s (or an arrival stamped
        // before the reference, as far back as a clock may be), and the
        // timestamps' difference under 2^31: no overflow at any rate a
        // u32 holds.
        let sent = i64::from(timestamp.wrapping_sub(s0) as i32);
        let d = since
            .saturating_mul(self.sample_rate)
            .saturating_sub(sent.saturating_mul(1_000_000_000));
        self.low = self.low.min(d);
        self.high = self.high.max(d);
        self.packets = self.packets.saturating_add(1);
        None
    }

    /// Forgets the period in progress, without a figure for it: the next
    /// arrival is a new reference. For a gap that is not the network's
    /// (the machine slept, the interface was away) or a restart of the
    /// stream's timestamps.
    pub fn restart(&mut self) {
        self.reference = None;
    }

    /// The period in progress so far, if one has begun: its TS-DF up to
    /// the last arrival. Not a full period's figure.
    pub fn so_far(&self) -> Option<Period> {
        self.reference.map(|_| self.period())
    }

    fn begin(&mut self, arrival_ns: i64, timestamp: u32) {
        self.reference = Some((arrival_ns, timestamp));
        (self.low, self.high, self.packets) = (0, 0, 1);
    }

    fn period(&self) -> Period {
        let spread = self.high.abs_diff(self.low);
        let rate = self.sample_rate as u64;
        Period {
            ts_df_ns: spread / rate + u64::from(spread % rate >= rate.div_ceil(2)),
            packets: self.packets,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    /// Feeds `(arrival_ns, timestamp)` pairs and returns the periods ended.
    fn run(rate: u32, arrivals: impl IntoIterator<Item = (i64, u32)>) -> Vec<Period> {
        let mut ts_df = TsDf::new(rate);
        arrivals
            .into_iter()
            .filter_map(|(r, s)| ts_df.arrival(r, s))
            .collect()
    }

    /// 48 kHz, 125 µs packets (6 frames), each arriving at its nominal time
    /// plus `offset(n)`.
    fn level_b(seconds: i64, offset: impl Fn(i64) -> i64) -> Vec<(i64, u32)> {
        (0..seconds * 8000 + 1)
            .map(|n| (n * 125_000 + offset(n), (n * 6) as u32))
            .collect()
    }

    #[test]
    fn a_perfectly_regular_stream_has_none() {
        let periods = run(48_000, level_b(3, |_| 0));
        assert_eq!(periods.len(), 3);
        for period in periods {
            assert_eq!(period.ts_df_ns, 0);
            assert_eq!(period.packets, 8000);
        }
    }

    #[test]
    fn one_late_packet_is_its_lateness() {
        // Packet 100 is 300 µs late: D(max) = 300 µs, D(min) = 0.
        let periods = run(48_000, level_b(1, |n| if n == 100 { 300_000 } else { 0 }));
        assert_eq!(periods[0].ts_df_ns, 300_000);
    }

    #[test]
    fn early_and_late_both_count_by_their_sign() {
        // One packet 200 µs late and one 50 µs early: max − min = 250 µs,
        // where an absolute deviation would give 200 µs.
        let periods = run(
            48_000,
            level_b(1, |n| match n {
                10 => 200_000,
                20 => -50_000,
                _ => 0,
            }),
        );
        assert_eq!(periods[0].ts_df_ns, 250_000);
    }

    #[test]
    fn a_late_reference_is_seen_as_every_other_packet_early() {
        // The reference itself 400 µs late: every other D is −400 µs.
        let periods = run(48_000, level_b(2, |n| if n == 0 { 400_000 } else { 0 }));
        assert_eq!(periods[0].ts_df_ns, 400_000);
    }

    #[test]
    fn a_constant_delay_is_not_variation() {
        let periods = run(48_000, level_b(2, |_| 3_000_000));
        assert!(periods.iter().all(|p| p.ts_df_ns == 0), "{periods:?}");
    }

    #[test]
    fn each_period_stands_alone() {
        // A 1 ms hold-up in the first second only.
        let periods = run(
            48_000,
            level_b(3, |n| if n == 4000 { 1_000_000 } else { 0 }),
        );
        let figures: Vec<u64> = periods.iter().map(|p| p.ts_df_ns).collect();
        assert_eq!(figures, [1_000_000, 0, 0]);
    }

    #[test]
    fn a_burst_after_a_stall_is_the_stall() {
        // The sender stalls for 2 ms, then sends the 16 packets it owes at
        // once, with the timestamps they should have had: the first of them
        // is 2 ms late, the last on time.
        let periods = run(
            48_000,
            level_b(1, |n| {
                if (1000..1016).contains(&n) {
                    1016 * 125_000 - n * 125_000
                } else {
                    0
                }
            }),
        );
        assert_eq!(periods[0].ts_df_ns, 2_000_000);
    }

    #[test]
    fn loss_does_not_change_it() {
        let arrivals = level_b(1, |n| if n == 50 { 100_000 } else { 0 })
            .into_iter()
            .enumerate()
            .filter(|(i, _)| i % 7 != 3)
            .map(|(_, a)| a);
        assert_eq!(run(48_000, arrivals)[0].ts_df_ns, 100_000);
    }

    #[test]
    fn a_clock_rate_difference_adds_its_drift_over_the_period() {
        // Arrivals stamped on a clock 50 ppm fast: 1 s of packets drifts
        // by 50 µs, all of it in the figure (the method takes none out).
        let periods = run(
            48_000,
            (0..8001i64).map(|n| (n * 125_000 + n * 125_000 * 50 / 1_000_000, (n * 6) as u32)),
        );
        // The last packet of the period is 7999 × 125 µs × 50 ppm late
        // (49,993.75 ns, stamped to the nanosecond below).
        assert_eq!(periods[0].ts_df_ns, 49_993);
    }

    #[test]
    fn exact_at_rates_that_do_not_divide_a_second() {
        // 44.1 kHz in 1 ms packets of 44 or 45 frames, by the timestamps:
        // arrival exactly at each packet's sampling time is no variation.
        let mut arrivals = Vec::new();
        for n in 0..2001i64 {
            let frame = n * 441 / 10;
            arrivals.push((frame * 1_000_000_000 / 44_100, frame as u32));
        }
        let periods = run(44_100, arrivals);
        // Truncating each arrival to the nanosecond leaves under 1 ns.
        assert!(periods.iter().all(|p| p.ts_df_ns <= 1), "{periods:?}");
    }

    #[test]
    fn through_a_timestamp_wrap() {
        let start = u32::MAX - 3000;
        let periods = run(
            48_000,
            (0..8001i64).map(|n| {
                let late = if n == 900 { 70_000 } else { 0 };
                (n * 125_000 + late, start.wrapping_add((n * 6) as u32))
            }),
        );
        assert_eq!(periods[0].ts_df_ns, 70_000);
    }

    #[test]
    fn a_restart_drops_the_period_in_progress() {
        let mut ts_df = TsDf::new(48_000);
        ts_df.arrival(0, 0);
        ts_df.arrival(125_000, 6);
        ts_df.arrival(250_000 + 900_000, 12); // 900 µs late
        assert_eq!(ts_df.so_far().map(|p| p.ts_df_ns), Some(900_000));
        ts_df.restart();
        assert_eq!(ts_df.so_far(), None);
        // A new reference, with timestamps unrelated to the old.
        assert_eq!(ts_df.arrival(10_000_000, 77_777), None);
        assert_eq!(ts_df.arrival(10_125_000, 77_783), None);
        let ended = ts_df.arrival(1_010_000_000, 77_777 + 48_000);
        assert_eq!(
            ended,
            Some(Period {
                ts_df_ns: 0,
                packets: 2
            })
        );
    }

    #[test]
    fn a_long_silence_ends_the_period_without_overflow() {
        let mut ts_df = TsDf::new(384_000);
        ts_df.arrival(0, 0);
        // Ten years later, and a timestamp far from the reference's.
        let ended = ts_df.arrival(10 * 365 * 86_400 * PERIOD_NS, 0x8000_0000);
        assert_eq!(ended.map(|p| p.packets), Some(1));
        // And one stamped long before the reference: saturated, not
        // wrapped.
        assert_eq!(
            ts_df.arrival(10 * 365 * 86_400 * PERIOD_NS - (1 << 62), 5),
            None
        );
        assert!(ts_df.so_far().is_some_and(|p| p.ts_df_ns > 1 << 40));
    }
}
