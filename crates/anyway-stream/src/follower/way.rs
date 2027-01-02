// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! How far off the time given may be, by the exchanges of a Sync and a Delay_Req.
//!
//! Two rules:
//!
//! 1. An exchange says where the leader's time is to within what it took longer
//!    than the quickest of the last two minutes, so the time given is off by no
//!    more than it is away from there and that.
//! 2. When the line through the Syncs, or the path delay, moves after that, the
//!    time given may be off by as much more: it was the leader's time that moved,
//!    or only the way to it.
//!
//! What they cannot show is a way that takes longer in one direction than in the
//! other all the time: half of the difference. "All the time" is two minutes.

use std::collections::VecDeque;

use super::{DELAY_KEPT_NS, GLIDE_RATE, LOCK_BOUND_NS, MAX_PATH_DELAY_NS};

/// The quickest exchange is that of so long, ns.
const KEPT_NS: i64 = DELAY_KEPT_NS;
/// As quick as the quickest: within the usual scatter of the Syncs, or this, ns.
const ALIKE_NS: f64 = 5_000.0;
/// So fast may the leader's time go another way than the line does, of the time
/// that passes, while the Syncs move; and with nothing to show it while the time
/// given is not known to be right, for so long, ns (the slowest Delay_Req
/// interval).
const SLEWED: f64 = 300e-6;
const STRAYS: f64 = 50e-6;
const STRAYS_NS: i64 = 32_000_000_000;
/// A quick exchange may have taken so much longer for the time that passed since
/// one was quick: where they are rare, the next as good may be minutes away, and
/// the drift is not known that long.
const RARER: f64 = 0.1e-6;
/// Syncs kept, to find those before and after a Delay_Req whose answer comes
/// late: a second of the fastest.
const SYNCS: usize = 130;
/// The noise is taken from what three in four Syncs differ by from the one before:
/// a way that changes every few seconds is in fewer, even at a Sync a second. Of
/// normal noise that is so many times its standard deviation (1.150 times the
/// root of two). From so many Syncs on.
const NOISE_SHARE: (usize, usize) = (3, 4);
const NOISE_SIGMAS: f64 = 1.627;
const NOISE_SYNCS: usize = 9;
/// Delay_Reqs that wait for the next Sync.
const WAITING: usize = 16;

/// A line: ns ahead of the local clock.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Line {
    pub(super) at_ns: i64,
    pub(super) offset_ns: i64,
    pub(super) drift: f64,
}

impl Line {
    fn at(&self, now_ns: i64) -> i64 {
        let moved = now_ns.saturating_sub(self.at_ns) as f64 * self.drift;
        self.offset_ns.saturating_add(moved.round() as i64)
    }

    /// How far this one is ahead of `other` at `now_ns`.
    fn over(&self, other: &Line, now_ns: i64) -> f64 {
        self.at(now_ns).saturating_sub(other.at(now_ns)) as f64
    }
}

/// An exchange, as measured.
#[derive(Debug, Clone, Copy)]
enum Measured {
    /// The leader's time when a Delay_Req came less the local time it left at.
    Outward(i64),
    /// By the peer delay mechanism: how long the way is.
    Length(i64),
}

/// What has moved since an exchange, ns: up, and down. If some of it was the
/// leader and some the way, the time given is off by no more than one of them.
#[derive(Debug, Clone, Copy, Default)]
struct Moves {
    up: f64,
    down: f64,
}

impl Moves {
    fn and(self, by_ns: f64) -> Moves {
        Moves {
            up: self.up + by_ns.max(0.0),
            down: self.down - by_ns.min(0.0),
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct Way {
    /// The latest Syncs: arrival, origin less arrival.
    syncs: VecDeque<(i64, i64)>,
    /// When, what, and how far off our own stamp of the departure may be.
    waiting: VecDeque<(i64, Measured, i64)>,
    /// How long the exchanges of [`KEPT_NS`] took, halved, each less than all
    /// after it: the first is the least. A stamp taken at the middle of a send
    /// call that was held up makes the way look shorter by up to half of what it
    /// may be off: all of that is added; and how much it is.
    least: VecDeque<(i64, i64, i64)>,
    /// Where the latest exchange as quick as the quickest, or one that says more
    /// since, puts the leader's time, to within how much, and when it was made.
    known: Option<(Line, f64, i64)>,
    /// The line was too young then for a drift.
    settling: bool,
    /// When the latest quick one was made.
    quick_ns: Option<i64>,
    /// How far off the time given was at an exchange, ns, with which path delay,
    /// and what has moved since.
    was_off_ns: f64,
    held_ns: i64,
    moves: Moves,
    /// The line through the Syncs now, and as it was before it began to move.
    line: Option<Line>,
    before: Line,
    moving: bool,
    young: bool,
    /// Whether it moved since a quick exchange; and for how long, ns, since the
    /// exchange that [`Way::was_off_ns`] is of, the leader's time may have moved
    /// without this showing.
    moved: bool,
    unseen_ns: i64,
    /// Whether the time given is called unsure; and how long ago that exchange
    /// was, ns.
    unsure: bool,
    since_ns: i64,
}

impl Way {
    /// Everything goes: another leader, or another way to it.
    pub(super) fn clear(&mut self) {
        *self = Way::default();
    }

    /// A Sync, whether or not it is taken into the line, which has usually this
    /// scatter; `held_ns` is the path delay in use.
    pub(super) fn sync(&mut self, rx_ns: i64, y_ns: i64, usual_ns: f64, held_ns: Option<i64>) {
        self.syncs.push_back((rx_ns, y_ns));
        if self.syncs.len() > SYNCS {
            self.syncs.pop_front();
        }
        while let Some(&(at_ns, measured, stamp_ns)) = self.waiting.front().filter(|w| w.0 <= rx_ns)
        {
            self.waiting.pop_front();
            if let (Some(line), Some(held_ns)) = (self.line, held_ns) {
                self.judge(at_ns, (measured, stamp_ns), usual_ns, &line, held_ns);
            }
        }
    }

    /// The line after a Sync. `moving`: the Syncs say that it is off, or there is
    /// no lock on it; `still`: not even the last of them does; `young`: it is made
    /// of few Syncs, and follows whatever they do.
    pub(super) fn line(&mut self, now: Line, moving: bool, still: bool, young: bool) {
        self.moved |= moving;
        if let Some(line) = self.line.filter(|_| moving || self.moved && young) {
            self.unseen_ns += now.at_ns.saturating_sub(line.at_ns).max(0);
        }
        if self.line.is_none() || !moving && !self.moving && still {
            self.before = now;
        }
        if self.moving && !moving {
            self.moves = self.moves.and(now.over(&self.before, now.at_ns));
            self.before = now;
        }
        if let Some(line) = self.line {
            self.since_ns += now.at_ns.saturating_sub(line.at_ns).max(0);
        }
        self.moving = moving;
        self.young = young;
        self.line = Some(now);
        // For more than two minutes no drift is known well enough: from then on
        // it is that of the line, while that does not move.
        if let Some((known, _, made_ns)) = &mut self.known {
            let old = now.at_ns.saturating_sub(*made_ns) > KEPT_NS;
            if !moving && (old || self.settling) {
                known.offset_ns = known.at(now.at_ns);
                (known.at_ns, known.drift) = (now.at_ns, now.drift);
                self.settling &= young;
            }
        }
    }

    /// Whether the time given is called unsure by what [`Way::error_ns`] says.
    pub(super) fn is_unsure(&mut self, unsure: bool) {
        self.unsure = unsure;
    }

    /// Whether an exchange as quick as the quickest was made after `then_ns`.
    pub(super) fn quick_since(&self, then_ns: i64) -> bool {
        self.quick_ns.is_some_and(|at| at > then_ns)
    }

    /// A Delay_Req that left at `tx_ns` and was `outward_ns` ahead when it came.
    /// `stamp_ns`: how far off `tx_ns` may be.
    pub(super) fn delay_req(&mut self, tx_ns: i64, outward_ns: i64, stamp_ns: i64) {
        self.wait(tx_ns, Measured::Outward(outward_ns), stamp_ns);
    }

    /// The way measured by the peer delay mechanism.
    pub(super) fn link(&mut self, at_ns: i64, length_ns: i64, stamp_ns: i64) {
        self.wait(at_ns, Measured::Length(length_ns), stamp_ns);
    }

    fn wait(&mut self, at_ns: i64, measured: Measured, stamp_ns: i64) {
        if self.waiting.len() >= WAITING {
            self.waiting.pop_front();
        }
        self.waiting.push_back((at_ns, measured, stamp_ns.max(0)));
    }

    /// Where the line between the Sync before and the one after is at `at_ns`, as
    /// a leader being slewed is followed by it; and how much further those two
    /// are apart than noise and a slew make them: a queue began or ended between
    /// them.
    fn between(&self, at_ns: i64, line: &Line, usual_ns: f64) -> Option<(i64, f64)> {
        let after = self.syncs.iter().position(|&(rx, _)| rx >= at_ns)?;
        let (rx, y) = self.syncs[after];
        let Some(&(rx0, y0)) = after.checked_sub(1).and_then(|n| self.syncs.get(n)) else {
            return Some((y, 0.0));
        };
        let gap = (rx - rx0).max(1) as f64;
        let by = y.saturating_sub(y0) as f64;
        let at = (at_ns - rx0) as f64 / gap * by;
        let slew_ns = if self.moving { GLIDE_RATE * gap } else { 0.0 };
        let apart_ns = (by - line.drift * gap).abs() - 2.0 * usual_ns - ALIKE_NS - slew_ns;
        Some((y0.saturating_add(at.round() as i64), apart_ns.max(0.0)))
    }

    fn judge(
        &mut self,
        at_ns: i64,
        (measured, stamp_ns): (Measured, i64),
        usual_ns: f64,
        line: &Line,
        held_ns: i64,
    ) {
        let Some((inward_ns, apart_ns)) = self.between(at_ns, line, usual_ns) else {
            return;
        };
        let length_ns = match measured {
            Measured::Outward(outward_ns) => outward_ns.saturating_sub(inward_ns) / 2,
            Measured::Length(length_ns) => length_ns,
        };
        let usable = (-LOCK_BOUND_NS..=MAX_PATH_DELAY_NS).contains(&length_ns);
        let no_less_ns = length_ns.saturating_add(stamp_ns);
        // The first counts as it is: another may be long in coming.
        if usable && (apart_ns == 0.0 || self.least.is_empty()) {
            while self.least.back().is_some_and(|&(_, l, _)| l >= no_less_ns) {
                self.least.pop_back();
            }
            self.least.push_back((at_ns, no_less_ns, stamp_ns));
            while self.least[0].0 < at_ns.saturating_sub(KEPT_NS) {
                self.least.pop_front();
            }
        }
        let Some(&(_, least_ns, least_stamp_ns)) = self.least.front() else {
            return;
        };
        // Half of what the stamp may be off goes into where the exchange puts the
        // leader's time, as into how long it took.
        let longer_ns = no_less_ns.saturating_sub(least_ns).max(0) as f64;
        let within_ns = longer_ns + apart_ns + (stamp_ns / 2) as f64;
        let since_ns = self.quick_ns.map_or(0, |at| at_ns.saturating_sub(at));
        let most_ns = usual_ns.max(ALIKE_NS) + RARER * since_ns.min(KEPT_NS) as f64;
        let quick = usable && within_ns <= most_ns + (least_stamp_ns / 2) as f64;
        let leaders = Line {
            at_ns,
            offset_ns: inward_ns.saturating_add(length_ns),
            // The line may have the drift of a way that becomes longer.
            drift: match &self.known {
                Some((known, ..)) if !quick => known.drift,
                _ => line.drift,
            },
        };
        if quick {
            self.quick_ns = Some(at_ns);
        }
        let given_ns = line.at(at_ns).saturating_add(held_ns);
        let off_ns = given_ns.saturating_sub(leaders.offset_ns).saturating_abs() as f64;
        let (error_ns, unseen_ns) = self.error_ns(held_ns);
        let says_more = off_ns + within_ns < error_ns + unseen_ns;
        if !quick && !says_more && self.known.is_some() {
            return;
        }
        self.known = Some((leaders, within_ns, at_ns));
        self.settling = self.young && (quick || self.settling);
        self.moved = self.moving;
        self.was_off_ns = off_ns + within_ns;
        self.held_ns = held_ns;
        self.moves = Moves::default();
        self.unseen_ns = line.at_ns.saturating_sub(at_ns).max(0);
        self.since_ns = self.unseen_ns;
        self.before = Line {
            drift: self.before.drift,
            ..*line
        };
    }

    /// The noise of the latest Syncs by what each differs from the one before, ns,
    /// the leader's time having this drift; `None` with too few.
    pub(super) fn noise_ns(&self, drift: f64) -> Option<f64> {
        if self.syncs.len() < NOISE_SYNCS {
            return None;
        }
        let pairs = self.syncs.iter().zip(self.syncs.iter().skip(1));
        let mut apart: Vec<f64> = pairs
            .map(|(&(rx0, y0), &(rx, y))| {
                let by = y.saturating_sub(y0) as f64;
                (by - drift * rx.saturating_sub(rx0) as f64).abs()
            })
            .collect();
        let nth = (apart.len() - 1) * NOISE_SHARE.0 / NOISE_SHARE.1;
        let (_, most, _) = apart.select_nth_unstable_by(nth, f64::total_cmp);
        Some(*most / NOISE_SIGMAS)
    }

    /// Whether the line moved since an exchange last said how far off it is.
    pub(super) fn has_moved(&self) -> bool {
        self.moved
    }

    /// How far off our own stamps are at the quickest exchange, ns.
    pub(super) fn stamp_ns(&self) -> f64 {
        self.least.front().map_or(0.0, |&(.., stamp)| stamp as f64)
    }

    /// What may have moved since without being seen.
    fn strayed_ns(&self) -> f64 {
        let slewed = if self.moved {
            SLEWED * self.unseen_ns as f64
        } else {
            0.0
        };
        let strayed = if self.moved || self.unsure {
            STRAYS * self.since_ns.min(STRAYS_NS) as f64
        } else {
            0.0
        };
        slewed.max(strayed)
    }

    /// How far off the time given may be by the second rule.
    fn moved_ns(&self, line: &Line, held_ns: i64) -> f64 {
        let mut moves = self.moves;
        if self.moving {
            moves = moves.and(line.over(&self.before, line.at_ns));
        }
        moves = moves.and(held_ns.saturating_sub(self.held_ns) as f64);
        self.was_off_ns + moves.up.max(moves.down)
    }

    /// How far off the exchanges and the Syncs say that the time given by the line
    /// and `held_ns` may be, ns; and how much more it may be unseen.
    pub(super) fn error_ns(&self, held_ns: i64) -> (f64, f64) {
        let (Some(line), Some((known, within_ns, _))) = (&self.line, &self.known) else {
            return (0.0, 0.0);
        };
        let given_ns = line.at(line.at_ns).saturating_add(held_ns);
        let off_ns = given_ns.saturating_sub(known.at(line.at_ns));
        let off_ns = off_ns.saturating_abs() as f64 + within_ns;
        (off_ns.max(self.moved_ns(line, held_ns)), self.strayed_ns())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_way_that_changes_now_and_then_is_no_noise() {
        // A Sync a second, 20 ppm of drift, and noise to and fro by 100 ns.
        let noise = |step_ns: i64| {
            let mut way = Way::default();
            for i in 0..60_i64 {
                let y = i * 20_000 + (i % 2) * 100 + (i / 5 % 2) * step_ns;
                way.sync(i * 1_000_000_000, y, 100.0, None);
            }
            way.noise_ns(20e-6).unwrap()
        };
        assert!(
            (noise(0) - 100.0 / NOISE_SIGMAS).abs() < 1.0,
            "{}",
            noise(0)
        );
        assert_eq!(noise(0), noise(1_000_000));
        assert_eq!(Way::default().noise_ns(0.0), None);
    }

    /// A way of 20 us, and one of the measurements with our own stamp 250 us off:
    /// it is not the quickest, by either mechanism.
    #[test]
    fn a_stamp_that_may_be_off_sets_no_quickest() {
        for by_peer_delay in [false, true] {
            let mut way = Way::default();
            let mut most = 0.0f64;
            for n in 0..400i64 {
                let at_ns = n * 125_000_000;
                let (off_ns, stamp_ns) = if n == 100 {
                    (250_000, 250_000)
                } else {
                    (0, 2_000)
                };
                if by_peer_delay {
                    way.link(at_ns, 20_000 - off_ns / 2, stamp_ns);
                } else {
                    way.delay_req(at_ns + off_ns, 20_000 - off_ns, stamp_ns);
                }
                way.sync(at_ns + 60_000_000, -20_000, 1_000.0, Some(20_000));
                let line = Line {
                    at_ns: at_ns + 60_000_000,
                    offset_ns: -20_000,
                    drift: 0.0,
                };
                way.line(line, false, true, n < 64);
                most = most.max(way.error_ns(20_000).0);
            }
            assert!(most < 10_000.0, "P2P {by_peer_delay}: {most:.0} ns");
        }
    }
}
