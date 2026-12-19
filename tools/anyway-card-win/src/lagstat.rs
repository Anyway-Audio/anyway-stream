// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Counts for the `lag` mode: how far the driver's output writes trail
//! the card's present, and how far apart they come.
//!
//! Plain data and arithmetic, so it is tested on every system; the
//! sampling loop that feeds it is in `win.rs`.

/// A histogram of whole values in bins of `bin`, the last bin open-ended.
#[derive(Clone, Debug)]
pub struct Histogram {
    bin: u64,
    counts: Vec<u64>,
    total: u64,
    most: u64,
}

impl Histogram {
    /// `bins` bins of width `bin` (at least 1 each).
    pub fn new(bin: u64, bins: usize) -> Histogram {
        Histogram {
            bin: bin.max(1),
            counts: vec![0; bins.max(1)],
            total: 0,
            most: 0,
        }
    }

    pub fn add(&mut self, value: u64) {
        let last = self.counts.len() - 1;
        let at = ((value / self.bin) as usize).min(last);
        self.counts[at] += 1;
        self.total += 1;
        self.most = self.most.max(value);
    }

    pub fn total(&self) -> u64 {
        self.total
    }

    pub fn most(&self) -> u64 {
        self.most
    }

    /// How many values were at least `value` (counted by bins: exact when
    /// `value` is a bin's start).
    pub fn at_least(&self, value: u64) -> u64 {
        let from = ((value / self.bin) as usize).min(self.counts.len());
        self.counts[from..].iter().sum()
    }

    /// The upper edge of the bin holding the `q` quantile (0..=1): no more
    /// than `1 - q` of the values are above it. The last bin's edge is the
    /// largest value seen. None when empty.
    pub fn quantile(&self, q: f64) -> Option<u64> {
        if self.total == 0 {
            return None;
        }
        let want = ((q.clamp(0.0, 1.0) * self.total as f64).ceil() as u64).max(1);
        let mut seen = 0;
        for (i, &c) in self.counts.iter().enumerate() {
            seen += c;
            if seen >= want {
                return Some(if i + 1 == self.counts.len() {
                    self.most
                } else {
                    ((i as u64 + 1) * self.bin - 1).min(self.most)
                });
            }
        }
        Some(self.most)
    }

    /// The non-empty bins as (start, count).
    pub fn bins(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.counts
            .iter()
            .enumerate()
            .filter(|(_, &c)| c > 0)
            .map(|(i, &c)| (i as u64 * self.bin, c))
    }
}

/// What one sample of the region saw: the QPC it was taken at, the card's
/// present frame then (rounded down), and the driver's output head.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sample {
    pub qpc: u64,
    pub present: u64,
    pub head: u64,
}

/// The `lag` mode's counts over a run.
#[derive(Clone, Debug)]
pub struct LagStats {
    /// Frames the head trailed the present, each sample.
    pub trail: Histogram,
    /// QPC ticks between two moves of the head, as the sampler saw them.
    pub head_gap: Histogram,
    /// QPC ticks between two samples (the sampler's own gaps: a head gap
    /// no longer than one of these may be the sampler's).
    pub sample_gap: Histogram,
    /// Frames the head moved at each move.
    pub step: Histogram,
    /// Samples where the head was ahead of the present.
    pub ahead: u64,
    last: Option<Sample>,
    /// When the head last moved.
    moved_at: Option<u64>,
}

impl LagStats {
    /// Histograms in bins of `frame_bin` frames and `tick_bin` QPC ticks.
    pub fn new(frame_bin: u64, tick_bin: u64) -> LagStats {
        LagStats {
            trail: Histogram::new(frame_bin, 200),
            head_gap: Histogram::new(tick_bin, 200),
            sample_gap: Histogram::new(tick_bin, 200),
            step: Histogram::new(frame_bin, 200),
            ahead: 0,
            last: None,
            moved_at: None,
        }
    }

    /// Counts a sample. Samples before the head first moves (no render
    /// stream yet) are not counted in the trail.
    pub fn add(&mut self, s: Sample) {
        if let Some(last) = self.last {
            self.sample_gap.add(s.qpc.saturating_sub(last.qpc));
            if s.head != last.head {
                if let Some(at) = self.moved_at {
                    self.head_gap.add(s.qpc.saturating_sub(at));
                    self.step.add(s.head.saturating_sub(last.head));
                }
                self.moved_at = Some(s.qpc);
            }
        }
        if self.moved_at.is_some() {
            match s.present.checked_sub(s.head) {
                Some(t) => self.trail.add(t),
                None => self.ahead += 1,
            }
        }
        self.last = Some(s);
    }

    /// Starts counting afresh (the head's history is kept, so the next
    /// move still gives a gap).
    pub fn clear(&mut self) {
        let (fb, tb) = (self.trail.bin, self.head_gap.bin);
        let (last, moved_at) = (self.last, self.moved_at);
        *self = LagStats::new(fb, tb);
        self.last = last;
        self.moved_at = moved_at;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_histogram_counts_its_bins_and_quantiles() {
        let mut h = Histogram::new(10, 5);
        for v in [0, 5, 9, 10, 25, 1000] {
            h.add(v);
        }
        assert_eq!(h.total(), 6);
        assert_eq!(h.most(), 1000);
        assert_eq!(h.at_least(10), 3);
        assert_eq!(h.at_least(40), 1);
        assert_eq!(h.quantile(0.5), Some(9));
        assert_eq!(h.quantile(1.0), Some(1000));
        assert_eq!(
            h.bins().collect::<Vec<_>>(),
            vec![(0, 3), (10, 1), (20, 1), (40, 1)]
        );
        assert_eq!(Histogram::new(1, 1).quantile(0.5), None);
    }

    /// A head that moves every 10 ticks by 48 frames, sampled every tick:
    /// trails of 0 to 9 ticks' worth, gaps of 10.
    #[test]
    fn a_steady_head_trails_by_at_most_one_step() {
        let mut stats = LagStats::new(1, 1);
        for q in 0..1000u64 {
            let head = (q / 10) * 48;
            let present = head + (q % 10) * 48 / 10;
            stats.add(Sample {
                qpc: q,
                present,
                head,
            });
        }
        assert_eq!(stats.head_gap.most(), 10);
        assert_eq!(stats.head_gap.at_least(11), 0);
        assert_eq!(stats.step.most(), 48);
        assert!(stats.trail.most() < 48);
        assert_eq!(stats.ahead, 0);
        assert_eq!(stats.sample_gap.most(), 1);
    }

    /// One stall of the head: the trail and the gap show it.
    #[test]
    fn a_stalled_head_shows_as_a_long_gap_and_a_long_trail() {
        let mut stats = LagStats::new(1, 1);
        let mut head = 0;
        for q in 0..2000u64 {
            if q % 10 == 0 && !(500..=900).contains(&q) {
                head = q * 48 / 10;
            }
            stats.add(Sample {
                qpc: q,
                present: q * 48 / 10,
                head,
            });
        }
        // Last move before the stall at 490, the next at 910.
        assert_eq!(stats.head_gap.most(), 420);
        assert_eq!(stats.trail.most(), 909 * 48 / 10 - 490 * 48 / 10);
        stats.clear();
        assert_eq!(stats.trail.total(), 0);
    }

    #[test]
    fn nothing_counts_in_the_trail_before_the_head_moves() {
        let mut stats = LagStats::new(1, 1);
        for q in 0..10 {
            stats.add(Sample {
                qpc: q,
                present: 1000 + q,
                head: 5,
            });
        }
        assert_eq!(stats.trail.total(), 0);
        stats.add(Sample {
            qpc: 10,
            present: 1010,
            head: 1010,
        });
        assert_eq!(stats.trail.total(), 1);
        assert_eq!(stats.trail.most(), 0);
    }
}
