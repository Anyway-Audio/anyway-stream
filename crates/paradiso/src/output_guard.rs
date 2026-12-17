// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The guard every sound card output passes through: samples that are not
//! numbers become silence, samples beyond what the card's format can hold
//! are clamped to its full scale, and subnormal samples become zero.
//!
//! A sum of feeds, or a resampler's overshoot on a full-scale signal, can
//! go past full scale, and an absurdly large sample can become infinite or
//! not a number on the way. A float sample outside full scale does not
//! clip on every path to a card: the conversion to 24-bit integers that
//! `cpal` uses (`dasp_sample` 0.11, `f32` to `I24`) has no range check,
//! and the card keeps the low 24 bits, so any sample outside -1.0 to just
//! under +1.0 wraps, its sign possibly flipped: +1.0 comes out as the most
//! negative 24-bit value, and -1 - 2^-23 as the most positive, each a
//! full-scale click of the wrong polarity. [`OutputLimit::integer`] is the
//! clamp that keeps such a conversion in range.
//!
//! [`guard`] runs in a sound card's callback: it asks for no memory, takes
//! no lock, and [`GuardCounters`] counts with relaxed atomics.

use std::sync::atomic::{AtomicU64, Ordering};

/// The range a card's samples are clamped to.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OutputLimit {
    low: f32,
    high: f32,
}

impl OutputLimit {
    /// A float card's full scale: -1.0 to 1.0.
    pub const FLOAT: OutputLimit = OutputLimit {
        low: -1.0,
        high: 1.0,
    };

    /// A float card allowed headroom above full scale: nothing is clamped
    /// (samples that are not numbers still become silence, and subnormals
    /// zero). For float cards only: an integer card cannot hold it.
    pub const FLOAT_HEADROOM: OutputLimit = OutputLimit {
        low: f32::NEG_INFINITY,
        high: f32::INFINITY,
    };

    /// The full scale of a card of signed `bits`-bit integer samples
    /// (2 to 32), for a conversion that multiplies by 2^(bits-1) and
    /// truncates, as `dasp_sample`'s (and so `cpal`'s) does: from -1.0 to
    /// the largest `f32` no greater than (2^(bits-1) - 1) / 2^(bits-1).
    /// For 16 and 24 bits that is exactly the largest integer value
    /// (32767/32768, 8388607/8388608); for 32 bits, whose largest value an
    /// `f32` cannot hold, it is the largest `f32` below 1.0, which converts
    /// to 2147483520.
    ///
    /// # Panics
    ///
    /// If `bits` is not from 2 to 32.
    pub fn integer(bits: u32) -> OutputLimit {
        assert!(
            (2..=32).contains(&bits),
            "an integer card's samples are 2 to 32 bits, not {bits}"
        );
        let scale = (1u64 << (bits - 1)) as f64;
        // Exact in an f64 for every width allowed.
        let largest = (scale - 1.0) / scale;
        let mut high = largest as f32;
        if high as f64 > largest {
            // Rounded up: take the float below (positive, so one less in
            // its bits).
            high = f32::from_bits(high.to_bits() - 1);
        }
        OutputLimit { low: -1.0, high }
    }

    /// The lowest sample let through.
    pub fn low(&self) -> f32 {
        self.low
    }

    /// The highest sample let through.
    pub fn high(&self) -> f32 {
        self.high
    }
}

/// What [`guard`] changed in a block, or a card's [`GuardCounters`] in
/// all.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct GuardCounts {
    /// Samples beyond the card's full scale, clamped to it.
    pub clamped: u64,
    /// Samples that were not numbers (NaN, or infinite), made silence.
    pub non_finite: u64,
}

impl GuardCounts {
    /// `clamped` samples clamped and `non_finite` made silence.
    pub fn new(clamped: u64, non_finite: u64) -> GuardCounts {
        GuardCounts {
            clamped,
            non_finite,
        }
    }

    /// Nothing clamped, nothing made silence.
    pub fn is_clean(&self) -> bool {
        self.clamped == 0 && self.non_finite == 0
    }
}

/// Guards one block for a card, in place: a sample that is not a number
/// becomes 0.0, one beyond `limit` becomes its bound, and a subnormal one
/// becomes 0.0 (uncounted: it is no change anyone can hear). Gives what it
/// changed. Asks for no memory and takes no lock.
#[inline]
pub fn guard(samples: &mut [f32], limit: OutputLimit) -> GuardCounts {
    let mut counts = GuardCounts::default();
    for sample in samples {
        let mut value = *sample;
        if !value.is_finite() {
            counts.non_finite += 1;
            *sample = 0.0;
            continue;
        }
        if value > limit.high {
            value = limit.high;
            counts.clamped += 1;
        } else if value < limit.low {
            value = limit.low;
            counts.clamped += 1;
        }
        if value.abs() < f32::MIN_POSITIVE {
            value = 0.0;
        }
        *sample = value;
    }
    counts
}

/// A card's counts of what [`guard`] changed, since it opened: written by
/// its callback, read by anyone, with relaxed atomics.
#[derive(Debug, Default)]
pub struct GuardCounters {
    clamped: AtomicU64,
    non_finite: AtomicU64,
}

impl GuardCounters {
    /// Counters at zero.
    pub fn new() -> GuardCounters {
        GuardCounters::default()
    }

    /// [`guard`]s `samples` to `limit` and counts what it changed. Asks for
    /// no memory and takes no lock.
    #[inline]
    pub fn guard(&self, samples: &mut [f32], limit: OutputLimit) -> GuardCounts {
        let counts = guard(samples, limit);
        self.add(counts);
        counts
    }

    /// Counts `counts`.
    #[inline]
    pub fn add(&self, counts: GuardCounts) {
        if counts.clamped > 0 {
            self.clamped.fetch_add(counts.clamped, Ordering::Relaxed);
        }
        if counts.non_finite > 0 {
            self.non_finite
                .fetch_add(counts.non_finite, Ordering::Relaxed);
        }
    }

    /// Everything counted so far.
    pub fn read(&self) -> GuardCounts {
        GuardCounts {
            clamped: self.clamped.load(Ordering::Relaxed),
            non_finite: self.non_finite.load(Ordering::Relaxed),
        }
    }
}

/// The words a status line uses for `counts` since the card opened:
/// "N samples clamped, M non-finite", `None` when both are nought.
pub fn guard_words(counts: GuardCounts) -> Option<String> {
    (!counts.is_clean()).then(|| {
        format!(
            "{} samples clamped, {} non-finite",
            counts.clamped, counts.non_finite
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SUBNORMAL: f32 = f32::MIN_POSITIVE / 4.0;

    #[test]
    fn integer_limits_are_the_largest_values_each_width_holds() {
        assert_eq!(OutputLimit::integer(16).high(), 32_767.0 / 32_768.0);
        assert_eq!(OutputLimit::integer(24).high(), 8_388_607.0 / 8_388_608.0);
        assert_eq!(OutputLimit::integer(32).high(), f32::from_bits(0x3F7F_FFFF));
        assert!(OutputLimit::integer(32).high() < 1.0);
        for bits in [16, 24, 32] {
            assert_eq!(OutputLimit::integer(bits).low(), -1.0);
        }
        // Each scaled by its width is in range, exactly.
        assert_eq!(OutputLimit::integer(16).high() * 32_768.0, 32_767.0);
        assert_eq!(OutputLimit::integer(24).high() * 8_388_608.0, 8_388_607.0);
        assert!((OutputLimit::integer(32).high() as f64) * 2_147_483_648.0 <= i32::MAX as f64);
    }

    #[test]
    #[should_panic]
    fn a_64_bit_integer_limit_is_refused() {
        let _ = OutputLimit::integer(64);
    }

    #[test]
    fn the_float_limit_clamps_to_full_scale_and_counts() {
        let mut block = [0.5, 1.0, -1.0, 1.5, -2.0, f32::MAX, f32::MIN];
        let counts = guard(&mut block, OutputLimit::FLOAT);
        assert_eq!(block, [0.5, 1.0, -1.0, 1.0, -1.0, 1.0, -1.0]);
        assert_eq!(
            counts,
            GuardCounts {
                clamped: 4,
                non_finite: 0
            }
        );
    }

    #[test]
    fn samples_that_are_not_numbers_become_silence() {
        for limit in [
            OutputLimit::FLOAT,
            OutputLimit::FLOAT_HEADROOM,
            OutputLimit::integer(24),
        ] {
            let mut block = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.25];
            let counts = guard(&mut block, limit);
            assert_eq!(block, [0.0, 0.0, 0.0, 0.25]);
            assert_eq!(
                counts,
                GuardCounts {
                    clamped: 0,
                    non_finite: 3
                }
            );
        }
    }

    #[test]
    fn headroom_clamps_nothing_but_still_silences_what_is_not_a_number() {
        let mut block = [1.5, -3.0, f32::MAX, f32::NAN, SUBNORMAL];
        let counts = guard(&mut block, OutputLimit::FLOAT_HEADROOM);
        assert_eq!(block, [1.5, -3.0, f32::MAX, 0.0, 0.0]);
        assert_eq!(
            counts,
            GuardCounts {
                clamped: 0,
                non_finite: 1
            }
        );
    }

    #[test]
    fn subnormals_become_zero_uncounted() {
        let mut block = [SUBNORMAL, -SUBNORMAL, f32::MIN_POSITIVE, -0.0];
        let counts = guard(&mut block, OutputLimit::FLOAT);
        assert_eq!(block[0].to_bits(), 0);
        assert_eq!(block[1].to_bits(), 0);
        assert_eq!(block[2], f32::MIN_POSITIVE);
        assert_eq!(block[3], 0.0);
        assert!(counts.is_clean());
    }

    #[test]
    fn counters_add_up_across_blocks() {
        let counters = GuardCounters::new();
        counters.guard(&mut [2.0, f32::NAN], OutputLimit::FLOAT);
        counters.guard(&mut [-2.0, 0.0, f32::INFINITY], OutputLimit::FLOAT);
        assert_eq!(
            counters.read(),
            GuardCounts {
                clamped: 2,
                non_finite: 2
            }
        );
    }

    #[test]
    fn the_status_words_are_said_only_when_something_was_changed() {
        assert_eq!(guard_words(GuardCounts::default()), None);
        assert_eq!(
            guard_words(GuardCounts {
                clamped: 12,
                non_finite: 0
            })
            .as_deref(),
            Some("12 samples clamped, 0 non-finite")
        );
    }
}
