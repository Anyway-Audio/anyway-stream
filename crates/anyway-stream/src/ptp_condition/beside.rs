// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The clocks heard on a running clock's own sockets, in every PTP domain:
//! who announces, who sends time, and when PTP version 1 last came.
//!
//! Kept by the receiving threads beside the clock, never by the clock
//! itself: a table of fixed size behind a lock of its own that those
//! threads only try. They never wait for it and allocate nothing here; while
//! it is being read, one message goes uncounted.

use std::sync::{Mutex, TryLockError};

use crate::proto::ptp::{Announce, ClockIdentity, Header, Message, PortIdentity, FLAG_TWO_STEP};

const S: i64 = 1_000_000_000;
/// Clocks kept at once.
const PLACES: usize = 24;
/// A clock silent this long gives its place to a new one: the slowest
/// Announce interval is 16 s (AES67 A.2.2).
const GONE_NS: i64 = 40 * S;

/// One port heard to announce, to send time, or both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Beside {
    pub(crate) port: PortIdentity,
    pub(crate) domain: u8,
    /// Its Announces: how many, the first and the last, and the grandmaster
    /// the last named.
    pub(crate) announces: u32,
    first_announce_ns: i64,
    last_announce_ns: i64,
    log_interval: i8,
    grandmaster: ClockIdentity,
    steps_removed: u16,
    /// Its Syncs, in the same way.
    pub(crate) syncs: u32,
    first_sync_ns: i64,
    last_sync_ns: i64,
    /// Since when its Syncs have said that the time follows in a second
    /// message (Follow_Up), and none of those came.
    without_follow_up_ns: Option<i64>,
}

impl Beside {
    fn new(port: PortIdentity, domain: u8) -> Beside {
        Beside {
            port,
            domain,
            announces: 0,
            first_announce_ns: 0,
            last_announce_ns: 0,
            log_interval: 0,
            grandmaster: ClockIdentity([0; 8]),
            steps_removed: 0,
            syncs: 0,
            first_sync_ns: 0,
            last_sync_ns: 0,
            without_follow_up_ns: None,
        }
    }

    fn last_ns(&self) -> i64 {
        self.last_announce_ns.max(self.last_sync_ns)
    }

    /// When its last Announce came, if one did.
    pub(crate) fn announced_ns(&self) -> Option<i64> {
        (self.announces > 0).then_some(self.last_announce_ns)
    }

    /// Whether it announces itself now: two Announces at least, the last not
    /// older than four of the intervals it states, and 6 s.
    pub(crate) fn announcing(&self, now_ns: i64) -> bool {
        let interval = S << self.log_interval.clamp(0, 4);
        self.announces >= 2 && now_ns - self.last_announce_ns < (4 * interval).max(6 * S)
    }

    /// For how long it has announced itself.
    pub(crate) fn announcing_for_ns(&self) -> i64 {
        self.last_announce_ns - self.first_announce_ns
    }

    /// Whether it sends time now: three Syncs at least, the last lately (the
    /// slowest Sync interval is 2 s).
    pub(crate) fn sending(&self, now_ns: i64) -> bool {
        self.syncs >= 3 && now_ns - self.last_sync_ns < 5 * S
    }

    /// For how long it has sent time without announcing itself.
    pub(crate) fn unannounced_ns(&self, now_ns: i64) -> i64 {
        let since = self.announced_ns().unwrap_or(i64::MIN);
        now_ns - since.max(self.first_sync_ns)
    }

    /// For how long it has announced itself without sending time.
    pub(crate) fn unsynced_ns(&self, now_ns: i64) -> i64 {
        let synced = (self.syncs > 0).then_some(self.last_sync_ns);
        now_ns - synced.unwrap_or(i64::MIN).max(self.first_announce_ns)
    }

    /// For how long its Syncs have come without the Follow_Up they promise.
    pub(crate) fn no_follow_up_for_ns(&self, now_ns: i64) -> i64 {
        let since = self.without_follow_up_ns.filter(|_| self.sending(now_ns));
        since.map_or(0, |since| now_ns - since)
    }

    /// How many clocks it says there are between it and the source.
    pub(crate) fn steps_removed(&self) -> u16 {
        self.steps_removed
    }

    /// The grandmaster it named last.
    pub(crate) fn grandmaster(&self) -> ClockIdentity {
        self.grandmaster
    }

    /// Whether it names itself as the grandmaster.
    pub(crate) fn is_grandmaster(&self) -> bool {
        self.steps_removed == 0 && self.grandmaster == self.port.clock
    }
}

/// What the table holds, copied out.
#[derive(Debug, Clone, Default)]
pub(crate) struct Around {
    pub(crate) clocks: Vec<Beside>,
    /// When PTP version 1 last came.
    pub(crate) version_1_ns: Option<i64>,
}

#[derive(Debug)]
struct Table {
    places: [Option<Beside>; PLACES],
    version_1_ns: Option<i64>,
}

/// See the module's documentation.
#[derive(Debug)]
pub(crate) struct HeardBeside(Mutex<Table>);

impl Default for HeardBeside {
    fn default() -> Self {
        HeardBeside(Mutex::new(Table {
            places: [None; PLACES],
            version_1_ns: None,
        }))
    }
}

impl HeardBeside {
    /// Runs `f` on the table, unless somebody reads it this moment.
    fn attempt(&self, f: impl FnOnce(&mut Table)) {
        match self.0.try_lock() {
            Ok(mut table) => f(&mut table),
            Err(TryLockError::Poisoned(poisoned)) => f(&mut poisoned.into_inner()),
            Err(TryLockError::WouldBlock) => {}
        }
    }

    /// Takes one message of another clock, in whatever domain, that came at
    /// `now` (asked for only when it is one that counts here).
    pub(crate) fn hear(&self, header: &Header, message: &Message, now: impl FnOnce() -> i64) {
        let announce: Option<&Announce> = match message {
            Message::Announce(announce) => Some(announce),
            Message::Sync { .. } => None,
            Message::FollowUp { .. } => {
                self.attempt(|table| {
                    let of = |held: &&mut Beside| {
                        held.port == header.source && held.domain == header.domain
                    };
                    if let Some(place) = table.places.iter_mut().flatten().find(of) {
                        place.without_follow_up_ns = None;
                    }
                });
                return;
            }
            _ => return,
        };
        let now_ns = now();
        self.attempt(|table| {
            let Some(place) = table.place(header.source, header.domain, now_ns) else {
                return;
            };
            match announce {
                Some(announce) => {
                    if place.announces == 0 || !place.announcing(now_ns) && place.announces > 1 {
                        place.first_announce_ns = now_ns;
                        place.announces = 0;
                    }
                    place.announces = place.announces.saturating_add(1);
                    place.last_announce_ns = now_ns;
                    place.log_interval = header.log_interval;
                    place.grandmaster = announce.grandmaster;
                    place.steps_removed = announce.steps_removed;
                }
                None => {
                    if place.syncs == 0 || now_ns - place.last_sync_ns > 5 * S {
                        place.first_sync_ns = now_ns;
                        place.syncs = 0;
                    }
                    place.syncs = place.syncs.saturating_add(1);
                    place.last_sync_ns = now_ns;
                    if header.flags & FLAG_TWO_STEP == 0 {
                        place.without_follow_up_ns = None;
                    } else if place.syncs == 1 || place.without_follow_up_ns.is_none() {
                        place.without_follow_up_ns = Some(now_ns);
                    }
                }
            }
        });
    }

    /// A message of PTP version 1 came at `now_ns`.
    pub(crate) fn hear_version_1(&self, now_ns: i64) {
        self.attempt(|table| table.version_1_ns = Some(now_ns));
    }

    /// What was heard, for a thread that may wait.
    pub(crate) fn around(&self) -> Around {
        // Copied out first, so that it is held for no allocation.
        let (places, version_1_ns) = {
            let table = self.0.lock().unwrap_or_else(|e| e.into_inner());
            (table.places, table.version_1_ns)
        };
        Around {
            clocks: places.into_iter().flatten().collect(),
            version_1_ns,
        }
    }
}

impl Table {
    /// The place of `port` in `domain`: its own, an empty one, or that of
    /// the clock silent for longest, if it has gone. None else, so that a
    /// flood of made-up names pushes out no clock that is there.
    fn place(&mut self, port: PortIdentity, domain: u8, now_ns: i64) -> Option<&mut Beside> {
        let own = |place: &Option<Beside>| {
            place.is_some_and(|held| held.port == port && held.domain == domain)
        };
        let at = match self.places.iter().position(own) {
            Some(at) => at,
            None => {
                let oldest = |place: &Option<Beside>| place.map_or(i64::MIN, |held| held.last_ns());
                let (at, last_ns) = self
                    .places
                    .iter()
                    .map(oldest)
                    .enumerate()
                    .min_by_key(|(_, last_ns)| *last_ns)?;
                if last_ns != i64::MIN && now_ns - last_ns < GONE_NS {
                    return None;
                }
                self.places[at] = Some(Beside::new(port, domain));
                at
            }
        };
        self.places[at].as_mut()
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(crate) fn port(last: u8) -> PortIdentity {
        PortIdentity {
            clock: ClockIdentity([0, 0x1d, 0xc1, 0xff, 0xfe, 0, 0, last]),
            port: 1,
        }
    }

    fn header(message_type: u8, last: u8, domain: u8) -> Header {
        Header {
            message_type,
            domain,
            flags: 0,
            correction: 0,
            source: port(last),
            sequence_id: 0,
            log_interval: 0,
        }
    }

    pub(crate) fn announce(heard: &HeardBeside, last: u8, domain: u8, at_ns: i64) {
        announce_as(heard, last, domain, at_ns, saying(last));
    }

    pub(crate) fn announce_as(
        heard: &HeardBeside,
        last: u8,
        domain: u8,
        at_ns: i64,
        saying: Announce,
    ) {
        let message = Message::Announce(saying);
        let header = header(crate::proto::ptp::ANNOUNCE, last, domain);
        heard.hear(&header, &message, || at_ns);
    }

    /// What clock `last` announces.
    pub(crate) fn saying(last: u8) -> Announce {
        Announce {
            origin_ns: 0,
            utc_offset: 37,
            priority1: 128,
            clock_class: 248,
            clock_accuracy: 0xfe,
            variance: 0xffff,
            priority2: 128,
            grandmaster: port(last).clock,
            steps_removed: 0,
            time_source: 0xa0,
        }
    }

    pub(crate) fn sync(heard: &HeardBeside, last: u8, domain: u8, at_ns: i64) {
        let header = header(crate::proto::ptp::SYNC, last, domain);
        heard.hear(&header, &Message::Sync { origin_ns: 0 }, || at_ns);
    }

    /// A Sync that promises a Follow_Up.
    pub(crate) fn two_step_sync(heard: &HeardBeside, last: u8, domain: u8, at_ns: i64) {
        let mut header = header(crate::proto::ptp::SYNC, last, domain);
        header.flags = FLAG_TWO_STEP;
        heard.hear(&header, &Message::Sync { origin_ns: 0 }, || at_ns);
    }

    #[test]
    fn clocks_are_kept_by_domain_with_what_they_send() {
        let heard = HeardBeside::default();
        for second in 0..12 {
            announce(&heard, 1, 0, second * S);
            sync(&heard, 1, 0, second * S);
            announce(&heard, 1, 5, second * S);
        }
        let around = heard.around();
        assert_eq!(around.clocks.len(), 2);
        let first = around.clocks[0];
        assert!(first.announcing(12 * S) && first.sending(12 * S) && first.is_grandmaster());
        assert_eq!(first.announcing_for_ns(), 11 * S);
        assert!(!around.clocks[1].sending(12 * S));
        // Gone, and counted afresh when it is back.
        assert!(!first.announcing(30 * S));
        announce(&heard, 1, 0, 30 * S);
        assert_eq!(heard.around().clocks[0].announces, 1);
    }

    #[test]
    fn a_sync_without_the_second_message_it_promises_is_noticed() {
        let heard = HeardBeside::default();
        let say = |kind, message: Message, at_ns| {
            let mut header = header(kind, 1, 0);
            header.flags = if kind == crate::proto::ptp::SYNC {
                FLAG_TWO_STEP
            } else {
                0
            };
            heard.hear(&header, &message, || at_ns);
        };
        let missing = |at_ns| heard.around().clocks[0].no_follow_up_for_ns(at_ns);
        for second in 0..8 {
            say(
                crate::proto::ptp::SYNC,
                Message::Sync { origin_ns: 0 },
                second * S,
            );
        }
        assert_eq!(missing(7 * S), 7 * S);
        let follow_up = Message::FollowUp {
            precise_origin_ns: 0,
        };
        say(crate::proto::ptp::FOLLOW_UP, follow_up, 7 * S);
        assert_eq!(missing(8 * S), 0);
        // One step: nothing is promised.
        for second in 8..16 {
            sync(&heard, 1, 0, second * S);
        }
        assert_eq!(missing(16 * S), 0);
    }

    #[test]
    fn a_flood_of_names_pushes_out_no_clock_that_is_there() {
        let heard = HeardBeside::default();
        announce(&heard, 1, 0, 0);
        announce(&heard, 1, 0, S);
        for name in 0..=255u8 {
            announce(&heard, name, 9, 2 * S);
        }
        let around = heard.around();
        assert_eq!(around.clocks.len(), PLACES);
        assert!(around.clocks[0].domain == 0 && around.clocks[0].announcing(3 * S));
    }

    #[test]
    fn a_receiving_thread_does_not_wait_for_a_reader() {
        let heard = HeardBeside::default();
        let held = heard.0.lock().unwrap();
        announce(&heard, 1, 0, 0);
        heard.hear_version_1(0);
        drop(held);
        assert!(heard.around().clocks.is_empty());
        assert_eq!(heard.around().version_1_ns, None);
    }
}
