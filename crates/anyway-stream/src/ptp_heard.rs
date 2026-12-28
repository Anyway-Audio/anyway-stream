// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The clocks heard in a network by one who only listens there: what each
//! announces, and how far its time is from the local clock. No I/O.
//!
//! What a leading port ([`crate::leading_port`]) and the look before two
//! networks are joined ([`crate::ptp_look`]) both go by.

use std::collections::VecDeque;

use crate::clock::ClockModel;
use crate::proto::ptp::{self, Announce, ClockIdentity, Header, Message, PortIdentity};
use crate::ptp_path_trace::Path;

const S: i64 = 1_000_000_000;

/// How long is listened before anything is decided: three of the slowest
/// default Announce interval, 2 s (IEEE 1588-2019 9.2.6.12, AES67 A.2.2).
pub(crate) const LOOK_NS: i64 = 6 * S;
/// And at most, when Syncs are heard and no Announce of the same clock: one
/// may come every 16 s (AES67 A.2.2).
pub(crate) const LONG_LOOK_NS: i64 = 48 * S;
/// Syncs lately that make a clock one that gives time, and the oldest the
/// last of them may be: the slowest Sync interval is 2 s.
const SYNCS: usize = 3;
const SYNC_LATELY_NS: i64 = 2_500_000_000;
/// The least a clock is remembered after its last Announce.
const GONE_NS: i64 = 6 * S;
/// Clocks kept at once, and other devices.
const CLOCKS: usize = 16;
const DEVICES: usize = 64;

/// A clock's name, and when it was first and last heard.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Named {
    pub(crate) name: ClockIdentity,
    pub(crate) first_ns: i64,
    pub(crate) last_ns: i64,
}
/// What counts as two times and not one, given by two clocks.
pub(crate) const APART_NS: i64 = 1_000_000;

/// The interval an Announce or a gap stands for: 1 to 16 s.
fn interval_ns(log: i8) -> i64 {
    S << log.clamp(0, 4)
}

/// One clock heard: a port that sends Announces, Syncs or both.
#[derive(Debug, Clone)]
pub(crate) struct Heard {
    pub(crate) port: PortIdentity,
    pub(crate) said: Option<Said>,
    /// When its last Announces came: at most five, each with another
    /// sequenceId than the one before.
    announces: VecDeque<i64>,
    sequence: Option<u16>,
    /// When its last Syncs came, and its time less the local clock's then.
    syncs: VecDeque<(i64, i64)>,
    /// A two-step Sync that waits for its Follow_Up (sequenceId, arrival,
    /// correction), or the other way round (sequenceId, time).
    waiting_sync: Option<(u16, i64, i64)>,
    waiting_follow_up: Option<(u16, i64)>,
    last_ns: i64,
    /// When it was first heard.
    pub(crate) first_ns: i64,
}

/// What a clock's last Announce says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Said {
    pub(crate) announce: Announce,
    pub(crate) flags: u16,
    pub(crate) path: Path,
    log_interval: i8,
}

impl Heard {
    fn new(port: PortIdentity, now_ns: i64) -> Heard {
        Heard {
            port,
            said: None,
            announces: VecDeque::with_capacity(5),
            sequence: None,
            syncs: VecDeque::with_capacity(SYNCS),
            waiting_sync: None,
            waiting_follow_up: None,
            last_ns: now_ns,
            first_ns: now_ns,
        }
    }

    /// The interval between its Announces: the one it states, or the longest
    /// gap lately, if that is longer.
    fn interval_ns(&self) -> i64 {
        let stated = self
            .said
            .as_ref()
            .map_or(S, |s| interval_ns(s.log_interval));
        let gaps = self.announces.iter().zip(self.announces.iter().skip(1));
        let longest = gaps.map(|(a, b)| b - a).max().unwrap_or(0);
        stated.max(longest.min(16 * S))
    }

    /// Whether it is still there: its last Announce is not older than four
    /// intervals, and 6 s at least.
    pub(crate) fn there(&self, now_ns: i64) -> bool {
        let last = self.announces.back();
        last.is_some_and(|last| now_ns - last < GONE_NS.max(4 * self.interval_ns()))
    }

    /// Whether it counts: its last two Announces came within four intervals
    /// (IEEE 1588-2019 9.3.2.4.5), so that one stray one changes nothing.
    pub(crate) fn counts(&self, now_ns: i64) -> bool {
        let window = GONE_NS.max(4 * self.interval_ns());
        let mut last = self.announces.iter().rev();
        let two = last.next().zip(last.next());
        self.there(now_ns) && two.is_some_and(|(last, before)| last - before < window)
    }

    /// Whether it gives time: three Syncs lately.
    pub(crate) fn gives_time(&self, now_ns: i64) -> bool {
        self.syncs.len() == SYNCS
            && now_ns - self.syncs[SYNCS - 1].0 < SYNC_LATELY_NS
            && now_ns - self.syncs[0].0 < SYNCS as i64 * SYNC_LATELY_NS
    }

    /// Its time less the local clock's, from its last Syncs: the largest, of
    /// the one that was held up least on its way. The way itself is not
    /// known, so it is a little less than the truth.
    pub(crate) fn ahead_ns(&self) -> Option<i64> {
        self.syncs.iter().map(|(_, ahead)| *ahead).max()
    }

    /// Its time, as a line from its last Sync on.
    pub(crate) fn line(&self) -> Option<ClockModel> {
        let (last, _) = self.syncs.back()?;
        let ahead = self.ahead_ns()?;
        Some(ClockModel {
            local_ref: *last,
            ptp_ref: last.saturating_add(ahead),
            drift: 0.0,
        })
    }

    /// Whether it has gone: nobody would follow it any more. Its Announces
    /// have timed out, or its Syncs stopped as long ago.
    pub(crate) fn gone(&self, now_ns: i64) -> bool {
        let silent = self
            .syncs
            .back()
            .is_none_or(|(at, _)| now_ns - at >= GONE_NS);
        !self.there(now_ns) || silent
    }

    fn sync(&mut self, at_ns: i64, ptp_ns: i64) {
        if self.syncs.len() >= SYNCS {
            self.syncs.pop_front();
        }
        self.syncs.push_back((at_ns, ptp_ns.saturating_sub(at_ns)));
    }
}

/// The clocks and devices heard in one network and PTP domain.
#[derive(Debug, Clone)]
pub(crate) struct Clocks {
    domain: u8,
    heard: Vec<Heard>,
    /// Clocks that asked for a delay: devices that follow somebody.
    devices: Vec<Named>,
    /// The PTP domain, and when, of the last Announce of another domain, and
    /// how many came.
    other_domain: Option<(u8, i64, u32)>,
}

impl Clocks {
    pub(crate) fn new(domain: u8) -> Clocks {
        Clocks {
            domain,
            heard: Vec::new(),
            devices: Vec::new(),
            other_domain: None,
        }
    }

    /// Forgets everything: another network may be on the cable now.
    pub(crate) fn clear(&mut self) {
        *self = Clocks::new(self.domain);
    }

    /// Takes one message, that came at local time `at_ns`. Gives the port
    /// whose Announce it was, if it was one that counts here: from this
    /// domain, less than 255 steps from its grandmaster (9.3.2.5 d) and with
    /// a path that can be read.
    pub(crate) fn hear(
        &mut self,
        buf: &[u8],
        header: &Header,
        message: &Message,
        at_ns: i64,
    ) -> Option<PortIdentity> {
        if header.domain != self.domain {
            if let Message::Announce(_) = message {
                let times = self.other_domain.map_or(0, |(_, _, times)| times);
                self.other_domain = Some((header.domain, at_ns, times.saturating_add(1)));
            }
            return None;
        }
        match message {
            Message::Announce(announce) => {
                let path = Path::of(buf)?;
                if announce.steps_removed >= 255 {
                    return None;
                }
                let heard = self.of(header.source, Some(announce), at_ns)?;
                // A copy of the last one says nothing new.
                if heard.sequence.replace(header.sequence_id) == Some(header.sequence_id) {
                    return None;
                }
                if heard.announces.len() >= 5 {
                    heard.announces.pop_front();
                }
                heard.announces.push_back(at_ns);
                heard.said = Some(Said {
                    announce: *announce,
                    flags: header.flags,
                    path,
                    log_interval: header.log_interval,
                });
                return Some(header.source);
            }
            Message::Sync { origin_ns } => {
                let correction = header.correction_ns();
                let two_step = header.two_step();
                let heard = self.of(header.source, None, at_ns)?;
                if !two_step {
                    heard.sync(at_ns, origin_ns.saturating_add(correction));
                    return None;
                }
                // The Follow_Up may be read first: it comes by another port.
                match heard.waiting_follow_up.take() {
                    Some((sequence, ptp_ns)) if sequence == header.sequence_id => {
                        heard.sync(at_ns, ptp_ns.saturating_add(correction));
                    }
                    _ => heard.waiting_sync = Some((header.sequence_id, at_ns, correction)),
                }
            }
            Message::FollowUp { precise_origin_ns } => {
                let ptp_ns = precise_origin_ns.saturating_add(header.correction_ns());
                let heard = self.of(header.source, None, at_ns)?;
                match heard.waiting_sync.take() {
                    Some((sequence, sync_ns, correction)) if sequence == header.sequence_id => {
                        heard.sync(sync_ns, ptp_ns.saturating_add(correction));
                    }
                    _ => heard.waiting_follow_up = Some((header.sequence_id, ptp_ns)),
                }
            }
            Message::DelayReq { .. } => {
                let clock = header.source.clock;
                if let Some(known) = self.devices.iter_mut().find(|d| d.name == clock) {
                    known.last_ns = at_ns;
                    return None;
                }
                if self.devices.len() >= DEVICES {
                    // The one heard longest ago gives way: a device that is
                    // there asks again.
                    let last = self.devices.iter().enumerate();
                    let (at, _) = last.min_by_key(|(_, device)| device.last_ns)?;
                    self.devices.swap_remove(at);
                }
                self.devices.push(Named {
                    name: clock,
                    first_ns: at_ns,
                    last_ns: at_ns,
                });
            }
            _ => {}
        }
        None
    }

    /// The clock at `port`, which `says` this if it is an Announce; new if
    /// there is room, or another gives way ([`Clocks::gives_way`]).
    fn of(
        &mut self,
        port: PortIdentity,
        says: Option<&Announce>,
        now_ns: i64,
    ) -> Option<&mut Heard> {
        let known = self.heard.iter().position(|h| h.port == port);
        let at = match known {
            Some(at) => at,
            None => {
                if self.heard.len() >= CLOCKS {
                    let at = self.gives_way(port, says, now_ns)?;
                    self.heard.swap_remove(at);
                }
                self.heard.push(Heard::new(port, now_ns));
                self.heard.len() - 1
            }
        };
        self.heard[at].last_ns = now_ns;
        self.heard.get_mut(at)
    }

    /// Which clock gives way to a new one when all places are taken: one that
    /// does not count, the one heard longest ago first, but none that has just
    /// announced itself as the better one. When all count, the worst of them
    /// to a better one, unless the network follows it. So neither a flood of
    /// names pushes out a clock that is there, nor does a crowd of worse
    /// clocks hide a better one.
    fn gives_way(&self, port: PortIdentity, says: Option<&Announce>, now_ns: i64) -> Option<usize> {
        let worse = |heard: &Heard| {
            let said = heard.said.as_ref().map(|said| &said.announce);
            said.is_none_or(|said| {
                says.is_some_and(|says| order((says, port), (said, heard.port)).is_lt())
            })
        };
        let all = || self.heard.iter().enumerate();
        let loose = |(_, heard): &(usize, &Heard)| {
            !heard.counts(now_ns) && (worse(heard) || now_ns - heard.last_ns >= GONE_NS)
        };
        if let Some((at, _)) = all().filter(loose).min_by_key(|(_, heard)| heard.last_ns) {
            return Some(at);
        }
        if !all().all(|(_, heard)| heard.counts(now_ns)) {
            return None;
        }
        let followed = self.followed(now_ns, |_, _| false).map(|heard| heard.port);
        all()
            .filter(|(_, heard)| Some(heard.port) != followed)
            .filter_map(|(at, heard)| Some((at, heard, heard.said.as_ref()?)))
            .max_by(|(_, a, x), (_, b, y)| order((&x.announce, a.port), (&y.announce, b.port)))
            .filter(|(_, heard, _)| worse(heard))
            .map(|(at, ..)| at)
    }

    /// Those that count now.
    pub(crate) fn counting(&self, now_ns: i64) -> impl Iterator<Item = (&Heard, &Said)> {
        self.heard
            .iter()
            .filter(move |heard| heard.counts(now_ns))
            .filter_map(|heard| Some((heard, heard.said.as_ref()?)))
    }

    pub(crate) fn get(&self, port: PortIdentity) -> Option<&Heard> {
        self.heard.iter().find(|heard| heard.port == port)
    }

    /// The clock the network follows: the best of those that count and give
    /// time, `but` those that `leave_out` says.
    pub(crate) fn followed(
        &self,
        now_ns: i64,
        leave_out: impl Fn(&Heard, &Said) -> bool,
    ) -> Option<&Heard> {
        let giving = self.counting(now_ns).filter(|(h, _)| h.gives_time(now_ns));
        giving
            .filter(|(heard, said)| !leave_out(heard, said))
            .min_by(|(a, x), (b, y)| order((&x.announce, a.port), (&y.announce, b.port)))
            .map(|(heard, _)| heard)
    }

    /// Whether Syncs come from a clock that has not announced itself yet.
    pub(crate) fn unannounced(&self, now_ns: i64) -> bool {
        self.heard
            .iter()
            .any(|heard| heard.gives_time(now_ns) && !heard.counts(now_ns))
    }

    /// The other PTP domain clocks announce in, if it was heard twice lately.
    pub(crate) fn other_domain(&self, now_ns: i64) -> Option<u8> {
        let (domain, at, times) = self.other_domain?;
        (times >= 2 && now_ns - at < GONE_NS).then_some(domain)
    }

    /// Whether an Announce of another domain came after `since_ns`.
    pub(crate) fn other_domain_since(&self, since_ns: i64) -> bool {
        self.other_domain.is_some_and(|(_, at, _)| at > since_ns)
    }

    /// The clocks that count, by their own names and their grandmasters',
    /// and the devices that only follow.
    pub(crate) fn names(&self, now_ns: i64) -> (Vec<Named>, &[Named]) {
        let mut leaders: Vec<Named> = Vec::new();
        for (heard, said) in self.counting(now_ns) {
            for name in [heard.port.clock, said.announce.grandmaster] {
                if !leaders.iter().any(|named| named.name == name) {
                    leaders.push(Named {
                        name,
                        first_ns: heard.first_ns,
                        last_ns: heard.last_ns,
                    });
                }
            }
        }
        (leaders, &self.devices)
    }
}

/// Which of two Announces, each with its sender, leads a network that hears
/// both: the lesser does. IEEE 1588-2019 9.3.4: two grandmasters by Figure
/// 34; one by two ways by Figure 35 as a port sees it that is no nearer to
/// either, the fewer steps and then the lower sender.
pub(crate) fn order(
    (a, from_a): (&Announce, PortIdentity),
    (b, from_b): (&Announce, PortIdentity),
) -> std::cmp::Ordering {
    let port = |p: PortIdentity| (p.clock, p.port);
    if a.grandmaster != b.grandmaster {
        return a.rank().cmp(&b.rank());
    }
    (a.steps_removed, port(from_a)).cmp(&(b.steps_removed, port(from_b)))
}

/// Reads `buf`, unless it is not for a clock like ours
/// ([`crate::follower::not_for_us`]).
pub(crate) fn read(buf: &[u8]) -> Option<(Header, Message)> {
    let (header, message) = ptp::parse(buf).ok()?;
    (!crate::follower::not_for_us(buf, &header)).then_some((header, message))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = 1_000_000;

    fn port(last: u8) -> PortIdentity {
        PortIdentity {
            clock: ClockIdentity([2, 0, 0, 0xff, 0xfe, 0, 0, last]),
            port: 1,
        }
    }

    fn header(from: u8, kind: u8, sequence: u16, flags: u16) -> Header {
        Header {
            message_type: kind,
            domain: 110,
            flags,
            correction: 0,
            source: port(from),
            sequence_id: sequence,
            log_interval: 0,
        }
    }

    fn give(clocks: &mut Clocks, header: Header, message: Message, at: i64) {
        let buf = ptp::write(&header, &message).unwrap();
        let (header, message) = read(&buf).unwrap();
        clocks.hear(&buf, &header, &message, at);
    }

    fn announce(clocks: &mut Clocks, from: u8, priority1: u8, sequence: u16, at: i64) {
        let said = Announce {
            origin_ns: 0,
            utc_offset: 37,
            priority1,
            clock_class: 248,
            clock_accuracy: 0xfe,
            variance: 0xffff,
            priority2: 128,
            grandmaster: port(from).clock,
            steps_removed: 0,
            time_source: 0xa0,
        };
        let header = header(from, ptp::ANNOUNCE, sequence, 8);
        give(clocks, header, Message::Announce(said), at);
    }

    /// A two-step Sync that left at `at` by a clock `ahead` of ours, and was
    /// `late` on its way; its Follow_Up first when `turned`.
    fn sync(c: &mut Clocks, from: u8, sequence: u16, at: i64, ahead: i64, late: i64, turned: bool) {
        let sync = header(from, ptp::SYNC, sequence, ptp::FLAG_TWO_STEP);
        let follow_up = header(from, ptp::FOLLOW_UP, sequence, 0);
        let body = Message::FollowUp {
            precise_origin_ns: at + ahead,
        };
        if turned {
            give(c, follow_up, body, at + late);
            give(c, sync, Message::Sync { origin_ns: 0 }, at + late);
        } else {
            give(c, sync, Message::Sync { origin_ns: 0 }, at + late);
            give(c, follow_up, body, at + late + MS);
        }
    }

    #[test]
    fn a_clock_counts_from_its_second_announce_until_four_intervals_after_the_last() {
        let mut clocks = Clocks::new(110);
        announce(&mut clocks, 1, 249, 1, S);
        assert_eq!(clocks.counting(S).count(), 0);
        // The same one again is no second.
        announce(&mut clocks, 1, 249, 1, S + 5);
        assert_eq!(clocks.counting(S + 5).count(), 0);
        announce(&mut clocks, 1, 249, 2, 2 * S);
        assert_eq!(clocks.counting(2 * S).count(), 1);
        assert_eq!(clocks.counting(2 * S + GONE_NS - 1).count(), 1);
        assert_eq!(clocks.counting(2 * S + GONE_NS).count(), 0);
        // One that announces every 4 s is not gone after 6.
        for n in 0..3 {
            announce(&mut clocks, 2, 249, n, 20 * S + i64::from(n) * 4 * S);
        }
        assert_eq!(clocks.counting(28 * S + 15 * S).count(), 1);
        assert_eq!(clocks.counting(28 * S + 16 * S).count(), 0);
    }

    #[test]
    fn its_time_is_read_from_the_sync_held_up_least_whichever_part_comes_first() {
        for turned in [false, true] {
            let mut clocks = Clocks::new(110);
            for (n, late) in [(0, 40_000), (1, 9 * MS), (2, 70_000)] {
                let at = S + i64::from(n) * 125 * MS;
                sync(&mut clocks, 1, n, at, 5 * S, late, turned);
            }
            let heard = clocks.get(port(1)).unwrap();
            assert!(heard.gives_time(2 * S));
            assert_eq!(heard.ahead_ns(), Some(5 * S - 40_000));
            assert!(!heard.gives_time(5 * S));
        }
    }

    #[test]
    fn the_network_follows_the_best_that_gives_time() {
        let mut clocks = Clocks::new(110);
        for n in 0..3 {
            let at = S + i64::from(n) * S;
            announce(&mut clocks, 1, 249, n, at);
            announce(&mut clocks, 2, 128, n, at);
            sync(&mut clocks, 1, n, at, 0, 0, false);
        }
        let followed = |c: &Clocks| c.followed(3 * S, |_, _| false).map(|h| h.port);
        // The better one gives no time.
        assert_eq!(followed(&clocks), Some(port(1)));
        assert!(!clocks.unannounced(3 * S));
        for n in 3..6 {
            sync(&mut clocks, 2, n, 3 * S, 0, 0, false);
        }
        assert_eq!(followed(&clocks), Some(port(2)));
    }

    #[test]
    fn a_flood_of_names_leaves_the_clocks_that_are_there() {
        let mut clocks = Clocks::new(110);
        announce(&mut clocks, 1, 249, 1, S);
        announce(&mut clocks, 1, 249, 2, 2 * S);
        for n in 0..10_000u32 {
            let mut header = header(9, ptp::ANNOUNCE, 1, 8);
            header.source.clock.0[..4].copy_from_slice(&n.to_be_bytes());
            let said = clocks.get(port(1)).unwrap().said.clone().unwrap();
            give(&mut clocks, header, Message::Announce(said.announce), 2 * S);
        }
        assert_eq!(clocks.heard.len(), CLOCKS);
        assert!(clocks.get(port(1)).is_some());
        for n in 0..10_000u32 {
            let mut header = header(9, ptp::DELAY_REQ, 1, 0);
            header.source.clock.0[..4].copy_from_slice(&n.to_be_bytes());
            give(&mut clocks, header, Message::DelayReq { origin_ns: 0 }, S);
        }
        assert_eq!(clocks.names(0).1.len(), DEVICES);
    }

    #[test]
    fn another_domain_is_noticed_and_not_listened_to() {
        let mut clocks = Clocks::new(111);
        announce(&mut clocks, 1, 1, 1, S);
        assert_eq!(clocks.other_domain(S), None);
        announce(&mut clocks, 1, 1, 2, 2 * S);
        assert_eq!(clocks.other_domain(2 * S), Some(110));
        assert_eq!(clocks.other_domain(9 * S), None);
        assert_eq!(clocks.names(0).0.len(), 0);
    }
}
