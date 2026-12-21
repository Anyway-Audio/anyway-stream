// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Clock quality, once for every Anyway program: the clockClass,
//! clockAccuracy and offsetScaledLogVariance a clock announces, how each
//! is encoded, how they are named for people, and which of two is the
//! better clock.
//!
//! The rule (the owner's, for every Anyway clock): clocks are ranked by
//! their true quality. A clock states in these three fields only what it
//! can show; a figure it cannot show is announced as unknown
//! ([`ACCURACY_UNKNOWN`], [`VARIANCE_UNKNOWN`]), never as a good value.
//! Rank is forced, where it must be, with priority1 alone.
//!
//! Anyway Stream's ordinary clock, Anyway Clock's appliance and Anyway
//! Route (through WebAssembly) all take their encoding and comparison
//! from here, so that no two of them can disagree about which clock is
//! better or what a figure means.
//!
//! References are to IEEE 1588-2019: clockClass 7.6.2.5 (Table 4),
//! clockAccuracy 7.6.2.6 (Table 5), offsetScaledLogVariance 7.6.2.7 and
//! 7.6.3.3, the data set comparison 9.3.4.

use alloc::format;
use alloc::string::String;

use super::Announce;

/// clockClass of a clock locked to a primary reference on the PTP
/// timescale (GNSS) (Table 4).
pub const CLASS_PRIMARY: u8 = 6;
/// clockClass of a clock in holdover from a primary reference, within its
/// holdover specification (Table 4).
pub const CLASS_HOLDOVER: u8 = 7;
/// clockClass of a clock no other class fits: free running, no traceable
/// source (Table 4).
pub const CLASS_DEFAULT: u8 = 248;
/// clockClass of a slave-only clock (Table 4).
pub const CLASS_SLAVE_ONLY: u8 = 255;

/// clockAccuracy "Unknown" (Table 5): what a clock states when the
/// information to bound its error is not available (7.6.2.6).
pub const ACCURACY_UNKNOWN: u8 = 0xFE;

/// offsetScaledLogVariance 0xFFFF: the variance is too large to be
/// represented or has not been computed (7.6.3.3).
pub const VARIANCE_UNKNOWN: u16 = 0xFFFF;

/// PTP_SCALED_LOG_VARIANCE_HYSTERESIS (7.6.3.3): 2^7 in the scaled
/// log2 (half a step of log2 of the variance).
pub const VARIANCE_HYSTERESIS: i32 = 1 << 7;

/// The clockAccuracy enumeration (Table 5) as (code, bound in
/// nanoseconds), finest first. 0x31 is "worse than 10 s", an infinite
/// bound here.
pub const ACCURACY_TABLE: [(u8, f64); 27] = [
    (0x17, 0.001),
    (0x18, 0.0025),
    (0x19, 0.01),
    (0x1A, 0.025),
    (0x1B, 0.1),
    (0x1C, 0.25),
    (0x1D, 1.0),
    (0x1E, 2.5),
    (0x1F, 10.0),
    (0x20, 25.0),
    (0x21, 100.0),
    (0x22, 250.0),
    (0x23, 1_000.0),
    (0x24, 2_500.0),
    (0x25, 10_000.0),
    (0x26, 25_000.0),
    (0x27, 100_000.0),
    (0x28, 250_000.0),
    (0x29, 1_000_000.0),
    (0x2A, 2_500_000.0),
    (0x2B, 10_000_000.0),
    (0x2C, 25_000_000.0),
    (0x2D, 100_000_000.0),
    (0x2E, 250_000_000.0),
    (0x2F, 1_000_000_000.0),
    (0x30, 10_000_000_000.0),
    (0x31, f64::INFINITY),
];

/// The smallest clockAccuracy whose bound covers `bound_ns`, a bound on
/// the clock's time error in nanoseconds (7.6.2.6 asks for a conservative
/// estimate, so the bound is rounded up to a code, never down).
/// [`ACCURACY_UNKNOWN`] when the bound is not a number or negative.
pub fn accuracy_for(bound_ns: f64) -> u8 {
    if bound_ns.is_nan() || bound_ns < 0.0 {
        return ACCURACY_UNKNOWN;
    }
    ACCURACY_TABLE
        .iter()
        .find(|(_, bound)| bound_ns <= *bound)
        .map_or(0x31, |(code, _)| *code)
}

/// The bound, nanoseconds, a clockAccuracy code states; `None` for
/// unknown, reserved and profile-defined codes.
pub fn accuracy_bound_ns(code: u8) -> Option<f64> {
    ACCURACY_TABLE
        .iter()
        .find(|(c, _)| *c == code)
        .map(|(_, bound)| *bound)
}

/// Names a clockAccuracy for people: "within 100 ns", "unknown".
pub fn accuracy_text(code: u8) -> String {
    match accuracy_bound_ns(code) {
        Some(b) if b.is_infinite() => "worse than 10 s".into(),
        Some(b) if b >= 1e9 => format!("within {} s", b / 1e9),
        Some(b) if b >= 1e6 => format!("within {} ms", b / 1e6),
        Some(b) if b >= 1e3 => format!("within {} us", b / 1e3),
        Some(b) if b >= 1.0 => format!("within {b} ns"),
        Some(b) => format!("within {} ps", b * 1e3),
        None if code == ACCURACY_UNKNOWN => "unknown".into(),
        None => format!("0x{code:02x} (reserved or profile-defined)"),
    }
}

/// Names a clockClass for people (Table 4).
pub fn class_text(class: u8) -> &'static str {
    match class {
        6 => "locked to a primary reference (GNSS)",
        7 => "holdover, within its limit",
        13 => "locked to an application-specific source",
        14 => "holdover from an application-specific source",
        52 | 187 => "holdover, beyond its limit (degradation A)",
        58 | 193 => "holdover from an application-specific source, beyond its limit",
        135 | 140 | 150 | 160 | 165 => "a profile's degraded class",
        248 => "default: free running, no traceable source",
        255 => "follower only",
        _ => "other",
    }
}

/// 2^−128 s², the smallest variance the representation holds (7.6.3.3
/// NOTE 2).
const SMALLEST_S2: f64 = f64::from_bits(((1023 - 128) as u64) << 52);
/// 2^128 s²: this and more is too large to be represented.
const TOO_LARGE_S2: f64 = f64::from_bits(((1023 + 128) as u64) << 52);
const MANTISSA: u64 = (1 << 52) - 1;
const ONE: u64 = 1023 << 52;

/// The scaled log variance of `variance_s2` (s²), before hysteresis: log2
/// of it, times 2^8, rounded up (7.6.3.3 b and c; rounded up so that the
/// figure is never better than the variance, the conservative estimate
/// 7.6.3.2 allows). `None` when there is nothing true to state: a variance
/// of 0 or less, not a number, or too large to be represented (2^128 s²
/// or more; 7.6.3.3 gives those 0xFFFF). A positive variance under
/// 2^−128 s² is held to −32768, which states 2^−128 s², more than it.
///
/// Computed without a floating-point logarithm (this crate is `no_std`):
/// the exponent is read from the bits, and the fraction's 256th power,
/// taken by eight squarings and rounded up a hair (2^−40, over the
/// squarings' own rounding), gives the eighth of a step.
pub fn scaled_log_variance(variance_s2: f64) -> Option<i32> {
    if variance_s2.is_nan() || variance_s2 <= 0.0 || variance_s2 >= TOO_LARGE_S2 {
        return None;
    }
    if variance_s2 < SMALLEST_S2 {
        return Some(i32::from(i16::MIN));
    }
    let bits = variance_s2.to_bits();
    let exponent = ((bits >> 52) & 0x7ff) as i32 - 1023;
    let fraction = f64::from_bits((bits & MANTISSA) | ONE);
    if fraction == 1.0 {
        return Some(exponent * 256);
    }
    let mut power = fraction;
    for _ in 0..8 {
        power *= power;
    }
    let power = (power * (1.0 + 1.0 / 1_099_511_627_776.0)).to_bits();
    let whole = ((power >> 52) & 0x7ff) as i32 - 1023;
    let steps = if power & MANTISSA == 0 {
        whole
    } else {
        whole + 1
    };
    let scaled = exponent * 256 + steps;
    // 0x7FFF + 0x8000 would be 0xFFFF, which says "not computed".
    (scaled < i32::from(i16::MAX)).then_some(scaled)
}

/// A scaled log variance (as [`scaled_log_variance`] gives, after any
/// hysteresis) offset by 0x8000 into the UInteger16 announced (7.6.3.3 e),
/// held to 0x0000..=0xFFFE.
pub fn offset_scaled(scaled: i32) -> u16 {
    (scaled.clamp(i32::from(i16::MIN), i32::from(i16::MAX) - 1) + 0x8000) as u16
}

/// The offsetScaledLogVariance of a variance of `variance_s2` (s²), with
/// no hysteresis: [`VARIANCE_UNKNOWN`] (0xFFFF) when
/// [`scaled_log_variance`] has nothing true to state, never 0x0000 (the
/// best figure) for a variance that was not measured.
pub fn offset_scaled_log_variance(variance_s2: f64) -> u16 {
    scaled_log_variance(variance_s2).map_or(VARIANCE_UNKNOWN, offset_scaled)
}

/// The three fields of clockQuality the best master clock algorithm
/// compares, in the order it compares them (9.3.4, Figure 34, after
/// priority1): lower is better in each.
///
/// The derived order is that comparison: `a < b` says `a` is the better
/// quality ([`Quality::better_than`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Quality {
    /// clockClass (7.6.2.5).
    pub class: u8,
    /// clockAccuracy (7.6.2.6).
    pub accuracy: u8,
    /// offsetScaledLogVariance (7.6.2.7).
    pub variance: u16,
}

impl Quality {
    /// The quality a clock with no outside reference can truthfully state:
    /// class 248, accuracy unknown, variance not computed.
    pub const fn free_running() -> Self {
        Quality {
            class: CLASS_DEFAULT,
            accuracy: ACCURACY_UNKNOWN,
            variance: VARIANCE_UNKNOWN,
        }
    }

    /// Whether this is the better quality: ahead on clockClass, else on
    /// clockAccuracy, else on offsetScaledLogVariance (9.3.4). This is the
    /// one "better clock" test for quality alone; two grandmasters are
    /// compared whole by [`Announce::rank`] (priority1 before these,
    /// priority2 and the identity after).
    pub fn better_than(self, other: Quality) -> bool {
        self < other
    }

    /// Whether `self`, as announced, claims more than `honest`, what can
    /// be shown, in any one field: a claim to check against the truthful
    /// quality rule. Unlike [`Quality::better_than`], each field counts on
    /// its own: a better class does not excuse a better accuracy than
    /// shown.
    pub fn overstates(self, honest: Quality) -> bool {
        self.class < honest.class
            || self.accuracy < honest.accuracy
            || self.variance < honest.variance
    }
}

impl Default for Quality {
    /// [`Quality::free_running`].
    fn default() -> Self {
        Quality::free_running()
    }
}

impl Announce {
    /// The grandmaster's quality this Announce states.
    pub fn quality(&self) -> Quality {
        Quality {
            class: self.clock_class,
            accuracy: self.clock_accuracy,
            variance: self.variance,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the standard library's logarithm gives, for comparison.
    fn by_log2(v: f64) -> i32 {
        (v.log2() * 256.0).ceil() as i32
    }

    #[test]
    fn the_standards_own_examples() {
        // 7.6.3.3 NOTE 1: 1.414 × 2^−73 s² is 0x3780.
        assert_eq!(offset_scaled_log_variance(1.414 * 2f64.powi(-73)), 0x3780);
        // NOTE 2: the least is 2^−128 s², 0x0000; the most about
        // 2^127.99219, 0xFFFE.
        assert_eq!(offset_scaled_log_variance(2f64.powi(-128)), 0x0000);
        assert_eq!(offset_scaled_log_variance(2f64.powf(127.99)), 0xFFFE);
    }

    #[test]
    fn nothing_measured_is_unknown_not_best() {
        // The drift D5 of the one-base audit: Stream stated 0x0000, the
        // best figure, for a variance of 0.
        for v in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(offset_scaled_log_variance(v), VARIANCE_UNKNOWN, "{v}");
            assert_eq!(scaled_log_variance(v), None, "{v}");
        }
        // Too large to be represented is 0xFFFF as well (7.6.3.3).
        assert_eq!(offset_scaled_log_variance(2f64.powi(128)), VARIANCE_UNKNOWN);
        assert_eq!(offset_scaled_log_variance(1e300), VARIANCE_UNKNOWN);
        // Smaller than the least is stated as the least: more than it.
        assert_eq!(offset_scaled_log_variance(2f64.powi(-140)), 0x0000);
        assert_eq!(offset_scaled_log_variance(f64::MIN_POSITIVE / 4.0), 0x0000);
    }

    #[test]
    fn rounded_up_and_exact_at_powers_of_two() {
        assert_eq!(
            offset_scaled_log_variance(2f64.powi(-60)),
            0x8000 - 60 * 256
        );
        assert_eq!(
            offset_scaled_log_variance(2f64.powi(-60) * 1.001),
            0x8000 - 60 * 256 + 1
        );
        // Anyway Clock's figure for an Allan deviation of 1e-10 at 1 s.
        assert_eq!(offset_scaled_log_variance(1e-20 / 3.0), 0x3BFA);
    }

    #[test]
    fn agrees_with_the_logarithm_or_errs_large() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        for _ in 0..200_000 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            // Across the representable range, log-uniform.
            let exponent = (seed >> 40) as i32 % 250 - 125;
            let fraction = 1.0 + (seed & MANTISSA) as f64 / (1u64 << 52) as f64;
            let v = fraction * 2f64.powi(exponent);
            let ours = scaled_log_variance(v).unwrap();
            let theirs = by_log2(v);
            // Never better than the logarithm says; one eighth of a step
            // worse only right at a boundary.
            assert!(ours == theirs || ours == theirs + 1, "{v}: {ours} {theirs}");
            if ours != theirs {
                let exact = v.log2() * 256.0;
                assert!((exact - exact.round()).abs() < 1e-9, "{v}: {exact}");
            }
        }
    }

    #[test]
    fn accuracy_codes_cover_their_bound() {
        assert_eq!(accuracy_for(100.0), 0x21);
        assert_eq!(accuracy_for(100.1), 0x22);
        assert_eq!(accuracy_for(0.0), 0x17);
        assert_eq!(accuracy_for(30e9), 0x31);
        assert_eq!(accuracy_for(f64::INFINITY), 0x31);
        assert_eq!(accuracy_for(f64::NAN), ACCURACY_UNKNOWN);
        assert_eq!(accuracy_for(-1.0), ACCURACY_UNKNOWN);
        assert_eq!(accuracy_bound_ns(0x23), Some(1_000.0));
        assert_eq!(accuracy_bound_ns(ACCURACY_UNKNOWN), None);
        assert_eq!(accuracy_bound_ns(0x80), None);
        assert_eq!(accuracy_text(0x21), "within 100 ns");
        assert_eq!(accuracy_text(0x27), "within 100 us");
        assert_eq!(accuracy_text(0x17), "within 1 ps");
        assert_eq!(accuracy_text(0xFE), "unknown");
        assert_eq!(accuracy_text(0x31), "worse than 10 s");
        assert_eq!(accuracy_text(0x80), "0x80 (reserved or profile-defined)");
        assert_eq!(
            class_text(248),
            "default: free running, no traceable source"
        );
    }

    #[test]
    fn better_is_the_comparisons_order() {
        let gnss = Quality {
            class: CLASS_PRIMARY,
            accuracy: 0x21,
            variance: 0x4E5D,
        };
        let free = Quality::free_running();
        assert!(gnss.better_than(free));
        assert!(!free.better_than(gnss));
        assert!(!free.better_than(free));
        // Class first: a better accuracy does not make up for a worse class.
        let precise_but_free = Quality {
            class: CLASS_DEFAULT,
            accuracy: 0x17,
            variance: 0x0000,
        };
        assert!(gnss.better_than(precise_but_free));
        // Then accuracy, then variance.
        let measured = Quality {
            variance: 0x4E5D,
            ..free
        };
        assert!(measured.better_than(free));
        assert!(precise_but_free.better_than(measured));
    }

    #[test]
    fn overstating_counts_each_field() {
        let honest = Quality::free_running();
        assert!(!honest.overstates(honest));
        let claimed = Quality {
            variance: 0x4000,
            ..honest
        };
        assert!(claimed.overstates(honest));
        // Better class but worse accuracy than shown still overstates.
        let shown = Quality {
            class: CLASS_DEFAULT,
            accuracy: 0x21,
            variance: VARIANCE_UNKNOWN,
        };
        let claimed = Quality {
            class: CLASS_PRIMARY,
            accuracy: 0x22,
            variance: VARIANCE_UNKNOWN,
        };
        assert!(claimed.overstates(shown));
    }

    #[test]
    fn an_announce_states_its_quality() {
        let announce = Announce {
            origin_ns: 0,
            utc_offset: 37,
            priority1: 128,
            clock_class: 6,
            clock_accuracy: 0x21,
            variance: 0x4E5D,
            priority2: 128,
            grandmaster: super::super::ClockIdentity([0; 8]),
            steps_removed: 0,
            time_source: 0x20,
        };
        assert_eq!(
            announce.quality(),
            Quality {
                class: 6,
                accuracy: 0x21,
                variance: 0x4E5D
            }
        );
    }
}
