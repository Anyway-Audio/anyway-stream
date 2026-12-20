// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Figures of merit, as the Rust PTP study's targets (section 5.1): offset
//! RMS, p99 and peak; MTIE and TDEV (the usual estimators, as ITU-T G.810
//! defines them; that text is not held here, so no clause is cited),
//! computed on a uniformly sampled time error; lock time; holdover error against
//! what the servo predicted; and how much the frequency moves per tick
//! (what a follower's audio clock sees).

use crate::math::{abs, sqrt};
use std::collections::VecDeque;

/// The observation intervals reported for MTIE and TDEV, seconds.
pub const TAUS_S: [f64; 3] = [1.0, 10.0, 100.0];

/// Figures for one run (or several runs, combined).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Summary {
    /// RMS of the time error after warm-up, ns.
    pub rms_ns: f64,
    /// 99th percentile of |time error| after warm-up, ns.
    pub p99_ns: f64,
    /// Largest |time error| after warm-up, ns.
    pub max_ns: f64,
    /// MTIE at [`TAUS_S`], ns.
    pub mtie_ns: Vec<f64>,
    /// TDEV at [`TAUS_S`], ns.
    pub tdev_ns: Vec<f64>,
    /// Time from start until |error| stays under 1 µs, seconds; `None` if
    /// it never does before the first event.
    pub lock_1us_s: Option<f64>,
    /// The same for 100 ns.
    pub lock_100ns_s: Option<f64>,
    /// Error at the end of each outage, ns, with the servo's one-sigma
    /// prediction.
    pub holdover: Vec<(f64, Option<f64>)>,
    /// RMS of the change of frequency per tick after warm-up, ppb.
    pub freq_step_rms_ppb: f64,
    /// For each event (a step of the leader or of the path, the end of an
    /// outage): the time from it until |error| is under 1 µs and 100 ns
    /// for [`HOLD_S`], seconds; `None` if it never is before the next.
    pub recovery_s: Vec<(Option<f64>, Option<f64>)>,
}

/// How long |error| must stay under a bound to count as locked, seconds.
pub const HOLD_S: f64 = 60.0;

/// Figures for a time-error series sampled every `dt_s`, after `warmup_s`;
/// lock times are taken over the part before `settle_end_s` (the first
/// event).
pub fn summarize(
    tie_ns: &[f64],
    freq_ppb: &[f64],
    dt_s: f64,
    warmup_s: f64,
    settle_end_s: f64,
) -> Summary {
    let w = ((warmup_s / dt_s) as usize).min(tie_ns.len());
    let steady = &tie_ns[w..];
    let n = steady.len().max(1) as f64;
    let rms_ns = sqrt(steady.iter().map(|x| x * x).sum::<f64>() / n);
    let mut mags: Vec<f64> = steady.iter().map(|x| abs(*x)).collect();
    mags.sort_by(|a, b| a.total_cmp(b));
    let max_ns = mags.last().copied().unwrap_or(0.0);
    let p99_ns = if mags.is_empty() {
        0.0
    } else {
        mags[((mags.len() - 1) as f64 * 0.99) as usize]
    };
    let mtie_ns = TAUS_S.iter().map(|t| mtie(steady, dt_s, *t)).collect();
    let tdev_ns = TAUS_S.iter().map(|t| tdev(steady, dt_s, *t)).collect();
    let end = ((settle_end_s / dt_s) as usize).min(tie_ns.len());
    let fw = w.min(freq_ppb.len());
    let fsteps: Vec<f64> = freq_ppb[fw..].windows(2).map(|p| p[1] - p[0]).collect();
    let freq_step_rms_ppb =
        sqrt(fsteps.iter().map(|x| x * x).sum::<f64>() / fsteps.len().max(1) as f64);
    Summary {
        rms_ns,
        p99_ns,
        max_ns,
        mtie_ns,
        tdev_ns,
        lock_1us_s: lock_time(&tie_ns[..end], dt_s, 1_000.0),
        lock_100ns_s: lock_time(&tie_ns[..end], dt_s, 100.0),
        holdover: Vec::new(),
        freq_step_rms_ppb,
        recovery_s: Vec::new(),
    }
}

/// The first time from which |error| stays under `threshold` for
/// [`HOLD_S`] (or to the end of the series, if that comes first), seconds
/// from the series' start; `None` if there is none.
pub fn lock_time(tie_ns: &[f64], dt_s: f64, threshold: f64) -> Option<f64> {
    let hold = (HOLD_S / dt_s) as usize;
    let mut start = None;
    for (i, x) in tie_ns.iter().enumerate() {
        if abs(*x) < threshold {
            let s = *start.get_or_insert(i);
            if i + 1 - s >= hold {
                return Some(s as f64 * dt_s);
            }
        } else {
            start = None;
        }
    }
    start.map(|s| s as f64 * dt_s)
}

/// For each time in `from_s`, the time from it until |error| has been
/// under 1 µs and under 100 ns for [`HOLD_S`], looking no further than the
/// next time in the list (they must be in order).
pub fn recoveries(tie_ns: &[f64], dt_s: f64, from_s: &[f64]) -> Vec<(Option<f64>, Option<f64>)> {
    let idx = |t: f64| ((t / dt_s + 0.5) as usize).min(tie_ns.len());
    from_s
        .iter()
        .enumerate()
        .map(|(k, &t)| {
            let a = idx(t);
            let b = from_s.get(k + 1).map_or(tie_ns.len(), |n| idx(*n));
            let seg = &tie_ns[a..b.max(a)];
            (lock_time(seg, dt_s, 1_000.0), lock_time(seg, dt_s, 100.0))
        })
        .collect()
}

/// Maximum time interval error over windows of `tau_s` (largest peak to
/// peak of the time error in any window), ns.
pub fn mtie(x: &[f64], dt_s: f64, tau_s: f64) -> f64 {
    let n = (tau_s / dt_s + 0.5) as usize;
    if n == 0 || x.len() <= n {
        return 0.0;
    }
    let mut maxq: VecDeque<usize> = VecDeque::new();
    let mut minq: VecDeque<usize> = VecDeque::new();
    let mut best: f64 = 0.0;
    for i in 0..x.len() {
        while maxq.back().is_some_and(|&j| x[j] <= x[i]) {
            maxq.pop_back();
        }
        maxq.push_back(i);
        while minq.back().is_some_and(|&j| x[j] >= x[i]) {
            minq.pop_back();
        }
        minq.push_back(i);
        // Window [i - n, i]: n + 1 points span tau.
        while maxq.front().is_some_and(|&j| j + n < i) {
            maxq.pop_front();
        }
        while minq.front().is_some_and(|&j| j + n < i) {
            minq.pop_front();
        }
        if i >= n {
            best = best.max(x[maxq[0]] - x[minq[0]]);
        }
    }
    best
}

/// Time deviation at `tau_s` (the standard estimator from second
/// differences of window sums), ns.
pub fn tdev(x: &[f64], dt_s: f64, tau_s: f64) -> f64 {
    let n = (tau_s / dt_s + 0.5) as usize;
    let len = x.len();
    if n == 0 || len < 3 * n + 1 {
        return 0.0;
    }
    let mut prefix = Vec::with_capacity(len + 1);
    prefix.push(0.0);
    let mut acc = 0.0;
    for v in x {
        acc += v;
        prefix.push(acc);
    }
    let window = |start: usize| prefix[start + n] - prefix[start];
    let count = len - 3 * n + 1;
    let mut sum = 0.0;
    for j in 0..count {
        let d = window(j + 2 * n) - 2.0 * window(j + n) + window(j);
        sum += d * d;
    }
    sqrt(sum / (6.0 * (n * n) as f64 * count as f64))
}

/// Several runs (seeds) of one scenario combined: RMS and TDEV as the root
/// of the mean square, p99 as the mean, peaks, MTIE and lock times as the
/// worst, holdovers all kept.
pub fn combine(runs: &[Summary]) -> Summary {
    let n = runs.len().max(1) as f64;
    let rms = |f: &dyn Fn(&Summary) -> f64| sqrt(runs.iter().map(|r| f(r) * f(r)).sum::<f64>() / n);
    let worst = |f: &dyn Fn(&Summary) -> Option<f64>| {
        let mut out = Some(0.0f64);
        for r in runs {
            out = match (out, f(r)) {
                (Some(a), Some(b)) => Some(a.max(b)),
                _ => None,
            };
        }
        out
    };
    let k = runs.first().map_or(0, |r| r.mtie_ns.len());
    Summary {
        rms_ns: rms(&|r| r.rms_ns),
        p99_ns: runs.iter().map(|r| r.p99_ns).sum::<f64>() / n,
        max_ns: runs.iter().map(|r| r.max_ns).fold(0.0, f64::max),
        mtie_ns: (0..k)
            .map(|i| runs.iter().map(|r| r.mtie_ns[i]).fold(0.0, f64::max))
            .collect(),
        tdev_ns: (0..k).map(|i| rms(&|r| r.tdev_ns[i])).collect(),
        lock_1us_s: worst(&|r| r.lock_1us_s),
        lock_100ns_s: worst(&|r| r.lock_100ns_s),
        holdover: runs.iter().flat_map(|r| r.holdover.clone()).collect(),
        freq_step_rms_ppb: rms(&|r| r.freq_step_rms_ppb),
        recovery_s: (0..runs.first().map_or(0, |r| r.recovery_s.len()))
            .map(|i| (worst(&|r| r.recovery_s[i].0), worst(&|r| r.recovery_s[i].1)))
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mtie_of_a_ramp_is_its_slope_times_tau() {
        let x: Vec<f64> = (0..1000).map(|i| i as f64 * 2.0).collect();
        assert_eq!(mtie(&x, 1.0, 10.0), 20.0);
    }

    #[test]
    fn tdev_of_white_phase_noise_falls_as_root_tau() {
        let mut rng = crate::sim::Rng::new(3);
        let x: Vec<f64> = (0..200_000).map(|_| rng.gauss()).collect();
        // White phase noise: TDEV(n) = sigma / sqrt(n), from the estimator's
        // definition (each second difference of n-sample sums has variance
        // 6 n sigma^2).
        let t1 = tdev(&x, 1.0, 1.0);
        let t100 = tdev(&x, 1.0, 100.0);
        assert!((t1 - 1.0).abs() < 0.03, "{t1}");
        assert!((t100 - 0.1).abs() < 0.02, "{t100}");
    }

    #[test]
    fn lock_time_is_the_start_of_a_long_enough_stay_under_the_bound() {
        let x = [5000.0, 2000.0, 900.0, 1100.0, 50.0, 20.0];
        assert_eq!(lock_time(&x, 1.0, 1000.0), Some(4.0));
        assert_eq!(lock_time(&x, 1.0, 100.0), Some(4.0));
        assert_eq!(lock_time(&x, 1.0, 10.0), None);
        // One excursion after HOLD_S under the bound does not undo it.
        let mut y = vec![0.0; 200];
        y[0] = 5000.0;
        y[150] = 5000.0;
        assert_eq!(lock_time(&y, 1.0, 1000.0), Some(1.0));
        assert_eq!(recoveries(&y, 1.0, &[150.0]), vec![(Some(1.0), Some(1.0))]);
    }
}
