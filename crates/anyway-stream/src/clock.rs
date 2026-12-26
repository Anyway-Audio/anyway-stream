// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Time bases.
//!
//! Three clocks matter to a stream. *Local* time is this machine's monotonic
//! clock in nanoseconds. *PTP* time is the network's shared clock (TAI
//! nanoseconds since 1970). The *media* clock counts audio frames since the
//! PTP epoch; an RTP timestamp is that count, plus the stream's offset,
//! truncated to 32 bits.

/// A straight-line map from local time to PTP time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClockModel {
    /// A local time, in nanoseconds.
    pub local_ref: i64,
    /// The PTP time at `local_ref`, in nanoseconds.
    pub ptp_ref: i64,
    /// How much faster PTP time runs than local time, as a fraction
    /// (20e-6 is 20 parts per million).
    pub drift: f64,
}

impl ClockModel {
    /// A model with no drift that reads `ptp_ns` at local time `local_ns`.
    pub fn fixed(local_ns: i64, ptp_ns: i64) -> Self {
        ClockModel {
            local_ref: local_ns,
            ptp_ref: ptp_ns,
            drift: 0.0,
        }
    }

    /// The PTP time, in nanoseconds, at local time `local_ns` (nanoseconds).
    /// Saturates at the `i64` limits rather than panicking.
    pub fn ptp_ns(&self, local_ns: i64) -> i64 {
        // Saturating: a model built from a hostile master's times must not
        // panic, and is wrong whatever it gives.
        let elapsed = local_ns.saturating_sub(self.local_ref);
        self.ptp_ref
            .saturating_add(elapsed)
            .saturating_add((elapsed as f64 * self.drift).round() as i64)
    }

    /// The local time, in nanoseconds, at PTP time `ptp_ns` (nanoseconds): the
    /// inverse of [`ClockModel::ptp_ns`]. Saturates at the `i64` limits.
    pub fn local_ns(&self, ptp_ns: i64) -> i64 {
        let elapsed = ptp_ns.saturating_sub(self.ptp_ref);
        self.local_ref
            .saturating_add((elapsed as f64 / (1.0 + self.drift)).round() as i64)
    }
}

impl ClockModel {
    /// The model, or its absence, as four words for a
    /// [`crate::ring::Snapshot`].
    pub(crate) fn to_words(model: Option<ClockModel>) -> [u64; 4] {
        match model {
            Some(model) => [
                1,
                model.local_ref as u64,
                model.ptp_ref as u64,
                model.drift.to_bits(),
            ],
            None => [0; 4],
        }
    }

    pub(crate) fn from_words([present, local_ref, ptp_ref, drift]: [u64; 4]) -> Option<Self> {
        (present != 0).then_some(ClockModel {
            local_ref: local_ref as i64,
            ptp_ref: ptp_ref as i64,
            drift: f64::from_bits(drift),
        })
    }
}

/// Something that knows what time it is on a stream's clock: a PTP
/// service, or a clock recovered from the stream itself.
pub trait ClockSource: Send + Sync {
    /// The current model, if there is a time to give.
    fn clock(&self) -> Option<ClockModel>;
    /// The same for a real-time thread: it never waits. The outer `None`
    /// means the clock was being updated at that instant; carry on with
    /// the last answer.
    fn try_clock(&self) -> Option<Option<ClockModel>>;
    /// Whether the time it gives now is the stream's own, recovered from
    /// its packets' arrival, rather than the network's PTP time; `None`
    /// when it does not say (the default). A receive's clock says, and its
    /// answer changes when the receive is retimed (see
    /// [`crate::playout::LinkOffset::follow_timing`]). Never waits: for a
    /// real-time thread.
    fn stream_timed(&self) -> Option<bool> {
        None
    }
    /// For a stream's own clock ([`ClockSource::stream_timed`]): the local
    /// time ([`crate::net::local_now_ns`]) of the first packet it has been
    /// recovered from since it last began afresh. In its first moments it
    /// still moves to the earliest packets, so what plays by it may want to
    /// listen for a while. `None` (the default) for any other clock, and when
    /// it does not say. A clock that passes another's time on has to pass
    /// this on too, as well as [`ClockSource::stream_timed`]: a stream's own
    /// clock that does not say is listened to for 200 ms by every feed, and
    /// two feeds of one stream may then play apart. Never waits: for a
    /// real-time thread.
    fn began_ns(&self) -> Option<i64> {
        None
    }
}

/// Converts between PTP time and a stream's frame count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaClock {
    /// The stream's sample rate, in frames per second.
    pub sample_rate: u32,
    /// RTP timestamp at the PTP epoch (`mediaclk:direct=` in the SDP).
    pub offset: u32,
}

impl MediaClock {
    /// Whole frames elapsed since the PTP epoch.
    pub fn frame(&self, ptp_ns: i64) -> i64 {
        (ptp_ns as i128 * self.sample_rate as i128).div_euclid(1_000_000_000) as i64
    }

    /// The frame current at a PTP time, and how far through it that time
    /// is (0.0..1.0).
    pub fn position(&self, ptp_ns: i64) -> (i64, f64) {
        let scaled = ptp_ns as i128 * self.sample_rate as i128;
        let frame = scaled.div_euclid(1_000_000_000) as i64;
        (frame, scaled.rem_euclid(1_000_000_000) as f64 / 1e9)
    }

    /// The PTP time at which `frame` begins, rounded up to a nanosecond.
    pub fn ptp_ns(&self, frame: i64) -> i64 {
        let rate = self.sample_rate as i128;
        ((frame as i128 * 1_000_000_000 + rate - 1).div_euclid(rate)) as i64
    }

    /// The RTP timestamp of a frame.
    pub fn timestamp(&self, frame: i64) -> u32 {
        (frame as u32).wrapping_add(self.offset)
    }

    /// The RTP timestamp current at a PTP time.
    pub fn timestamp_at(&self, ptp_ns: i64) -> u32 {
        self.timestamp(self.frame(ptp_ns))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PTP_NOW: i64 = 1_797_000_000_000_000_000;

    #[test]
    fn model_applies_drift_both_ways() {
        let model = ClockModel {
            local_ref: 1_000,
            ptp_ref: PTP_NOW,
            drift: 50e-6,
        };
        assert_eq!(model.ptp_ns(1_000), PTP_NOW);
        // One second of local time is one second plus 50 µs of PTP time.
        assert_eq!(model.ptp_ns(1_000_001_000), PTP_NOW + 1_000_050_000);
        assert_eq!(model.local_ns(PTP_NOW + 1_000_050_000), 1_000_001_000);
        assert_eq!(model.ptp_ns(-999_999_000), PTP_NOW - 1_000_050_000);
    }

    #[test]
    fn frames_and_time_agree() {
        let clock = MediaClock {
            sample_rate: 48_000,
            offset: 0,
        };
        assert_eq!(clock.frame(0), 0);
        assert_eq!(clock.frame(1_000_000_000), 48_000);
        assert_eq!(clock.frame(20_833), 0);
        assert_eq!(clock.frame(20_834), 1);
        for frame in [0, 1, 47, 48_000, 86_256_000_000_123] {
            let start = clock.ptp_ns(frame);
            assert_eq!(clock.frame(start), frame);
            assert_eq!(clock.frame(start - 1), frame - 1);
        }
    }

    #[test]
    fn timestamps_wrap_and_take_the_offset() {
        let clock = MediaClock {
            sample_rate: 48_000,
            offset: 10,
        };
        assert_eq!(clock.timestamp(0), 10);
        assert_eq!(clock.timestamp((1 << 32) - 5), 5);
        assert_eq!(clock.timestamp((1 << 32) + 7), 17);
        let frame = clock.frame(PTP_NOW);
        assert_eq!(clock.timestamp_at(PTP_NOW), (frame as u32).wrapping_add(10));
    }
}
