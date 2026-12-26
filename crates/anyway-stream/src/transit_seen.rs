// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! How long a session's packets were under way by the clock it is timed
//! by, a second at a time, told to whoever asks without a lock.

use std::sync::Arc;

use crate::ring::Snapshot;

const SECOND_NS: i64 = 1_000_000_000;

/// The packets of one second, all of one sender at one media clock offset
/// (a second in which either changes is not told), by the clock the stream is timed by: how long
/// after the time its timestamp stands for each arrived. On the sender's
/// clock that is the network's delay and the packet's own length, some
/// milliseconds at most and never below zero but for the two clocks' error.
/// A sender on another clock shows as far off, though its description says
/// that its time is traceable.
///
/// A timestamp has 32 bits, so only the difference within half its range is
/// known (12 h either way at 48 kHz): a sender that is wrong by a whole
/// number of ranges is not told apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct TransitSeen {
    /// The earliest packet's, in nanoseconds.
    pub least_ns: i64,
    /// The latest packet's, in nanoseconds.
    pub most_ns: i64,
    /// The packets it is of.
    pub packets: u64,
    /// When the last of them arrived, in local time
    /// ([`crate::net::local_now_ns`]): what is old says nothing of now.
    pub until_ns: i64,
}

/// The second under way, and the last whole one for readers.
pub(crate) struct Seen {
    began_ns: i64,
    now: TransitSeen,
    told: Arc<Snapshot<4>>,
}

/// A reader of what [`Seen`] tells.
#[derive(Clone)]
pub(crate) struct SeenReader(Arc<Snapshot<4>>);

const NOTHING: TransitSeen = TransitSeen {
    least_ns: i64::MAX,
    most_ns: i64::MIN,
    packets: 0,
    until_ns: 0,
};

impl Seen {
    pub(crate) fn new() -> (Seen, SeenReader) {
        let told = Arc::new(Snapshot::new([0; 4]));
        let seen = Seen {
            began_ns: 0,
            now: NOTHING,
            told: told.clone(),
        };
        (seen, SeenReader(told))
    }

    /// The second starts again at the next packet; what was told stays.
    pub(crate) fn reset(&mut self) {
        self.now = NOTHING;
    }

    /// A packet that arrived at local `arrival_ns`, `transit_ns` after its
    /// time; `None` when the clock gives no time: the second starts again.
    /// A few instructions, and no allocation.
    pub(crate) fn note(&mut self, arrival_ns: i64, transit_ns: Option<i64>) {
        let Some(transit) = transit_ns else {
            self.reset();
            return;
        };
        if self.now.packets > 0 && arrival_ns.saturating_sub(self.began_ns) >= SECOND_NS {
            let n = self.now;
            self.told.write([
                n.least_ns as u64,
                n.most_ns as u64,
                n.packets,
                n.until_ns as u64,
            ]);
            self.now = NOTHING;
        }
        if self.now.packets == 0 {
            self.began_ns = arrival_ns;
        }
        self.now.least_ns = self.now.least_ns.min(transit);
        self.now.most_ns = self.now.most_ns.max(transit);
        self.now.packets += 1;
        self.now.until_ns = arrival_ns;
    }
}

impl SeenReader {
    pub(crate) fn read(&self) -> Option<TransitSeen> {
        let [least, most, packets, until] = self.0.read();
        (packets > 0).then_some(TransitSeen {
            least_ns: least as i64,
            most_ns: most as i64,
            packets,
            until_ns: until as i64,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_whole_second_is_told_and_one_without_a_clock_is_not() {
        let ms = 1_000_000;
        let (mut seen, told) = Seen::new();
        for k in 0..1_000 {
            seen.note(k * ms, Some(2 * ms + k));
            assert_eq!(told.read(), None);
        }
        seen.note(1_000 * ms, Some(-3 * SECOND_NS));
        let first = told.read().unwrap();
        assert_eq!((first.least_ns, first.most_ns), (2 * ms, 2 * ms + 999));
        assert_eq!((first.packets, first.until_ns), (1_000, 999 * ms));
        // The clock is lost within the next: none of it is told.
        seen.note(1_500 * ms, None);
        seen.note(1_501 * ms, Some(5));
        seen.note(2_400 * ms, Some(6));
        assert_eq!(told.read(), Some(first));
        seen.note(2_501 * ms, Some(7));
        let next = told.read().unwrap();
        assert_eq!((next.least_ns, next.most_ns, next.packets), (5, 6, 2));
    }
}
