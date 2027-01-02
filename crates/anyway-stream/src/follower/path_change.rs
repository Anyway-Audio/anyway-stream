// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A path delay that has changed and stayed changed, for as long as it does.
//!
//! The path delay in use is the mean of both directions, by either mechanism
//! (IEEE 1588-2019 11.3 and 11.4): with `t_ms` the way from the leader and `t_sm`
//! the way to it, `mean = (t_ms + t_sm) / 2`. The time given is right if the two
//! are equal. Let one of them grow by G, and the other not:
//!
//! - the mean grows by G / 2;
//! - the time given goes off by G / 2: late if it is `t_ms` (the Syncs come G
//!   later, and the mean makes up for half of it), early if it is `t_sm` (the
//!   Syncs come as before, and the mean adds half of G to them).
//!
//! If both grow by G, the mean grows by G and the time stays right. The messages
//! are the same four stamps in all these cases and do not tell them apart. So the
//! most that a change put the time off by is the change of the mean itself. Two
//! things are not in that bound: a difference between the directions that was
//! there before, and one direction growing by as much as the other shrinks, which
//! leaves the mean as it was.

use std::collections::VecDeque;

use anyway_stream_proto::ptp::PortIdentity;

use super::{PathDelayChange, DELAY_KEPT_NS, DELAY_WINDOW, WINDOW_NS};

/// A change counts once it has lasted so long, ns: by then the line is made of
/// Syncs of the way as it is now alone.
const LASTS_NS: i64 = WINDOW_NS;
/// And once so many path delays show it: one alone may have waited in a queue.
const SHOWN_BY: usize = 3;
/// It is over once the path delay has been near the old one for so long without
/// a break, ns. Longer than [`LASTS_NS`]: a way that goes to and fro every few
/// seconds is one change that lasts, and not one after another.
const BACK_FOR_NS: i64 = DELAY_KEPT_NS;

/// The path delays kept: local time, delay, what our stamp may be off.
type Kept = VecDeque<(i64, i64, i64)>;

/// What the path delay is compared with, and the change that stands.
#[derive(Debug, Default)]
pub(super) struct PathChange {
    /// Whose path it is. It outlasts a lock lost, a sleep and a leader away for a
    /// while: none of them makes the time right.
    leader: Option<PortIdentity>,
    /// The path delay once it had settled, ns. Small changes do not move it, so
    /// that many of them add up.
    before_ns: Option<i64>,
    /// Since when the time has been locked and no Sync has said that it is off.
    calm_ns: Option<i64>,
    /// Away from the old one: whether longer, and since when.
    away: Option<(bool, i64)>,
    /// Near the old one again, since when.
    back_ns: Option<i64>,
    /// The change, and how near the old one is near, ns.
    stands: Option<(PathDelayChange, i64)>,
}

/// Since when the path delay in use is what it is now: when the first was
/// measured of the latest in a row that are `so`. The least of those kept is
/// used, so a longer one is in use only once all of them are, and a shorter one
/// at once.
fn since(so: impl Fn(i64) -> bool, kept: &Kept) -> Option<i64> {
    let latest = kept.back()?.0;
    let row = kept.iter().rev().take_while(|&&(_, delay, _)| so(delay));
    Some(row.last().map_or(latest, |&(at_ns, ..)| at_ns))
}

/// Whether the path delays kept are all of the way as it has been since
/// `since_ns`, and enough: a single short one is the least for as long as it is
/// kept.
fn all_since(longer: bool, since_ns: i64, kept: &Kept) -> bool {
    let first = kept.front().map_or(i64::MIN, |&(at_ns, ..)| at_ns);
    kept.len() >= SHOWN_BY && (longer || first > since_ns)
}

impl PathChange {
    /// At a Sync taken at `now_ns`: `delay_ns` is the path delay in use, `calm`
    /// whether the time is locked and no Sync says that it is off, and `most_ns`
    /// what a change has to be more than.
    pub(super) fn look(
        &mut self,
        leader: PortIdentity,
        now_ns: i64,
        calm: bool,
        most_ns: i64,
        delay_ns: i64,
        kept: &Kept,
    ) {
        if self.leader != Some(leader) {
            *self = PathChange {
                leader: Some(leader),
                ..PathChange::default()
            };
        }
        if !calm {
            self.calm_ns = None;
        }
        let calm_ns = calm.then(|| *self.calm_ns.get_or_insert(now_ns));
        let calm_for = |ns: i64| calm_ns.is_some_and(|at| now_ns.saturating_sub(at) >= ns);
        let Some(before_ns) = self.before_ns else {
            let span_ns = match (kept.front(), kept.back()) {
                (Some(first), Some(last)) => last.0.saturating_sub(first.0),
                _ => 0,
            };
            let whole = kept.len() >= DELAY_WINDOW || span_ns >= LASTS_NS;
            if calm_for(LASTS_NS) && whole && kept.len() >= SHOWN_BY {
                self.before_ns = Some(delay_ns);
            }
            return;
        };
        let by_ns = delay_ns.saturating_sub(before_ns);
        if let Some((change, near_ns)) = &mut self.stands {
            change.now_ns = delay_ns;
            if by_ns.saturating_abs() > *near_ns {
                self.back_ns = None;
                return;
            }
            let longer = self.away.is_some_and(|(longer, _)| !longer);
            if self.back_ns.is_none() {
                let near = *near_ns;
                let is_near = |delay: i64| delay.saturating_sub(before_ns).saturating_abs() <= near;
                self.back_ns = since(is_near, kept);
            }
            let over = self.back_ns.is_some_and(|at| {
                now_ns.saturating_sub(at) >= BACK_FOR_NS && all_since(longer, at, kept)
            });
            if over {
                (self.stands, self.away, self.back_ns) = (None, None, None);
            }
            return;
        }
        if by_ns.saturating_abs() <= most_ns {
            self.away = None;
            return;
        }
        let longer = by_ns > 0;
        if self.away.is_none_or(|(was, _)| was != longer) {
            let is_away = |delay: i64| {
                let by_ns = delay.saturating_sub(before_ns);
                by_ns.saturating_abs() > most_ns && (by_ns > 0) == longer
            };
            self.away = since(is_away, kept).map(|at| (longer, at));
        }
        let Some((_, at_ns)) = self.away else {
            return;
        };
        let lasts = now_ns.saturating_sub(at_ns) >= LASTS_NS && calm_for(LASTS_NS);
        if lasts && all_since(longer, at_ns, kept) {
            let change = PathDelayChange {
                before_ns,
                now_ns: delay_ns,
                changed_at_ns: at_ns,
            };
            self.stands = Some((change, most_ns / 2));
        }
    }

    /// The change that stands, of the path to `leader`.
    pub(super) fn of(&self, leader: PortIdentity) -> Option<PathDelayChange> {
        let (change, _) = self.stands.filter(|_| self.leader == Some(leader))?;
        Some(change)
    }
}
