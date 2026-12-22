// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Running figures of a series of times: its spread and a histogram.

#[allow(unused_imports)]
use alloc::{
    boxed::Box,
    format,
    string::{String, ToString},
    vec,
    vec::Vec,
};
use serde::{Deserialize, Serialize};

/// The smallest, mean and largest of a series of times, in nanoseconds.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Spread {
    /// How many values.
    pub count: u64,
    /// The smallest (0 for none).
    pub min_ns: i64,
    /// The mean (0 for none).
    pub mean_ns: f64,
    /// The largest (0 for none).
    pub max_ns: i64,
    /// The standard deviation (of the whole series, not a sample's; 0 for
    /// fewer than 2 values).
    pub stddev_ns: f64,
}

/// The square root, for a build with no standard library (`core` has
/// none): Newton's iteration from a power of two near the root, which
/// settles to the last bit or two in a few steps. 0 for anything not
/// over 0.
pub(crate) fn sqrt(x: f64) -> f64 {
    if x.is_nan() || x <= 0.0 {
        return 0.0;
    }
    if x.is_infinite() {
        return x;
    }
    // Halve the exponent for the first guess.
    let exponent = ((x.to_bits() >> 52) & 0x7ff) as i64 - 1023;
    let mut root = f64::from_bits(((exponent / 2 + 1023) as u64) << 52);
    for _ in 0..8 {
        root = 0.5 * (root + x / root);
    }
    root
}

/// `x` rounded to the nearest whole number, halves away from zero, for
/// a build with no standard library. A value at or over 2^52 is whole
/// already.
pub(crate) fn round(x: f64) -> f64 {
    if x.is_nan() || x.abs() >= 4_503_599_627_370_496.0 {
        return x;
    }
    let whole = x as i64 as f64;
    let part = x - whole;
    if part >= 0.5 {
        whole + 1.0
    } else if part <= -0.5 {
        whole - 1.0
    } else {
        whole
    }
}

/// Gathers a [`Spread`] (Welford's running mean and variance).
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Acc {
    count: u64,
    min: i64,
    max: i64,
    mean: f64,
    m2: f64,
}

impl Acc {
    pub(crate) fn add(&mut self, v: i64) {
        if self.count == 0 {
            (self.min, self.max) = (v, v);
        } else {
            self.min = self.min.min(v);
            self.max = self.max.max(v);
        }
        self.count += 1;
        let x = v as f64;
        let d = x - self.mean;
        self.mean += d / self.count as f64;
        self.m2 += d * (x - self.mean);
    }

    pub(crate) fn count(&self) -> u64 {
        self.count
    }

    pub(crate) fn min(&self) -> Option<i64> {
        (self.count > 0).then_some(self.min)
    }

    pub(crate) fn spread(&self) -> Spread {
        Spread {
            count: self.count,
            min_ns: self.min,
            mean_ns: self.mean,
            max_ns: self.max,
            stddev_ns: if self.count > 1 {
                sqrt(self.m2 / self.count as f64)
            } else {
                0.0
            },
        }
    }
}

/// The upper edges of the interval histogram's buckets, in nanoseconds.
/// Fixed, so that two reports compare: fine around 125 µs and 1 ms (the
/// packet times of ST 2110-30's levels), and with an edge at 17 ms and at
/// 20 ms (AES67-2023 7.5).
pub const INTERVAL_EDGES_NS: [i64; 30] = [
    10_000,
    20_000,
    50_000,
    100_000,
    125_000,
    150_000,
    200_000,
    250_000,
    333_000,
    500_000,
    750_000,
    900_000,
    950_000,
    1_000_000,
    1_050_000,
    1_100_000,
    1_250_000,
    1_500_000,
    2_000_000,
    3_000_000,
    4_000_000,
    5_000_000,
    7_500_000,
    10_000_000,
    17_000_000,
    20_000_000,
    50_000_000,
    100_000_000,
    1_000_000_000,
    i64::MAX,
];

/// A histogram: `counts[i]` values were at or under `edges_ns[i]` and
/// over `edges_ns[i - 1]`. The last edge is `i64::MAX` (no upper bound).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Histogram {
    /// Each bucket's upper edge, in nanoseconds, rising.
    pub edges_ns: Vec<i64>,
    /// Each bucket's count.
    pub counts: Vec<u64>,
}

impl Histogram {
    pub(crate) fn intervals() -> Histogram {
        Histogram {
            edges_ns: INTERVAL_EDGES_NS.to_vec(),
            counts: vec![0; INTERVAL_EDGES_NS.len()],
        }
    }

    pub(crate) fn add(&mut self, v: i64) {
        let i = self.edges_ns.partition_point(|e| *e < v);
        if let Some(c) = self.counts.get_mut(i) {
            *c += 1;
        }
    }
}

/// Counts how often each of a few values was seen: the payload types, the
/// DSCPs, the packet lengths of a stream. Holds at most [`Tally::MAX`]
/// different values; further ones are counted together in `others`.
#[derive(Debug, Clone, Default)]
pub(crate) struct Tally {
    seen: Vec<(u32, u64)>,
    pub(crate) others: u64,
}

impl Tally {
    pub(crate) const MAX: usize = 16;

    pub(crate) fn add(&mut self, value: u32) {
        if let Some(entry) = self.seen.iter_mut().find(|(v, _)| *v == value) {
            entry.1 += 1;
        } else if self.seen.len() < Self::MAX {
            self.seen.push((value, 1));
        } else {
            self.others += 1;
        }
    }

    /// The value seen most often (the first seen among equals).
    pub(crate) fn mode(&self) -> Option<u32> {
        let mut best: Option<(u32, u64)> = None;
        for (v, n) in &self.seen {
            if best.is_none_or(|(_, bn)| *n > bn) {
                best = Some((*v, *n));
            }
        }
        best.map(|(v, _)| v)
    }

    /// Every value with its count, most seen first.
    pub(crate) fn counts(&self) -> Vec<Counted> {
        let mut all: Vec<Counted> = self
            .seen
            .iter()
            .map(|(value, packets)| Counted {
                value: *value,
                packets: *packets,
            })
            .collect();
        all.sort_by(|a, b| b.packets.cmp(&a.packets).then(a.value.cmp(&b.value)));
        all
    }

    pub(crate) fn total_not(&self, value: u32) -> u64 {
        self.others
            + self
                .seen
                .iter()
                .filter(|(v, _)| *v != value)
                .map(|(_, n)| n)
                .sum::<u64>()
    }
}

/// A value and the packets that carried it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Counted {
    /// The value.
    pub value: u32,
    /// The packets that carried it.
    pub packets: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_square_root_and_the_rounding_are_the_standard_librarys() {
        extern crate std;
        let mut x = 1e-300f64;
        while x < 1e300 {
            let (mine, theirs) = (sqrt(x), x.sqrt());
            assert!(
                (mine - theirs).abs() <= theirs * 4e-16,
                "sqrt {x}: {mine} {theirs}"
            );
            x *= 1.37;
        }
        assert_eq!(sqrt(0.0), 0.0);
        assert_eq!(sqrt(-4.0), 0.0);
        assert_eq!(sqrt(f64::NAN), 0.0);
        assert_eq!(sqrt(f64::INFINITY), f64::INFINITY);
        for v in [
            0.0,
            0.4,
            0.5,
            0.6,
            1.5,
            2.5,
            -0.5,
            -0.4,
            -1.5,
            1e15 + 0.5,
            -7.25,
            3e300,
        ] {
            assert_eq!(round(v), f64::round(v), "round {v}");
        }
    }

    #[test]
    fn a_spread_gives_min_mean_max_and_deviation() {
        let mut acc = Acc::default();
        for v in [2, 4, 4, 4, 5, 5, 7, 9] {
            acc.add(v);
        }
        let s = acc.spread();
        assert_eq!((s.count, s.min_ns, s.max_ns), (8, 2, 9));
        assert!((s.mean_ns - 5.0).abs() < 1e-9);
        assert!((s.stddev_ns - 2.0).abs() < 1e-9);
    }

    #[test]
    fn a_value_on_an_edge_falls_in_that_edges_bucket() {
        let mut h = Histogram::intervals();
        h.add(1_000_000);
        h.add(1_000_001);
        h.add(5);
        h.add(i64::MAX);
        let at = |edge: i64| h.counts[h.edges_ns.iter().position(|e| *e == edge).unwrap()];
        assert_eq!(at(1_000_000), 1);
        assert_eq!(at(1_050_000), 1);
        assert_eq!(at(10_000), 1);
        assert_eq!(at(i64::MAX), 1);
    }

    #[test]
    fn a_tally_names_the_most_seen_and_keeps_a_bound() {
        let mut t = Tally::default();
        for v in [97, 97, 98, 97] {
            t.add(v);
        }
        assert_eq!(t.mode(), Some(97));
        assert_eq!(t.total_not(97), 1);
        for v in 0..40 {
            t.add(1000 + v);
        }
        assert_eq!(t.counts().len(), Tally::MAX);
        assert_eq!(t.others, 40 - (Tally::MAX as u64 - 2));
    }
}
