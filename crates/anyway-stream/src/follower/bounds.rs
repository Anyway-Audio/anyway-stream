// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! What the packets prove of the master's time, whatever goes on: **a queue
//! makes a packet late and never early.** So the master's time is not behind
//! what its fastest Syncs say, a path delay added; and not ahead of what the
//! fastest Delay_Reqs say, a path delay taken off.
//!
//! The follower moves its time from that by its line through all the Syncs
//! only as far as that line may well be wrong ([`MOVED_FREELY_NS`],
//! [`OF_THE_SCATTER`]), and further only as far as this proves it wrong: then
//! each step brings it nearer the master's. So nothing needs to tell a slewed
//! master from a queue, and a wrong reading does little harm
//! ([`Bounds::allow`]). What it stands on: the master's rate is within
//! [`RATE_CHANGES`] of the line's, the path's least delay is the same both
//! ways (else no follower knows better), and no more than a few of the
//! latest Syncs are stamped wrong ([`OF_LATEST`]).

use std::collections::VecDeque;

/// How far the time may be moved with nothing proved, ns: what is not worth
/// a proof.
const MOVED_FREELY_NS: i64 = 5_000;
/// And later by this much more of the scatter of the Syncs about the line. A
/// line through all of them is early by half of the average queueing, and
/// that is 0.87 of the scatter if the queues are of any length up to some,
/// 0.5 if they are exponential, 0.44 if most are short and a few long.
const OF_THE_SCATTER: f64 = 0.4;
/// What the master's rate may change by, a fraction, from the line's: a
/// master being slewed by an NTP client was seen at 179 ppm. An older packet
/// proves less by as much.
const RATE_CHANGES: f64 = 200e-6;
/// Of the latest so many Syncs, the edge is that of the so many'th fastest: a
/// Follow_Up stamped late makes its Sync look fast.
const OF_LATEST: [(usize, usize); 2] = [(4, 3), (8, 4)];
/// The Delay_Reqs that count, and the delays that the least is taken of.
const REQUESTS: usize = 4;
const DELAYS: usize = 16;
/// How long the least path delay is remembered: this long and as long again.
const LEAST_NS: i64 = 300_000_000_000;
/// What the stamps themselves may make a delay less than nothing by, ns.
const NEGATIVE_NS: i64 = 10_000;
/// What is allowed for in the least path delay beside how it varies, ns.
const DELAY_SPARE_NS: f64 = 1_000.0;

/// See the module's text. All in the master's time less the local time, ns.
#[derive(Debug, Default)]
pub(super) struct Bounds {
    /// (arrival, origin less arrival), the latest.
    syncs: VecDeque<(i64, i64)>,
    /// (departure, arrival less departure), the latest.
    requests: VecDeque<(i64, i64)>,
    /// The latest delays there and back, ns.
    delays: VecDeque<i64>,
    /// The least of them lately, before that, and since when.
    least: Option<(i64, i64, i64)>,
}

impl Bounds {
    pub(super) fn clear(&mut self) {
        *self = Bounds::default();
    }

    pub(super) fn add_sync(&mut self, rx_ns: i64, y: i64) {
        self.syncs.push_back((rx_ns, y));
        if self.syncs.len() > OF_LATEST[OF_LATEST.len() - 1].0 {
            self.syncs.pop_front();
        }
    }

    /// A Delay_Req that left at `tx_ns` and arrived `back_ns` later by the
    /// master's time; `drift` is the line's.
    pub(super) fn add_delay(&mut self, tx_ns: i64, back_ns: i64, drift: f64) {
        // As the Syncs were, nothing taken off for their age: a delay
        // measured too long would make the edges meet too soon.
        let Some(edge) = self.fastest_sync(tx_ns, drift, 0.0) else {
            return;
        };
        self.requests.push_back((tx_ns, back_ns));
        if self.requests.len() > REQUESTS {
            self.requests.pop_front();
        }
        let delay = back_ns.saturating_sub(edge);
        // The master's time stepped since: a proof of that, and no delay.
        if delay < -NEGATIVE_NS {
            return;
        }
        self.delays.push_back(delay);
        if self.delays.len() > DELAYS {
            self.delays.pop_front();
        }
        let (this, last, began) = self.least.get_or_insert((delay, delay, tx_ns));
        if tx_ns.saturating_sub(*began) >= LEAST_NS {
            (*this, *last, *began) = (delay, *this, tx_ns);
        }
        *this = delay.min(*this);
    }

    /// When the last Delay_Req answered left.
    pub(super) fn last_request_ns(&self) -> Option<i64> {
        self.requests.back().map(|&(at, _)| at)
    }

    /// The edge the Syncs give at `at_ns`, the path delay not in it, if the
    /// master's rate may change by `changes`.
    fn fastest_sync(&self, at_ns: i64, drift: f64, changes: f64) -> Option<i64> {
        let &(_, base) = self.syncs.back()?;
        let by = |&(x, y): &(i64, i64)| {
            let age = at_ns.saturating_sub(x) as f64;
            y.saturating_sub(base) as f64 + drift * age - changes * age.abs()
        };
        let mut best: Option<f64> = None;
        for (latest, rank) in OF_LATEST {
            if self.syncs.len() < latest {
                break;
            }
            let from = self.syncs.len() - latest;
            let mut said: Vec<f64> = self.syncs.range(from..).map(by).collect();
            said.sort_unstable_by(|a, b| b.total_cmp(a));
            best = Some(best.map_or(said[rank - 1], |b| b.max(said[rank - 1])));
        }
        Some(base.saturating_add(best? as i64))
    }

    /// The master's time at `at_ns` is not behind the first and not ahead of
    /// the second, less the local time, ns.
    fn edges(&self, at_ns: i64, drift: f64) -> Option<(i64, i64)> {
        let (this, last, _) = self.least?;
        let mut delays: Vec<i64> = self.delays.iter().copied().collect();
        delays.sort_unstable();
        // The least of few may be far from the least there is.
        let spare = match delays.get(2) {
            Some(third) => (third - delays[0]) as f64 + DELAY_SPARE_NS,
            None => return None,
        };
        let one_way = this.min(last) / 2 - spare as i64;
        let behind = self
            .fastest_sync(at_ns, drift, RATE_CHANGES)?
            .saturating_add(one_way);
        let ahead = self
            .requests
            .iter()
            .map(|&(x, back)| {
                let age = at_ns.saturating_sub(x) as f64;
                back.saturating_add((drift * age + RATE_CHANGES * age.abs()) as i64)
            })
            .min()?
            .saturating_sub(one_way);
        Some((behind, ahead))
    }

    /// `wanted`, as near to it as may be from `plain`, the time by the line
    /// through all: both the master's time at `at_ns`.
    pub(super) fn allow(
        &self,
        at_ns: i64,
        plain: i64,
        wanted: i64,
        drift: f64,
        scatter_ns: f64,
    ) -> i64 {
        let (mut least, mut most) = (
            plain.saturating_sub(MOVED_FREELY_NS),
            plain.saturating_add(MOVED_FREELY_NS + (OF_THE_SCATTER * scatter_ns) as i64),
        );
        // Edges that contradict each other prove nothing.
        if let Some((behind, ahead)) = self.edges(at_ns, drift).filter(|(b, a)| b <= a) {
            least = least.min(at_ns.saturating_add(ahead));
            most = most.max(at_ns.saturating_add(behind));
        }
        wanted.clamp(least, most)
    }
}
