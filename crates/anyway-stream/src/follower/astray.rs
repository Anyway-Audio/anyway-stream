// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Whether the leader's Syncs say that the time given is off, and by how much.
//!
//! The line through the Syncs of 16 s follows a leader whose clock is being
//! slewed (185 ppm was seen) seconds late, and up to 0.5 ms off. Its Syncs then
//! all lie on one side of the line, further each time, while noise lies on
//! both.

use std::collections::VecDeque;

/// So many Syncs in a row over so long, ns, all on one side of the line and all
/// far from it, say that the time is off. At 8 a second the one is the other; at
/// 128 a second four Syncs are a queue of 30 ms.
const IN_A_ROW: usize = 4;
const ROW_NS: i64 = 350_000_000;
/// It is said once the last of them is over 50 us off, and late ones only once
/// they span this, ns: a copy over the network makes them late for as long as it
/// lasts, and most are over within half a second. How far off the time may be has
/// them in it at once.
const LATE_ROW_NS: i64 = 1_000_000_000;
/// Far is this, ns, or so many times the usual scatter about the line, if that
/// is more. No queue makes a Sync early, but one that lasts makes them all late,
/// so late ones have to be further off.
const EARLY: (f64, f64) = (10_000.0, 3.0);
const LATE: (f64, f64) = (30_000.0, 5.0);
/// Two early ones in a row are enough so many scatters off, and three of any
/// that come this far apart, ns: a queue does not last from the first to the
/// last, and at a Sync a second a fourth is a second more.
const PLAIN_SCATTERS: f64 = 10.0;
const APART_NS: i64 = 2_000_000_000;
/// So long and so many Syncs without such a row before the time is called right
/// again.
const CALM_NS: i64 = 2_000_000_000;
const CALM_SYNCS: u32 = 8;
/// The scatter from before is what is usual for so long; then what it is now
/// (a network that has become noisier).
const USUAL_KEPT_NS: i64 = super::WINDOW_NS;
/// So long after the row began the line is made of the Syncs since then, if it
/// is the leader's clock that moved: the shortest that a rate is taken from.
const SHORT_NS: i64 = super::DRIFT_MIN_SPAN_NS;
/// Such a line is taken if its Syncs lie about it as closely as they did about
/// the one before, so many times over, or as this, ns.
const SHORT_SCATTERS: f64 = 1.5;
const SHORT_SCATTER_NS: f64 = 2_000.0;
/// The error stated is so many times the scatter, and so much more, ns, beside
/// what the latest Syncs are off.
const STATED_SCATTERS: f64 = 2.0;
const STATED_PLUS_NS: f64 = 5_000.0;

/// A Sync, as it was found.
#[derive(Debug, Clone, Copy)]
struct Heard {
    rx_ns: i64,
    /// From the line through those before it, ns.
    off_ns: i64,
    /// The scatter of those, ns.
    scatter_ns: f64,
}

#[derive(Debug, Default)]
pub(super) struct Astray {
    latest: VecDeque<Heard>,
    /// The scatter about the line before the time went off.
    usual_ns: f64,
    /// The Syncs up to now that are all far, on one side: how many, and when the
    /// first came.
    row: (usize, i64),
    /// Since when the time is off, and when a row last said so.
    off: Option<(i64, i64)>,
    /// Whether it is to be said: early ones did, or late ones for long enough.
    said: bool,
    /// Syncs since a row last said so.
    calm: u32,
    /// When the first Sync of that row came.
    began_ns: i64,
    /// Whether that was early: a line bent by a load is off the other way once
    /// that is over, and nothing is gained by a shorter one.
    began_early: bool,
    /// When the line was last made anew, or was last off: not until it is a
    /// whole one through steady Syncs is it made anew again.
    whole_from_ns: Option<i64>,
    /// A Delay_Req since came as much earlier as the Syncs come later, or as
    /// much later as they come earlier: no queue does that, so it is the
    /// leader's clock that moved.
    both_ways: bool,
}

impl Astray {
    /// Everything goes: another line, or none.
    pub(super) fn clear(&mut self) {
        *self = Astray::default();
    }

    /// A Sync that came at `rx_ns`, `off_ns` from the line, which the Syncs it
    /// was made of are `scatter_ns` about.
    pub(super) fn hear(&mut self, rx_ns: i64, off_ns: i64, scatter_ns: f64) {
        self.latest.push_back(Heard {
            rx_ns,
            off_ns,
            scatter_ns,
        });
        if self.latest.len() > IN_A_ROW {
            self.latest.pop_front();
        }
        let since = self.off.map(|(since, _)| since);
        if since.is_none_or(|since| rx_ns.saturating_sub(since) > USUAL_KEPT_NS) {
            // Before this row: the first of it are in the scatter already.
            self.usual_ns = self.latest.front().map_or(scatter_ns, |h| h.scatter_ns);
        }
        self.calm = self.calm.saturating_add(1);
        let was_off = self.is();
        let before = self.latest.iter().rev().nth(1).map_or(0, |h| h.off_ns);
        self.row = if !self.far(off_ns) {
            (0, rx_ns)
        } else if self.row.0 > 0 && before.signum() == off_ns.signum() {
            (self.row.0 + 1, self.row.1)
        } else {
            (1, rx_ns)
        };
        self.off = match self.off {
            _ if self.row_says_so() => {
                if since.is_none() {
                    // Those before it, if fewer than four said so, are about
                    // the line still.
                    let same = |h: &&Heard| {
                        h.off_ns.signum() == off_ns.signum()
                            && h.off_ns.saturating_abs() as f64 > EARLY.1 * self.usual_ns
                    };
                    let row = self.latest.iter().rev().take_while(same);
                    let began_ns = row.last().map_or(rx_ns, |h| h.rx_ns);
                    self.began_ns = match self.row {
                        (0, _) => began_ns,
                        (_, first_ns) => began_ns.min(first_ns),
                    };
                    self.began_early = off_ns > 0;
                    self.both_ways = false;
                }
                self.calm = 0;
                Some((since.unwrap_or(rx_ns), rx_ns))
            }
            Some((_, said)) if self.calm >= CALM_SYNCS && rx_ns.saturating_sub(said) > CALM_NS => {
                None
            }
            off => off,
        };
        let lasts_ns = rx_ns.saturating_sub(self.row.1);
        let long_ns = if off_ns > 0 { ROW_NS } else { LATE_ROW_NS };
        let far = off_ns.saturating_abs() as f64 > super::WAY_OFF_NS;
        self.said |= far && self.row_says_so() && lasts_ns >= long_ns;
        self.said &= self.is();
        if was_off && !self.is() {
            self.whole_from_ns = Some(rx_ns);
        }
    }

    /// Whether a Sync so far from the line, ns, is far from it.
    fn far(&self, off_ns: i64) -> bool {
        // Once the time is off, either side counts as the early one.
        let (least_ns, scatters) = if off_ns > 0 || self.is() { EARLY } else { LATE };
        off_ns.saturating_abs() as f64 > least_ns.max(scatters * self.usual_ns)
    }

    /// Whether the latest Syncs say that the time is off.
    fn row_says_so(&self) -> bool {
        let Some(last) = self.latest.back() else {
            return false;
        };
        let (syncs, first_ns) = self.row;
        let lasts_ns = last.rx_ns.saturating_sub(first_ns);
        let plain_ns = EARLY.0.max(PLAIN_SCATTERS * self.usual_ns);
        syncs >= IN_A_ROW && lasts_ns >= ROW_NS
            || syncs >= 3 && lasts_ns >= APART_NS
            || last.off_ns > 0 && self.row_ns(2).is_some_and(|(least, _)| least > plain_ns)
    }

    /// The least and the most, ns, that the latest `n` Syncs are off, if all are
    /// on one side.
    fn row_ns(&self, n: usize) -> Option<(f64, f64)> {
        let from = self.latest.len().checked_sub(n)?;
        let mut row = self.latest.range(from..).map(|h| h.off_ns);
        let first = row.next()?;
        let (mut least, mut most) = (first.saturating_abs(), first.saturating_abs());
        for off in row {
            if off.signum() != first.signum() {
                return None;
            }
            least = least.min(off.saturating_abs());
            most = most.max(off.saturating_abs());
        }
        Some((least as f64, most as f64))
    }

    /// A path delay measured against the line, `more_ns` over the one held: half
    /// of what the leader's clock moved, if it did.
    pub(super) fn hear_delay(&mut self, more_ns: i64) {
        let Some(last) = self.latest.back().filter(|_| self.is()) else {
            return;
        };
        let share = more_ns as f64 / last.off_ns as f64;
        self.both_ways |= (0.25..=0.75).contains(&share);
    }

    /// From when on the line is to be made of the Syncs, if this one shows that
    /// it is the leader's clock that moved, and there are enough since.
    pub(super) fn start_again_ns(&self) -> Option<i64> {
        let last = self.latest.back().filter(|_| self.is())?;
        let since = |then_ns| last.rx_ns.saturating_sub(then_ns);
        let whole = self
            .whole_from_ns
            .is_none_or(|at| since(at) >= super::WINDOW_NS);
        let same_way = self.began_early == (last.off_ns > 0);
        let enough = whole && since(self.began_ns) >= SHORT_NS;
        (enough && same_way && self.both_ways && self.row_says_so()).then_some(self.began_ns)
    }

    /// How far off the line the last Sync was, ns.
    pub(super) fn last_off_ns(&self) -> i64 {
        self.latest.back().map_or(0, |h| h.off_ns)
    }

    /// Whether a line through the Syncs since then, `scatter_ns` about it, is as
    /// good as the one before was.
    pub(super) fn as_good(&self, scatter_ns: f64) -> bool {
        scatter_ns <= (SHORT_SCATTERS * self.usual_ns).max(SHORT_SCATTER_NS)
    }

    /// The line was made anew.
    pub(super) fn started_again(&mut self) {
        self.whole_from_ns = self.latest.back().map(|h| h.rx_ns);
        self.latest.clear();
        self.row = (0, 0);
        self.said = false;
        self.off = None;
    }

    /// The scatter about the line before the time went off, ns.
    pub(super) fn usual_ns(&self) -> f64 {
        self.usual_ns
    }

    /// Whether the last Sync is about the line.
    pub(super) fn still(&self) -> bool {
        self.row.0 == 0
    }

    /// Whether that is to be said.
    pub(super) fn is_said(&self) -> bool {
        self.said
    }

    /// Whether the time given is off.
    pub(super) fn is(&self) -> bool {
        self.off.is_some()
    }

    /// How far off the latest Syncs say it is, ns: 0 while they lie on both
    /// sides of it.
    pub(super) fn by_ns(&self) -> f64 {
        let mut last = self.latest.iter().rev().map(|h| h.off_ns);
        let (Some(last), Some(before)) = (last.next(), last.next()) else {
            return 0.0;
        };
        // Until the next Sync it may go on as from that one to this.
        let grows = (last.saturating_abs() - before.saturating_abs()).max(0) as f64;
        let most = if self.is() {
            let all = self.latest.iter().map(|h| h.off_ns.saturating_abs());
            all.max().unwrap_or(0) as f64
        } else {
            self.row_ns(2).map_or(0.0, |(_, most)| most)
        };
        if most > 0.0 {
            most + grows
        } else {
            0.0
        }
    }

    /// The error to state, ns, `scatter_ns` being the scatter now.
    pub(super) fn error_ns(&self, scatter_ns: f64) -> f64 {
        STATED_SCATTERS * scatter_ns + STATED_PLUS_NS + self.by_ns()
    }
}
