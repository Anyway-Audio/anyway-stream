// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A closer reading of the same Syncs and Delay_Resps than the follower's
//! own line through all of them, used while it can be proved right.
//!
//! The follower's line ([`super::Follower::compute_fit`]) goes through all
//! the Syncs of 16 s. It holds in any weather, but it is late by half of the
//! average queueing on the way, and up to 0.5 ms behind a master whose clock
//! is being set (slewed, by its NTP client). This one goes through the
//! fastest of the packets both ways, and through fewer Syncs once the latest
//! show that the master's rate has changed.
//!
//! What they show is told from a queue by one fact: **a queue makes a packet
//! late and never early.** Syncs that come ever later may be a slower master
//! or a queue; a Delay_Req that reaches the master *earlier* than the fastest
//! before it could proves the slower master. Syncs that come earlier than any
//! before them may be a faster master or a long queue gone; a Delay_Req that
//! arrives as much later proves the faster master. While neither is proved the
//! refinement is in doubt, and holds its line only as long as something else shows it
//! right ([`Refined::prove`]); after [`DOUBT_NS`] without, the follower gives
//! its own line, as it always did. So it does on a peer-to-peer port, which
//! measures no delay to the master itself.

use std::collections::VecDeque;

use super::{
    Fit, Sums, DELAY_KEPT_NS, DELAY_WINDOW, DRIFT_LIMIT, DRIFT_MIN_SPAN_NS, FASTEST_SYNC_NS,
    LOCK_SAMPLES, MAX_SAMPLES, MAX_SYNC_INTERVAL_NS, SUMS_REBASE_NS, WINDOW_NS,
};
use crate::clock::ClockModel;

/// The share of the packets, the fastest, that time is taken from, one in
/// this many, both ways: queues in switches and in either machine only ever
/// add delay, so these carry the least of it.
const FASTEST_OF: usize = 4;
/// But no fewer Syncs than this, for a line through them.
const FASTEST_AT_LEAST: usize = 8;
/// How long the refinement is used in doubt with nothing to show it right (or
/// two Sync intervals). A master slewed by 179 ppm is 0.09 ms from it by
/// then, and the follower's own line nearly as far.
const DOUBT_NS: i64 = 500_000_000;
/// And what is in doubt must be more than this, ns, to count.
const DOUBTFUL_NS: f64 = 10_000.0;
/// Late Syncs whose lateness changes by less than this, a fraction, are a
/// queue that stands and not a slower master.
const SAME_RATE: f64 = 2e-6;
/// A Delay_Req this close to the fastest, ns, met no queue (and so many
/// times the noise).
const PUNCTUAL_NS: f64 = 1_000.0;
const PUNCTUAL: f64 = 4.0;

/// Fewer Syncs a second than one in this long are few; and then the line is
/// trusted only where so little would show, ns.
const SPARSE_NS: i64 = 250_000_000;
const SPARSE_UNSEEN_NS: f64 = 50_000.0;
/// The fewest Syncs, over at least so long, that may say by themselves that
/// the master's rate has changed.
const LATEST: usize = 4;
const LATEST_NS: i64 = 300_000_000;
/// The line through the latest `n` Syncs must end this many times
/// `noise / sqrt(n)` from the line through all for the rate to have changed
/// (its own end is uncertain by about 2). The factor is for 8 Syncs or
/// fewer, and falls with each doubling to the last figure, as fewer Syncs
/// are the likelier to be all delayed.
const STRAYED: f64 = 14.0;
const STRAYED_FALLS: f64 = 0.75;
const STRAYED_LAST: f64 = 8.0;
/// And at least so far, ns.
const STRAYED_LEAST_NS: f64 = 50.0;
/// The first Sync held after a change of rate is from before it if it is so
/// many times the noise from the line ([`Refined::without_those_before`]).
const BEFORE: f64 = 6.0;
/// A line over this long is good enough to measure path delays against.
const GOOD_LINE_NS: i64 = 4_000_000_000;
/// Above 16 Syncs a second the line is drawn again 16 times a second, not at
/// every one: with 2048 held it is a matter of tens of microseconds.
const REFIT_ALWAYS_BELOW: usize = (WINDOW_NS / (4 * FASTEST_SYNC_NS)) as usize / 2 + 1;
const REFIT_NS: i64 = 1_000_000_000 / 16;
/// What the stamps themselves may make a path delay less than nothing by.
const NEGATIVE_DELAY_NS: i64 = 5_000;
/// How long the least path delay is remembered ([`Delays::least`]).
const DELAY_LEAST_NS: i64 = 300_000_000_000;

/// How many of `n` packets are used, with `syncs` Syncs held: the fastest
/// quarter, or as large a share as the [`FASTEST_AT_LEAST`] Syncs are.
///
/// The same share both ways, as the line through the Syncs is late by the
/// average queueing of those it goes through, and the path delay must have
/// that much added to it: if the one is of average packets and the other of
/// the fastest, the time given is early by half of how much they differ,
/// however long it is averaged. Taken alike, it cancels.
fn fastest(n: usize, syncs: usize) -> usize {
    let of = syncs.max(1);
    let kept = (of / FASTEST_OF).max(FASTEST_AT_LEAST).min(of);
    ((n * kept + of / 2) / of).clamp(1, n.max(1))
}

/// The least-squares line through `points`, (slope, value at 0).
fn own_line(points: &[(f64, f64)]) -> (f64, f64) {
    let n = points.len() as f64;
    let mean_x = points.iter().map(|p| p.0).sum::<f64>() / n;
    let mean_y = points.iter().map(|p| p.1).sum::<f64>() / n;
    let sxx: f64 = points.iter().map(|p| (p.0 - mean_x).powi(2)).sum();
    let sxy: f64 = points.iter().map(|p| (p.0 - mean_x) * (p.1 - mean_y)).sum();
    let slope = if sxx > 0.0 { sxy / sxx } else { 0.0 };
    (slope, mean_y - slope * mean_x)
}

/// The line through the `used` of `points` that are the furthest above
/// `line`, the earliest to arrive for when they left.
fn through_the_fastest(
    points: &[(f64, f64)],
    above: &mut Vec<f64>,
    used: usize,
    line: (f64, f64),
    with_drift: bool,
) -> (f64, f64) {
    let off = |&(x, y): &(f64, f64)| y - line.1 - line.0 * x;
    above.clear();
    above.extend(points.iter().map(off));
    let last = used.clamp(1, points.len()) - 1;
    let (_, &mut least, _) = above.select_nth_unstable_by(last, |a, b| b.total_cmp(a));
    let fast: Vec<(f64, f64)> = points.iter().copied().filter(|p| off(p) >= least).collect();
    let (slope, value) = own_line(&fast);
    if with_drift {
        let held = slope.clamp(-DRIFT_LIMIT, DRIFT_LIMIT);
        let mean_x = fast.iter().map(|p| p.0).sum::<f64>() / fast.len() as f64;
        (held, value + (slope - held) * mean_x)
    } else {
        (
            0.0,
            fast.iter().map(|p| p.1).sum::<f64>() / fast.len() as f64,
        )
    }
}

/// One path delay measured.
#[derive(Debug, Clone, Copy)]
struct PathDelay {
    /// Local time the request left.
    at_ns: i64,
    delay_ns: i64,
    /// The master's time the request arrived less `at_ns`: what the delay
    /// is worked out from again as the line through the Syncs is redrawn.
    back_ns: i64,
    /// Measured against a line not yet good, or in doubt.
    poor: bool,
}

/// The path delay measurements kept: at most [`DELAY_WINDOW`], none older
/// than [`DELAY_KEPT_NS`] before the newest.
#[derive(Debug, Default)]
struct Delays {
    kept: VecDeque<PathDelay>,
    /// The least delay used in this [`DELAY_LEAST_NS`] and the last, ns, and
    /// when this one began: a path takes longer when a queue stands in it,
    /// and the time given is wrong by as much if it does one way only.
    least: Option<(i64, i64, i64)>,
}

impl Delays {
    fn push(&mut self, delay: PathDelay) {
        self.kept.push_back(delay);
        while self.kept.len() > DELAY_WINDOW
            || self
                .kept
                .front()
                .is_some_and(|old| delay.at_ns.saturating_sub(old.at_ns) > DELAY_KEPT_NS)
        {
            self.kept.pop_front();
        }
    }

    /// Works the delays measured against a poor line out again, against
    /// `fit`, for as long as it is poor itself and once when it no longer is
    /// (`good`). The first lines after a lock are poor (flat until 2 s of
    /// Syncs are held), and a delay measured against one would be wrong for
    /// as long as it is kept. One measured against a good line stays: while
    /// the master's rate changes, that line was the better one for its
    /// moment.
    ///
    /// Only for requests sent since `from_ns`, the first Sync held: the line
    /// says nothing certain of a time before its own. One far below 0 (by
    /// more than `noise_ns` explains) is no delay: the master's time stepped
    /// about then. It goes, as the least are used.
    fn redraw(&mut self, fit: &Fit, from_ns: i64, good: bool, noise_ns: f64) {
        for delay in self
            .kept
            .iter_mut()
            .filter(|d| d.at_ns >= from_ns && d.poor)
        {
            delay.delay_ns = delay.back_ns.saturating_sub(fit.at(delay.at_ns)) / 2;
            delay.poor = !good;
        }
        let least = -(4.0 * noise_ns) as i64 - NEGATIVE_DELAY_NS;
        self.kept.retain(|d| d.delay_ns >= least);
    }

    /// Those measured since `from_ns` were against a line found wrong.
    fn poor_since(&mut self, from_ns: i64) {
        for delay in self.kept.iter_mut().filter(|d| d.at_ns >= from_ns) {
            delay.poor = true;
        }
    }

    /// The delays used: the fastest share of those kept with `syncs` Syncs
    /// held, less those that a queue held up (further from the least than
    /// `noise_ns` explains), and their mean, ns.
    fn used(&self, syncs: usize, noise_ns: f64) -> Option<(Vec<f64>, f64)> {
        let mut delays: Vec<f64> = self.kept.iter().map(|d| d.delay_ns as f64).collect();
        delays.sort_unstable_by(f64::total_cmp);
        let near = delays.first()? + PUNCTUAL * noise_ns + PUNCTUAL_NS;
        let near = delays.partition_point(|&d| d <= near);
        delays.truncate(fastest(delays.len(), syncs).min(near));
        let mean = delays.iter().sum::<f64>() / delays.len() as f64;
        Some((delays, mean))
    }

    /// The least delay used in the last five to ten minutes, ns.
    fn least_lately(&self) -> Option<i64> {
        self.least.map(|(this, last, _)| this.min(last))
    }

    /// How much longer `delay_ns`, used at `now_ns`, is than that, ns.
    fn above_least(&mut self, delay_ns: i64, now_ns: i64) -> i64 {
        let (this, last, began) = self.least.get_or_insert((delay_ns, delay_ns, now_ns));
        if now_ns.saturating_sub(*began) >= DELAY_LEAST_NS {
            (*this, *last, *began) = (delay_ns, *this, now_ns);
        }
        *this = delay_ns.min(*this);
        delay_ns - (*this).min(*last)
    }
}

/// What the latest Syncs say of a line ([`Refined::held_against`]).
#[derive(Debug, Clone, Copy)]
struct Held {
    /// The master's rate has changed.
    strayed: bool,
    /// By the Syncs since then; the latest time there is if by none.
    from_ns: i64,
    /// It may have, or a queue fills or goes.
    in_doubt: bool,
    /// How far off the time given may be, ns.
    error_ns: f64,
    /// How far off it is if the latest Syncs are right, ns; 0 while they
    /// agree with the line.
    excess_ns: f64,
    /// How far off it could be and they would still agree, ns.
    unseen_ns: f64,
}

impl Default for Held {
    fn default() -> Held {
        Held {
            strayed: false,
            from_ns: i64::MAX,
            in_doubt: false,
            error_ns: 0.0,
            excess_ns: 0.0,
            unseen_ns: f64::MAX,
        }
    }
}

/// See the module's text.
#[derive(Debug, Default)]
pub(super) struct Refined {
    /// (arrival, origin less arrival) of the Syncs the line goes through.
    samples: VecDeque<(i64, i64)>,
    sums: Sums,
    fit: Option<Fit>,
    /// The line is through fewer Syncs since the master's rate changed.
    shortened: bool,
    /// The noise of one Sync's arrival, ns ([`Refined::arrival_noise_ns`]).
    noise_ns: f64,
    /// The same when the line was last not in doubt.
    calm_ns: f64,
    delays: Delays,
    delay_ns: Option<i64>,
    /// How much longer the path is than it lately was, ns.
    longer_ns: i64,
    in_doubt: bool,
    /// Lines in a row not in doubt; one that shows the master's rate to have
    /// changed is as good as [`LOCK_SAMPLES`].
    agreed: u32,
    /// What the latest Syncs could be off the line by and not be seen, ns.
    unseen_ns: f64,
    /// Local time at which the line was last shown right.
    proved_ns: Option<i64>,
    error_ns: f64,
    excess_ns: f64,
    std_ns: f64,
}

impl Refined {
    /// Forgets everything measured.
    pub(super) fn clear(&mut self) {
        *self = Refined::default();
    }

    /// Starts from the Syncs the follower keeps as it claims a lock; from no
    /// path delays if it is the first (`fresh`).
    pub(super) fn restart<'a>(
        &mut self,
        samples: impl Iterator<Item = &'a (i64, i64)>,
        fresh: bool,
    ) {
        let delays = std::mem::take(&mut self.delays);
        self.clear();
        if !fresh {
            self.delays = delays;
        }
        self.samples = samples.copied().collect();
        self.sums = Sums::of(self.samples.iter());
        if let Some(&(at_ns, _)) = self.samples.back() {
            self.draw(at_ns);
        }
    }

    /// How far a Sync that arrived at `rx_ns` is from the line, ns.
    pub(super) fn off_ns(&self, rx_ns: i64, y: i64) -> Option<i64> {
        Some(y.saturating_sub(self.fit?.at(rx_ns)))
    }

    /// Takes a Sync that arrived at `rx_ns`, `y` being the master's time it
    /// left less that.
    pub(super) fn add_sync(&mut self, rx_ns: i64, y: i64) {
        self.samples.push_back((rx_ns, y));
        self.sums.add((rx_ns, y));
        if self
            .sums
            .reference
            .is_some_and(|(xr, _)| rx_ns.saturating_sub(xr) > SUMS_REBASE_NS)
        {
            self.sums = Sums::of(self.samples.iter());
        }
        while self.samples.len() > MAX_SAMPLES
            || self
                .samples
                .front()
                .is_some_and(|&(x, _)| rx_ns - x > WINDOW_NS)
        {
            self.drop_first();
        }
        let fresh = self.fit.as_ref().is_some_and(|fit| {
            self.samples.len() > REFIT_ALWAYS_BELOW
                && (0..REFIT_NS).contains(&rx_ns.saturating_sub(fit.x0))
        });
        if !fresh {
            self.draw(rx_ns);
        }
    }

    /// Takes a delay exchange: the request left at `tx_ns` and arrived at
    /// `receive_ns` of the master's time.
    pub(super) fn add_delay(&mut self, receive_ns: i64, tx_ns: i64) {
        let Some(fit) = &self.fit else {
            return;
        };
        let back_ns = receive_ns.saturating_sub(tx_ns);
        // The line reads (true offset − delay), and the request measures
        // (true offset + delay), so the difference is twice the delay.
        let delay_ns = back_ns.saturating_sub(fit.at(tx_ns)) / 2;
        self.delays.push(PathDelay {
            at_ns: tx_ns,
            delay_ns,
            back_ns,
            // In doubt the line may be the wrong one: too short a delay.
            poor: self.in_doubt || !self.good_line(),
        });
        self.use_delays(tx_ns);
        self.prove(tx_ns);
    }

    /// The time by it, once a path delay is measured.
    pub(super) fn time(&self) -> Option<ClockModel> {
        self.with_delay(self.delay_ns?)
    }

    /// The time by its line and a path delay from elsewhere.
    pub(super) fn with_delay(&self, delay_ns: i64) -> Option<ClockModel> {
        let fit = self.fit.as_ref()?;
        Some(ClockModel {
            local_ref: fit.x0,
            ptp_ref: fit.x0.saturating_add(fit.y0).saturating_add(delay_ns),
            drift: fit.drift,
        })
    }

    /// Whether it has been shown right lately enough, at `now_ns`, to be
    /// used.
    pub(super) fn trusted(&self, now_ns: i64) -> bool {
        // With few Syncs a second a line is soon through too few to tell a
        // change of rate, or anything smaller than the noise hides.
        let sparse = self.gap_ns() > SPARSE_NS;
        if sparse && (self.samples.len() < LOCK_SAMPLES || self.unseen_ns > SPARSE_UNSEEN_NS) {
            return false;
        }
        // A line through few Syncs is no better than its last ones; and one
        // that agrees with it, in the midst of doubt, no proof.
        let good = self.good_line();
        if self.doubtful() && !good || self.agreed < if good { 2 } else { LOCK_SAMPLES as u32 } {
            return false;
        }
        self.proved_ns.is_some_and(|at| {
            now_ns.saturating_sub(at) <= DOUBT_NS.max(self.gap_ns().saturating_mul(2))
        })
    }

    /// Whether a path delay measured now would tell a slower master from a
    /// queue.
    pub(super) fn in_doubt(&self) -> bool {
        self.in_doubt
    }

    /// Whether by more than matters: a line that is off by less than this for
    /// a while is still far better than one through a change of rate.
    fn doubtful(&self) -> bool {
        self.in_doubt && self.excess_ns > DOUBTFUL_NS
    }

    /// How far the time by it may be off by what the Syncs say, ns.
    pub(super) fn error_ns(&self) -> f64 {
        self.error_ns + self.longer_ns as f64 / 2.0
    }

    /// How far off it is if the latest Syncs are right, ns; 0 in the
    /// ordinary course, however noisy.
    pub(super) fn excess_ns(&self) -> f64 {
        self.excess_ns
    }

    /// The likely error of the line's end and of the path delay, one standard
    /// deviation, ns.
    pub(super) fn std_ns(&self) -> f64 {
        let delay =
            self.delays
                .used(self.samples.len(), self.noise_ns)
                .map_or(0.0, |(used, mean)| {
                    let square: f64 = used.iter().map(|d| (d - mean).powi(2)).sum();
                    2.0 * square.sqrt() / used.len() as f64
                });
        self.std_ns.hypot(delay)
    }

    /// The likely error of the master's rate by it, ppb: that of the end of
    /// the line, turned about its middle. `None` while the line is held flat.
    pub(super) fn rate_std_ppb(&self) -> Option<f64> {
        let span_ns = self.span_ns();
        (self.with_drift() && span_ns > 0).then(|| 2e9 * self.std_ns / span_ns as f64)
    }

    fn drop_first(&mut self) {
        if let Some(old) = self.samples.pop_front() {
            self.sums.remove(old);
        }
    }

    fn span_ns(&self) -> i64 {
        match (self.samples.front(), self.samples.back()) {
            (Some(&(first, _)), Some(&(last, _))) => last.saturating_sub(first),
            _ => 0,
        }
    }

    /// The mean interval of the Syncs held, ns.
    pub(super) fn gap_ns(&self) -> i64 {
        (self.span_ns() / (self.samples.len().max(2) - 1) as i64).min(MAX_SYNC_INTERVAL_NS)
    }

    fn good_line(&self) -> bool {
        self.span_ns() >= GOOD_LINE_NS && self.samples.len() >= LOCK_SAMPLES
    }

    fn with_drift(&self) -> bool {
        self.samples.len() >= LATEST && (self.span_ns() >= DRIFT_MIN_SPAN_NS || self.shortened)
    }

    /// Draws the line again, at a Sync that arrived at `rx_ns`.
    fn draw(&mut self, rx_ns: i64) {
        let fit = self.fit_the_present();
        let from_ns = self.samples.front().map_or(rx_ns, |&(x, _)| x);
        let good = self.good_line() && !self.in_doubt;
        self.delays.redraw(&fit, from_ns, good, self.noise_ns);
        self.shortened &= rx_ns - from_ns < DRIFT_MIN_SPAN_NS || self.samples.len() < LOCK_SAMPLES;
        self.fit = Some(fit);
        self.use_delays(rx_ns);
        self.prove(rx_ns);
    }

    fn use_delays(&mut self, now_ns: i64) {
        let Some((_, mean)) = self.delays.used(self.samples.len(), self.noise_ns) else {
            return;
        };
        // One below 0 is the stamps' error and counts as measured; the delay
        // of a path cannot be.
        let delay = (mean.round() as i64).max(0);
        self.delay_ns = Some(delay);
        if self.good_line() && !self.in_doubt && self.delays.kept.iter().all(|d| !d.poor) {
            self.longer_ns = self.delays.above_least(delay, now_ns);
        }
    }

    /// Notes when something shows the line right: the latest Syncs agree
    /// with it; or, when they come later, a Delay_Req that met no queue
    /// reached the master when the line says it should; or they come later by
    /// the same all the time, so the master's rate is what it was.
    fn prove(&mut self, now_ns: i64) {
        if !self.in_doubt {
            self.calm_ns = self.noise_ns;
        }
        if !self.doubtful() || self.lateness_stands() {
            self.proved_ns = Some(now_ns);
            return;
        }
        let (Some(fit), Some(least), Some(last)) = (
            &self.fit,
            self.fastest_there_and_back(i64::MAX),
            self.delays.kept.back(),
        ) else {
            return;
        };
        let there_and_back = last.back_ns.saturating_sub(fit.at(last.at_ns)) as f64;
        let near = PUNCTUAL * self.calm_ns + PUNCTUAL_NS;
        if (there_and_back - least).abs() <= near {
            self.proved_ns = self.proved_ns.max(Some(last.at_ns));
        }
    }

    /// Whether the latest Syncs, late as they are, are late by the same: the
    /// slope of some lot of them, against the line, is under [`SAME_RATE`]
    /// and known that well.
    fn lateness_stands(&self) -> bool {
        let Some(fit) = &self.fit else {
            return false;
        };
        let mut n = LATEST;
        while n <= self.samples.len() {
            let points: Vec<(f64, f64)> = self
                .samples
                .range(self.samples.len() - n..)
                .map(|&(x, y)| ((x - fit.x0) as f64, y.saturating_sub(fit.at(x)) as f64))
                .collect();
            let (slope, value) = own_line(&points);
            let mean = points.iter().map(|p| p.0).sum::<f64>() / n as f64;
            let spread: f64 = points.iter().map(|p| (p.0 - mean).powi(2)).sum();
            let off: f64 = points
                .iter()
                .map(|p| (p.1 - value - slope * p.0).powi(2))
                .sum();
            let uncertain = (off / (n - 2) as f64 / spread).sqrt();
            if slope.abs() + 2.0 * uncertain <= SAME_RATE {
                return true;
            }
            n *= 2;
        }
        false
    }

    /// Twice the fastest path delay of those measured before `before_ns`,
    /// ns. Those measured against a line since found wrong, or in doubt, are
    /// too short; through a long slew there are no others held, and then the
    /// least from before it is what there is.
    fn fastest_there_and_back(&self, before_ns: i64) -> Option<f64> {
        let before = self.delays.kept.iter().filter(|d| d.at_ns < before_ns);
        let settled = before.filter(|d| !d.poor).map(|d| d.delay_ns).min();
        let least = settled.or_else(|| self.delays.least_lately())?;
        Some(2.0 * least as f64)
    }

    /// Whether a master whose Syncs since `from_ns` come ever further from
    /// `fit` (by `line`, through them) runs at another rate, and not a queue
    /// fills or goes: then a Delay_Req since shows the same, by reaching the
    /// master earlier (a slower one) or later (a faster one) by about as much
    /// as the Syncs say, against the fastest before it, and by more than the
    /// path delays differ among themselves.
    fn has_turned(&self, fit: &Fit, from_ns: i64, line: (f64, f64)) -> bool {
        let Some(least) = self.fastest_there_and_back(from_ns) else {
            return false;
        };
        let mut before: Vec<i64> = self
            .delays
            .kept
            .iter()
            .filter(|d| d.at_ns < from_ns && !d.poor)
            .map(|d| d.delay_ns)
            .collect();
        before.sort_unstable();
        let spread = before
            .get(before.len() / 2)
            .map_or(0.0, |&middle| 2.0 * middle as f64 - least);
        let way = line.1.signum();
        self.delays
            .kept
            .iter()
            .filter(|d| d.at_ns >= from_ns)
            .any(|d| {
                // Both counted towards where the Syncs go.
                let by_syncs = way * (line.1 + line.0 * (d.at_ns - fit.x0) as f64);
                let by_delay = way * (d.back_ns.saturating_sub(fit.at(d.at_ns)) as f64 - least);
                // Where they had already gone some of it.
                by_syncs > self.noise_ns.max(STRAYED_LEAST_NS).max(line.1.abs() / 4.0)
                    && by_delay > (by_syncs / 2.0).max(spread)
            })
    }

    /// The noise of one Sync's arrival, ns: the RMS of the second
    /// differences of all held, which a change of rate does not enter and a
    /// late packet does. With few held (the older ones just went), the
    /// figure from before.
    fn arrival_noise_ns(&self) -> f64 {
        let n = self.samples.len();
        if n < 2 * LATEST && self.noise_ns > 0.0 {
            return self.noise_ns;
        }
        let squares = self.second_differences();
        (squares.iter().sum::<f64>() / squares.len().max(1) as f64).sqrt()
    }

    /// As [`Refined::arrival_noise_ns`], without the two largest: a change of
    /// rate enters one of them, and may count for more than all the noise.
    fn plain_noise_ns(&self) -> f64 {
        let mut squares = self.second_differences();
        squares.sort_unstable_by(f64::total_cmp);
        squares.truncate(squares.len() - (squares.len() / 2).min(2));
        (squares.iter().sum::<f64>() / squares.len().max(1) as f64).sqrt()
    }

    /// Of the arrivals held, squared, each the noise of one, ns².
    fn second_differences(&self) -> Vec<f64> {
        let y = |i: usize| self.samples[i].1.saturating_sub(self.samples[0].1) as f64;
        (2..self.samples.len())
            .map(|i| (y(i) - 2.0 * y(i - 1) + y(i - 2)).powi(2) / 6.0)
            .collect()
    }

    /// Holds the latest 4, 8, 16... Syncs against `fit`, the line through
    /// all: whether any of them says the master's rate has changed, and how
    /// far off the time given may be by what they say, until the next Sync.
    ///
    /// Each lot's own line (through its fastest, as that through all) ends
    /// where the time is by it.
    fn held_against(&self, fit: &Fit) -> Held {
        let len = self.samples.len();
        if len <= LATEST {
            return Held {
                error_ns: 4.0 * self.noise_ns / (len.max(1) as f64).sqrt(),
                ..Held::default()
            };
        }
        let gap = self.gap_ns() as f64;
        // Two of the last few well on the way there: one Sync with a wrong
        // stamp (a Follow_Up's, taken late) is not a change of rate, nor is
        // a line bent past them all by late Syncs before punctual ones.
        let together = |to: f64, share: f64| {
            self.samples
                .range(len - LATEST..)
                .filter(|&&(x, y)| y.saturating_sub(fit.at(x)) as f64 / to > share)
                .count()
                >= 2
        };
        let (mut held, mut beyond) = (Held::default(), 0.0f64);
        // What the longest lot can be off by and still agree.
        let mut unseen = STRAYED_LEAST_NS;
        let (mut n, mut factor) = (LATEST, STRAYED);
        let mut above = Vec::new();
        while n * 5 / 4 < len {
            let from_ns = self.samples[len - n].0;
            if fit.x0 - from_ns >= LATEST_NS {
                let points: Vec<(f64, f64)> = self
                    .samples
                    .range(len - n..)
                    .map(|&(x, y)| ((x - fit.x0) as f64, y.saturating_sub(fit.at(x)) as f64))
                    .collect();
                let mut line = own_line(&points);
                let used = fastest(n, n);
                if used < n {
                    for _ in 0..2 {
                        line = through_the_fastest(&points, &mut above, used, line, true);
                    }
                }
                let own = self.noise_ns / (n as f64).sqrt();
                unseen = (factor * own).max(STRAYED_LEAST_NS);
                let by_the_next = line.1.abs().max((line.1 + line.0 * gap).abs());
                beyond = beyond.max(by_the_next - 4.0 * own);
                if line.1.abs() > unseen {
                    let faster = line.1 > 0.0;
                    let agreed = if faster {
                        // Earlier than any before them, not only than late
                        // ones just before.
                        let before = self.samples.iter().take(len - n);
                        let earliest = before
                            .map(|&(x, y)| y.saturating_sub(fit.at(x)) as f64)
                            .fold(0.0, f64::max);
                        together(line.1, 0.5) && together(earliest.max(1.0), 1.0)
                    } else {
                        n >= 4 * LATEST || together(line.1, 0.25)
                    };
                    if agreed && self.has_turned(fit, from_ns, line) {
                        held.strayed = true;
                        held.from_ns = held.from_ns.min(from_ns);
                    } else {
                        held.in_doubt |= agreed;
                    }
                    held.excess_ns = held.excess_ns.max(by_the_next);
                }
            }
            if n >= 2 * LATEST {
                factor = (factor * STRAYED_FALLS).max(STRAYED_LAST);
            }
            n *= 2;
        }
        let own = 4.0 * self.noise_ns / (len as f64).sqrt();
        // Twice: a rate that goes on changing bends the line, and the path
        // delays measured against it.
        held.error_ns = 2.0 * beyond.max(unseen) + own;
        held.unseen_ns = unseen;
        held
    }

    /// The line through the Syncs held; fewer of them when the latest show
    /// that the master's rate has changed, by a quarter at a time until they
    /// agree, for those from before are of another rate. The window grows
    /// back by itself.
    fn fit_the_present(&mut self) -> Fit {
        self.noise_ns = self.arrival_noise_ns();
        let mut fit = self.compute_fit();
        (self.error_ns, self.excess_ns) = (0.0, 0.0);
        let mut turned = false;
        self.in_doubt = false;
        loop {
            let held = self.held_against(&fit);
            // What was said against the whole window stands for this Sync:
            // the few left cannot yet say how good their own line is.
            self.error_ns = self.error_ns.max(held.error_ns);
            self.excess_ns = self.excess_ns.max(held.excess_ns);
            self.std_ns = self.likely_error_ns(&fit) + self.excess_ns;
            // While the line is held flat there is no rate known to have
            // changed.
            if !self.with_drift() {
                return fit;
            }
            // Shown once, it holds for each shorter line of this Sync.
            turned |= held.strayed;
            self.unseen_ns = held.unseen_ns;
            if !(turned && (held.strayed || held.in_doubt)) {
                self.in_doubt = held.in_doubt;
                self.agreed = match (self.doubtful(), turned) {
                    (true, _) => 0,
                    (false, true) => LOCK_SAMPLES as u32,
                    (false, false) => self.agreed.saturating_add(1),
                };
                if self.shortened && !held.in_doubt {
                    fit = self.without_those_before(fit);
                }
                self.error_ns = self.error_ns.max(self.aside_ns(&fit));
                return fit;
            }
            // Measured against the line that is now left.
            self.delays.poor_since(held.from_ns);
            let keep = (self.samples.len() * 3 / 4).max(LATEST);
            while self.samples.len() > keep {
                self.drop_first();
            }
            self.shortened = true;
            fit = self.compute_fit();
        }
    }

    /// `fit` without the first few Syncs held, if they are off it by more
    /// than noise: from before the change of rate for which the window was
    /// shortened, they bend the line, and the path delays measured by it.
    fn without_those_before(&mut self, mut fit: Fit) -> Fit {
        let limit = BEFORE * self.plain_noise_ns() + STRAYED_LEAST_NS;
        while self.samples.len() > LATEST {
            let (x, y) = self.samples[0];
            if (y.saturating_sub(fit.at(x)) as f64).abs() <= limit {
                break;
            }
            self.drop_first();
            fit = self.compute_fit();
        }
        fit
    }

    /// How far the latest three Syncs all are from `fit`, on one side, ns: a
    /// small step of the master's time is followed over many seconds.
    fn aside_ns(&self, fit: &Fit) -> f64 {
        let len = self.samples.len();
        let latest = self.samples.range(len.saturating_sub(3)..);
        let off = latest.map(|&(x, y)| y.saturating_sub(fit.at(x)) as f64);
        let (least, most) = off.fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), x| {
            (a.min(x), b.max(x))
        });
        least.max(-most).max(0.0)
    }

    /// The likely error of the end of `fit`, one standard deviation, ns, from
    /// how its fastest Syncs lie about it.
    fn likely_error_ns(&self, fit: &Fit) -> f64 {
        let mut offs: Vec<f64> = self
            .samples
            .iter()
            .map(|&(x, y)| y.saturating_sub(fit.at(x)) as f64)
            .collect();
        offs.sort_unstable_by(|a, b| b.total_cmp(a));
        let used = fastest(offs.len(), offs.len());
        let square: f64 = offs[..used].iter().map(|off| off * off).sum();
        // The end of a line is twice as uncertain as its middle; half as
        // much again as only the fastest are looked at, which lie closer;
        // and twice that, as Syncs near each other are late together (the
        // true error was 1.3 to 4 times the figure without, simulated).
        6.0 * square.sqrt() / used as f64
    }

    /// The least-squares line through the samples held, then again without
    /// those more than twice the scatter from it, and then through the
    /// fastest alone ([`fastest`]); the scatter given is that of the line
    /// before.
    fn compute_fit(&self) -> Fit {
        let &(x0, y_last) = self.samples.back().expect("at least one sample");
        let with_drift = self.with_drift();
        let (mut slope, mut value, mut scatter) = self.sums.line(with_drift, x0, y_last);
        let (first, first_scatter) = ((slope, value), scatter);
        if scatter > 0.0 {
            let mut kept = Sums {
                reference: self.sums.reference,
                ..Sums::default()
            };
            for &(x, y) in &self.samples {
                let off = y.saturating_sub(y_last) as f64 - value - slope * (x - x0) as f64;
                if off.abs() <= 2.0 * scatter {
                    kept.add((x, y));
                }
            }
            if kept.n >= 4 && (kept.n as usize) < self.samples.len() {
                (slope, value, scatter) = kept.line(with_drift, x0, y_last);
            }
        }
        // Then the line through the fastest: those furthest above it (the
        // master's time less a short delay). Twice, as the first choice is
        // made along a line the slow ones still lean on.
        let used = fastest(self.samples.len(), self.samples.len());
        if scatter > 0.0 && used < self.samples.len() {
            // One far above the line is no fast packet but a wrong stamp (a
            // Follow_Up's, taken late): never among them.
            let (first_slope, first_value) = first;
            let points: Vec<(f64, f64)> = self
                .samples
                .iter()
                .map(|&(x, y)| ((x - x0) as f64, y.saturating_sub(y_last) as f64))
                .filter(|&(x, y)| y - first_value - first_slope * x <= 2.0 * first_scatter)
                .collect();
            if !points.is_empty() {
                let mut above: Vec<f64> = Vec::with_capacity(points.len());
                for _ in 0..2 {
                    (slope, value) =
                        through_the_fastest(&points, &mut above, used, (slope, value), with_drift);
                }
            }
        }
        Fit {
            x0,
            y0: y_last.saturating_add(value.round() as i64),
            drift: slope,
            rms_ns: scatter,
        }
    }
}
