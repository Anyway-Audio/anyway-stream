// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Two legs of one stream (SMPTE ST 2022-7): how far apart the same
//! packet arrives on each, and what came on neither.

use alloc::collections::BTreeMap;
#[allow(unused_imports)]
use alloc::{
    boxed::Box,
    format,
    string::{String, ToString},
    vec,
    vec::Vec,
};

use crate::ptp::ms;
use crate::report::{Leg, RedundantReport};
use crate::sequence::Sequence;
use crate::stats::Acc;
use crate::stream::{Kept, Key, Stream, Taken, RECENT};
use crate::verdict::{Level, Verdict};

/// The path differentials of ST 2022-7 clause 7, Table 1, for low bit
/// rate streams (audio is one): the class and its bound in nanoseconds,
/// narrowest first.
pub(crate) const CLASSES: [(&str, i64); 4] = [
    ("D", 150_000),
    ("A", 10_000_000),
    ("B", 50_000_000),
    ("C", 450_000_000),
];

#[derive(Debug, Clone)]
pub(crate) struct Pair {
    first: Key,
    second: Key,
    /// The second leg's arrival less the first's.
    skew: Acc,
    matched: u64,
    /// Packets of each leg since the pair was made, duplicates left out.
    packets: [u64; 2],
    /// Both legs' packets as one stream: what it lacks came on neither.
    merged: Sequence,
}

impl Pair {
    /// Pairs two streams, and takes the packets each has kept so far
    /// from the first sequence number both have kept: the earlier ones
    /// of the leg seen first have no twin to wait for.
    pub(crate) fn new(first: Key, second: Key, streams: &mut BTreeMap<Key, Stream>) -> Pair {
        let mut pair = Pair {
            first,
            second,
            skew: Acc::default(),
            matched: 0,
            packets: [0; 2],
            merged: Sequence::default(),
        };
        let kept = |streams: &BTreeMap<Key, Stream>, key: &Key| -> Vec<Kept> {
            let mut all: Vec<Kept> = streams[key]
                .recent
                .iter()
                .filter(|k| k.valid)
                .copied()
                .collect();
            all.sort_by_key(|k| k.arrival_ns);
            all
        };
        let (a, b) = (kept(streams, &first), kept(streams, &second));
        let (Some(a0), Some(b0)) = (a.first(), b.first()) else {
            return pair;
        };
        // The later of the two legs' oldest kept sequence numbers.
        let from = if (b0.sequence.wrapping_sub(a0.sequence) as i16) > 0 {
            b0.sequence
        } else {
            a0.sequence
        };
        let mut both: Vec<(Kept, Key)> = a
            .into_iter()
            .map(|k| (k, first))
            .chain(b.into_iter().map(|k| (k, second)))
            .collect();
        both.sort_by_key(|(k, _)| k.arrival_ns);
        for key in [first, second] {
            if let Some(s) = streams.get_mut(&key) {
                s.recent.fill(Kept::default());
            }
        }
        for (k, key) in both {
            if (k.sequence.wrapping_sub(from) as i16) >= 0 {
                let taken = Taken {
                    sequence: k.sequence,
                    timestamp: k.timestamp,
                    duplicate: false,
                    payload: k.payload,
                };
                pair.packet(streams, key, &taken, k.arrival_ns);
            }
        }
        pair
    }

    pub(crate) fn packet(
        &mut self,
        streams: &mut BTreeMap<Key, Stream>,
        key: Key,
        taken: &Taken,
        arrival_ns: i64,
    ) {
        if taken.duplicate {
            return;
        }
        let is_second = key == self.second;
        self.packets[usize::from(is_second)] += 1;
        self.merged
            .packet(taken.sequence, taken.timestamp, arrival_ns);
        let other = if is_second { self.first } else { self.second };
        let twin = streams
            .get_mut(&other)
            .map(|s| &mut s.recent[usize::from(taken.sequence) % RECENT])
            .filter(|kept| {
                kept.valid
                    && !kept.matched
                    && kept.sequence == taken.sequence
                    && kept.timestamp == taken.timestamp
                    && kept.payload == taken.payload
            });
        match twin {
            Some(kept) => {
                kept.matched = true;
                self.matched += 1;
                let later = arrival_ns - kept.arrival_ns;
                self.skew.add(if is_second { later } else { -later });
            }
            None => {
                if let Some(own) = streams.get_mut(&key) {
                    own.keep(taken, arrival_ns);
                }
            }
        }
    }

    pub(crate) fn report(&self) -> RedundantReport {
        let leg = |k: &Key| Leg {
            source: k.source,
            destination: k.destination,
            port: k.port,
        };
        let skew = self.skew.spread();
        let differential = skew.min_ns.abs().max(skew.max_ns.abs());
        let class = CLASSES
            .iter()
            .find(|(_, bound)| differential <= *bound)
            .map(|(name, _)| name.to_string());
        let lost = self.merged.report().lost;
        let mut verdicts = Vec::new();
        let clause = ["SMPTE ST 2022-7:2019 7"];
        verdicts.push(if self.matched == 0 {
            Verdict::new(
                "st2022_7_skew",
                Level::NotMeasured,
                &clause,
                "No packet was seen on both legs.".into(),
            )
        } else {
            match &class {
                Some(name) => Verdict::new(
                    "st2022_7_skew",
                    Level::Info,
                    &clause,
                    format!(
                        "Path differential at the capture point at most {}: within what a class {name} receiver takes ({}; Table 1, low bit rate streams).",
                        ms(differential as f64),
                        ms(CLASSES.iter().find(|(n, _)| n == name).map_or(0, |c| c.1) as f64),
                    ),
                ),
                None => Verdict::new(
                    "st2022_7_skew",
                    Level::Fail,
                    &clause,
                    format!(
                        "Path differential at the capture point up to {}: beyond the 450 ms a class C receiver takes (Table 1).",
                        ms(differential as f64)
                    ),
                ),
            }
        });
        verdicts.push(Verdict::new(
            "st2022_7_recovery",
            if lost == 0 { Level::Pass } else { Level::Fail },
            &["SMPTE ST 2022-7:2019 6", "SMPTE ST 2022-7:2019 7"],
            format!(
                "{lost} sequence number(s) came on neither leg; {} came on one leg only.",
                (self.packets[0] - self.matched.min(self.packets[0]))
                    + (self.packets[1] - self.matched.min(self.packets[1]))
            ),
        ));
        RedundantReport {
            ssrc: self.first.ssrc,
            legs: [leg(&self.first), leg(&self.second)],
            matched: self.matched,
            only_first: self.packets[0].saturating_sub(self.matched),
            only_second: self.packets[1].saturating_sub(self.matched),
            lost_on_both: lost,
            skew,
            path_differential_ns: differential,
            receiver_class: class,
            verdicts: crate::verdict::mark_own(verdicts),
        }
    }
}
