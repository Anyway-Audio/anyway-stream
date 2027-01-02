// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A PTPv2 ordinary clock: follows the best leader on the network, and
//! when allowed, becomes the grandmaster if there is none better.
//!
//! The rule that decides (the best timeTransmitter clock algorithm, reduced to one
//! port) is: compare this clock's own description with the best one
//! announced by anyone else, and be leader only if this one wins. So a
//! clock listens first, steps down once a better clock has qualified (two
//! Announces within four of its announce intervals, so that one stray
//! message unseats nothing; a follower too follows a leader, the first
//! one included, only once it has qualified: IEEE 1588-2019 9.3.2.5), and
//! takes over when the leader it was following goes quiet for four
//! announce intervals (at least 6 s) plus a random part of up to one
//! interval (9.2.6.12), and no better clock heard lately may still be
//! there, or announces worse than this one in two Announces in a row.
//! On taking over it carries on from the time it had been following, so
//! streams in progress do not see the clock jump. On yielding it slews to
//! the new leader's time when the two are close ([`SLEW_LIMIT_NS`]) and
//! steps when they are not, and says which in its [`PtpEvent`]s. A clock
//! that hears another using its own identity stops serving while it hears
//! it ([`NotServing::IdentityClash`]).
//!
//! Like [`Follower`], this owns no sockets. Pass in what arrives, send
//! what [`OrdinaryClock::handle_message`] and [`OrdinaryClock::poll`]
//! return, and report departures with [`OrdinaryClock::sent`].

use std::collections::VecDeque;
use std::net::Ipv4Addr;

use anyway_stream_proto::ptp::{self, Announce, ClockIdentity, Header, Message, PortIdentity};

use crate::clock::ClockModel;
pub use crate::follower::PortIntervals;
use crate::follower::{Follower, LockState, PtpProfile, ServeGuard, Status, ANNOUNCE_INTERVAL_NS};
use crate::leading_port::{HomeLeader, HomeWord, DOUBT_NS, STANDBY_NS};
use crate::peer_delay::PeerDelay;
pub use crate::peer_delay::{DelayMechanism, PeerDelayStatus};
use crate::phc_tools::nmea::day_may_leap;
use crate::ptp_path_trace::Path;
use crate::ptp_unicast::{
    self, Asker, Destination, Due, Grantor, UnicastClients, UnicastServing, UnicastStatus,
    UnicastTable,
};

/// The AES67 media profile's default announce interval, 2 s: AES67-2023
/// A.2.2 gives a default portDS.logAnnounceInterval of 1. A real leader may
/// announce this slowly.
const PROFILE_ANNOUNCE_INTERVAL_NS: i64 = 2_000_000_000;
/// How long to listen for a better clock before becoming leader: three
/// announce intervals, of this clock's or the profile default's, whichever
/// is longer (6 s). Three, so that one or two lost Announces from a real
/// leader announcing at the default rate do not make this clock serve
/// beside it, and then step when it yields.
const LISTEN_NS: i64 = 3 * if ANNOUNCE_INTERVAL_NS > PROFILE_ANNOUNCE_INTERVAL_NS {
    ANNOUNCE_INTERVAL_NS
} else {
    PROFILE_ANNOUNCE_INTERVAL_NS
};
/// Eight Syncs a second, the AES67 media profile's default (the IEEE 1588
/// default profiles' is one a second: [`PtpProfile::sync_log_interval`]).
#[cfg(test)]
const SYNC_INTERVAL_NS: i64 = 125_000_000;
#[cfg(test)]
const SYNC_LOG_INTERVAL: i8 = -3;
/// Followers may measure delay once a second (portDS.logMinDelayReqInterval,
/// unless configured: [`PortIntervals::log_min_delay_req_interval`]).
const DELAY_LOG_INTERVAL: i8 = 0;

/// Delay_Reqs answered while serving, for each requester (port identity):
/// 128 a second, ST 2059-2's fastest (logMinDelayReqInterval -7; AES67's
/// is slower), with 32 more at once, so that a follower asking at either
/// profile's fastest is always answered.
const DELAY_REQ_RATE: i64 = 128;
const DELAY_REQ_BURST: i64 = 32;
/// And in all, shared by every requester: 1024 a second and 256 at once
/// (eight followers at the fastest, or a thousand at AES67's once a
/// second).
const DELAY_REQ_RATE_ALL: i64 = 1024;
const DELAY_REQ_BURST_ALL: i64 = 256;
/// Besides the shared total, each established requester (see
/// [`DelayReqLimit`]) has 2 a second and 4 at once of its own, which no
/// other requester can spend: twice what a follower asks for on average
/// at the once a second this clock states (its waits drawn from 0 to
/// 2 s). At most [`DELAY_REQ_REQUESTERS`] (256) are established, so all
/// told at most 1024 + 512 = 1536 a second are answered (security review
/// 2 part 3, F-25).
const DELAY_REQ_RATE_RESERVED: i64 = 2;
const DELAY_REQ_BURST_RESERVED: i64 = 4;
/// A requester is established once answered twice, the first at least
/// this long before.
const DELAY_REQ_ESTABLISHED_NS: i64 = 500_000_000;
/// A requester not answered for this long is forgotten, established or
/// not: twice the slowest Delay_Req interval a leader may allow (32 s).
/// Requests refused do not count, so a record cannot be kept alive by
/// requests that are not answered: an established follower refused for
/// this long loses its record and reserve, and is established afresh by
/// two answers over 500 ms once answered again. A forger sending as it
/// (its identity and its address) can cause that: during a flood its
/// requests are answered from the follower's reserve (2 a second), and
/// otherwise from the follower's own bucket (128 a second), emptying
/// either. Swept at most once a second when the table is full, and from
/// one address whenever that address is at [`DELAY_REQ_PER_SOURCE`].
const DELAY_REQ_IDLE_NS: i64 = 64_000_000_000;
/// Requesters (a port identity from one address) whose rate is kept, in a
/// table made once at this size (about 30 KB) and scanned once at each
/// request; at most [`DELAY_REQ_PER_SOURCE`] for one address.
/// Past this, of those not established the one answered longest ago gives
/// way (its next request starts afresh, within the total); an established
/// one is never pushed out, only forgotten once idle. A requester that
/// finds all 256 established (a leader with more than 256 followers, or
/// records a forger established) is answered from the shared total alone,
/// untracked: a flood of spoofed requests can starve it.
const DELAY_REQ_REQUESTERS: usize = 256;
/// And for each address requests come from, when known: 256 a second and
/// 64 at once (two followers at the fastest on one host), so that a host
/// giving a new port identity at each request takes at most this of the
/// total.
const DELAY_REQ_RATE_SOURCE: i64 = 256;
const DELAY_REQ_BURST_SOURCE: i64 = 64;
/// Requester records kept for one source address, at most. A new identity
/// from an address at the cap takes the place of that address's records
/// idle past [`DELAY_REQ_IDLE_NS`], else of its record not established
/// that was answered longest ago; only with all 8 established and live
/// is it answered untracked, from the shared total and the address's
/// bucket alone. A record's reserve pays without the address's bucket,
/// so answers paid from reserves towards one address are at most 8 x 2 a
/// second (and 8 x 4 at once), beside the address's 256 a second (and 64
/// at once). Not protected: during a flood, a forger sending new
/// identities from one address at about 16 a second keeps a newcomer
/// there the oldest record not established, so it is pushed out before
/// its second answer and never becomes established. Keeping 8 forged
/// records established costs 16 answers over 500 ms, then 8 every 64 s.
const DELAY_REQ_PER_SOURCE: usize = 8;
/// Addresses whose rate is kept. Past this only an address whose bucket
/// is full again gives way (forgetting it loses nothing), so the 256 a
/// second of an address being answered holds however many others come
/// between; with none to give way a new address has no token (only a
/// reserve can answer it) until one is full again, within 250 ms.
const DELAY_REQ_SOURCES: usize = 64;

/// A token bucket: up to `burst` at once, `rate` a second after.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Bucket {
    /// Tokens, in billionths of one (one token is 1e9).
    tokens: i128,
    at_ns: i64,
}

impl Bucket {
    pub(crate) fn full(burst: i64, at_ns: i64) -> Self {
        Bucket {
            tokens: i128::from(burst) * 1_000_000_000,
            at_ns,
        }
    }

    /// Refills to `now_ns`; whether one token was there to take (not
    /// taken).
    pub(crate) fn ready(&mut self, rate: i64, burst: i64, now_ns: i64) -> bool {
        let gap = i128::from(now_ns.saturating_sub(self.at_ns).max(0));
        self.tokens = (self.tokens + gap * i128::from(rate)).min(i128::from(burst) * 1_000_000_000);
        self.at_ns = self.at_ns.max(now_ns);
        self.tokens >= 1_000_000_000
    }

    pub(crate) fn take(&mut self) {
        self.tokens -= 1_000_000_000;
    }

    /// Whether it would be full at `now_ns`: forgetting it then loses
    /// nothing, as it would be made again full.
    pub(crate) fn full_at(&self, rate: i64, burst: i64, now_ns: i64) -> bool {
        let gap = i128::from(now_ns.saturating_sub(self.at_ns).max(0));
        self.tokens + gap * i128::from(rate) >= i128::from(burst) * 1_000_000_000
    }
}

/// What is kept of a requester: a port identity from one source address
/// (`None` where the system does not say it). The same identity from
/// another address is another requester, so a host that sends under a
/// follower's identity from its own address spends neither that
/// follower's own bucket nor its reserve.
#[derive(Debug, Clone, Copy)]
struct Requester {
    identity: PortIdentity,
    source: Option<Ipv4Addr>,
    own: Bucket,
    reserved: Bucket,
    /// When it was first answered, and how many times since.
    first_answered_ns: Option<i64>,
    answered: u32,
    /// When it was last answered (or recorded, before its first answer):
    /// what its idleness is judged by.
    answered_ns: i64,
}

impl Requester {
    fn established(&self, now_ns: i64) -> bool {
        self.answered >= 2
            && self
                .first_answered_ns
                .is_some_and(|first| now_ns.saturating_sub(first) >= DELAY_REQ_ESTABLISHED_NS)
    }
}

/// The rate Delay_Reqs are answered at while serving. Three buckets must
/// have a token: the address's, the requester's own, and either the
/// requester's reserve (established requesters) or the total shared by
/// all. So a flood of requests each from a new (spoofed) address and
/// identity can drain only the shared total: a follower already
/// established is still answered from its reserve.
#[derive(Debug, Clone)]
pub(crate) struct DelayReqLimit {
    all: Option<Bucket>,
    requesters: Vec<Requester>,
    sources: Vec<(Ipv4Addr, Bucket)>,
    pub(crate) refused: u64,
    /// When idle requesters were last swept out.
    swept_ns: Option<i64>,
}

impl Default for DelayReqLimit {
    fn default() -> Self {
        DelayReqLimit {
            all: None,
            // Made once, at their full size: nothing grows per request.
            requesters: Vec::with_capacity(DELAY_REQ_REQUESTERS),
            sources: Vec::with_capacity(DELAY_REQ_SOURCES),
            refused: 0,
            swept_ns: None,
        }
    }
}

/// The bucket of `address`, made full if new. When the table is full,
/// only an address whose bucket would be full now gives way (the one used
/// longest ago among them): forgetting it loses nothing. So requests from
/// other addresses, answered or not, can never reset a bucket that is
/// being spent, and an address is held to its 256 a second (and 64 at
/// once) however many others come between. With none to give way, `None`:
/// the address has no token (security review 2 part 3, round 2 R2-3).
fn source_bucket(
    table: &mut Vec<(Ipv4Addr, Bucket)>,
    address: Ipv4Addr,
    now_ns: i64,
) -> Option<usize> {
    if let Some(index) = table.iter().position(|(a, _)| *a == address) {
        return Some(index);
    }
    if table.len() >= DELAY_REQ_SOURCES {
        let victim = (0..table.len())
            .filter(|&i| {
                table[i]
                    .1
                    .full_at(DELAY_REQ_RATE_SOURCE, DELAY_REQ_BURST_SOURCE, now_ns)
            })
            .min_by_key(|&i| table[i].1.at_ns)?;
        table.swap_remove(victim);
    }
    table.push((address, Bucket::full(DELAY_REQ_BURST_SOURCE, now_ns)));
    Some(table.len() - 1)
}

impl DelayReqLimit {
    /// The index of the record of `identity` from `source`, made (with
    /// full buckets) if new and there is room (see
    /// [`DELAY_REQ_REQUESTERS`]).
    fn requester(
        &mut self,
        identity: PortIdentity,
        source: Option<Ipv4Addr>,
        now_ns: i64,
    ) -> Option<usize> {
        let mut from_source = 0;
        for (index, r) in self.requesters.iter().enumerate() {
            if r.source == source {
                if r.identity == identity {
                    return Some(index);
                }
                from_source += 1;
            }
        }
        // A known address has at most so many records (see
        // [`DELAY_REQ_PER_SOURCE`]). At the cap a place is made at that
        // address: its records idle past DELAY_REQ_IDLE_NS go, else the
        // one not established answered longest ago. Only with all of
        // them established and live is a new identity untracked.
        if source.is_some() && from_source >= DELAY_REQ_PER_SOURCE {
            let before = self.requesters.len();
            self.requesters.retain(|r| {
                r.source != source || now_ns.saturating_sub(r.answered_ns) <= DELAY_REQ_IDLE_NS
            });
            if self.requesters.len() == before {
                let victim = (0..self.requesters.len())
                    .filter(|&i| {
                        let r = &self.requesters[i];
                        r.source == source && !r.established(now_ns)
                    })
                    .min_by_key(|&i| self.requesters[i].answered_ns)?;
                self.requesters.swap_remove(victim);
            }
        }
        // The idle are swept out at most once a second, so that a flood
        // of new keys costs one scan each, not three.
        let sweep = self
            .swept_ns
            .is_none_or(|at| now_ns.saturating_sub(at) >= 1_000_000_000);
        if self.requesters.len() >= DELAY_REQ_REQUESTERS && sweep {
            self.swept_ns = Some(now_ns);
            self.requesters
                .retain(|r| now_ns.saturating_sub(r.answered_ns) <= DELAY_REQ_IDLE_NS);
        }
        if self.requesters.len() >= DELAY_REQ_REQUESTERS {
            let victim = (0..self.requesters.len())
                .filter(|&i| !self.requesters[i].established(now_ns))
                .min_by_key(|&i| self.requesters[i].answered_ns)?;
            self.requesters.swap_remove(victim);
        }
        self.requesters.push(Requester {
            identity,
            source,
            own: Bucket::full(DELAY_REQ_BURST, now_ns),
            reserved: Bucket::full(DELAY_REQ_BURST_RESERVED, now_ns),
            first_answered_ns: None,
            answered: 0,
            answered_ns: now_ns,
        });
        Some(self.requesters.len() - 1)
    }

    /// Whether to answer a request from `requester` at `now_ns`.
    pub(crate) fn admit(
        &mut self,
        requester: PortIdentity,
        source: Option<Ipv4Addr>,
        now_ns: i64,
    ) -> bool {
        // The address's bucket: one over its rate takes nothing from the
        // requester's or the total's, unless the requester's reserve pays.
        let source_index =
            source.and_then(|address| source_bucket(&mut self.sources, address, now_ns));
        let source_ready = match (source, source_index) {
            (None, _) => true,
            (Some(_), None) => false,
            (Some(_), Some(i)) => {
                self.sources[i]
                    .1
                    .ready(DELAY_REQ_RATE_SOURCE, DELAY_REQ_BURST_SOURCE, now_ns)
            }
        };
        let all = self
            .all
            .get_or_insert_with(|| Bucket::full(DELAY_REQ_BURST_ALL, now_ns));
        let all_ready = all.ready(DELAY_REQ_RATE_ALL, DELAY_REQ_BURST_ALL, now_ns);
        let index = self.requester(requester, source, now_ns);
        let (own_ready, reserve_ready) = match index {
            Some(i) => {
                let r = &mut self.requesters[i];
                let own_ready = r.own.ready(DELAY_REQ_RATE, DELAY_REQ_BURST, now_ns);
                let reserve_ready = r.established(now_ns)
                    && r.reserved
                        .ready(DELAY_REQ_RATE_RESERVED, DELAY_REQ_BURST_RESERVED, now_ns);
                (own_ready, reserve_ready)
            }
            // Untracked (every record established): the total alone.
            None => (true, false),
        };
        // Paid from its reserve, an established requester needs no token
        // of its address: so requests spoofing its address (under other
        // identities) cannot starve it. Records per address are capped
        // (DELAY_REQ_PER_SOURCE), so answers paid so towards one address
        // stay bounded.
        if !(own_ready && (reserve_ready || (source_ready && all_ready))) {
            self.refused += 1;
            return false;
        }
        if let Some(i) = index {
            let r = &mut self.requesters[i];
            r.own.take();
            if reserve_ready {
                r.reserved.take();
            }
            r.first_answered_ns.get_or_insert(now_ns);
            r.answered = r.answered.saturating_add(1);
            r.answered_ns = now_ns;
        }
        if !reserve_ready {
            if let Some(all) = self.all.as_mut() {
                all.take();
            }
            if let Some(i) = source_index {
                self.sources[i].1.take();
            }
        }
        true
    }
}

/// Announce flag: the time is on the PTP timescale (TAI). Second octet of
/// flagField, bit 3 (1588-2008 Table 20; the same in 1588-2019 Table 37).
const FLAG_PTP_TIMESCALE: u16 = 0x0008;
/// Announce flag: the UTC offset announced is known to be right. Second
/// octet of flagField, bit 2 (1588-2008 Table 20; the same in 1588-2019
/// Table 37).
const FLAG_UTC_OFFSET_VALID: u16 = 0x0004;
/// Announce flags as this clock has always sent them; the tests compare
/// against it.
#[cfg(test)]
const FLAGS_ANNOUNCE: u16 = FLAG_PTP_TIMESCALE | FLAG_UTC_OFFSET_VALID;
/// flagField leap61 and leap59: the last minute of the UTC day has a second
/// more, or one less (IEEE 1588-2019 Table 37).
const FLAG_LEAP61: u16 = 0x0001;
const FLAG_LEAP59: u16 = 0x0002;

/// A UTC day, ns.
const DAY_NS: i64 = 86_400_000_000_000;
/// A leap second still announced this long after midnight is the one just
/// gone, not one for the next: a leader may take a few Announces to drop the
/// flag (IEEE 1588-2019 9.4).
const LEAP_OVER_NS: i64 = 3_600_000_000_000;
/// How long after a leap second the host may take to know the new offset: it
/// reads its sources again every minute.
const HOST_LEAP_NS: i64 = 180_000_000_000;
/// How long before midnight UTC a leap second the host knows of is
/// announced (IEEE 1588-2019 9.4).
const LEAP_SAID_NS: i64 = 12 * 3_600_000_000_000;

/// How long before its midnight a host may stop saying that a leap second
/// is ahead, as it is making it: a kernel that takes one away does so at
/// 23:59:58. Before that, one no longer said is taken back.
const LEAP_MADE_NS: i64 = 2_000_000_000;

/// The least time between two [`PtpEvent::AnnounceIntervalDiffers`].
const INTERVAL_SAID_NS: i64 = 60_000_000_000;

/// A leap second a host knows of, at the end of the UTC day now running
/// ([`OrdinaryClock::set_known_leap`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostLeap {
    /// 1 when the last minute has 61 seconds, -1 when it has 59.
    pub by: i16,
    /// How long until that day's midnight by the host's own clock, ns.
    pub in_ns: i64,
}

/// Set apart, in the seed, from its other draws: the random part of the
/// time a clock listens before it serves.
const LISTEN_DRAW: u64 = 0x6c69_7374_656e_2121;

/// A leap second the host knows of, on this clock's own time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OwnLeap {
    /// To come: the PTP time from which the offset is another, ns, by how
    /// much, and what it is then.
    /// `host_at` is the local time the host comes to its own midnight.
    Ahead {
        at_ns: i64,
        by: i16,
        after: i16,
        host_at: i64,
    },
    /// Made: until this local time the host may still give the offset from
    /// before.
    Made { until: i64, before: i16 },
}

/// The UTC offset of the leader followed, kept while this clock carries that
/// leader's time on (IEEE 1588-2019 9.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CarriedUtc {
    offset: i16,
    /// The leap second the leader announced: the PTP time from which the
    /// offset is another, ns, and by how much.
    leap: Option<(i64, i16)>,
    /// Local time until which the host may still have the offset from before
    /// a leap second.
    host_late_until: Option<i64>,
    /// The host knows another offset.
    disputed: bool,
    /// The leader announced a leap second on a day none is on: what it says
    /// of UTC is not to be trusted.
    doubtful: bool,
    /// Which has been said.
    said: bool,
}

/// Whether a leap second at the end of the UTC day that PTP time `ptp_ns` is
/// in cannot be ([`day_may_leap`]). Not in the day's first hour, when a flag
/// may be left standing from the day before.
fn no_leap_day(offset: i16, ptp_ns: i64) -> bool {
    let utc_ns = ptp_ns.saturating_sub(i64::from(offset) * 1_000_000_000);
    utc_ns.rem_euclid(DAY_NS) >= LEAP_OVER_NS && !day_may_leap(utc_ns.div_euclid(1_000_000_000))
}

/// The leap second in an Announce's flags, for the end of the UTC day that
/// PTP time `ptp_ns` is in: when the offset changes, PTP time, and by what.
/// `None` on a day that no leap second is on ([`no_leap_day`]).
fn leap_ahead(flags: u16, offset: i16, ptp_ns: i64) -> Option<(i64, i16)> {
    let by = match (flags & FLAG_LEAP61 != 0, flags & FLAG_LEAP59 != 0) {
        (true, false) => 1,
        (false, true) => -1,
        _ => return None,
    };
    let offset_ns = i64::from(offset) * 1_000_000_000;
    let utc_ns = ptp_ns.checked_sub(offset_ns)?;
    if utc_ns.rem_euclid(DAY_NS) < LEAP_OVER_NS || no_leap_day(offset, ptp_ns) {
        return None;
    }
    let midnight = (utc_ns.div_euclid(DAY_NS) + 1).checked_mul(DAY_NS)?;
    // 23:59:60 comes first, or 23:59:59 does not come.
    let at = midnight.checked_add(offset_ns + i64::from(by) * 1_000_000_000)?;
    Some((at, by))
}
/// Test hook (`test-hooks` builds only): what every clock of this process
/// announces in place of its own, so that a test can be a grandmaster
/// whose time is traceable (SMPTE ST 2110-10 clause 8.2). 0 for nothing;
/// else bit 31 set, the flags to add in bits 0 to 15 and the
/// clockAccuracy in bits 16 to 23. Set with [`set_announce_for_tests`].
#[cfg(feature = "test-hooks")]
static ANNOUNCE_FOR_TESTS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Test hook (`test-hooks` builds only): every clock of this process adds
/// `flags` to its Announce's flagField and states `accuracy` as its
/// clockAccuracy, from its next Announce on; `None` goes back to its own.
/// The flags of a grandmaster whose time is traceable are 0x0010
/// (timeTraceable) and 0x0020 (frequencyTraceable).
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn set_announce_for_tests(said: Option<(u16, u8)>) {
    let word = said.map_or(0, |(flags, accuracy)| {
        1 << 31 | u32::from(accuracy) << 16 | u32::from(flags)
    });
    ANNOUNCE_FOR_TESTS.store(word, std::sync::atomic::Ordering::Relaxed);
}

/// What [`set_announce_for_tests`] set: the flags to add and the accuracy.
fn announce_for_tests() -> Option<(u16, u8)> {
    #[cfg(feature = "test-hooks")]
    {
        let word = ANNOUNCE_FOR_TESTS.load(std::sync::atomic::Ordering::Relaxed);
        if word & 1 << 31 != 0 {
            return Some((word as u16, (word >> 16) as u8));
        }
    }
    None
}

/// TAI − UTC, unchanged since 2017.
const UTC_OFFSET_S: i16 = 37;
/// clockClass for a clock that may be leader but has no outside reference:
/// the class to use when no other applies, 255 being follow-only
/// (IEEE 1588-2019 7.6.2.5, Table 4; 1588-2008 Table 5).
const CLASS_DEFAULT: u8 = crate::proto::ptp::quality::CLASS_DEFAULT;
/// clockClass of a follow-only clock (IEEE 1588-2008 7.6.2.4, Table 5;
/// 1588-2019 7.6.2.5, Table 4): what a clock that only follows
/// ([`ClockConfig::leader_capable`] false) reports of itself.
const CLASS_FOLLOW_ONLY: u8 = crate::proto::ptp::quality::CLASS_SLAVE_ONLY;
/// clockAccuracy "unknown", for when no estimate can be made (IEEE
/// 1588-2019 7.6.2.6, Table 5; 1588-2008 Table 6).
const ACCURACY_UNKNOWN: u8 = crate::proto::ptp::quality::ACCURACY_UNKNOWN;
/// offsetScaledLogVariance when it has not been computed: the largest
/// (IEEE 1588-2019 7.6.2.7, 7.6.3.3).
const VARIANCE_UNKNOWN: u16 = crate::proto::ptp::quality::VARIANCE_UNKNOWN;
/// timeSource INTERNAL_OSCILLATOR (IEEE 1588-2019 7.6.2.8, Table 6;
/// 1588-2008 Table 7).
const TIME_SOURCE_INTERNAL_OSCILLATOR: u8 = 0xa0;

/// How good a clock says its time is, in its Announce: the clockQuality
/// fields the best timeTransmitter clock algorithm compares after priority1
/// (IEEE 1588-2019 9.3.4: clockClass, then clockAccuracy, then
/// offsetScaledLogVariance, lower winning each), and the timeSource it
/// states (not compared). More fields may come.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ClockQuality {
    /// clockClass (IEEE 1588-2019 7.6.2.5).
    pub clock_class: u8,
    /// clockAccuracy (7.6.2.6).
    pub clock_accuracy: u8,
    /// offsetScaledLogVariance (7.6.2.7).
    pub offset_scaled_log_variance: u16,
    /// timeSource (7.6.2.8).
    pub time_source: u8,
}

impl ClockQuality {
    /// The true quality of a clock run by this library: a computer's own
    /// oscillator with no outside time reference, so class 248 (the class
    /// for a clock no other class fits; 6 and 7 are for a clock locked
    /// to, or designed to hold over from, a primary reference on the PTP
    /// timescale, 13 and 14 the same for an application-specific source
    /// on the ARB timescale: IEEE 1588-2019 7.6.2.5, Table 4),
    /// accuracy unknown (0xFE: no estimate can be made), variance not
    /// computed (0xFFFF; a clock configured so announces the variance it
    /// measures once it has followed a better clock, see
    /// [`OrdinaryClock::quality`]), time source internal oscillator
    /// (0xA0). It says
    /// the same after carrying on from a leader it followed: such a clock
    /// is not designed to hold that leader's quality. Any clock that knows
    /// better, a GPS-locked grandmaster (class 6) above all, outranks it
    /// at equal priority1.
    pub const fn free_running() -> Self {
        ClockQuality {
            clock_class: CLASS_DEFAULT,
            clock_accuracy: ACCURACY_UNKNOWN,
            offset_scaled_log_variance: VARIANCE_UNKNOWN,
            time_source: TIME_SOURCE_INTERNAL_OSCILLATOR,
        }
    }
}

impl Default for ClockQuality {
    /// [`ClockQuality::free_running`].
    fn default() -> Self {
        ClockQuality::free_running()
    }
}

/// The largest difference, between the time this clock was giving and the
/// time of a leader it has just locked to, that is closed by slewing rather
/// than by stepping: 1 ms.
///
/// Why 1 ms: it is one packet time at AES67's default 48 samples per
/// packet, and the jitter a receiver must already absorb. A sender whose
/// timestamps are off by less than that still lands inside a receiver's
/// buffer while the slew closes the gap, so its streams can carry on. Past
/// it, a receiver would drop or misplace packets anyway, and the Anyway Stream
/// bridge already resynchronises its line on any jump over 48 frames
/// (1 ms at 48 kHz), so stepping at once, and saying so, costs nothing more.
/// Two clocks that both followed one leader, or a last resort seeded from
/// an NTP-kept system clock, are usually well inside it; a free-running
/// clock that never followed anything is far outside it.
pub const SLEW_LIMIT_NS: i64 = 1_000_000;

/// How fast a slew closes the difference, as a fraction of time: 100 parts
/// per million, so the largest slew ([`SLEW_LIMIT_NS`]) takes 10 s.
///
/// Why 100 ppm: while slewing, the time given runs this much fast or slow
/// against the leader's, which to anything downstream looks like a clock a
/// little off rate, of the order of an ordinary crystal's tolerance and a
/// fifth of the largest drift [`crate::follower`] accepts from a leader
/// (500 ppm). Slower would leave streams off the leader's time for
/// minutes; much faster would look like a rate no real clock has.
///
/// What it costs: while a slew lasts, this machine's sends leave, and
/// carry RTP timestamps, by a time that moves at up to 100 ppm against the
/// leader's and stays up to [`SLEW_LIMIT_NS`] off it until the slew ends.
/// How a Dante receiver takes that has not been measured (a bench item).
pub const SLEW_RATE: f64 = 100e-6;

/// Events kept for [`OrdinaryClock::events`]; older ones are dropped.
pub const EVENTS_KEPT: usize = 64;

/// Announces sent that are remembered, by number and content, to tell this
/// clock's own (heard back through multicast loopback, perhaps several
/// times, perhaps changed on the way) from another clock's with the same
/// identity: a minute's worth at one a second.
const ANNOUNCES_REMEMBERED: usize = 64;
/// An Announce with this clock's identity whose number it sent longer ago
/// than [`ANNOUNCES_REMEMBERED`], but within this many numbers of its
/// latest, is taken for a late copy of its own and ignored, neither echo
/// nor twin. 1024 numbers is about 17 minutes at one a second: far longer
/// than any network holds a packet, and short enough that a twin's numbers
/// rarely (1 in 64) land in it by chance.
const STALE_SEQUENCES: u64 = 1024;
/// Signs of a twin (an Announce with this clock's identity that it did not
/// send) needed, within [`CLASH_WINDOW_NS`], before it stops serving: two,
/// so that one forged or corrupted packet unseats nothing.
const CLASH_EVIDENCE: usize = 2;
const CLASH_WINDOW_NS: i64 = 4 * ANNOUNCE_INTERVAL_NS;
/// With no sign of a twin for this long (three announce intervals), a clash
/// is over and the clock takes part in the election again. Until then, and
/// for as long after any single sign, it will not start serving.
const CLASH_CLEAR_NS: i64 = 3 * ANNOUNCE_INTERVAL_NS;
/// After a clash clears, a clock listens up to this many extra announce
/// intervals, chosen from its seed, so that two twins that stopped together
/// do not start again together: the first to serve is heard by the other
/// while it is still listening, and that one stays quiet.
const CLASH_BACKOFF_STEPS: u64 = 8;

/// Why a clock is not serving time, and will not become leader (or, for
/// [`NotServing::HeardBetterClock`], not yet).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum NotServing {
    /// Another clock on the network uses this clock's identity: two
    /// programs on one network card, both taking the card's address. Each
    /// would drop the other's messages as its own, so neither could follow
    /// the other and they would never settle. This one stops serving, and
    /// gives no time, until it has heard nothing from the other for three
    /// announce intervals; then it listens again, and serves only if the
    /// other is still silent. Give one of them its own identity.
    IdentityClash,
    /// It was configured to follow only ([`ClockConfig::leader_capable`]
    /// false).
    FollowOnly,
    /// It has no leader, and not yet: a better clock was heard lately and
    /// may still be there (one that has just taken over, or one whose
    /// Announces come irregularly or less often than it says). It waits,
    /// after that clock's last Announce, for four of the largest of its
    /// last four gaps between Announces (each held to 16 s) and at least
    /// 6 s, as a follower would hold it, or 48 s if fewer than two gaps are
    /// known; then serves if nothing better is heard.
    /// [`PtpEvent::Following`] or [`PtpEvent::Serving`] ends it. Only a
    /// clock that could serve waits so; following is not held back.
    HeardBetterClock,
    /// The interface is on Wi-Fi, or built on it: a leader there would give
    /// wired followers milliseconds of offset (Wi-Fi delays packets by tens
    /// to hundreds of milliseconds), so this clock only follows. Never set
    /// by an [`OrdinaryClock`] itself: `PtpService` says it, from
    /// [`crate::net::link_kind`] read when it starts.
    Wireless,
    /// What kind of link the interface is on could not be told (a tether,
    /// a tunnel, macOS loopback, an address no interface holds), so this
    /// clock does not serve when alone and only follows. Never set by an
    /// [`OrdinaryClock`] itself; see [`NotServing::Wireless`].
    UnknownLink,
}

/// What happened to this clock, for hosts that must react: see
/// The profile identifier of IEEE 1588-2019's delay request-response
/// default profile (I.3.1); 2008's is
/// [`ptp::management::DEFAULT_E2E_PROFILE`].
pub const PROFILE_1588_2019_E2E: [u8; 6] = [0x00, 0x1b, 0x19, 0x01, 0x01, 0x00];
/// The profile identifier of IEEE 1588-2019's peer-to-peer default
/// profile (I.4.1); 2008's is [`ptp::management::DEFAULT_P2P_PROFILE`].
pub const PROFILE_1588_2019_P2P: [u8; 6] = [0x00, 0x1b, 0x19, 0x02, 0x01, 0x00];

/// [`OrdinaryClock::events`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PtpEvent {
    /// This clock became the grandmaster. `carried_on`: it serves the time
    /// it had been following, so nothing jumps; otherwise it serves its own
    /// time (the seed given to [`OrdinaryClock::new`], or what it served
    /// before), which also does not jump if it was giving that already.
    Serving {
        /// True if it serves the time it had been following.
        carried_on: bool,
    },
    /// A leader qualified and is now followed. Its time is not known until
    /// [`PtpEvent::Locked`]; meanwhile [`OrdinaryClock::clock`] gives none,
    /// and hosts carry on with the last model they had.
    Following {
        /// The identity of the grandmaster the leader names.
        grandmaster: ClockIdentity,
    },
    /// The followed leader's time is now given. If a time was given
    /// before, a [`PtpEvent::Slewing`] or [`PtpEvent::TimeStepped`] comes
    /// just before this, saying how the two met.
    Locked {
        /// The identity of the grandmaster whose time is now given.
        grandmaster: ClockIdentity,
    },
    /// The leader followed went quiet for the receipt time-out.
    LeaderLost {
        /// The identity of the grandmaster the leader had named.
        grandmaster: ClockIdentity,
    },
    /// The lock just claimed (within 16 s) was a false one: two Syncs in a
    /// row were measured 50 ms or more from the time it gave, the second
    /// `off_by_ns`. The time is withdrawn at once ([`OrdinaryClock::clock`]
    /// gives none) and measured afresh: the next [`PtpEvent::Locked`] needs
    /// 6 of 8 Syncs that agree within 1 ms and a path delay measured after
    /// them,
    /// and is joined to the time given before by the usual rule (a
    /// [`PtpEvent::TimeStepped`] for this much). Said once for each.
    LockFailed {
        /// The identity of the grandmaster the failed lock followed.
        grandmaster: ClockIdentity,
        /// How far the second Sync was from the time the lock gave, in nanoseconds.
        off_by_ns: i64,
    },
    /// Without the option of IEEE 1588a-2023 17.8 ([`Election::stated_interval`]
    /// off, as under `--conformance strict`): a better leader states another
    /// Announce interval than this clock's own, which its time-outs are
    /// counted in. One that announces less often is lost and found again, and
    /// this clock serves in between, for as long as the two differ. Said once
    /// for each leader and interval, and at most once a minute.
    AnnounceIntervalDiffers {
        /// The leader, by its clock identity.
        leader: ClockIdentity,
        /// The logAnnounceInterval it states.
        stated_log: i8,
        /// This clock's own.
        own_log: i8,
    },
    /// This clock serves the time of a leader it followed, with the UTC offset
    /// that leader gave, and the host knows another. The leader's is kept, not
    /// announced as valid. Said once each time this clock takes over.
    UtcOffsetDisputed {
        /// The offset announced, TAI less UTC, s.
        leaders_s: i16,
        /// The offset the host knows.
        host_s: i16,
    },
    /// The path delay to the leader followed moved from `from_ns` to
    /// `to_ns`, by more than the lock bound. The lock is withdrawn with it
    /// ([`OrdinaryClock::clock`] gives none) and claimed again on the next
    /// Syncs, joined to the time given before by the usual rule, so the
    /// time given never moves by it unannounced. Said once for each.
    PathDelayChanged {
        /// The identity of the grandmaster followed.
        grandmaster: ClockIdentity,
        /// The path delay before, in nanoseconds.
        from_ns: i64,
        /// The path delay now, in nanoseconds.
        to_ns: i64,
    },
    /// Messages came under the port identity of the leader followed that
    /// no single leader sends (one sequenceId with two contents, two
    /// numberings advancing at once, or many numberings begun), so another
    /// host is likely sending in its name. Detection only: PTP is
    /// unauthenticated, which is the leader's cannot be told, and the
    /// time given may be pulled by the other (`docs/robustness.md`). Said
    /// at most once a minute; [`ClockStatus::leader_contested`] counts
    /// each.
    LeaderContested {
        /// The port identity messages were seen under.
        leader: PortIdentity,
    },
    /// Another clock was heard using this clock's identity, and this clock
    /// took a new one, with random bits ([`ClockConfig::renew_identity`]),
    /// then listened again before serving. Once in a run: whatever carries
    /// the new identity afterwards is forged, dropped and counted
    /// ([`ClockStatus::forged_announces`]).
    IdentityRenewed {
        /// The identity given up.
        from: ClockIdentity,
        /// The identity taken.
        to: ClockIdentity,
    },
    /// The leader followed went on announcing itself, but its Syncs (or
    /// the Follow_Ups that give their times) did not come for 8 of its Sync
    /// intervals: its stated one (held to 62.5 ms to 2 s), or the longest
    /// of its last four gaps if longer, 1 s before its first Sync, and at
    /// least 2 s (2 s for the media profile's 8 a second, 8 s for a leader
    /// that never sends one), after which an Announce of it came, and still
    /// none for two Sync intervals (at least 1 s) after that Announce. So
    /// 3 to 4 s after its last Sync at the profile's rates with Announces
    /// once a second, and 9 to 11 s after it was followed for a leader that
    /// never sends one. A leader whose Announces stop with its Syncs has
    /// gone, and is [`PtpEvent::LeaderLost`] at its receipt time-out as
    /// before; one back from such an outage sends its Sync soon after its
    /// first Announce and is kept. This clock gives no time from it, and
    /// does not count it locked, from then until a Sync is measured.
    ///
    /// With `barred_ns` `None`, no other qualified leader was known: it is
    /// still followed, its last fit held, and nothing else changes (a clock
    /// that could serve does not, while it announces). The first Sync
    /// measured locks again with no fresh start if it came within 16 s of
    /// the last (the fit's window), and is then joined to the time given
    /// before by the usual rule ([`PtpEvent::Slewing`] for a difference up
    /// to [`SLEW_LIMIT_NS`]); after a longer gap it is measured afresh,
    /// eight Syncs before it locks.
    ///
    /// With `barred_ns` `Some`, another qualified leader was there, and is
    /// followed instead (a [`PtpEvent::Following`] comes with it). This one
    /// is barred so long: 10 s, doubling each time it is barred again
    /// within 10 minutes of its last bar ending, up to 60 s. Its Announces
    /// are not heard meanwhile, nor hold back a clock that could serve;
    /// then it is heard afresh, and must qualify again before it is
    /// followed. [`ClockStatus::no_sync`] counts both kinds. No
    /// [`PtpEvent::LeaderLost`] comes with it.
    NoSync {
        /// The identity of the grandmaster whose Syncs stopped.
        grandmaster: ClockIdentity,
        /// How long the leader is barred, in nanoseconds; `None` if it was kept.
        barred_ns: Option<i64>,
    },
    /// The new leader's time differs from the time given before by `by_ns`
    /// (new minus old), at most [`SLEW_LIMIT_NS`]. The time given starts
    /// where it was and moves to the leader's at [`SLEW_RATE`], arriving
    /// after `duration_ns`. Nothing jumps and the generation is unchanged:
    /// running sends and receives carry on. Until it ends, what they send
    /// is up to `by_ns` off the leader's time (see [`SLEW_RATE`]). Only a
    /// followed time is slewed; a served one never is.
    Slewing {
        /// The difference, new minus old, in nanoseconds.
        by_ns: i64,
        /// How long the slew takes, in nanoseconds.
        duration_ns: i64,
    },
    /// The time given jumped by `by_ns` (new minus old), more than
    /// [`SLEW_LIMIT_NS`], and [`ClockStatus::generation`] went up by one.
    ///
    /// Whether to resynchronise is the host's to decide, by the size: in
    /// Anyway Stream today a send resynchronises on a jump over 100 ms, a
    /// receive restarts its cursor on one over 1 s, and the bridge
    /// resynchronises its line on one over 48 frames (1 ms at 48 kHz).
    /// Smaller steps they ride through. Do not resynchronise on every step
    /// just because one was reported.
    TimeStepped {
        /// The jump, new minus old, in nanoseconds.
        by_ns: i64,
    },
    /// This clock stopped serving, or will not start, for the reason given;
    /// [`ClockStatus::not_serving`] says the same from then on. Sent when it
    /// happens, not for how the clock was configured: a clock configured to
    /// follow only says so in its status alone. No event marks a clash
    /// clearing: the status stops saying it, and [`PtpEvent::Serving`]
    /// follows if the clock wins the election again.
    /// [`NotServing::HeardBetterClock`] is sent when the wait starts
    /// (just after [`PtpEvent::LeaderLost`], when a leader was lost), and
    /// ends with the [`PtpEvent::Following`] or [`PtpEvent::Serving`] that
    /// comes next.
    NotServing(NotServing),
    /// The machine slept for `slept_ns` (as [`crate::sleep`] tells it),
    /// and the local clock stopped meanwhile, so every map from local time
    /// to PTP time made before, the one this clock gave included, is
    /// behind by about that much. Sent by [`OrdinaryClock::resumed`], which
    /// `PtpService` calls when the process's record of sleeps
    /// ([`crate::sleep::monitor`]) shows one.
    ///
    /// From then on the clock gives no time ([`OrdinaryClock::clock`] gives
    /// `None`, [`ClockStatus::locked`] is false) until it has a time again:
    /// a follower once relocked (it keeps its leader and measures afresh,
    /// about a second), a serving clock after listening again for 6 s as at
    /// start: it follows any leader heard meanwhile, and takes the role
    /// back from a worse one carrying its time on, so no clock steps; if it
    /// hears none it serves its own time moved on by the sleep.
    /// A follower shows [`Role::Follower`] with its leader, not locked; a
    /// serving clock shows [`Role::Listening`]. The first time given after
    /// is always a [`PtpEvent::TimeStepped`], and
    /// [`ClockStatus::generation`] goes up by one then, however small the
    /// step: whatever was timed from the old map must be timed again.
    /// [`ClockStatus::resumes`] counts these events.
    Resumed {
        /// How long the machine slept, in nanoseconds.
        slept_ns: i64,
    },
    /// While serving, Syncs whose send took over [`LATE_SEND_NS`]: `count`
    /// of them since this event was last sent, the slowest send taking
    /// `slowest_send_ns`. Each still got its Follow_Up, with the departure
    /// taken as the middle of its send, which may be off by up to half of
    /// it; followers fold such a time into theirs. Sent at the first such
    /// Sync, then at most once every 10 s while they go on (the
    /// count gathers the ones between); [`ClockStatus::late_sync_stamps`]
    /// counts every one.
    LateSyncStamps {
        /// How many Syncs since the last such event.
        count: u64,
        /// The longest send among them, in nanoseconds.
        slowest_send_ns: i64,
    },
    /// The priority1 this clock announces was changed while it ran
    /// ([`OrdinaryClock::set_priority1`]), from `from` to `to`.
    Priority1Changed {
        /// The priority1 announced before.
        from: u8,
        /// The priority1 announced from now on.
        to: u8,
    },
    /// Announces naming `grandmaster` were heard and refused: a host's
    /// allow-list is on ([`ClockConfig::allowed_grandmasters`]) and does
    /// not list it, so it is not followed, and does not hold this clock
    /// back from serving (SMPTE ER 1009 5.2). Said at most once a minute
    /// for one identity, and at most [`REFUSED_SAID_PER_MINUTE`] times a
    /// minute in all, so a flood of made-up identities cannot fill the
    /// events; [`ClockStatus::refused_grandmasters`] lists those heard in
    /// the last minute.
    GrandmasterRefused {
        /// The grandmaster the refused Announces named.
        grandmaster: ClockIdentity,
    },
    /// The time of the grandmaster followed moved by `by_ns` (new minus
    /// old) while its identity stayed the same, beyond the step guard
    /// ([`ClockConfig::max_step_ns`]), and is not followed: this clock
    /// gives the time it gave before, run on at the leader's rate
    /// (holdover), until the host accepts the step
    /// ([`OrdinaryClock::accept_step`]), the leader's time comes back within
    /// the limit, or the grandmaster changes (SMPTE ER 1009 5.12). Said
    /// once for each step held; [`ClockStatus::step_held`] stands
    /// meanwhile.
    StepHeld {
        /// The grandmaster whose time moved.
        grandmaster: ClockIdentity,
        /// How far, new minus old, in nanoseconds.
        by_ns: i64,
    },
}

/// The most grandmasters an allow-list holds
/// ([`AllowedGrandmasters`]): 64, many more than a network has, so that
/// the list stays a fixed size and [`ClockConfig`] stays `Copy`.
pub const MAX_ALLOWED_GRANDMASTERS: usize = 64;

/// The grandmasters a clock may follow ([`ClockConfig::allowed_grandmasters`]):
/// at most [`MAX_ALLOWED_GRANDMASTERS`], kept in a fixed-size array.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct AllowedGrandmasters {
    len: u8,
    ids: [ClockIdentity; MAX_ALLOWED_GRANDMASTERS],
}

/// More grandmasters were given for an allow-list than it holds
/// ([`MAX_ALLOWED_GRANDMASTERS`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TooManyGrandmasters {
    /// How many were given.
    pub given: usize,
}

impl std::fmt::Display for TooManyGrandmasters {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} grandmasters given for the allow-list; it holds at most {}",
            self.given, MAX_ALLOWED_GRANDMASTERS
        )
    }
}

impl std::error::Error for TooManyGrandmasters {}

impl AllowedGrandmasters {
    /// A list of `ids`, duplicates dropped. An empty list allows no clock
    /// but this one. Fails if more than [`MAX_ALLOWED_GRANDMASTERS`]
    /// different identities are given.
    pub fn new(ids: &[ClockIdentity]) -> Result<Self, TooManyGrandmasters> {
        let mut list = AllowedGrandmasters {
            len: 0,
            ids: [ClockIdentity::default(); MAX_ALLOWED_GRANDMASTERS],
        };
        for &id in ids {
            if list.contains(id) {
                continue;
            }
            if list.len as usize >= MAX_ALLOWED_GRANDMASTERS {
                return Err(TooManyGrandmasters { given: ids.len() });
            }
            list.ids[list.len as usize] = id;
            list.len += 1;
        }
        Ok(list)
    }

    /// The identities listed.
    pub fn as_slice(&self) -> &[ClockIdentity] {
        &self.ids[..self.len as usize]
    }

    /// Those listed in the form IEEE 1588-2008 gave an identity: a
    /// hardware address with FF-FE in the middle. An Anyway clock no
    /// longer has one (since 0.1.0-beta.9), so if it is meant, the list
    /// refuses it; another maker's clock may well have one still.
    pub fn old_form(&self) -> impl Iterator<Item = ClockIdentity> + '_ {
        self.as_slice()
            .iter()
            .copied()
            .filter(|id| id.0[3..5] == [0xff, 0xfe])
    }

    /// Whether `id` is listed.
    pub fn contains(&self, id: ClockIdentity) -> bool {
        self.as_slice().contains(&id)
    }
}

impl std::fmt::Debug for AllowedGrandmasters {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.as_slice()).finish()
    }
}

/// A grandmaster refused by the allow-list and heard lately
/// ([`ClockStatus::refused_grandmasters`]). More fields may come.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct RefusedGrandmaster {
    /// The grandmaster named.
    pub grandmaster: ClockIdentity,
    /// The last Announce naming it: its priority1, quality and the rest.
    pub announce: Announce,
    /// The port that sent that Announce.
    pub sender: PortIdentity,
    /// When that Announce arrived, on this machine's local clock, in
    /// nanoseconds.
    pub last_heard_ns: i64,
}

/// How many refused grandmasters are kept and shown
/// ([`ClockStatus::refused_grandmasters`]): 8, the least heard lately
/// giving way, each forgotten a minute after it was last heard.
pub const REFUSED_KEPT: usize = 8;

/// How long a refused grandmaster is kept after it was last heard, and
/// the least time between two [`PtpEvent::GrandmasterRefused`] for one
/// identity: a minute.
const REFUSED_NS: i64 = 60_000_000_000;

/// The most [`PtpEvent::GrandmasterRefused`] said in any minute, whatever
/// the identities: 8.
pub const REFUSED_SAID_PER_MINUTE: usize = 8;

/// Worse Announces in a row (distinct sequenceIds, no better one between)
/// from the leader followed before a clock that may serve takes the role
/// over from it, and Announces in a row naming a grandmaster the
/// allow-list refuses before it is left: 2, so that one stray or forged
/// Announce changes nothing (SMPTE ER 1009 5.11).
const ANNOUNCES_IN_A_ROW: u32 = 2;

/// Announces in a row from one port: its last sequenceId and how many.
#[derive(Debug, Clone, Copy)]
struct InARow {
    port: PortIdentity,
    sequence: u16,
    count: u32,
}

/// Counts an Announce from `port` numbered `sequence` into `row`, and
/// gives how many there are in a row now: a copy (the same sequenceId
/// again) is not counted, and one from another port starts again.
fn count_in_a_row(row: &mut Option<InARow>, port: PortIdentity, sequence: u16) -> u32 {
    match row {
        Some(r) if r.port == port && r.sequence == sequence => r.count,
        Some(r) if r.port == port => {
            r.sequence = sequence;
            r.count += 1;
            r.count
        }
        _ => {
            *row = Some(InARow {
                port,
                sequence,
                count: 1,
            });
            1
        }
    }
}

/// The step guard's limit in use for `max_step_ns`
/// ([`ClockConfig::max_step_ns`]): its size, and at least
/// [`SLEW_LIMIT_NS`], since a smaller difference is slewed, never stepped.
fn step_limit(max_step_ns: i64) -> u64 {
    max_step_ns.unsigned_abs().max(SLEW_LIMIT_NS as u64)
}

/// A step held by the step guard: the grandmaster, the step, and the time
/// given meanwhile.
#[derive(Debug, Clone, Copy)]
struct StepHold {
    grandmaster: ClockIdentity,
    by_ns: i64,
    model: ClockModel,
}

/// An event, when it happened, and its number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timed {
    /// When it happened, on this machine's local clock (the time passed to
    /// the call that noticed it), in nanoseconds.
    pub at_local_ns: i64,
    /// Its number on the clock that produced it: 1 for the first, then one
    /// more per event, so a gap means a reader missed events.
    pub sequence: u64,
    /// What happened.
    pub event: PtpEvent,
}

/// A slew in progress: the time given is the followed time less `by_ns`,
/// closing at [`SLEW_RATE`] from `start_ns`.
#[derive(Debug, Clone, Copy)]
struct Slew {
    start_ns: i64,
    by_ns: i64,
}

impl Slew {
    fn apply(&self, followed: ClockModel) -> ClockModel {
        ClockModel {
            local_ref: self.start_ns,
            ptp_ref: followed.ptp_ns(self.start_ns).saturating_sub(self.by_ns),
            drift: followed.drift + self.by_ns.signum() as f64 * SLEW_RATE,
        }
    }

    /// How much of it is still to come, without its sign.
    fn left_ns(&self, now_ns: i64) -> i64 {
        let done = now_ns.saturating_sub(self.start_ns).max(0) as f64 * SLEW_RATE;
        (self.by_ns.unsigned_abs() as f64 - done).max(0.0) as i64
    }

    fn done(&self, now_ns: i64) -> bool {
        now_ns.saturating_sub(self.start_ns) as f64 * SLEW_RATE >= self.by_ns.unsigned_abs() as f64
    }
}

/// priority1 and priority2 of a clock of last resort: the largest, so that
/// any clock that is configured at all outranks it.
pub const LAST_RESORT_PRIORITY: u8 = 255;

/// The default priority1 and priority2: 128, the default of IEEE 1588's
/// default profiles and of AES67's media profile, and so of devices left
/// as they came. Two clocks at it are ranked by their quality
/// ([`ClockQuality`]), then by their identity.
pub const DEFAULT_PRIORITY: u8 = 128;

/// priority1 of a computer's clock serving by quality
/// ([`ClockConfig::by_quality`]): 250. A clock this library runs is
/// software-timestamped and free-running, so it is not more accurate than
/// a device's hardware clock, and priority1 is compared before the quality
/// (IEEE 1588-2019 9.3.4). At 250 it ranks behind any clock announcing
/// 249 or less (a Dante unit in AES67 mode, 249 as measured on our bench;
/// a clock left at the default 128, a disciplined grandmaster above all)
/// and ahead of any announcing 251 to 255 (a clock of last resort, 255).
/// Clocks at 250 are ranked by quality, then priority2, then identity, so
/// a device announcing 250 with no better quality than this, or 251 or
/// more, is led by it.
pub const COMPUTER_PRIORITY1: u8 = 250;

/// How a clock takes part. Build one with [`ClockConfig::by_quality`],
/// [`ClockConfig::last_resort`], [`ClockConfig::preferred`] or
/// [`ClockConfig::follow_only`], then change fields if need be; more fields
/// may come.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct ClockConfig {
    /// The PTP domain number (0 to 255) the clock takes part in.
    pub domain: u8,
    /// This clock's port identity: its clock identity and port number.
    pub identity: PortIdentity,
    /// Whether this clock may become leader. When false it only follows.
    pub leader_capable: bool,
    /// First tie-breaker between candidate leaders; lower wins. Devices
    /// default to 128, so a higher number makes this a clock of last resort.
    pub priority1: u8,
    /// Second tie-breaker, after priority1 and the clock quality; lower wins.
    pub priority2: u8,
    /// Whether to announce the UTC offset ([`ClockConfig::utc_offset`]) as
    /// valid (currentUtcOffsetValid). Set it only when the time served came
    /// from a clock that is itself kept to UTC, such as a system clock that
    /// NTP keeps, and the offset is known; otherwise followers are told not
    /// to trust the offset.
    pub utc_offset_valid: bool,
    /// Whether this clock takes a new identity when another clock is heard
    /// using its own (see [`PtpEvent::IdentityRenewed`]): for an identity
    /// this program made, not one an operator gave. Not done while this
    /// clock has an allow-list ([`ClockConfig::allowed_grandmasters`]), as
    /// other clocks' lists would refuse the new one. Off by default; on in
    /// [`crate::ptp_service`] unless `PtpConfig::identity` is given.
    pub renew_identity: bool,
    /// currentUtcOffset announced when serving (TAI − UTC, seconds):
    /// [`crate::net::TAI_OFFSET_S`] by default, this machine's own
    /// ([`crate::net::tai_offset`]) under [`crate::ptp_service`]. Once a
    /// leader that stated its offset as valid has been followed, the
    /// leader's is announced instead.
    pub utc_offset: i16,
    /// Mixed into where this clock's Announce numbers start, and into its
    /// waits after an identity clash, with its seed time. Give each
    /// process a different value (`PtpService` takes a random one), so that
    /// two clocks that share an identity and start in the same nanosecond
    /// still number apart. 0 by default.
    pub sequence_seed: u64,
    /// minorVersionPTP written in every message this clock sends: 1 (IEEE
    /// 1588-2019, PTP 2.1, header octet 1 then 0x12 and controlField 0;
    /// the default) or 0 (IEEE 1588-2008, PTP 2.0, controlField by message
    /// type as that edition asks). A 2008-era device should ignore these
    /// four bits (reserved in its edition), but one that reads the whole
    /// octet as the version would drop every message: for such gear, set 0.
    /// Only the low four bits are used. Messages received are accepted
    /// whatever their minor version, as long as versionPTP is 2.
    pub ptp_minor_version: u8,
    /// Whether it answers PTP management messages (true by default, as
    /// AES67 A.2.3 and ST 2059-2 6.3 ask): read-only GETs of its data
    /// sets, NOT_SUPPORTED to everything else (see [`ManagementCounts`]).
    /// False for a network that blocks management: every management
    /// message is then counted and ignored.
    pub answers_management: bool,
    /// The profile it follows by ([`PtpProfile::Aes67Media`] by default).
    /// A profile that is follow-only ([`PtpProfile::follow_only`], as
    /// ST 2059-2 is here) makes the clock follow only, as if
    /// [`ClockConfig::leader_capable`] were false, and its status says
    /// [`NotServing::FollowOnly`]; [`crate::ptp_service::PtpService`]
    /// refuses to be asked to serve under it, rather than not serving.
    pub profile: PtpProfile,
    /// The quality its Announce states: [`ClockQuality::free_running`],
    /// the truth for a clock this library runs, from every constructor.
    /// Change it only for a clock that really has a better reference;
    /// a better claim than the truth takes the network's clock from a
    /// better clock.
    ///
    /// A clockClass of 1 to 127 is not carried through to IEEE 1588-2019's
    /// state decision: such a clock is to be PASSIVE while a better leader
    /// is there (9.3.3, figure 33), and this one follows that leader
    /// instead, also under [`Election::STANDARD`]. With 128 or more, as
    /// every constructor and [`crate::ptp_service`] give, PASSIVE is never
    /// asked of a clock with one port.
    pub quality: ClockQuality,
    /// The grandmasters this clock may follow, when set: an Announce
    /// naming any other is refused ([`PtpEvent::GrandmasterRefused`]), so
    /// that clock never qualifies, is not followed, and does not hold this
    /// clock back from serving. This clock's own identity always counts as
    /// listed. A leader followed that names an unlisted grandmaster in
    /// two Announces in a row is left. `None` (the
    /// default) allows every clock: the best clock leads, as ever. An
    /// opt-in control against a rogue leader (SMPTE ER 1009 5.2, 5.11);
    /// change it while running with
    /// [`OrdinaryClock::set_allowed_grandmasters`].
    pub allowed_grandmasters: Option<AllowedGrandmasters>,
    /// The step guard, when set: the largest change, in nanoseconds, in the
    /// time of the grandmaster followed that is followed while that
    /// grandmaster's identity stays the same (taken as at least
    /// [`SLEW_LIMIT_NS`], 1 ms: a smaller difference is slewed, never
    /// stepped; the sign is ignored). A larger one is held, not
    /// followed ([`PtpEvent::StepHeld`]), until the host accepts it
    /// ([`OrdinaryClock::accept_step`]). `None` (the default) follows every
    /// step, as a real grandmaster's must be. An opt-in control against a
    /// delay or replay attack (SMPTE ER 1009 5.12); change it while running
    /// with [`OrdinaryClock::set_max_step`].
    pub max_step_ns: Option<i64>,
    /// How the port measures its path delay: `None` (the default) for
    /// its profile's ([`PtpProfile::default_delay_mechanism`]: the delay
    /// request-response mechanism but under [`PtpProfile::Ieee1588P2P`]).
    /// See [`crate::peer_delay`].
    pub delay_mechanism: Option<DelayMechanism>,
    /// portDS.logMinPdelayReqInterval, for a P2P port: Pdelay_Reqs go
    /// every 2^this seconds. `None` (the default) for the profile's: 0 (one
    /// a second), but under ST 2059-2 the Sync interval (6.5.2). Held to the
    /// profile's range ([`PtpProfile::pdelay_req_range`]).
    pub log_min_pdelay_req_interval: Option<i8>,
    /// portDS.logAnnounceInterval, logSyncInterval, logMinDelayReqInterval
    /// and announceReceiptTimeout: each `None` for the profile's default.
    /// Checked by [`PortIntervals::refusal`] in
    /// [`crate::ptp_service::PtpService`]; out of the profile's range here,
    /// a value is clamped to it.
    pub intervals: PortIntervals,
    /// How this clock takes and gives up the leader's role:
    /// [`Election::ANYWAY`] by default, [`Election::STANDARD`] for the
    /// IEEE 1588-2019 state decision as written (`--conformance strict`).
    pub election: Election,
    /// The clocks to follow by address ([`crate::ptp_unicast`]). With any,
    /// this clock only follows, whatever
    /// [`ClockConfig::leader_capable`] says, hears only them, and sends to
    /// no group. Empty, the default: the PTP groups, as ever.
    pub unicast_leaders: UnicastTable,
    /// For how many seconds it asks them for messages at a time, held to
    /// [`ptp_unicast::DURATION_RANGE_S`].
    pub unicast_duration_s: u32,
    /// Serve by address too, while this clock leads
    /// ([`ptp_unicast::serve`]). Nothing for a clock that only follows.
    pub unicast_serve: bool,
    /// Machines beyond the own subnets that are served.
    pub unicast_clients: UnicastClients,
}

/// This program's departures from the election IEEE 1588-2019 gives
/// (Anyway Base's docs/design/conformance.md, rows
/// `ptp.follow-then-take-over`, `ptp.serve-hold`, `ptp.two-worse-announces`,
/// `ptp.sync-required`, `ptp.records-kept`, `ptp.stated-interval`,
/// `ptp.listen-floor` and `ptp.first-delay-req`), each on (`true`, the
/// default) or off. Off, the clock does what 9.3.3 and 9.2.6.12 say: it
/// applies the state decision at once and serves when the receipt
/// time-out expires.
///
/// With them, whether a clock heard qualifies in this program's longer
/// window (`ptp.foreign-window-floor`), which the profile decides unless it
/// is given here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Election {
    /// A better clock joining follows the current leader until locked,
    /// then takes over carrying its time, so nothing steps (also after a
    /// sleep, and when its priority1 is lowered while it runs). Off: it
    /// does not follow a worse leader; once it has listened it serves its
    /// own time, and the clocks following step to it.
    pub follow_first: bool,
    /// A clock that heard a better leader lately waits for it to come
    /// back (48 to 64 s) before it serves. Off: it serves when the
    /// receipt time-out expires.
    pub serve_hold: bool,
    /// The leader followed must announce worse than this clock twice in a
    /// row before this clock takes over (SMPTE ER 1009 5.11). Off: at the
    /// first such Announce.
    pub second_worse: bool,
    /// Under the two AES67 profiles, the window two Announces of a clock
    /// must fall in before it can be followed: `Some(true)`, at least 4 s,
    /// and four of the intervals it keeps when they are longer than those
    /// it states; `Some(false)`, four of the intervals it states
    /// (IEEE 1588-2019 9.3.2.4.5). `None`, the first under
    /// [`PtpProfile::Aes67Media`] and the second under
    /// [`PtpProfile::Aes67Defaults`]. Every other profile has the second,
    /// whatever is given.
    pub foreign_window_floor: Option<bool>,
    /// A better leader is followed at its first Sync, the one before kept
    /// till then, and one that announces and sends no Sync is left alone for
    /// 10 to 60 s while another is known. Off: the best by its Announces is
    /// followed at once and for as long as it is the best, with no time
    /// from it while it sends no Sync (IEEE 1588-2019 9.3.2.3 weighs
    /// Announces alone).
    pub needs_sync: bool,
    /// The leaders weighed and not chosen are remembered (16 at most, for
    /// 64 s): when the leader goes, the best of them is followed at once,
    /// and a new one takes the place of the oldest that has not qualified.
    /// Off: they are deleted (IEEE 1588-2019 9.3.2.3 b), so a clock that
    /// may serve serves when its leader is lost, and an Announce from a
    /// new leader is discarded while the list is full (9.5.3 b). A flood of
    /// made-up leaders then keeps a real one out for as long as it goes on.
    pub keeps_records: bool,
    /// The receipt time-out and the foreign-leader window are counted in
    /// the Announce interval the leader states: the option of IEEE
    /// 1588a-2023 17.8. Off: in this clock's own (9.2.6.12, 9.3.2.4.5), so
    /// every clock of the domain must have the same one.
    pub stated_interval: bool,
    /// A clock that starts listens for 6 s at least before it serves. Off:
    /// for announceReceiptTimeout of its own Announce intervals and a
    /// random part of up to one more (9.2.6.12).
    pub listen_floor: bool,
    /// Until a first path delay is held, a Delay_Req goes every second,
    /// also to a leader that has said it allows fewer. Off: no more often,
    /// on average, than it says (9.5.11.2). Not of the election, but one of
    /// the same rows.
    pub early_delay_req: bool,
}

impl Election {
    /// This program's election: all departures on, and the window as
    /// the profile has it.
    pub const ANYWAY: Election = Election {
        follow_first: true,
        serve_hold: true,
        second_worse: true,
        foreign_window_floor: None,
        needs_sync: true,
        keeps_records: true,
        stated_interval: true,
        listen_floor: true,
        early_delay_req: true,
    };
    /// The election IEEE 1588-2019 gives: all off, and the window
    /// four intervals.
    pub const STANDARD: Election = Election {
        follow_first: false,
        serve_hold: false,
        second_worse: false,
        foreign_window_floor: Some(false),
        needs_sync: false,
        keeps_records: false,
        stated_interval: false,
        listen_floor: false,
        early_delay_req: false,
    };

    /// With each of three departures as given, the window as the profile
    /// has it, and the rest on (see the `with_` functions).
    pub const fn new(follow_first: bool, serve_hold: bool, second_worse: bool) -> Election {
        Election {
            follow_first,
            serve_hold,
            second_worse,
            ..Election::ANYWAY
        }
    }

    /// The same with [`Election::foreign_window_floor`] as given.
    pub const fn with_foreign_window_floor(mut self, floor: Option<bool>) -> Election {
        self.foreign_window_floor = floor;
        self
    }

    /// With [`Election::needs_sync`] as given.
    pub const fn with_sync_needed(self, needs_sync: bool) -> Election {
        Election { needs_sync, ..self }
    }

    /// With [`Election::keeps_records`] as given.
    pub const fn with_records_kept(self, keeps_records: bool) -> Election {
        Election {
            keeps_records,
            ..self
        }
    }

    /// With [`Election::stated_interval`] as given.
    pub const fn with_stated_interval(self, stated_interval: bool) -> Election {
        Election {
            stated_interval,
            ..self
        }
    }

    /// With [`Election::listen_floor`] as given.
    pub const fn with_listen_floor(self, listen_floor: bool) -> Election {
        Election {
            listen_floor,
            ..self
        }
    }

    /// With [`Election::early_delay_req`] as given.
    pub const fn with_early_delay_req(self, early_delay_req: bool) -> Election {
        Election {
            early_delay_req,
            ..self
        }
    }
}

impl Default for Election {
    fn default() -> Election {
        Election::ANYWAY
    }
}

impl ClockConfig {
    /// A clock that serves whenever it is the best clock the network has,
    /// by the best timeTransmitter clock algorithm (IEEE 1588-2019 9.3), and follows
    /// any better one: priority1 [`COMPUTER_PRIORITY1`] (250), priority2
    /// [`DEFAULT_PRIORITY`] (128), and its true quality
    /// ([`ClockQuality::free_running`]: class 248, accuracy unknown,
    /// variance not computed). So any clock at a lower priority1 leads:
    /// a disciplined grandmaster at the default 128 (a GPS-locked one,
    /// class 6), a Dante unit in AES67 mode (249 measured). One at a
    /// higher priority1 (a [`ClockConfig::last_resort`], at 255) follows
    /// this one; among clocks alike (computers running this library) the
    /// quality, then the lower identity, decides. `utc_offset_valid`
    /// is as for [`ClockConfig::utc_offset_valid`]. Cannot fail.
    ///
    /// Waiting to serve, yielding and taking over work as
    /// [`ClockConfig::last_resort`] describes, with its figures; only the
    /// clocks it yields to differ.
    pub fn by_quality(domain: u8, identity: PortIdentity, utc_offset_valid: bool) -> Self {
        ClockConfig {
            priority1: COMPUTER_PRIORITY1,
            priority2: DEFAULT_PRIORITY,
            ..ClockConfig::last_resort(domain, identity, utc_offset_valid)
        }
    }

    /// A clock that serves only when it hears no other leader, and yields
    /// to any that it does hear: priority1 and priority2 are
    /// [`LAST_RESORT_PRIORITY`], and it describes itself as an
    /// unsynchronised clock (class 248, accuracy and variance unknown,
    /// internal oscillator). Ties between two such clocks go to the lower
    /// identity. `utc_offset_valid` is as for
    /// [`ClockConfig::utc_offset_valid`]. Cannot fail.
    ///
    /// Known limits, by design or not yet fixed (figures from the
    /// simulation in this module's tests, deterministic, unless said):
    /// - **Following is as in 0.1.0-alpha.4, but for four differences**
    ///   (the tests in `against_alpha4` pin alpha.4's figures). A leader is
    ///   dropped four of its stated intervals, and at least 6 s, after its
    ///   last Announce (6.0 s at 0.25 s and 1 s, 8.0 s at 2 s, 16.0 s at
    ///   4 s); the lock is kept through 5 lost Announces at 1 s and 3 at
    ///   2 s; a better leader is followed on its first Announce. What
    ///   differs: (1) the largest of its last four measured gaps (at most
    ///   16 s) counts as its interval if longer, and a leader dropped
    ///   before two gaps of it were known is judged by the gap that brings
    ///   it back. That buys: a leader that says 1 s and sends every 4, 8 or
    ///   16 s is never dropped in 600 s (measured; qualified on its second
    ///   Announce, by when its gap is known), where alpha.4 drops one
    ///   sending every 8 s 19 times; every 30 s not measured since
    ///   qualification (it was dropped once in 600 s before). It costs,
    ///   and this is the one way a follower can do worse than alpha.4: a
    ///   dead leader whose gaps are not yet known, or that understated its
    ///   interval, is held longer than 6 s. One heard once that returns
    ///   after a gap of G s and then dies is held 4 x G (12, 28, 40 s for
    ///   3, 7, 10 s), 64 s for any G from 16 to 64 s, and 6 s from 65 s on;
    ///   one stating 1 s and sending every 8, 16 or 30 s that dies is held
    ///   32, 64, 64 s; a new device that reuses a slow leader's port
    ///   identity within 64 s inherits its record (held up to 64 s); these
    ///   holds are before the random part of up to one interval. The
    ///   bound is 64 s (4 x 16 s). While it lasts a follow-only clock gives
    ///   extrapolated time and does not fail over. (2) When the leader
    ///   times out, a better clock that has qualified and still announces
    ///   is followed at once, not on its next Announce. (3) Gaps known to
    ///   be short are not lengthened by an outage: a 1 s leader back after
    ///   10 to 200 s is still dropped 6 to 7 s after its last Announce
    ///   (6.29 to 6.60 s measured). (4) The time-out has a random part of
    ///   up to one interval (IEEE 1588-2019 9.2.6.12; measured 6.955 s at
    ///   0.25 s and 1 s, 9.905 s at 2 s, 19.81 s at 4 s), and a leader, the
    ///   first one included, is followed only once it has qualified
    ///   (9.3.2.5). The costs below fall only on a clock that would serve.
    /// - **A stray better Announce every 7 s** (from a device that never
    ///   follows up with Sync) keeps a follower unlocked almost all the
    ///   time: 570 s of 600, against 560 s in alpha.4. Unchanged from
    ///   alpha.4; the Sync rule in docs/STATUS.md should bound it (not
    ///   tested).
    /// - **Waiting to serve** ([`NotServing::HeardBetterClock`]). With no
    ///   leader, this clock does not start serving while any better clock
    ///   heard lately may still be there: as long as a follower would hold
    ///   it (four of the largest of its stated interval and last four gaps,
    ///   each held to 16 s, at least 6 s), or 48 s while fewer than two
    ///   gaps of it are known; a record is forgotten 64 s after its last
    ///   Announce, each plus the random part of up to one interval.
    ///   Measured: a regular leader that stops is served after in 5.46 s
    ///   at 1 s (6.46 s after its last Announce) and 8.115 s at 2 s; with
    ///   two or three clocks of last resort, the next serves 6.14 s after
    ///   the winner's last Announce and the third follows it without a
    ///   step; a leader heard three times a second apart, 6.29 s after its
    ///   last; one heard once or twice (a cable pulled just after it
    ///   appeared, a stray Announce), 48 s after its last, so one stray
    ///   better Announce heard while listening has this clock serve at
    ///   49 s, not 6 s; one back from an outage that dies within its next
    ///   four Announces, 40 s after its last (10 s outage), 64 s (63 s
    ///   outage), as for a clock first heard after 65 s or more (48 s with
    ///   one gap since, 6 to 7 s with two or three: 6.29 and 6.455 s
    ///   measured). In these corners the
    ///   network has no leader for up to 64 s, while every follower has
    ///   failed over as it always did. A clock already serving yields to a
    ///   better clock as soon as it qualifies, and the same wait then
    ///   decides when it may serve again.
    /// - **After one long gap.** A regular 1 s leader loses 14 Announces
    ///   in a row (a 15 s gap; this clock serves beside it for 9 s of it,
    ///   then yields again). If it dies within its next four Announces,
    ///   followers lose it 5.5 s after it stops, as always, but this clock
    ///   waits 59.5 s to serve (5.5 s from the fifth on; tested).
    /// - **Irregular announcers.** Gaps of 1 s and 7, 15 or 31 s in turn,
    ///   2 s and 14 s, or three of 1 s and one of 13 s, over 600 s: this
    ///   clock, once it has heard the leader, starts or stops serving at
    ///   most 3 times and serves at most once (1, 1, 1, 13: once in its
    ///   first long gap, 9 s). Joining mid-gap adds the serve before it
    ///   hears the leader at all: 2 serves and 14.2 s at 1, 1, 1, 13, and
    ///   25 s in a 31 s gap. With random gaps from 0.5 to 12 s it never
    ///   served, but was beside the leader for 0 to 22.7 s over 80 runs
    ///   before the leader qualified (review saw 31.1 s on other runs; not
    ///   a bound). Following, it (and a follow-only clock) loses such a
    ///   leader once, in its first long gap, or not at all; at 1, 1, 1, 13
    ///   the short gaps are known first and each 13 s gap is taken for an
    ///   outage: 37 losses in 600 s, as alpha.4's rule gives.
    /// - **A leader announcing less often than the profile allows** (it
    ///   stops at 16 s). At 50 s between Announces, which the longest
    ///   time-out (64 s) still covers, about 50 to 150 s of two leaders in
    ///   600, depending on phase (52 to 149 s measured), all before it
    ///   first qualifies. Less often
    ///   than every 64 s, it is dropped in every gap and served beside most
    ///   of the time (not measured).
    /// - **Heavy Announce loss.** A real leader whose Announces are lost
    ///   may be taken for gone, and this clock serve beside it until it
    ///   qualifies again, without stepping if the two are close. With each
    ///   Announce lost at random: 0 s of two leaders in 600 at 30% loss,
    ///   0 s and 2 s at 50% (two random sequences each).
    /// - **A better clock that announces but never sends Sync** is followed
    ///   and gives no time, and this clock never serves while it announces
    ///   (see docs/STATUS.md). One better Announce every 48 s or less from
    ///   such a device keeps a clock that is listening from serving at all
    ///   (0 s in 600 at 10, 30, 47 and 48 s; about 50 s at 49 and 50 s;
    ///   80 s at 64 s), and unseats one already serving with three packets
    ///   (at 47 or 48 s it serves 108 to 110 s of 600, then follows the
    ///   device). That is cheaper than forging this clock's identity (two
    ///   packets every 4 s).
    /// - **Joining a network already served by a worse clock** (a computer
    ///   with a higher identity, a clock of last resort), a clock at
    ///   priority1 250 or more (by quality, or a last resort) first
    ///   follows it, worse or not, until locked and done listening
    ///   (6 s), then takes the role over carrying the time it followed on:
    ///   the worse clock and everything following it yield to the same
    ///   time, with no step (simulated: the followers keep their
    ///   generation, and the three clocks agree within 0.1 ms). A better
    ///   clock is followed as ever. A clock serving by preference (a
    ///   lower priority1, `--grandmaster`) still brings its own time, and
    ///   the network steps to it. Before 0.1.0-beta.4 it served its own
    ///   time at once and the network stepped.
    /// - **Joining a network whose leader announces less often than this
    ///   clock listens (6 s)**, it may serve before it hears that leader,
    ///   then yield on its second Announce (its third, if it states a
    ///   shorter interval than it keeps), stepping if their times are more
    ///   than [`SLEW_LIMIT_NS`] apart.
    /// - **Twins** (two clocks with one identity, [`NotServing::IdentityClash`]):
    ///   detection is one-sided. The clock that starts later, or the one
    ///   behind, stops within 1 to 2 s, and the other carries on; one that
    ///   joins a twin already serving never serves. Two started in the same
    ///   instant with the same [`ClockConfig::sequence_seed`] send
    ///   identical Announces and are never told apart (114 s of two
    ///   leaders in 120); with different seeds, 1 s. With a random seed
    ///   each, equal first Announce numbers are about 1 in 65,536.
    pub fn last_resort(domain: u8, identity: PortIdentity, utc_offset_valid: bool) -> Self {
        ClockConfig {
            domain,
            identity,
            leader_capable: true,
            priority1: LAST_RESORT_PRIORITY,
            priority2: LAST_RESORT_PRIORITY,
            utc_offset_valid,
            sequence_seed: 0,
            ptp_minor_version: 1,
            profile: PtpProfile::Aes67Media,
            answers_management: true,
            quality: ClockQuality::free_running(),
            allowed_grandmasters: None,
            max_step_ns: None,
            delay_mechanism: None,
            log_min_pdelay_req_interval: None,
            intervals: PortIntervals::default(),
            election: Election::ANYWAY,
            unicast_leaders: UnicastTable::default(),
            unicast_duration_s: ptp_unicast::DEFAULT_DURATION_S,
            unicast_serve: false,
            unicast_clients: UnicastClients::default(),
            utc_offset: UTC_OFFSET_S,
            renew_identity: false,
        }
    }

    /// A clock that may serve, with the priorities given, for when it is
    /// meant to be leader or to stand behind a chosen one (1 to 127 to
    /// win over devices at their default of 128; 254 to rank behind any
    /// configured clock but ahead of a [`ClockConfig::last_resort`]). Its
    /// description is otherwise a last resort's. The UTC offset is not
    /// announced as valid; set [`ClockConfig::utc_offset_valid`] if it is.
    /// Cannot fail.
    pub fn preferred(domain: u8, identity: PortIdentity, priority1: u8, priority2: u8) -> Self {
        ClockConfig {
            domain,
            identity,
            leader_capable: true,
            priority1,
            priority2,
            utc_offset_valid: false,
            sequence_seed: 0,
            ptp_minor_version: 1,
            profile: PtpProfile::Aes67Media,
            answers_management: true,
            quality: ClockQuality::free_running(),
            allowed_grandmasters: None,
            max_step_ns: None,
            delay_mechanism: None,
            log_min_pdelay_req_interval: None,
            intervals: PortIntervals::default(),
            election: Election::ANYWAY,
            unicast_leaders: UnicastTable::default(),
            unicast_duration_s: ptp_unicast::DEFAULT_DURATION_S,
            unicast_serve: false,
            unicast_clients: UnicastClients::default(),
            utc_offset: UTC_OFFSET_S,
            renew_identity: false,
        }
    }

    /// A clock that follows and never serves
    /// ([`NotServing::FollowOnly`]). Cannot fail.
    pub fn follow_only(domain: u8, identity: PortIdentity) -> Self {
        ClockConfig {
            domain,
            identity,
            leader_capable: false,
            // It never competes; what it says of itself is the default of
            // every profile (IEEE 1588-2019 I.3.2, ST 2059-2 6.5.2).
            priority1: DEFAULT_PRIORITY,
            priority2: DEFAULT_PRIORITY,
            utc_offset_valid: false,
            sequence_seed: 0,
            ptp_minor_version: 1,
            profile: PtpProfile::Aes67Media,
            answers_management: true,
            quality: ClockQuality::free_running(),
            allowed_grandmasters: None,
            max_step_ns: None,
            delay_mechanism: None,
            log_min_pdelay_req_interval: None,
            intervals: PortIntervals::default(),
            election: Election::ANYWAY,
            unicast_leaders: UnicastTable::default(),
            unicast_duration_s: ptp_unicast::DEFAULT_DURATION_S,
            unicast_serve: false,
            unicast_clients: UnicastClients::default(),
            utc_offset: UTC_OFFSET_S,
            renew_identity: false,
        }
    }

    /// The ranges [`ClockConfig::intervals`] are held to.
    fn interval_ranges(&self) -> Option<crate::follower::IntervalRanges> {
        self.profile.interval_ranges()
    }

    /// portDS.logAnnounceInterval: the configured one, held to its range
    /// ([`ClockConfig::intervals`]), else the profile's.
    pub fn log_announce_interval(&self) -> i8 {
        match (self.intervals.log_announce_interval, self.interval_ranges()) {
            (Some(log), Some(r)) => log.clamp(
                *r.log_announce_interval.start(),
                *r.log_announce_interval.end(),
            ),
            _ => self.profile.announce_log_interval(),
        }
    }

    /// portDS.logSyncInterval, as [`ClockConfig::log_announce_interval`].
    pub fn log_sync_interval(&self) -> i8 {
        match (self.intervals.log_sync_interval, self.interval_ranges()) {
            (Some(log), Some(r)) => {
                log.clamp(*r.log_sync_interval.start(), *r.log_sync_interval.end())
            }
            _ => self.profile.sync_log_interval(),
        }
    }

    /// portDS.logMinDelayReqInterval, as
    /// [`ClockConfig::log_announce_interval`]; 0 by default, held under
    /// AES67 to logSyncInterval to logSyncInterval + 5 (A.2.2). Under
    /// ST 2059-2 the Sync interval by default (6.5.3).
    pub fn log_min_delay_req_interval(&self) -> i8 {
        let Some(r) = self.interval_ranges() else {
            return DELAY_LOG_INTERVAL;
        };
        let range = r.delay_req(self.log_sync_interval());
        let default = match self.profile {
            // ST 2059-2:2021 6.5.3.
            PtpProfile::St2059_2 => self.log_sync_interval(),
            _ => DELAY_LOG_INTERVAL,
        };
        let log = self.intervals.log_min_delay_req_interval.unwrap_or(default);
        if range.is_empty() {
            return log;
        }
        log.clamp(*range.start(), *range.end())
    }

    /// portDS.logMinPdelayReqInterval: the configured one, held to the
    /// profile's range, else the profile's default.
    pub fn log_min_pdelay_req_interval(&self) -> i8 {
        let sync = self.log_sync_interval();
        let (range, _) = self.profile.pdelay_req_range(sync);
        self.log_min_pdelay_req_interval
            .unwrap_or_else(|| self.profile.default_log_min_pdelay_req_interval(sync))
            .clamp(*range.start(), *range.end())
    }

    /// portDS.announceReceiptTimeout, as
    /// [`ClockConfig::log_announce_interval`].
    pub fn announce_receipt_timeout(&self) -> u8 {
        self.receipt_timeout_override()
            .unwrap_or_else(|| self.profile.announce_receipt_timeout())
    }

    fn receipt_timeout_override(&self) -> Option<u8> {
        let range = self.profile.receipt_timeout_range();
        self.intervals
            .announce_receipt_timeout
            .map(|n| n.clamp(*range.start(), *range.end()))
    }

    /// How long a clock that may serve listens before it does: three
    /// announce intervals, of this clock's or the profile default's,
    /// whichever is longer (6 s, [`LISTEN_NS`]); under IEEE 1588's default
    /// profiles at least announceReceiptTimeout of this clock's own
    /// Announce intervals (IEEE 1588-2019 9.2.6.12), which is 6 s
    /// at their defaults. Without [`Election::listen_floor`],
    /// announceReceiptTimeout of its own Announce intervals and `random`
    /// (0 to `u64::MAX`, for 0 to 1) of one more, whatever that comes to.
    fn listen_ns(&self, random: u64) -> i64 {
        let interval = log_interval_ns(self.log_announce_interval());
        let own = i64::from(self.announce_receipt_timeout()) * interval;
        if self.election.listen_floor {
            return own.max(LISTEN_NS);
        }
        own + ((u128::from(random) * interval as u128) >> 64) as i64
    }

    /// The delay mechanism the port uses: [`ClockConfig::delay_mechanism`],
    /// or its profile's.
    pub fn delay_mechanism(&self) -> DelayMechanism {
        self.delay_mechanism
            .unwrap_or_else(|| self.profile.default_delay_mechanism())
    }

    /// Whether Announces naming `grandmaster` may be heard: always with no
    /// allow-list ([`ClockConfig::allowed_grandmasters`]), and always for
    /// this clock's own identity.
    pub fn allows(&self, grandmaster: ClockIdentity) -> bool {
        grandmaster == self.identity.clock
            || self
                .allowed_grandmasters
                .is_none_or(|list| list.contains(grandmaster))
    }

    /// The flags this clock's Announce carries on its own time: never
    /// traceable, never a leap second.
    fn announce_flags(&self) -> u16 {
        let flags = if self.utc_offset_valid {
            FLAG_PTP_TIMESCALE | FLAG_UTC_OFFSET_VALID
        } else {
            FLAG_PTP_TIMESCALE
        };
        flags | announce_for_tests().map_or(0, |(added, _)| added)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// What a clock is doing in its domain now.
#[non_exhaustive]
pub enum Role {
    /// Neither following nor serving: waiting to hear whether a better
    /// clock exists, or held back from serving
    /// ([`ClockStatus::not_serving`] says why).
    Listening,
    /// This clock is the grandmaster.
    Leader,
    /// Following another clock.
    Follower,
}

/// Which UDP port a message goes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Port {
    /// The event port (UDP 319): Sync, Delay_Req, Pdelay_Req and
    /// Pdelay_Resp.
    Event,
    /// The general port (UDP 320): Announce, Follow_Up, Delay_Resp,
    /// Pdelay_Resp_Follow_Up and management.
    General,
}

/// Which multicast group a message goes to (IEEE 1588-2008 Annex D,
/// Table D.2; 1588-2019 Annex C).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Group {
    /// The primary group, 224.0.1.129: every message but the peer delay
    /// mechanism's.
    Primary,
    /// The peer delay group, 224.0.0.107: Pdelay_Req, Pdelay_Resp and
    /// Pdelay_Resp_Follow_Up.
    PeerDelay,
}

/// A message whose departure time must be reported back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Sent {
    /// A Sync; the number is its sequenceId.
    Sync(u16),
    /// A Delay_Req; the number is its sequenceId.
    DelayReq(u16),
    /// A Pdelay_Req; the number is its sequenceId. Its departure is t1.
    PdelayReq(u16),
    /// A Pdelay_Resp answering another port; the number is its
    /// sequenceId. Its departure (t3) goes in the Pdelay_Resp_Follow_Up
    /// returned.
    PdelayResp(u16),
    /// A Sync to one client of a clock that serves by address
    /// ([`crate::ptp_unicast::serve`]). Its Follow_Up is returned.
    UnicastSync {
        /// The client.
        client: u32,
        /// Its sequenceId.
        sequence: u16,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
/// A message to send.
#[non_exhaustive]
pub struct Transmit {
    /// Which UDP port to send it to.
    pub port: Port,
    /// The message, as it goes on the wire.
    pub bytes: Vec<u8>,
    /// When set, call [`OrdinaryClock::sent`] with this once it has left.
    pub report: Option<Sent>,
    /// Which group it goes to, when it goes to a group.
    pub group: Group,
    /// The one address it goes to instead, from a clock that follows or
    /// serves by address ([`crate::ptp_unicast`]); `None` from every other.
    pub to: Option<Destination>,
}

/// logMessageInterval of a unicast message (IEEE 1588-2019 Table 42).
const NO_INTERVAL: i8 = ptp::management::LOG_INTERVAL_NONE;

/// How long a lesser clock's Announce is still reported in
/// [`ClockStatus::lesser_heard`].
const LESSER_HEARD_NS: i64 = 6_000_000_000;

/// A send call that takes longer than this leaves a Sync's departure
/// uncertain by more than 100 µs: 200 µs. Such a Sync still gets its
/// Follow_Up (IEEE 1588-2019 7.3.8.3: a Sync flagged two-step is followed
/// by one), stamped with the middle of the call where neither the network
/// card nor the kernel stamps departures, and is then counted
/// ([`ClockStatus::late_sync_stamps`], [`PtpEvent::LateSyncStamps`]).
///
/// Why 200 µs: the departure is taken as the midpoint of the call, so a
/// call of T can be off by up to T/2. On one Linux machine the call took 2
/// to 3 µs (median), at worst 69 µs over 3000 calls; a stall past 200 µs
/// is the thread being preempted or the system under load, and it can put
/// up to half of itself into a follower's time, against the 1 to 2 ms link
/// offsets AES67 receivers use.
pub const LATE_SEND_NS: i64 = 200_000;

/// The least time between two [`PtpEvent::LateSyncStamps`].
const LATE_SYNC_EVENT_INTERVAL_NS: i64 = 10_000_000_000;

/// PTP management messages (IEEE 1588-2019 clause 15) this clock heard
/// in its domain, and what became of them, since it started. A count
/// rising fast is the sign of a flood or of a loop (SMPTE ER 1009:2023
/// 5.8, 5.9).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ManagementCounts {
    /// Every management message heard (not this clock's own).
    pub received: u64,
    /// Answered with the data asked for (a GET this clock supports).
    pub answered: u64,
    /// Answered NOT_SUPPORTED: a GET of anything else, or any SET or
    /// COMMAND.
    pub not_supported: u64,
    /// Not answered, as no answer is due: answers and errors, other TLVs
    /// (ST 2059-2's SM TLV among them), messages addressed to another
    /// clock, messages that do not parse, and every message while
    /// answering is off ([`ClockConfig::answers_management`]).
    pub ignored: u64,
    /// Not answered for their rate: past 8 a second from one source
    /// address (bursts of 16) or 64 a second in all (bursts of 128), or
    /// a SET or COMMAND past one refusal a second.
    pub rate_limited: u64,
}

/// A snapshot of a clock for display and for hosts; more fields may come.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct ClockStatus {
    /// What the clock is doing.
    pub role: Role,
    /// This clock's own clock identity.
    pub identity: ClockIdentity,
    /// State of the following side; meaningful when `role` is `Follower`.
    pub follower: Status,
    /// Goes up by one each time the time given steps by more than
    /// [`SLEW_LIMIT_NS`] ([`PtpEvent::TimeStepped`]), and when a time is
    /// first given again after a sleep ([`PtpEvent::Resumed`]), which is
    /// also a [`PtpEvent::TimeStepped`] whatever its size; at no other
    /// time: not on a slew, not on a change of grandmaster that carries the
    /// time on, not at the sleep itself. Starts at 0. A change says the time jumped, not by how much, and
    /// most jumps it counts are small enough for streams to ride through:
    /// hosts decide by the size in the event (see
    /// [`PtpEvent::TimeStepped`] for the thresholds Anyway Stream uses), not by
    /// the change alone.
    pub generation: u64,
    /// Why this clock will not become leader, or not yet, if so.
    pub not_serving: Option<NotServing>,
    /// The peer delay mechanism: the delay mechanism the port uses, and
    /// on a P2P port the link delay to its peer, the neighbor rate ratio
    /// and the counts of requests and answers ([`PeerDelayStatus`]).
    pub peer_delay: PeerDelayStatus,
    /// Always 0. Up to 0.1.0-beta.1 a `PtpService` sent no Follow_Up for
    /// a Sync whose send was slow, and counted those here; every two-step
    /// Sync now gets its Follow_Up, and slow sends are counted in
    /// [`ClockStatus::late_sync_stamps`].
    pub follow_ups_withheld: u64,
    /// Always 0, as [`ClockStatus::follow_ups_withheld`].
    pub follow_ups_withheld_beyond_run: u64,
    /// The clock serves ([`ClockStatus::role`] is [`Role::Leader`]) and its
    /// link is back after it was gone: it listens, and sends nothing of it,
    /// though it gives this host its time
    /// ([`OrdinaryClock::link_came_back`]).
    pub listening_after_link: bool,
    /// Syncs this clock sent while serving, their departure stamped by
    /// neither the network card nor the kernel, whose send took over
    /// [`LATE_SEND_NS`], as reported to [`OrdinaryClock::sent_between`]:
    /// each got its Follow_Up all the same, with a departure that may be
    /// off by up to half its send. A serving host should watch it (and
    /// [`PtpEvent::LateSyncStamps`]): while it climbs, followers are given
    /// times less exact than this clock's usual. Starts at 0.
    pub late_sync_stamps: u64,
    /// Sleeps of the machine this clock was told of
    /// ([`PtpEvent::Resumed`]); starts at 0. From `PtpService::status`
    /// instead: the count of the process's record of sleeps
    /// ([`crate::sleep::monitor`]) up to which the service has acted on
    /// them, which a stream can compare with what it saw itself.
    pub resumes: u64,
    /// Messages a `PtpService` discarded unread after a sleep: what was
    /// queued on its sockets from before it, and any that arrived with
    /// it. Counted by `PtpService`; 0 from an [`OrdinaryClock`] itself.
    pub stale_discarded: u64,
    /// Messages a `PtpService` did not hear because they came in on
    /// another interface than its own (where the system says which), or,
    /// with `PtpConfig::on_link_only`, from an address off that
    /// interface's subnets and not link-local. Counted by
    /// `PtpService`; 0 from an [`OrdinaryClock`] itself.
    pub off_link_discarded: u64,
    /// PTP messages heard without the interface check, because the
    /// service's interface could not be found by its address when one
    /// came in on another index (the check fails open). Counted by
    /// `PtpService`; 0 from an [`OrdinaryClock`] itself.
    pub arrivals_unchecked: u64,
    /// Another PTP program (ptp4l, a vendor's service, another that uses
    /// this library) runs on this computer: it has the PTP event port too. The two may not hear each
    /// other, so both may serve one domain, and what followers ask by unicast
    /// reaches one of them only. Looked for every 5 s, on Linux; false where
    /// it cannot be told. Said by `PtpService`; false from an
    /// [`OrdinaryClock`] itself.
    pub another_program: bool,
    /// Leaders this clock stopped following because they announced but
    /// their Syncs did not come ([`PtpEvent::NoSync`]); starts at 0.
    pub no_sync: u64,
    /// A clock this one ranks above, heard announcing within the last 6 s
    /// and not followed (a clock that may serve does not follow a worse
    /// one): its announced description, which names it
    /// ([`Announce::grandmaster`]). `None` when none was heard lately.
    /// A host shows it while the role is [`Role::Listening`], so that
    /// "no leader" is not said of a network that has a lesser one.
    pub lesser_heard: Option<Announce>,
    /// minorVersionPTP of the leader followed, from its last Announce: 0
    /// for IEEE 1588-2008, 1 for 1588-2019. `None` when not following, or
    /// until a newly followed leader's first Announce after it is followed.
    pub leader_minor_version: Option<u8>,
    /// minorVersionPTP this clock writes in every message it sends
    /// ([`ClockConfig::ptp_minor_version`]): 1 for IEEE 1588-2019 (PTP 2.1,
    /// the default), 0 for 1588-2008 (PTP 2.0).
    pub ptp_minor_version: u8,
    /// Syncs from the leader followed dropped unmeasured since the start:
    /// beyond a bucket of 512 measurements and 512 exact copies a second,
    /// a bound on the work only
    /// ([`crate::follower::Follower::syncs_refused`]).
    pub syncs_refused: u64,
    /// Exact copies of a Sync from the leader followed (the same
    /// sequenceId and content), processed and counted
    /// ([`crate::follower::Follower::duplicate_syncs`]).
    pub duplicate_syncs: u64,
    /// Delay_Resps from the leader followed not used: a path delay over
    /// 10 ms or under -1 ms, or an answer over 1 s after its request
    /// ([`crate::follower::Follower::delay_resps_refused`]).
    pub delay_resps_refused: u64,
    /// Times the leader followed was found contested: Syncs under its
    /// one port identity that no single leader sends
    /// ([`PtpEvent::LeaderContested`]).
    pub leader_contested: u64,
    /// Announces dropped because they carry this clock's identity after it
    /// drew that at random ([`PtpEvent::IdentityRenewed`]): nobody else has
    /// it, so they are forged. The clock goes on as if they had not come.
    pub forged_announces: u64,
    /// Changes of the path delay beyond the lock bound, each withdrawing
    /// the lock ([`PtpEvent::PathDelayChanged`], at most one in 10 s): a
    /// climbing count means a path delay that wanders (some Wi-Fi).
    pub path_delay_changes: u64,
    /// What the Announce of the leader followed says of its grandmaster's
    /// time (traceability, timescale, UTC offset, class, accuracy, time
    /// source); `None` when not following one.
    pub grandmaster_quality: Option<crate::follower::GrandmasterQuality>,
    /// Delay_Reqs not answered while serving, as beyond the rate
    /// answered: 32 at once and 128 a second for each requester (a port
    /// identity from one address), 64 at once and 256 a second for each
    /// address, and either 256 at once and 1024 a second shared by all or,
    /// for a requester already answered (established), 4 at once and 2 a
    /// second of its own, which needs no token of its address. The rates
    /// of 256 requesters are kept, at most 8 from one address; beyond
    /// that, a new one is answered from the shared total alone
    /// (`DELAY_REQ_RATE` and those after it, in this module).
    pub delay_reqs_refused: u64,
    /// PTP management messages heard, answered, refused and dropped
    /// ([`ManagementCounts`]).
    pub management: ManagementCounts,
    /// The quality this clock announces now ([`OrdinaryClock::quality`]):
    /// the offsetScaledLogVariance is measured once the clock has followed
    /// a better clock for half a minute. A clock that only follows
    /// announces nothing; its clockClass here is 255 (follow-only).
    pub quality: ClockQuality,
    /// How steady this machine's clock is, as measured.
    pub steadiness: Steadiness,
    /// How far the last Sync taken was from the time followed, ns: the
    /// scatter of one measurement, mostly noise around 0, not a servo's
    /// offset from leader ([`crate::follower::Follower::last_offset_ns`]);
    /// `None` when not following.
    pub offset_ns: Option<i64>,
    /// Grandmasters the allow-list refused ([`PtpEvent::GrandmasterRefused`])
    /// heard in the last minute, at most [`REFUSED_KEPT`], most lately
    /// heard first; the rest of the array `None`. All `None` while no
    /// allow-list is set.
    pub refused_grandmasters: [Option<RefusedGrandmaster>; REFUSED_KEPT],
    /// The step held by the step guard ([`PtpEvent::StepHeld`]): how far
    /// the leader's time is now from the time given, new minus old, in
    /// nanoseconds. `None` when none is held.
    pub step_held: Option<i64>,
    /// Delay_Reqs this clock sent to the leaders it followed, since it
    /// started.
    pub delay_reqs_sent: u64,
    /// Of those, the ones that got no Delay_Resp within 1 s (SMPTE ER 1009
    /// 5.6: a leader that leaves its followers' requests unanswered).
    /// Counted 1 s after each was sent. A request sent just before the
    /// leader changed counts as missing unless the old leader's answer
    /// still came, so a change of leader can add one.
    pub delay_resps_missing: u64,
    /// Syncs from the port of the leader followed (whichever it was when
    /// they came) since the start, before any check of their content or
    /// rate. Compared over time with [`ClockStatus::leader_sync_log_interval`],
    /// a rate well over the stated one is a sign of forged Syncs (SMPTE
    /// ER 1009 5.4, 5.5).
    pub leader_syncs: u64,
    /// Announces from the port of the leader followed since the start, as
    /// [`ClockStatus::leader_syncs`], those this clock did not act on
    /// (worse than it, or naming an unlisted grandmaster) included.
    pub leader_announces: u64,
    /// logMessageInterval the leader followed states in its Syncs (log2
    /// of seconds: -3 is 8 a second), from its last Sync; `None` when not
    /// following, or before its first.
    pub leader_sync_log_interval: Option<i8>,
    /// logMessageInterval the leader followed states in its Announces,
    /// from its last; `None` when not following, or before its first
    /// after it was followed.
    pub leader_announce_log_interval: Option<i8>,
}

/// How steady this machine's own clock is: its PTP variance at τ = 1 s
/// (IEEE 1588-2019 7.6.3.2), in s², as [`crate::steadiness`] measures it.
/// The square root is the typical variation in seconds over a second. More
/// fields may come.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[non_exhaustive]
pub struct Steadiness {
    /// The receive path's, against the leader followed now, whatever it
    /// is ([`crate::follower::Follower::variance_s2`]); `None` until half a
    /// minute locked to it.
    pub variance_s2: Option<f64>,
    /// The variance this clock states, from the last measured against a
    /// better clock: the receive path's doubled, plus its departure stamps'
    /// own error ([`crate::steadiness`]). What the announced
    /// offsetScaledLogVariance is from (with 7.6.3.3's hysteresis).
    /// `None` until one was followed for half a minute; then kept, while
    /// following a peer and while serving, for the rest of the run.
    pub kept_s2: Option<f64>,
    /// The grandmaster `kept_s2` was measured against.
    pub measured_against: Option<ClockIdentity>,
}

impl ClockStatus {
    /// True when this clock is the grandmaster, serving time.
    pub fn serving(&self) -> bool {
        self.role == Role::Leader
    }

    /// The clock the network's time comes from, if one is established:
    /// this one when leader.
    pub fn grandmaster(&self) -> Option<ClockIdentity> {
        match self.role {
            Role::Leader => Some(self.identity),
            Role::Follower => self.follower.grandmaster,
            Role::Listening => None,
        }
    }

    /// True when [`OrdinaryClock::clock`] has a time to give.
    pub fn locked(&self) -> bool {
        match self.role {
            Role::Leader => true,
            Role::Follower => self.follower.state.has_time(),
            Role::Listening => false,
        }
    }
}

/// A PTP ordinary clock: follows the best clock heard, or serves as grandmaster
/// when it is allowed to and none better is. A state machine with no I/O: the
/// host passes in received messages and the local time (nanoseconds), and sends
/// what [`OrdinaryClock::poll`] gives it.
pub struct OrdinaryClock {
    config: ClockConfig,
    /// The address of the message being handled, when given
    /// ([`OrdinaryClock::handle_message_from`]).
    message_source: Option<Ipv4Addr>,
    /// The UDP port the message being handled came from, when given
    /// ([`OrdinaryClock::handle_datagram_from`]).
    message_source_port: Option<u16>,
    /// The rate Delay_Reqs are answered at while serving.
    delay_reqs: DelayReqLimit,
    /// The rate management requests are answered at.
    management: crate::ptp_management::ManagementLimit,
    /// The port's address and hardware address, when the host gives them
    /// ([`OrdinaryClock::set_port_addresses`]), for CLOCK_DESCRIPTION.
    port_addresses: (Option<Ipv4Addr>, Option<[u8; 6]>),
    follower: Follower,
    /// Set when it follows by address: whom it asks for what.
    unicast: Option<Box<Asker>>,
    /// Set when it serves by address: whom it granted what.
    grantor: Option<Box<Grantor>>,
    /// The peer delay mechanism: measures the link on a P2P port, and
    /// answers the peer; counts what it ignores on an E2E port.
    /// How far off the stamp of the last Pdelay_Req's departure may be, ns.
    pdelay_stamp_ns: i64,
    peer_delay: PeerDelay,
    role: Role,
    /// This clock's own time, used when leader.
    own_time: ClockModel,
    /// The last time followed, to carry on from when taking over.
    followed_time: Option<ClockModel>,
    /// The UTC offset the leader followed states as valid, kept while its
    /// time is carried on; `None` while serving on this clock's own time.
    carried_utc: Option<CarriedUtc>,
    /// See [`OrdinaryClock::set_known_leap`].
    own_leap: Option<OwnLeap>,
    /// The leader and interval last said to differ, and when.
    interval_said: Option<((PortIdentity, i8), i64)>,
    /// The UTC offset the host last knew, and whether it knows it now
    /// ([`OrdinaryClock::set_known_utc_offset`]).
    host_utc: Option<i16>,
    host_knows_utc: bool,
    /// The last time given by [`OrdinaryClock::clock`], and whether it is
    /// giving one now.
    given: Option<ClockModel>,
    giving: bool,
    slew: Option<Slew>,
    generation: u64,
    /// See [`ClockStatus::resumes`].
    resumes: u64,
    /// Set by a sleep: the next time given is a step, whatever its size.
    step_on_lock: bool,
    /// Set at the start (for a clock at priority1 [`COMPUTER_PRIORITY1`]
    /// or more) and by a sleep, for a clock that may serve: it
    /// follows any leader it hears, worse ones too, and takes the role
    /// from a worse one only by carrying its time on (see
    /// [`OrdinaryClock::resumed`]), so that a better clock joining never
    /// steps the network's time.
    rejoining: bool,
    /// This clock's steadiness as last measured against a better clock
    /// (s², with the grandmaster it was measured against), and the
    /// offsetScaledLogVariance reported from it ([`crate::steadiness`]).
    steadiness: Option<(f64, ClockIdentity)>,
    reported_variance: crate::steadiness::Reported,
    /// How long recent sends took, for the departure term of the
    /// steadiness.
    departures: crate::steadiness::Departures,
    /// The receive path's variance (s²) under the variance stated, when
    /// that was measured with sends the kernel stamped.
    stated_with_stamps: Option<f64>,
    /// The leader and grandmaster followed when last looked at.
    seen_leader: Option<(PortIdentity, ClockIdentity)>,
    events: VecDeque<Timed>,
    event_sequence: u64,
    /// The last Announces sent: number, and a hash of the message without
    /// its flags and correction field.
    announced: VecDeque<(u16, u64)>,
    /// Announces sent since this clock was made.
    announces_sent: u64,
    /// See [`ClockStatus::no_sync`].
    no_sync: u64,
    /// Path delay changes said ([`PtpEvent::PathDelayChanged`]).
    path_delay_changes: u64,
    /// See [`ClockStatus::lesser_heard`], and when it was heard.
    lesser_heard: Option<(Announce, i64)>,
    /// When Announces with this clock's identity that it did not send
    /// arrived, within [`CLASH_WINDOW_NS`].
    twin_heard: VecDeque<i64>,
    /// Set while a twin is taken to exist; see [`NotServing::IdentityClash`].
    clash: bool,
    /// Better clocks heard, for when this one may start serving.
    guard: ServeGuard,
    /// Set while the guard keeps this clock, with no leader, from serving;
    /// see [`NotServing::HeardBetterClock`].
    held: bool,
    /// Clashes that have cleared, which varies the wait after the next.
    clashes_cleared: u64,
    /// Whether this clock's identity is one it drew at random after a
    /// clash ([`PtpEvent::IdentityRenewed`]): once in a run, since what
    /// carries that one is then forged.
    renewed: bool,
    /// See [`ClockStatus::forged_announces`].
    forged_announces: u64,
    /// Mixed from the seed time, to vary waits between clocks.
    seed: u64,
    listen_until: Option<i64>,
    /// While it serves: until when it sends nothing of it, its link being
    /// back ([`OrdinaryClock::link_came_back`]).
    quiet_until: Option<i64>,
    next_announce: i64,
    next_sync: i64,
    announce_sequence: u16,
    sync_sequence: u16,
    /// See [`ClockStatus::late_sync_stamps`].
    late_sync_stamps: u64,
    /// Late stamps not yet in a [`PtpEvent::LateSyncStamps`], and the
    /// slowest of their sends.
    late_unsaid: (u64, i64),
    /// When the last [`PtpEvent::LateSyncStamps`] was sent.
    late_said_at: Option<i64>,
    /// Grandmasters refused lately, and when each was last said.
    refused: Vec<(RefusedGrandmaster, i64)>,
    /// When [`PtpEvent::GrandmasterRefused`] was said in the last minute.
    refused_said: VecDeque<i64>,
    /// Worse Announces in a row from the leader followed.
    worse_in_a_row: Option<InARow>,
    /// Announces in a row from the leader followed naming an unlisted
    /// grandmaster.
    unlisted_in_a_row: Option<InARow>,
    /// The same for Announces naming this clock as grandmaster
    /// ([`OrdinaryClock::named_as_grandmaster`]).
    naming_us_in_a_row: Option<InARow>,
    /// The step held by the step guard.
    step_hold: Option<StepHold>,
    /// Set by [`OrdinaryClock::accept_step`] until the next time given is
    /// joined to the one before: that join is not guarded.
    step_accepted: bool,
    /// The grandmaster of the time last given.
    given_grandmaster: Option<ClockIdentity>,
    /// Announces from the leader followed not handed to the follower
    /// (worse, or naming an unlisted grandmaster), for
    /// [`ClockStatus::leader_announces`].
    leader_announces_withheld: u64,
    /// Set while ports of this clock lead other networks.
    led: Option<Box<Led>>,
}

/// What this clock keeps for ports of its own that lead other networks
/// ([`crate::leading_port`]). Without one nothing here is asked.
#[derive(Default)]
struct Led {
    /// The path the last Announce of each clock heard came by.
    paths: VecDeque<(PortIdentity, Path)>,
    /// The leading ports heard here, the last ones last.
    own_ports: VecDeque<OwnPort>,
    /// When the leader last offered this clock its own time.
    circle_ns: Option<i64>,
    /// Whether an Announce that has come through this clock is dropped
    /// ([`crate::leading_port::LeadConfig::path_trace`]).
    path_trace: bool,
    /// The steps held back that a person let go, counted, and how far the
    /// last one was.
    accepted: (u64, i64),
}

/// A leading port of this clock, by its number, that was heard at home: when
/// last, and when last within [`CLASH_WINDOW_NS`] of the time before.
struct OwnPort {
    number: u16,
    last_ns: i64,
    twice_ns: Option<i64>,
}

/// As many as a clock leads networks. A forger's numbers push out others.
const OWN_PORTS_KEPT: usize = 8;

/// Paths kept at once: as many as the follower keeps clocks.
const PATHS_KEPT: usize = 16;

/// Where this clock's Announce numbers start: from its seed time, so that
/// two clocks that share an identity and started apart are unlikely to send
/// the same numbers, and the clash shows even without multicast loopback.
fn first_sequence(own_time: &ClockModel, seed: u64) -> u16 {
    let t = own_time.ptp_ref as u64 ^ seed;
    (t ^ (t >> 16) ^ (t >> 32) ^ (t >> 48)) as u16
}

/// A hash (64-bit FNV-1a) of an Announce as sent, without the flag field
/// (header bytes 6 and 7) and the correction field (8 to 15).
pub(crate) fn announce_hash(buf: &[u8]) -> u64 {
    buf.iter()
        .enumerate()
        .map(|(index, &byte)| if (6..16).contains(&index) { 0 } else { byte })
        .fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
            (hash ^ byte as u64).wrapping_mul(0x0100_0000_01b3)
        })
}

/// A message as [`ptp::write`] gives it (IEEE 1588-2008: minorVersionPTP
/// 0, controlField by message type), as the edition of `minor` writes it:
/// minorVersionPTP `minor` in the high four bits of header octet 1, which
/// `ptp::write` leaves 0 and `ptp::parse` does not read (IEEE 1588-2019
/// 13.3.2.4 and 13.3.2.5; reserved in 1588-2008). From minor version 1
/// controlField (octet 32) is also sent as 0: IEEE 1588-2019 13.3.2.13
/// keeps the 2008 values only for the version 1 hardware option (C.4.2),
/// which is not offered here, and says it is ignored on receipt. At minor
/// version 0 it keeps the values the 2008 edition asks for.
pub(crate) fn with_minor_version(mut bytes: Vec<u8>, minor: u8) -> Vec<u8> {
    if let Some(octet) = bytes.get_mut(1) {
        *octet = (minor & 0x0f) << 4 | (*octet & 0x0f);
    }
    if minor & 0x0f != 0 {
        if let Some(control) = bytes.get_mut(32) {
            *control = 0;
        }
    }
    bytes
}

/// 2^`log` seconds, in nanoseconds, for a log from -7 to 5.
pub(crate) fn log_interval_ns(log: i8) -> i64 {
    let log = log.clamp(-7, 5);
    if log >= 0 {
        1_000_000_000i64 << log
    } else {
        1_000_000_000i64 >> -log
    }
}

/// `model` with its PTP time `by_ns` later at every local time.
fn moved_on(model: ClockModel, by_ns: i64) -> ClockModel {
    ClockModel {
        ptp_ref: model.ptp_ref.saturating_add(by_ns),
        ..model
    }
}

/// A well-mixed 64-bit value from `x` (splitmix64's finaliser).
pub(crate) fn mix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

impl OrdinaryClock {
    /// `own_time` maps local time to the PTP time this clock will serve if
    /// it becomes leader with nothing to carry on from; normally the system
    /// clock.
    pub fn new(config: ClockConfig, own_time: ClockModel) -> Self {
        let config = ClockConfig {
            leader_capable: config.leader_capable
                && !config.profile.follow_only()
                && config.unicast_leaders.is_empty(),
            // Of a clock by address, no peer is known.
            delay_mechanism: if config.unicast_leaders.is_empty() {
                config.delay_mechanism
            } else {
                Some(DelayMechanism::E2E)
            },
            ..config
        };
        let mechanism = config.delay_mechanism();
        let mut follower = Follower::with_profile(config.domain, config.identity, config.profile);
        follower.set_delay_mechanism(mechanism);
        follower.set_receipt_timeout(config.receipt_timeout_override());
        follower.set_foreign_window_floor(config.election.foreign_window_floor);
        follower.set_needs_sync(config.election.needs_sync);
        follower.set_keeps_records(config.election.keeps_records);
        follower.set_early_delay_req(config.election.early_delay_req);
        follower.set_own_interval(
            (!config.election.stated_interval).then(|| config.log_announce_interval()),
        );
        let unicast = (!config.unicast_leaders.is_empty()).then(|| {
            follower.set_delay_contract(None);
            Box::new(Asker::new(
                &config.unicast_leaders,
                config.identity,
                config.domain,
                config.profile,
                config.receipt_timeout_override(),
                [
                    config.log_announce_interval(),
                    config.log_sync_interval(),
                    config.log_min_delay_req_interval(),
                ],
                config.unicast_duration_s.clamp(
                    *ptp_unicast::DURATION_RANGE_S.start(),
                    *ptp_unicast::DURATION_RANGE_S.end(),
                ),
                mix(config.sequence_seed ^ u64::from_be_bytes(config.identity.clock.0)),
            ))
        });
        let grantor = (config.unicast_serve && config.leader_capable).then(|| {
            Box::new(Grantor::new(
                config.identity,
                config.domain,
                config.profile,
                config.unicast_clients,
                mix(config.sequence_seed ^ !u64::from_be_bytes(config.identity.clock.0)),
            ))
        });
        OrdinaryClock {
            config,
            follower,
            unicast,
            grantor,
            pdelay_stamp_ns: 0,
            peer_delay: PeerDelay::new(
                mechanism,
                config.log_min_pdelay_req_interval(),
                config.domain,
                config.identity,
            ),
            role: Role::Listening,
            own_time,
            followed_time: None,
            carried_utc: None,
            own_leap: None,
            interval_said: None,
            host_utc: None,
            host_knows_utc: false,
            given: None,
            giving: false,
            slew: None,
            generation: 0,
            resumes: 0,
            step_on_lock: false,
            // Joining: a computer's clock or a clock of last resort
            // (priority1 250 or more, no reference of its own) follows
            // whoever serves, worse ones too, until locked, and takes the
            // role from a worse one only by carrying its time on, as after
            // a sleep. A clock given a lower priority1 (served by
            // preference) brings its own time, as before.
            rejoining: config.leader_capable
                && config.priority1 >= COMPUTER_PRIORITY1
                && config.election.follow_first,
            steadiness: None,
            reported_variance: Default::default(),
            departures: Default::default(),
            stated_with_stamps: None,
            delay_reqs: DelayReqLimit::default(),
            management: Default::default(),
            port_addresses: (None, None),
            message_source: None,
            message_source_port: None,
            seen_leader: None,
            events: VecDeque::new(),
            event_sequence: 0,
            announced: VecDeque::new(),
            announces_sent: 0,
            no_sync: 0,
            path_delay_changes: 0,
            lesser_heard: None,
            twin_heard: VecDeque::new(),
            clash: false,
            guard: ServeGuard::default(),
            held: false,
            clashes_cleared: 0,
            renewed: false,
            forged_announces: 0,
            seed: mix(own_time.ptp_ref as u64 ^ config.sequence_seed),
            listen_until: None,
            quiet_until: None,
            next_announce: 0,
            next_sync: 0,
            announce_sequence: first_sequence(&own_time, config.sequence_seed),
            sync_sequence: 0,
            late_sync_stamps: 0,
            late_unsaid: (0, 0),
            late_said_at: None,
            refused: Vec::new(),
            refused_said: VecDeque::new(),
            worse_in_a_row: None,
            unlisted_in_a_row: None,
            naming_us_in_a_row: None,
            step_hold: None,
            step_accepted: false,
            given_grandmaster: None,
            leader_announces_withheld: 0,
            led: None,
        }
    }

    /// Checks an Announce that carries this clock's identity.
    /// - One whose number and content match one it sent lately is its own,
    ///   heard back through multicast loopback, however many copies arrive.
    ///   Content is compared without the flags and the correction field,
    ///   which a transparent clock or a bridge may change on the way.
    /// - One whose number it sent longer ago (see [`STALE_SEQUENCES`]) is a
    ///   late copy of its own, and ignored.
    /// - Any other (a number it never sent, or different content under one
    ///   it sent lately) is a sign of another clock with the same identity;
    ///   [`CLASH_EVIDENCE`] of them within [`CLASH_WINDOW_NS`] make a clash.
    ///   Unless this clock drew its identity at random after an earlier one:
    ///   nobody else can have that (one chance in 2^40), so it is forged,
    ///   dropped as IEEE 1588-2019 9.3.2.5 a) drops what this port sent,
    ///   and counted.
    fn heard_own_identity(&mut self, buf: &[u8], sequence: u16, now_ns: i64) {
        let hash = announce_hash(buf);
        match self.announced.iter().find(|(sent, _)| *sent == sequence) {
            Some(&(_, sent_hash)) if sent_hash == hash => return,
            Some(_) => {}
            None => {
                let back = self.announce_sequence.wrapping_sub(sequence) as u64;
                if back < self.announces_sent.min(STALE_SEQUENCES) {
                    return;
                }
            }
        }
        if self.renewed {
            self.forged_announces += 1;
            return;
        }
        self.twin_heard.push_back(now_ns);
        // Only whether CLASH_EVIDENCE arrived within the window, and when
        // the last did, is ever asked: the newest CLASH_EVIDENCE say both.
        // Keeping more would let a flood of forged Announces grow this
        // without bound (as many as arrive in 4 s).
        while self.twin_heard.len() > CLASH_EVIDENCE
            || self
                .twin_heard
                .front()
                .is_some_and(|&t| now_ns.saturating_sub(t) > CLASH_WINDOW_NS)
        {
            self.twin_heard.pop_front();
        }
        if !self.clash && self.twin_heard.len() >= CLASH_EVIDENCE {
            // With an allow-list the network goes by identities it was
            // told: every other clock's list would refuse a new one, and
            // each would then lead beside this one.
            if self.config.renew_identity
                && self.config.allowed_grandmasters.is_none()
                && self.renew_identity(now_ns)
            {
                return;
            }
            self.clash = true;
            self.push(now_ns, PtpEvent::NotServing(NotServing::IdentityClash));
        }
    }

    /// Takes a new identity after a clash: an ELI on the same
    /// Administrator CID as the one given up (3A-A3-F8 if that was none),
    /// with 40 bits from the system's random source, so twins part and a
    /// forger cannot foresee it; then listens again before serving. Not
    /// done (`false`) when the system gives no random bits.
    fn renew_identity(&mut self, now_ns: i64) -> bool {
        use anyway_conformance::identity::{from_random, AdministratorCid};
        let Some(bits) = crate::identity_claim::system_random() else {
            return false;
        };
        let from = self.config.identity.clock;
        let cid = AdministratorCid::from_octets([from.0[0], from.0[1], from.0[2]])
            .unwrap_or(AdministratorCid::Cid3aa3f8);
        let to = ClockIdentity(from_random(cid, bits).0);
        self.config.identity.clock = to;
        self.follower.set_identity(self.config.identity);
        if let Some(grantor) = self.grantor.as_mut() {
            grantor.set_identity(self.config.identity);
        }
        self.peer_delay.set_identity(self.config.identity);
        self.renewed = true;
        self.twin_heard.clear();
        self.announced.clear();
        if self.role == Role::Leader {
            self.role = Role::Listening;
        }
        self.listen_until = Some(now_ns.saturating_add(self.listen_ns()));
        self.push(now_ns, PtpEvent::IdentityRenewed { from, to });
        true
    }

    /// [`ClockConfig::listen_ns`], with a random part of its own each time.
    fn listen_ns(&self) -> i64 {
        self.config.listen_ns(mix(self.seed
            ^ LISTEN_DRAW
            ^ (self.resumes << 32)
            ^ self.clashes_cleared))
    }

    /// Whether a sign of a twin arrived within [`CLASH_CLEAR_NS`].
    fn twin_heard_lately(&self, now_ns: i64) -> bool {
        self.twin_heard
            .back()
            .is_some_and(|&t| now_ns.saturating_sub(t) <= CLASH_CLEAR_NS)
    }

    /// Ends a clash once the twin has been silent for [`CLASH_CLEAR_NS`],
    /// and has the clock listen again, for longer by a wait of its own.
    fn clear_clash(&mut self, now_ns: i64) {
        if !self.clash || self.twin_heard_lately(now_ns) {
            return;
        }
        self.clash = false;
        self.twin_heard.clear();
        self.clashes_cleared += 1;
        let steps = mix(self.seed ^ self.clashes_cleared) % CLASH_BACKOFF_STEPS;
        self.listen_until = Some(now_ns + self.listen_ns() + steps as i64 * ANNOUNCE_INTERVAL_NS);
    }

    /// Whether `announce`, sent by `sender`, is better than this clock's
    /// own data set D0, by the data set comparison of IEEE 1588-2019 9.3.4
    /// (Figures 34 and 35), as 9.3.3 compares D0 with Ebest. D0's sender
    /// and receiver are this clock with port number 0 (9.3.4, Table 29).
    ///
    /// One naming this clock as grandmaster is never better: it can only
    /// say what this clock itself says, relayed, or be forged, and Figure
    /// 35 alone would prefer it at equal steps from a lower port. Such an
    /// Announce does not come this far when heard
    /// ([`OrdinaryClock::named_as_grandmaster`]).
    fn better_than_own(&self, announce: &Announce, sender: PortIdentity) -> bool {
        if announce.grandmaster == self.config.identity.clock {
            return false;
        }
        let own = self.own_announce();
        let me = PortIdentity {
            clock: self.config.identity.clock,
            port: 0,
        };
        matches!(
            crate::follower::compare_data_sets(
                crate::follower::DataSet {
                    announce: &own,
                    sender: me,
                    receiver: me,
                },
                crate::follower::DataSet {
                    announce,
                    sender,
                    receiver: me,
                },
            ),
            crate::follower::Comparison::BBetter | crate::follower::Comparison::BBetterByTopology
        )
    }

    /// How this clock describes itself to the network.
    fn own_announce(&self) -> Announce {
        Announce {
            origin_ns: 0,
            utc_offset: self
                .carried_utc
                .map_or(self.config.utc_offset, |carried| carried.offset),
            priority1: self.config.priority1,
            clock_class: self.config.quality.clock_class,
            clock_accuracy: announce_for_tests()
                .map_or(self.config.quality.clock_accuracy, |(_, accuracy)| accuracy),
            variance: self.quality().offset_scaled_log_variance,
            priority2: self.config.priority2,
            grandmaster: self.config.identity.clock,
            steps_removed: 0,
            time_source: self.config.quality.time_source,
        }
    }

    /// The quality this clock announces now: the one configured, with,
    /// when that leaves the variance not computed (0xFFFF), the one
    /// measured against a better clock it followed (see
    /// [`crate::steadiness`] and [`ClockStatus::steadiness`]).
    ///
    /// A clock that only follows ([`ClockConfig::leader_capable`] false,
    /// as under `--no-serve` or a follow-only profile) announces nothing,
    /// and its clockClass is 255 whatever was configured (IEEE 1588-2008
    /// 7.6.2.4, Table 5; 1588-2019 7.6.2.5, Table 4): so its
    /// DEFAULT_DATA_SET, its PARENT_DATA_SET while it follows no one, and
    /// [`ClockStatus::quality`] say.
    pub fn quality(&self) -> ClockQuality {
        let mut quality = self.config.quality;
        if quality.offset_scaled_log_variance == crate::steadiness::NOT_COMPUTED {
            quality.offset_scaled_log_variance = self.reported_variance.value();
        }
        if !self.config.leader_capable {
            quality.clock_class = CLASS_FOLLOW_ONLY;
        }
        quality
    }

    /// While locked to a leader better than this clock on everything the
    /// best timeTransmitter clock algorithm compares before the variance
    /// (priority1, clockClass, clockAccuracy: a suitable reference, IEEE
    /// 1588-2019 7.6.3.5), takes the steadiness measured against it as
    /// this clock's own. Measured against a peer it says as much about
    /// the peer, so it is not taken; against a worse clock neither. The
    /// last value taken is kept while following a peer and while serving,
    /// and is what the Announce states from then on.
    fn measure_steadiness(&mut self) {
        if self.role != Role::Follower || !self.follower.locked() {
            return;
        }
        let Some(leader) = self.follower.status().announce else {
            return;
        };
        let own = self.own_announce();
        // A clock that cannot serve ranks behind every leader, whatever its
        // priority1 says.
        let better = !self.config.leader_capable
            || (leader.priority1, leader.clock_class, leader.clock_accuracy)
                < (own.priority1, own.clock_class, own.clock_accuracy);
        if !better {
            return;
        }
        if let Some(receive) = self.follower.variance_s2() {
            self.stated_with_stamps = self.departures.any_stamped().then_some(receive);
            let stated = crate::steadiness::stated_variance(receive, self.departures.variance_s2());
            self.steadiness = Some((stated, leader.grandmaster));
            self.reported_variance.update(stated);
        }
    }

    /// Notes how exactly a send was stamped: the length of its call, or 0
    /// for one the kernel stamped.
    ///
    /// The variance measured earlier stands while this clock serves, so
    /// that leaders do not change places over noise. One exception: it was
    /// measured with the kernel's stamps, and now every send remembered was
    /// timed by its call alone. The figure stated is then no longer true,
    /// and is stated again, once, with the calls' own error.
    fn departure_took(&mut self, took_ns: i64) {
        self.departures.sent(took_ns);
        if !self.departures.none_stamped() {
            return;
        }
        if let (Some(receive), Some((_, against))) =
            (self.stated_with_stamps.take(), self.steadiness)
        {
            let stated = crate::steadiness::stated_variance(receive, self.departures.variance_s2());
            self.steadiness = Some((stated, against));
            self.reported_variance.update(stated);
        }
    }

    fn header(&self, message_type: u8, flags: u16, sequence_id: u16, log_interval: i8) -> Header {
        Header {
            message_type,
            domain: self.config.domain,
            flags,
            correction: 0,
            source: self.config.identity,
            sequence_id,
            log_interval,
        }
    }

    /// The port's IPv4 address and hardware address, as CLOCK_DESCRIPTION
    /// gives them (IEEE 1588-2019 15.5.3.1.2.4 and 15.5.3.1.2.5).
    pub(crate) fn set_port_addresses(&mut self, address: Ipv4Addr, hardware: Option<[u8; 6]>) {
        self.port_addresses = (Some(address), hardware);
    }

    /// Whether an answer may go to `from` by unicast: an address of one
    /// host, never a group, the limited broadcast, 0.0.0.0 or loopback (a
    /// forged source would otherwise turn one request into an answer to
    /// every clock; SMPTE ER 1009:2023 5.8, 5.9). On a loopback port, as in
    /// tests, loopback and 0.0.0.0 (linuxptp's `pmc` sends from it there)
    /// are this host and are allowed.
    fn may_answer_management_to(&self, from: Ipv4Addr) -> bool {
        if from.is_multicast() || from.is_broadcast() {
            return false;
        }
        // Following by address, its sockets reach beyond the link: only a
        // clock of the table or a neighbour is answered.
        if self
            .unicast
            .as_ref()
            .is_some_and(|unicast| !unicast.may_answer(from))
        {
            return false;
        }
        let loopback_port = self.port_addresses.0.is_some_and(|a| a.is_loopback());
        loopback_port || !(from.is_unspecified() || from.is_loopback())
    }

    /// The answer to a management message, if one is due
    /// ([`crate::ptp_management`]).
    fn answer_management(&mut self, buf: &[u8], now_ns: i64) -> Vec<Transmit> {
        if !self.config.answers_management {
            self.management.counts.received += 1;
            self.management.counts.ignored += 1;
            return Vec::new();
        }
        let source = self.message_source;
        if self.unicast.is_some() && source.is_none() {
            self.management.counts.received += 1;
            self.management.counts.ignored += 1;
            return Vec::new();
        }
        // From UDP port 0 an answer cannot be sent back (IEEE 1588-2008
        // D.2, 2019 C.2: it goes to the request's source port): ignored,
        // and no rate is taken for it.
        if source.is_some_and(|from| !self.may_answer_management_to(from))
            || self.message_source_port == Some(0)
        {
            self.management.counts.received += 1;
            self.management.counts.ignored += 1;
            return Vec::new();
        }
        let own = self.config.identity;
        let mut limit = std::mem::take(&mut self.management);
        let reply = crate::ptp_management::answer(buf, own, &mut limit, source, now_ns, || {
            self.data_sets(now_ns)
        });
        self.management = limit;
        reply
            .map(|bytes| Transmit {
                port: Port::General,
                bytes: with_minor_version(bytes, self.config.ptp_minor_version),
                report: None,
                group: Group::Primary,
                to: None,
            })
            .into_iter()
            .collect()
    }

    /// The answer to a management message `buf` of a program on this computer
    /// ([`crate::ptp_management::answer_here`]). It is not counted in the
    /// status, which tells of the network.
    pub(crate) fn answer_here(&self, buf: &[u8], held: bool, now_ns: i64) -> Option<Vec<u8>> {
        crate::ptp_management::answer_here(buf, self.config.identity, held, || {
            self.data_sets(now_ns)
        })
        .map(|bytes| with_minor_version(bytes, self.config.ptp_minor_version))
    }

    /// This clock's data sets as management gives them (IEEE 1588-2019
    /// clause 8; 15.5.3).
    fn data_sets(&self, now_ns: i64) -> crate::ptp_management::DataSets {
        use crate::ptp_management::{DataSets, Description};
        use ptp::management::{
            port_state, time_interval, CurrentDs, DefaultDs, ParentDs, PortDs, TimePropertiesDs,
            AES67_PROFILE, DEFAULT_E2E_PROFILE, DEFAULT_P2P_PROFILE, ST2059_2_PROFILE,
        };
        let quality = self.quality();
        // As the clock is now: a follow-only clock's class is 255.
        let own = Announce {
            clock_class: quality.clock_class,
            ..self.own_announce()
        };
        let followed = match self.role {
            Role::Follower => self.follower.leader_announce(),
            _ => None,
        };
        let status = self.follower.status();
        let (parent, gm, flags) = match followed {
            Some((port, announce, flags)) => (port, announce, flags),
            None => (self.config.identity, own, self.announce_flags(now_ns)),
        };
        let current = match followed {
            Some((_, announce, _)) => CurrentDs {
                steps_removed: announce.steps_removed.saturating_add(1),
                offset_from_master: time_interval(self.follower.last_offset_ns().unwrap_or(0)),
                mean_path_delay: time_interval(status.path_delay_ns.unwrap_or(0)),
            },
            None => CurrentDs {
                steps_removed: 0,
                offset_from_master: 0,
                mean_path_delay: 0,
            },
        };
        let state = match self.role {
            Role::Leader => port_state::MASTER,
            Role::Follower if self.follower.locked() => port_state::SLAVE,
            Role::Follower => port_state::UNCALIBRATED,
            Role::Listening => port_state::LISTENING,
        };
        DataSets {
            default: DefaultDs {
                // Every Sync sent is two-step.
                two_step: true,
                slave_only: !self.config.leader_capable,
                number_ports: 1,
                priority1: self.config.priority1,
                clock_class: quality.clock_class,
                clock_accuracy: quality.clock_accuracy,
                variance: quality.offset_scaled_log_variance,
                priority2: self.config.priority2,
                identity: self.config.identity.clock,
                domain: self.config.domain,
            },
            current,
            parent: ParentDs {
                parent,
                parent_stats: false,
                observed_variance: 0xffff,
                observed_rate: 0x7fff_ffff,
                grandmaster_priority1: gm.priority1,
                grandmaster_class: gm.clock_class,
                grandmaster_accuracy: gm.clock_accuracy,
                grandmaster_variance: gm.variance,
                grandmaster_priority2: gm.priority2,
                grandmaster: gm.grandmaster,
            },
            time_properties: TimePropertiesDs {
                utc_offset: gm.utc_offset,
                flags: (flags & 0x3f) as u8,
                time_source: gm.time_source,
            },
            port: PortDs {
                identity: self.config.identity,
                state,
                log_min_delay_req_interval: self.config.log_min_delay_req_interval(),
                // portDS.meanLinkDelay: the peer delay measured, 0 with
                // request-response (8.2.15.3.3). While none is kept (held
                // after a second responder, or a new peer not measured
                // yet) the one the follower still uses.
                mean_link_delay: match self.peer_delay.mechanism() {
                    DelayMechanism::P2P => time_interval(
                        self.peer_delay
                            .link_delay_ns()
                            .or(status.path_delay_ns)
                            .unwrap_or(0),
                    ),
                    _ => 0,
                },
                log_announce_interval: self.announce_log_interval(),
                announce_receipt_timeout: self.config.announce_receipt_timeout(),
                log_sync_interval: self.config.log_sync_interval(),
                delay_mechanism: self.peer_delay.mechanism().code(),
                log_min_pdelay_req_interval: self.peer_delay.log_interval(),
                version: 2,
            },
            description: Description {
                physical_address: self.port_addresses.1.map_or(Vec::new(), |mac| mac.to_vec()),
                protocol_address: self.port_addresses.0,
                product_description: format!(
                    "Anyway Audio;Anyway Stream;{}",
                    self.config.identity.clock
                ),
                profile: match self.config.profile {
                    PtpProfile::St2059_2 => ST2059_2_PROFILE,
                    // The edition spoken names the profile: 2019's
                    // identifiers (I.3.1, I.4.1) in PTP 2.1, 2008's
                    // (J.3.1, J.4.1) in 2.0.
                    PtpProfile::Ieee1588E2E if self.config.ptp_minor_version >= 1 => {
                        PROFILE_1588_2019_E2E
                    }
                    PtpProfile::Ieee1588P2P if self.config.ptp_minor_version >= 1 => {
                        PROFILE_1588_2019_P2P
                    }
                    PtpProfile::Ieee1588E2E => DEFAULT_E2E_PROFILE,
                    PtpProfile::Ieee1588P2P => DEFAULT_P2P_PROFILE,
                    _ => AES67_PROFILE,
                },
            },
        }
    }

    /// logAnnounceInterval this clock states and sends at: 0 (1 s) by
    /// default, 1 (2 s) under [`PtpProfile::Aes67Defaults`] (AES67-2018
    /// A.2.2).
    fn announce_log_interval(&self) -> i8 {
        self.config.log_announce_interval()
    }

    /// [`ptp::write`], with this clock's minorVersionPTP
    /// ([`ClockConfig::ptp_minor_version`]).
    fn write(&self, header: &Header, message: &Message) -> Option<Vec<u8>> {
        ptp::write(header, message)
            .map(|bytes| with_minor_version(bytes, self.config.ptp_minor_version))
    }

    /// As [`OrdinaryClock::handle_message`], with the address the message
    /// came from when known: Delay_Reqs answered while serving are then
    /// limited by that address too, not only by the port identity the
    /// message gives.
    pub fn handle_message_from(
        &mut self,
        buf: &[u8],
        rx_local_ns: i64,
        source: Option<Ipv4Addr>,
    ) -> Vec<Transmit> {
        self.message_source = source;
        let out = self.handle_message(buf, rx_local_ns);
        self.message_source = None;
        out
    }

    /// As [`OrdinaryClock::handle_message_from`], with the sender's UDP
    /// port too: a management request from port 0, which no answer can
    /// reach, is counted ignored.
    pub(crate) fn handle_datagram_from(
        &mut self,
        buf: &[u8],
        rx_local_ns: i64,
        source: Option<std::net::SocketAddrV4>,
    ) -> Vec<Transmit> {
        self.message_source_port = source.map(|from| from.port());
        let out = self.handle_message_from(buf, rx_local_ns, source.map(|from| *from.ip()));
        self.message_source_port = None;
        out
    }

    /// Feeds one message from either port, with its arrival time. Returns
    /// anything to send in reply.
    pub fn handle_message(&mut self, buf: &[u8], rx_local_ns: i64) -> Vec<Transmit> {
        let Ok((mut header, message)) = ptp::parse(buf) else {
            return Vec::new();
        };
        if header.domain != self.config.domain || crate::follower::not_for_us(buf, &header) {
            return Vec::new();
        }
        let granted;
        let buf = if self.unicast.is_some() && header.message_type != ptp::MANAGEMENT {
            match self.heard_by_address(buf, &header, rx_local_ns) {
                Ok(bytes) => {
                    granted = bytes;
                    header.log_interval = granted[33] as i8;
                    &granted[..]
                }
                Err(replies) => {
                    self.update_role(rx_local_ns);
                    return replies;
                }
            }
        } else {
            buf
        };
        if self.for_the_led_network(buf, &header, &message, rx_local_ns) {
            self.update_role(rx_local_ns);
            return Vec::new();
        }
        if let (true, Message::Announce(_)) =
            (header.source.clock == self.config.identity.clock, &message)
        {
            self.heard_own_identity(buf, header.sequence_id, rx_local_ns);
            self.update_role(rx_local_ns);
            return Vec::new();
        }
        if header.source == self.config.identity {
            return Vec::new();
        }
        if header.message_type == ptp::MANAGEMENT {
            return self.answer_management(buf, rx_local_ns);
        }
        if header.message_type == ptp::SIGNALING && self.grantor.is_some() {
            if self.quiet() {
                return Vec::new();
            }
            return self.asked_by_address(buf, rx_local_ns);
        }
        let mut out = Vec::new();
        match message {
            Message::Announce(announce) => {
                let status = self.follower.status();
                let from_leader = status.leader == Some(header.source);
                if announce.grandmaster == self.config.identity.clock {
                    self.named_as_grandmaster(&header, from_leader, rx_local_ns);
                    self.update_role(rx_local_ns);
                    return out;
                }
                if !self.allowed(announce.grandmaster) {
                    if from_leader {
                        self.leader_announces_withheld += 1;
                    }
                    self.refuse(&header, announce, rx_local_ns);
                    // The leader followed, or the one waiting to take
                    // over, naming an unlisted grandmaster: left at the
                    // second such Announce in a row, so that one forged
                    // Announce changes nothing.
                    let waiting = self.follower.candidate_port() == Some(header.source);
                    if (from_leader || waiting)
                        && count_in_a_row(
                            &mut self.unlisted_in_a_row,
                            header.source,
                            header.sequence_id,
                        ) >= ANNOUNCES_IN_A_ROW
                    {
                        self.unlisted_in_a_row = None;
                        if from_leader {
                            self.leave_leader(rx_local_ns);
                        } else {
                            self.follower.forget_candidate();
                        }
                    }
                    self.update_role(rx_local_ns);
                    return out;
                }
                if self
                    .naming_us_in_a_row
                    .is_some_and(|row| row.port == header.source)
                {
                    self.naming_us_in_a_row = None;
                }
                if self
                    .unlisted_in_a_row
                    .is_some_and(|row| row.port == header.source)
                {
                    self.unlisted_in_a_row = None;
                }
                // A clock no better than this one is not worth following;
                // it will hear this clock's announcements and yield.
                let worse = !self.better_than_own(&announce, header.source);
                if !worse || !self.config.leader_capable {
                    self.note_leaders_interval(&header, rx_local_ns);
                }
                // The leader followed, better than this clock until now,
                // announcing worse: only the second such Announce in a row
                // counts, so that one stray or forged one changes nothing
                // (SMPTE ER 1009 5.11).
                let was_better = status
                    .announce
                    .is_some_and(|a| self.better_than_own(&a, header.source));
                if from_leader
                    && worse
                    && was_better
                    && self.config.leader_capable
                    && self.config.election.second_worse
                {
                    let count =
                        count_in_a_row(&mut self.worse_in_a_row, header.source, header.sequence_id);
                    if count < ANNOUNCES_IN_A_ROW {
                        self.leader_announces_withheld += 1;
                        self.update_role(rx_local_ns);
                        return out;
                    }
                    self.worse_in_a_row = None;
                } else if from_leader {
                    self.worse_in_a_row = None;
                }
                // A leader barred for sending no Sync is not waited for.
                let barred = self.follower.barred(header.source, rx_local_ns);
                if self.config.leader_capable && worse {
                    self.lesser_heard = Some((announce, rx_local_ns));
                    // A clock that announced better and now announces worse
                    // (lowered while it runs) holds this one back no longer.
                    self.guard.forget_port(header.source);
                    // The leader followed now announces worse than this
                    // clock: take the role over carrying its time, as soon
                    // as locked, rather than drop it at the receipt
                    // time-out and serve an unrelated time.
                    if self.follower.status().leader == Some(header.source) {
                        self.rejoining = true;
                    }
                }
                if self.config.leader_capable && !worse && !barred {
                    self.guard
                        .heard(header.source, &announce, header.log_interval, rx_local_ns);
                }
                // Back from a sleep, a clock follows whoever serves, worse
                // or not, to take the role back without a step.
                if !(self.config.leader_capable && worse) || self.rejoining {
                    self.follower.handle_message(buf, rx_local_ns);
                } else if from_leader {
                    self.leader_announces_withheld += 1;
                }
            }
            // A P2P port answers no Delay_Req, serving or not: the
            // request-response mechanism is not its (8.2.15.4.4; one
            // mechanism a link, J.3.3, J.4.3 notes).
            Message::DelayReq { .. } if self.peer_delay.mechanism() != DelayMechanism::E2E => {
                self.peer_delay.other_mechanism();
            }
            Message::PdelayReq { .. } => {
                // On the timescale this clock gives (11.4.1: an ordinary
                // clock's domain's), or its own while it gives none.
                let timescale = self.clock().unwrap_or(self.own_time);
                if let Some((bytes, sequence)) =
                    self.peer_delay.answer(&header, rx_local_ns, timescale)
                {
                    out.push(Transmit {
                        port: Port::Event,
                        bytes: with_minor_version(bytes, self.config.ptp_minor_version),
                        report: Some(Sent::PdelayResp(sequence)),
                        group: Group::PeerDelay,
                        to: None,
                    });
                }
            }
            Message::PdelayResp {
                request_receipt_ns,
                requesting,
            } => {
                self.peer_delay
                    .handle_resp(&header, request_receipt_ns, requesting, rx_local_ns);
                self.take_link_delay();
            }
            Message::PdelayRespFollowUp {
                response_origin_ns,
                requesting,
            } => {
                self.peer_delay.handle_follow_up(
                    &header,
                    response_origin_ns,
                    requesting,
                    rx_local_ns,
                );
                self.take_link_delay();
            }
            Message::DelayReq { .. } if self.quiet() => {}
            Message::DelayReq { .. } if self.answers_client(&header, rx_local_ns, &mut out) => {}
            Message::DelayReq { .. }
                if self.role == Role::Leader
                    && !self
                        .delay_reqs
                        .admit(header.source, self.message_source, rx_local_ns) => {}
            Message::DelayReq { .. } if self.role == Role::Leader => {
                let mut reply = self.header(
                    ptp::DELAY_RESP,
                    0,
                    header.sequence_id,
                    self.config.log_min_delay_req_interval(),
                );
                reply.correction = header.correction;
                let message = Message::DelayResp {
                    receive_ns: self.own_time.ptp_ns(rx_local_ns),
                    requesting: header.source,
                };
                if let Some(bytes) = self.write(&reply, &message) {
                    out.push(Transmit {
                        port: Port::General,
                        bytes,
                        report: None,
                        group: Group::Primary,
                        to: None,
                    });
                }
            }
            _ => self.follower.handle_message(buf, rx_local_ns),
        }
        self.update_role(rx_local_ns);
        out
    }

    /// Why no port of this clock can lead another network, if so.
    pub(crate) fn why_it_cannot_lead(&self) -> Option<&'static str> {
        if self.unicast.is_some() || self.grantor.is_some() {
            return Some(
                "a clock that follows or serves by address gives no other network its time",
            );
        }
        (self.config.profile == PtpProfile::St2059_2)
            .then_some("under the ST 2059-2 profile this clock only follows")
    }

    /// The port's address, as given to it.
    pub(crate) fn port_address(&self) -> Option<Ipv4Addr> {
        self.port_addresses.0
    }

    /// minorVersionPTP of what it sends.
    pub(crate) fn ptp_minor_version(&self) -> u8 {
        self.config.ptp_minor_version
    }

    /// Ports of this clock lead other networks from now on, with path trace or
    /// without; or none does any more.
    pub(crate) fn set_leads(&mut self, path_trace: Option<bool>) {
        self.led = path_trace.map(|path_trace| {
            let mut led = self.led.take().unwrap_or_default();
            led.path_trace = path_trace;
            led
        });
    }

    /// For tests: see [`OrdinaryClock::set_leads`].
    #[cfg(feature = "test-hooks")]
    pub(crate) fn leads(&self) -> bool {
        self.led.is_some()
    }

    /// While a port of this clock leads another network: whether `message` is
    /// that port's, or an Announce that has come through this clock (IEEE
    /// 1588-2019 16.2.3), and so not for the follower. Notes the path of any
    /// other Announce.
    fn for_the_led_network(
        &mut self,
        buf: &[u8],
        header: &Header,
        message: &Message,
        now_ns: i64,
    ) -> bool {
        let own = self.config.identity;
        let (Some(led), Message::Announce(_)) = (self.led.as_mut(), message) else {
            return false;
        };
        if header.source.clock == own.clock {
            if header.source.port == own.port {
                return false;
            }
            // Its own port, not a twin: both cables are in one network.
            let number = header.source.port;
            let known = led.own_ports.iter().position(|port| port.number == number);
            let before = known.and_then(|at| led.own_ports.remove(at));
            let twice = before
                .as_ref()
                .is_some_and(|before| now_ns - before.last_ns <= CLASH_WINDOW_NS);
            if led.own_ports.len() >= OWN_PORTS_KEPT {
                led.own_ports.pop_front();
            }
            led.own_ports.push_back(OwnPort {
                number,
                last_ns: now_ns,
                twice_ns: if twice {
                    Some(now_ns)
                } else {
                    before.and_then(|before| before.twice_ns)
                },
            });
            return true;
        }
        if !led.path_trace || !Path::passed(buf, own.clock) {
            // A list that cannot be read is none: the steps guard then.
            let path = Path::of(buf).unwrap_or_default();
            led.paths.retain(|(port, _)| *port != header.source);
            if led.paths.len() >= PATHS_KEPT {
                // Not the leader's, however many others come.
                let leader = self.follower.status().leader;
                let oldest = led.paths.iter().position(|(port, _)| Some(*port) != leader);
                led.paths.remove(oldest.unwrap_or(0));
            }
            led.paths.push_back((header.source, path));
            return false;
        }
        let from_leader = self.follower.status().leader == Some(header.source);
        if from_leader {
            led.circle_ns = Some(now_ns);
        }
        self.named_as_grandmaster(header, from_leader, now_ns);
        true
    }

    /// What a port that leads another network goes by: the time, whose it is
    /// and how good it is, in one go.
    pub(crate) fn home_word(&self, now_ns: i64) -> HomeWord {
        let status = self.follower.status();
        let led = self.led.as_deref();
        let (sync_ns, sync_every_ns) = self.follower.leader_sync().unwrap_or((now_ns, 0));
        let leader = self
            .follower
            .leader_announce()
            .filter(|_| self.role == Role::Follower)
            .map(|(port, announce, flags)| HomeLeader {
                port,
                announce,
                flags,
                path: led
                    .and_then(|led| led.paths.iter().find(|(from, _)| *from == port))
                    .map(|(_, path)| path.clone())
                    .unwrap_or_default(),
                sync_ns,
                patience_ns: if self.follower.another_announces(now_ns) {
                    STANDBY_NS
                } else {
                    // One Sync of the slowest may be lost.
                    DOUBT_NS.max(sync_every_ns * 5 / 2)
                },
            });
        let time = self.clock();
        let slewing = self.slew.map_or(0, |slew| slew.left_ns(now_ns));
        HomeWord {
            number: 0,
            identity: self.config.identity.clock,
            serving: self.role == Role::Leader,
            time,
            drift: match self.follower.clock() {
                Some(followed) if self.role == Role::Follower => followed.drift,
                _ => time.map_or(0.0, |time| time.drift),
            },
            leader,
            own: self.own_announce(),
            own_flags: self.announce_flags(now_ns),
            step_held: self.step_hold.is_some(),
            accepted: led.map_or((0, 0), |led| led.accepted),
            generation: self.generation,
            resumes: self.resumes,
            // Never better than what is stated of it.
            spread_ns: (status.time_error_ns.unwrap_or(0))
                .max(status.jitter_ns as i64)
                .saturating_add(slewing),
            announced: self.announced.back().copied(),
            own_ports: led.map_or_else(Vec::new, |led| {
                let twice = |port: &OwnPort| Some((port.number, port.twice_ns?));
                led.own_ports.iter().filter_map(twice).collect()
            }),
            circle_ns: led.and_then(|led| led.circle_ns),
            returns: 0,
        }
    }

    /// A message to a clock that follows by address: with the interval its
    /// sender granted, when it is one to hear (IEEE 1588-2019 Table 42: a
    /// unicast message states none); otherwise what it is answered with.
    fn heard_by_address(
        &mut self,
        buf: &[u8],
        header: &Header,
        now_ns: i64,
    ) -> Result<Vec<u8>, Vec<Transmit>> {
        let from = self.message_source.map(std::net::IpAddr::V4);
        let Some(unicast) = self.unicast.as_mut() else {
            return Err(Vec::new());
        };
        if let Ok(message) = ptp::signaling::parse(buf) {
            let answer = unicast.signaling(&message, from, now_ns);
            if let Some(port) = answer.withdrew {
                self.follower.leave_for_another(port, now_ns);
            }
            return Err(answer
                .reply
                .map(|(to, bytes)| self.to_address(Destination::given(to), Port::General, bytes))
                .into_iter()
                .collect());
        }
        match unicast.hear(header, from, now_ns) {
            Some(log) => {
                let mut bytes = buf.to_vec();
                bytes[33] = log as u8;
                Ok(bytes)
            }
            None => Err(Vec::new()),
        }
    }

    /// A message to one address, with this clock's minorVersionPTP and the
    /// unicast flag (IEEE 1588-2019 13.3.2.8).
    fn to_address(&self, to: Destination, port: Port, bytes: Vec<u8>) -> Transmit {
        let mut bytes = with_minor_version(bytes, self.config.ptp_minor_version);
        bytes[6] |= (ptp::FLAG_UNICAST >> 8) as u8;
        Transmit {
            port,
            bytes,
            report: None,
            group: Group::Primary,
            to: Some(to),
        }
    }

    /// What the follower is doing, for the requester.
    fn followed(&self, now_ns: i64) -> ptp_unicast::Followed {
        let status = self.follower.status();
        ptp_unicast::Followed {
            leader: status.leader,
            waiting: self.follower.candidate_port(),
            locked: status.state.has_time(),
            delay_age_ns: self
                .follower
                .has_delay()
                .then(|| self.follower.delay_age_ns(now_ns))
                .flatten(),
            too_long: self.follower.way_too_long(),
        }
    }

    /// As [`OrdinaryClock::poll`] for a clock that follows by address:
    /// what it asks its clocks for, and its Delay_Reqs, which go only to a
    /// clock that granted to answer them.
    fn poll_by_address(&mut self, now_ns: i64) -> Vec<Transmit> {
        let mut out = Vec::new();
        let leader = self.follower.status().leader;
        if let (Some(unicast), Some(leader)) = (self.unicast.as_mut(), leader) {
            self.follower
                .set_delay_contract(unicast.delay_req_log(leader, now_ns));
            if let Some(last) = unicast.delay_sequence(leader, self.follower.delay_sequence()) {
                self.follower.set_delay_sequence(last);
            }
            // Make before break: the better clock takes over once it is
            // known to answer Delay_Reqs too, if there is a time to lose.
            let holds = self.follower.locked()
                && self
                    .follower
                    .candidate_port()
                    .is_some_and(|port| !unicast.passed(port));
            self.follower.hold_candidate(holds);
        }
        let request = self.follower.poll_delay_req(now_ns);
        // The poll may have left that leader for another, which has granted
        // nothing yet: then this request goes nowhere.
        let kept = leader.filter(|_| self.follower.status().leader == leader);
        if let (Some(unicast), Some((bytes, sequence)), Some(leader)) =
            (self.unicast.as_mut(), request, kept)
        {
            if let Some(to) = unicast.delay_req_goes(leader) {
                out.push(Transmit {
                    report: Some(Sent::DelayReq(sequence)),
                    ..self.to_address(Destination::given(to), Port::Event, bytes)
                });
            }
        }
        let followed = self.followed(now_ns);
        let Some(unicast) = self.unicast.as_mut() else {
            return out;
        };
        let due = unicast.poll(now_ns, followed);
        if due.other_way {
            // What was measured is of the other way.
            self.follower.resumed(now_ns);
        }
        if due.waiting_gives_none {
            self.follower.refuse_candidate(now_ns);
        }
        if due.gives_none {
            self.follower.give_up_for_another(now_ns);
        }
        for (to, bytes) in due.general {
            out.push(self.to_address(Destination::given(to), Port::General, bytes));
        }
        for (to, bytes) in due.trials {
            out.push(self.to_address(Destination::given(to), Port::Event, bytes));
        }
        out
    }

    /// A Signaling message to a clock that serves by address.
    fn asked_by_address(&mut self, buf: &[u8], now_ns: i64) -> Vec<Transmit> {
        // Whether it leads is judged as of now, not as of the last poll.
        self.update_role(now_ns);
        let leads = self.role == Role::Leader;
        let from = self.message_source.map(std::net::IpAddr::V4);
        let answer = match (self.grantor.as_mut(), ptp::signaling::parse(buf)) {
            (Some(grantor), Ok(message)) => grantor.signaling(&message, from, leads, now_ns),
            _ => None,
        };
        answer
            .map(|(to, bytes)| self.to_address(to, Port::General, bytes))
            .into_iter()
            .collect()
    }

    /// A Delay_Req of a client whose answers were granted: answered to it
    /// alone, at the rate granted, whatever others ask. `false` when
    /// nothing was granted, for the ways every other Delay_Req is answered.
    fn answers_client(&mut self, header: &Header, rx_ns: i64, out: &mut Vec<Transmit>) -> bool {
        if self.role != Role::Leader {
            return false;
        }
        let from = self.message_source.map(std::net::IpAddr::V4);
        let granted = self
            .grantor
            .as_mut()
            .and_then(|grantor| grantor.delay_req(from, header.source, rx_ns));
        let Some(answered) = granted else {
            return false;
        };
        let Some(to) = answered else {
            return true;
        };
        // No interval is stated by unicast (Table 42): it was granted.
        let mut reply = self.header(ptp::DELAY_RESP, 0, header.sequence_id, NO_INTERVAL);
        reply.correction = header.correction;
        let message = Message::DelayResp {
            receive_ns: self.own_time.ptp_ns(rx_ns),
            requesting: header.source,
        };
        if let Some(bytes) = ptp::write(&reply, &message) {
            out.push(self.to_address(to, Port::General, bytes));
        }
        true
    }

    /// What a clock that serves by address owes its clients at `now_ns`:
    /// each its own Announces and Syncs, with the content of the multicast
    /// ones; and, once it no longer leads, the cancels.
    fn poll_clients(&mut self, now_ns: i64, out: &mut Vec<Transmit>) {
        let leads = self.role == Role::Leader;
        let Some(grantor) = self.grantor.as_mut() else {
            return;
        };
        let (due, cancels) = grantor.poll(leads, now_ns);
        for due in due {
            let (to, port, header, message, report) = match due {
                Due::Announce { to, sequence } => (
                    to,
                    Port::General,
                    self.header(
                        ptp::ANNOUNCE,
                        self.announce_flags(now_ns),
                        sequence,
                        NO_INTERVAL,
                    ),
                    Message::Announce(self.own_announce()),
                    None,
                ),
                Due::Sync {
                    to,
                    client,
                    sequence,
                } => (
                    to,
                    Port::Event,
                    self.header(ptp::SYNC, ptp::FLAG_TWO_STEP, sequence, NO_INTERVAL),
                    Message::Sync { origin_ns: 0 },
                    Some(Sent::UnicastSync { client, sequence }),
                ),
            };
            if let Some(bytes) = ptp::write(&header, &message) {
                out.push(Transmit {
                    report,
                    ..self.to_address(to, port, bytes)
                });
            }
        }
        for (to, bytes) in cancels {
            out.push(self.to_address(to, Port::General, bytes));
        }
    }

    /// What this clock does for clients by address; `None` when it does not
    /// serve so.
    pub fn unicast_serving(&self, now_ns: i64) -> Option<UnicastServing> {
        self.grantor.as_ref().map(|grantor| grantor.status(now_ns))
    }

    /// The state of each clock address, for a clock that follows by
    /// address; `None` for every other.
    pub fn unicast_status(&self, now_ns: i64) -> Option<UnicastStatus> {
        let unicast = self.unicast.as_ref()?;
        Some(unicast.status(now_ns, self.followed(now_ns)))
    }

    /// How far off the time followed is by what the messages show
    /// ([`crate::follower::Follower::seen_error_ns`]).
    pub(crate) fn seen_error_ns(&self) -> Option<i64> {
        self.follower.seen_error_ns()
    }

    /// What a clock's condition is judged by beside its status
    /// ([`crate::ptp_condition`]): whether the time given is still on its way
    /// to the leader's, how old the last path delay is, and the last one
    /// measured if it was too long to use, ns.
    pub(crate) fn way_there(&self, now_ns: i64) -> (bool, Option<i64>, Option<i64>) {
        let slewing = self.slew.is_some_and(|slew| !slew.done(now_ns));
        let following = self.role == Role::Follower;
        let age_ns = self.follower.delay_age_ns(now_ns);
        let refused_ns = self.follower.refused_delay_ns();
        (
            slewing && following,
            age_ns.filter(|_| following),
            refused_ns.filter(|ns| following && *ns > 0),
        )
    }

    /// Gives back what other clocks granted, and withdraws what this one
    /// did: the messages to send before this clock goes away. Nothing is
    /// waited for.
    pub fn leave(&mut self, now_ns: i64) -> Vec<Transmit> {
        let given_back = self.unicast.as_mut().map(|unicast| unicast.leave());
        let withdrawn = self.grantor.as_mut().map(|grantor| grantor.leave(now_ns));
        let given_back = given_back.into_iter().flatten();
        given_back
            .map(|(to, bytes)| (Destination::given(to), bytes))
            .chain(withdrawn.into_iter().flatten())
            .map(|(to, bytes)| self.to_address(to, Port::General, bytes))
            .collect()
    }

    /// The subnets of the interface's addresses (address, netmask), whose
    /// machines may be answered by a clock that follows by address.
    pub(crate) fn set_subnets(&mut self, subnets: Vec<(Ipv4Addr, Ipv4Addr)>) {
        if let Some(unicast) = self.unicast.as_mut() {
            unicast.set_subnets(subnets);
        } else if let Some(grantor) = self.grantor.as_mut() {
            grantor.set_subnets(subnets);
        }
    }

    /// The interface has another address: grants were made to the old one.
    pub(crate) fn address_changed(&mut self, now_ns: i64) {
        if let Some(unicast) = self.unicast.as_mut() {
            unicast.start_again(now_ns);
            // The way is another one too.
            self.follower.resumed(now_ns);
        }
        if let Some(grantor) = self.grantor.as_mut() {
            grantor.forget();
        }
    }

    /// An Announce from another port naming this clock as grandmaster: a
    /// boundary clock that follows it, or a forgery. Never followed, for
    /// the clock would follow itself, whether or not it may serve and
    /// whatever the allow-list. The leader followed, or the one waiting to
    /// take over, saying so is left: at the second in a row, so that one
    /// forged Announce changes nothing (SMPTE ER 1009 5.11), or at the
    /// first where the election acts at the first.
    fn named_as_grandmaster(&mut self, header: &Header, from_leader: bool, now_ns: i64) {
        self.guard.forget_port(header.source);
        if from_leader {
            self.leader_announces_withheld += 1;
        }
        if !from_leader && self.follower.candidate_port() != Some(header.source) {
            return;
        }
        let in_a_row = count_in_a_row(
            &mut self.naming_us_in_a_row,
            header.source,
            header.sequence_id,
        );
        if in_a_row < ANNOUNCES_IN_A_ROW && self.config.election.second_worse {
            return;
        }
        self.naming_us_in_a_row = None;
        if from_leader {
            self.leave_leader(now_ns);
        } else {
            self.follower.forget_candidate();
        }
    }

    /// Hands a link delay the peer delay mechanism measured to the
    /// follower, as its path delay.
    fn take_link_delay(&mut self) {
        // The link delays kept were of another link, or of one not known:
        // the follower's filter goes too, so the next measured is the one
        // used (it goes on with the last until then).
        if self.peer_delay.take_forgotten() {
            self.follower.forget_link_delays();
        }
        if let Some((at, delay)) = self.peer_delay.take_measurement() {
            self.follower.link_delay(at, delay, self.pdelay_stamp_ns);
        }
    }

    /// What the peer delay mechanism has measured and counted.
    pub fn peer_delay(&self) -> PeerDelayStatus {
        self.peer_delay.status()
    }

    /// The port at the other end of the exchange `what` belongs to, when
    /// known: the leader for a Delay_Req, the peer for a Pdelay_Req, the
    /// requester for a Pdelay_Resp; for a host to time it as the other end
    /// times it (in software, when that is another program on this machine).
    pub(crate) fn counterpart(&self, what: Sent) -> Option<PortIdentity> {
        match what {
            Sent::DelayReq(_) => self.follower.status().leader,
            Sent::PdelayReq(_) => self.peer_delay.peer(),
            Sent::PdelayResp(sequence) => self.peer_delay.requester_of(sequence),
            Sent::Sync(_) | Sent::UnicastSync { .. } => None,
        }
    }

    /// Whether this clock times `message`, an event message: a Sync of the
    /// leader it follows, a Delay_Req while it leads, or a peer delay
    /// message on a port that uses them.
    pub(crate) fn times(&self, message: &[u8]) -> bool {
        if message.len() < ptp::HEADER_LEN || message[4] != self.config.domain {
            return false;
        }
        match message[0] & 0x0f {
            ptp::SYNC => self.counterpart(Sent::DelayReq(0)).is_some_and(|leader| {
                message[20..28] == leader.clock.0 && message[28..30] == leader.port.to_be_bytes()
            }),
            ptp::DELAY_REQ => self.serves(),
            _ => self.config.delay_mechanism() == DelayMechanism::P2P,
        }
    }

    fn update_role(&mut self, now_ns: i64) {
        let before = self.role;
        // The listening period runs from the first look, whether or not a
        // leader is followed meanwhile: a clock that follows from the
        // start has listened by the time it loses its leader.
        let listen_ns = self.listen_ns();
        self.listen_until.get_or_insert(now_ns + listen_ns);
        if self
            .lesser_heard
            .is_some_and(|(_, at)| now_ns.saturating_sub(at) > LESSER_HEARD_NS)
        {
            self.lesser_heard = None;
        }
        if self.quiet_until.is_some_and(|until| now_ns >= until) {
            self.quiet_until = None;
        }
        self.clear_clash(now_ns);
        self.forget_refused(now_ns);
        self.finish_rejoining(now_ns);
        self.make_own_leap(now_ns);
        let following = self.follower.status().state != LockState::NoLeader;
        if following {
            self.note_leaders_utc(now_ns);
        } else {
            self.carry_utc_on(now_ns);
        }
        // A better clock heard lately may have just taken over from a
        // leader that went, or be one that announces irregularly: wait for
        // it rather than serve beside it. A clock already serving goes on
        // until a better one qualifies.
        let was_held = self.held;
        self.held = self.config.leader_capable
            && self.config.election.serve_hold
            && !following
            && !self.clash
            && self.role != Role::Leader
            && self.guard.holds(now_ns);
        let role = if following {
            Role::Follower
        } else if !self.config.leader_capable
            || self.clash
            || self.held
            || (self.role != Role::Leader && self.twin_heard_lately(now_ns))
        {
            // Likewise a twin: the one that hears the other first stays
            // quiet.
            Role::Listening
        } else {
            // Set above.
            if self.listen_until.is_some_and(|until| now_ns < until) && !self.quiet() {
                Role::Listening
            } else {
                Role::Leader
            }
        };
        let mut carried_on = false;
        if role != Role::Leader {
            self.quiet_until = None;
        } else if !self.quiet() {
            self.rejoining = false;
        }
        if role == Role::Leader && self.role != Role::Leader {
            // Carry on from the time that was being followed, if any, so
            // nothing downstream sees a jump.
            if let Some(time) = self.followed_time.take() {
                self.own_time = time;
                carried_on = true;
            } else {
                // Its own time: no leader's offset goes with it.
                self.carried_utc = None;
            }
            self.next_announce = now_ns;
            self.next_sync = now_ns;
        }
        self.role = role;
        self.measure_steadiness();
        self.observe(now_ns, before, carried_on);
        if self.held && !was_held {
            self.push(now_ns, PtpEvent::NotServing(NotServing::HeardBetterClock));
        }
    }

    fn push(&mut self, at_local_ns: i64, event: PtpEvent) {
        self.event_sequence += 1;
        if self.events.len() >= EVENTS_KEPT {
            self.events.pop_front();
        }
        self.events.push_back(Timed {
            at_local_ns,
            sequence: self.event_sequence,
            event,
        });
    }

    /// Turns what changed since the last look into events, and decides how
    /// a newly locked time meets the one given before.
    fn observe(&mut self, now_ns: i64, before: Role, carried_on: bool) {
        let status = self.follower.status();
        let leader = status.leader.zip(status.grandmaster);
        if let Some(grandmaster) = self.follower.take_lost() {
            self.push(now_ns, PtpEvent::LeaderLost { grandmaster });
        }
        if let Some((grandmaster, off_by_ns)) = self.follower.take_failed_lock() {
            self.push(
                now_ns,
                PtpEvent::LockFailed {
                    grandmaster,
                    off_by_ns,
                },
            );
        }
        if let Some(leader) = self.follower.take_contested() {
            self.push(now_ns, PtpEvent::LeaderContested { leader });
        }
        if let Some((from_ns, to_ns)) = self.follower.take_path_delay_change() {
            self.path_delay_changes += 1;
            if let Some(grandmaster) = status.grandmaster {
                self.push(
                    now_ns,
                    PtpEvent::PathDelayChanged {
                        grandmaster,
                        from_ns,
                        to_ns,
                    },
                );
            }
        }
        if let Some(no_sync) = self.follower.take_no_sync() {
            if no_sync.barred_ns.is_some() {
                self.guard.forget_port(no_sync.port);
            }
            self.no_sync += 1;
            self.push(
                now_ns,
                PtpEvent::NoSync {
                    grandmaster: no_sync.grandmaster,
                    barred_ns: no_sync.barred_ns,
                },
            );
        }
        if leader != self.seen_leader {
            if let Some((_, grandmaster)) = leader {
                self.lesser_heard = None;
                self.push(now_ns, PtpEvent::Following { grandmaster });
            }
            self.seen_leader = leader;
        }
        if self.role == Role::Leader && before != Role::Leader {
            self.push(now_ns, PtpEvent::Serving { carried_on });
        }

        self.judge_step_hold(now_ns, status.grandmaster);
        if self.slew.is_some_and(|slew| slew.done(now_ns)) || self.clock().is_none() {
            self.slew = None;
        }
        let now_giving = self.clock();
        let mut held = false;
        if let (false, Some(model), Some(given)) = (self.giving, now_giving, self.given) {
            let by_ns = model.ptp_ns(now_ns).saturating_sub(given.ptp_ns(now_ns));
            let following = self.role == Role::Follower;
            // The step guard: the same grandmaster's time moved beyond
            // the limit is held, not followed. Not after a sleep (the
            // local clock stopped, not the leader's), nor once accepted.
            let guarded = self.config.max_step_ns.filter(|_| {
                following
                    && !self.step_on_lock
                    && !self.step_accepted
                    && status.grandmaster.is_some()
                    && status.grandmaster == self.given_grandmaster
            });
            self.step_accepted = false;
            if let (Some(limit), Some(grandmaster)) = (guarded, status.grandmaster) {
                if by_ns.unsigned_abs() > step_limit(limit) {
                    held = true;
                    self.step_hold = Some(StepHold {
                        grandmaster,
                        by_ns,
                        model: ClockModel {
                            local_ref: now_ns,
                            ptp_ref: given.ptp_ns(now_ns),
                            drift: model.drift,
                        },
                    });
                    self.push(now_ns, PtpEvent::StepHeld { grandmaster, by_ns });
                }
            }
            if held {
            } else if self.step_on_lock || by_ns.unsigned_abs() > SLEW_LIMIT_NS as u64 {
                self.generation += 1;
                self.push(now_ns, PtpEvent::TimeStepped { by_ns });
            } else if following && by_ns != 0 {
                // A served time is never slewed: it already continues the
                // time given, so this is only a followed one.
                self.slew = Some(Slew {
                    start_ns: now_ns,
                    by_ns,
                });
                let duration_ns = (by_ns.unsigned_abs() as f64 / SLEW_RATE).round() as i64;
                self.push(now_ns, PtpEvent::Slewing { by_ns, duration_ns });
            }
        }
        if let (false, false, Some(_), Role::Follower) = (held, self.giving, now_giving, self.role)
        {
            if let Some(grandmaster) = status.grandmaster {
                self.push(now_ns, PtpEvent::Locked { grandmaster });
            }
        }
        let now_giving = self.clock();
        if now_giving.is_some() {
            self.given = now_giving;
            self.step_on_lock = false;
            self.given_grandmaster = match self.role {
                Role::Leader => Some(self.config.identity.clock),
                _ => status.grandmaster,
            };
        }
        self.giving = now_giving.is_some();
    }

    /// While a step is held: lets it go when it no longer stands (this
    /// clock no longer follows, the grandmaster changed, the guard was
    /// turned off, or the leader's time came back within the limit), so
    /// that the time followed is joined to the time held as usual: a slew
    /// or a step, said as ever. Otherwise notes how far the leader's time
    /// is now from the time held.
    fn judge_step_hold(&mut self, now_ns: i64, grandmaster: Option<ClockIdentity>) {
        let Some(hold) = self.step_hold.as_mut() else {
            return;
        };
        let off_ns = self
            .follower
            .clock()
            .filter(|_| self.follower.locked())
            .map(|model| {
                model
                    .ptp_ns(now_ns)
                    .saturating_sub(hold.model.ptp_ns(now_ns))
            });
        if let Some(off_ns) = off_ns {
            hold.by_ns = off_ns;
        }
        let release = self.role != Role::Follower
            || grandmaster != Some(hold.grandmaster)
            || self.config.max_step_ns.is_none_or(|limit| {
                off_ns.is_some_and(|off| off.unsigned_abs() <= step_limit(limit))
            });
        if release {
            self.step_hold = None;
            self.giving = false;
        }
    }

    /// Whether Announces naming `grandmaster` may be heard
    /// ([`ClockConfig::allows`]).
    fn allowed(&self, grandmaster: ClockIdentity) -> bool {
        self.config.allows(grandmaster)
    }

    /// Notes an Announce the allow-list refused, and says so when due.
    fn refuse(&mut self, header: &Header, announce: Announce, now_ns: i64) {
        self.forget_refused(now_ns);
        let grandmaster = announce.grandmaster;
        let shown = RefusedGrandmaster {
            grandmaster,
            announce,
            sender: header.source,
            last_heard_ns: now_ns,
        };
        let said_at = match self
            .refused
            .iter()
            .position(|(r, _)| r.grandmaster == grandmaster)
        {
            Some(index) => {
                let (_, said_at) = self.refused.remove(index);
                said_at
            }
            None => {
                if self.refused.len() >= REFUSED_KEPT {
                    // The one heard longest ago goes.
                    let oldest =
                        (0..self.refused.len()).min_by_key(|&i| self.refused[i].0.last_heard_ns);
                    if let Some(oldest) = oldest {
                        self.refused.remove(oldest);
                    }
                }
                i64::MIN
            }
        };
        let due = now_ns.saturating_sub(said_at) >= REFUSED_NS
            && self.refused_said.len() < REFUSED_SAID_PER_MINUTE;
        let said_at = if due {
            self.refused_said.push_back(now_ns);
            self.push(now_ns, PtpEvent::GrandmasterRefused { grandmaster });
            now_ns
        } else {
            said_at
        };
        self.refused.push((shown, said_at));
    }

    /// Forgets refused grandmasters not heard for a minute, and the times
    /// [`PtpEvent::GrandmasterRefused`] was said over a minute ago.
    fn forget_refused(&mut self, now_ns: i64) {
        self.refused
            .retain(|(r, _)| now_ns.saturating_sub(r.last_heard_ns) < REFUSED_NS);
        while self
            .refused_said
            .front()
            .is_some_and(|&at| now_ns.saturating_sub(at) >= REFUSED_NS)
        {
            self.refused_said.pop_front();
        }
    }

    /// Leaves the leader followed (no longer allowed), carrying its time
    /// on should this clock take the role.
    fn leave_leader(&mut self, now_ns: i64) {
        self.note_followed(now_ns);
        self.follower.leave_leader(now_ns);
        self.worse_in_a_row = None;
    }

    /// The allow-list now ([`ClockConfig::allowed_grandmasters`]).
    pub fn allowed_grandmasters(&self) -> Option<AllowedGrandmasters> {
        self.config.allowed_grandmasters
    }

    /// Sets the allow-list ([`ClockConfig::allowed_grandmasters`]) from now
    /// on, without starting over. Clocks heard that it refuses are
    /// forgotten at once (they no longer hold this clock back from
    /// serving); a leader followed that it refuses is left at once, for
    /// the best other listed leader already qualified, if one is (followed
    /// at once, measured afresh), or else this clock serves, carrying the
    /// followed time on if it was locked, once it may (as when a leader is
    /// lost). `None` turns it off: every clock is heard again, and must
    /// qualify again before it is followed.
    pub fn set_allowed_grandmasters(&mut self, list: Option<AllowedGrandmasters>, now_ns: i64) {
        self.config.allowed_grandmasters = list;
        self.unlisted_in_a_row = None;
        let config = self.config;
        self.refused.retain(|(r, _)| !config.allows(r.grandmaster));
        let allowed = move |id: ClockIdentity| config.allows(id);
        self.follower.forget_unlisted(allowed);
        self.guard.forget_unlisted(allowed);
        if self
            .lesser_heard
            .is_some_and(|(heard, _)| !allowed(heard.grandmaster))
        {
            self.lesser_heard = None;
        }
        if self
            .follower
            .status()
            .grandmaster
            .is_some_and(|grandmaster| !allowed(grandmaster))
        {
            self.leave_leader(now_ns);
        }
        self.update_role(now_ns);
    }

    /// Sets the step guard ([`ClockConfig::max_step_ns`]) from now on.
    /// `None` turns it off; a step held is then followed at once, as is
    /// one within a new, larger limit.
    pub fn set_max_step(&mut self, max_step_ns: Option<i64>, now_ns: i64) {
        self.config.max_step_ns = max_step_ns;
        self.update_role(now_ns);
    }

    /// Accepts the step held ([`PtpEvent::StepHeld`]): the leader's time
    /// is followed from now on, joined to the time held as any step is
    /// ([`PtpEvent::TimeStepped`], the generation up by one), at once if
    /// this clock is locked, else when it next is. Does nothing when no
    /// step is held.
    pub fn accept_step(&mut self, now_ns: i64) {
        if let Some(hold) = self.step_hold.take() {
            if let Some(led) = &mut self.led {
                led.accepted = (led.accepted.0 + 1, hold.by_ns);
            }
            self.giving = false;
            self.step_accepted = true;
            self.update_role(now_ns);
        }
    }

    /// The events since `*cursor`, oldest first, and moves `*cursor` past
    /// them. Start a cursor at 0 to read every event still kept. Each
    /// reader keeps its own cursor, so any number of readers see every
    /// event once. Only the last [`EVENTS_KEPT`] are kept: a reader that
    /// falls further behind misses the oldest, which shows as a gap in
    /// [`Timed::sequence`]. A cursor belongs to one clock: numbers from
    /// another `OrdinaryClock`, or from one made anew, do not line up with
    /// it. Never fails.
    pub fn events(&self, cursor: &mut u64) -> Vec<Timed> {
        let out: Vec<Timed> = self
            .events
            .iter()
            .filter(|timed| timed.sequence > *cursor)
            .copied()
            .collect();
        if let Some(last) = out.last() {
            *cursor = last.sequence;
        }
        out
    }

    /// Tells the clock that the machine slept for `slept_ns` and has just
    /// woken, at local time `now_ns`: a [`crate::sleep::SleepWatch`] or
    /// [`crate::sleep::SleepCursor`] said so. The local clock stopped while it slept, so the time given and
    /// the measurements behind it are wrong by about `slept_ns`.
    ///
    /// The clock then:
    /// - drops its follower's measurements and keeps its leader, so it
    ///   gives no time until relocked: 6 of 8 Syncs measured after the
    ///   wake that agree within 1 ms, and a path delay measured after them;
    /// - if serving, stops at once (no Announce, Sync or Follow_Up leaves
    ///   with the old time) and listens again for the full listening
    ///   period, as at start, since another leader may have taken over;
    /// - if it may serve, follows any leader it hears from then on, worse
    ///   than itself or not, until locked. A better one it goes on
    ///   following. From a worse one it takes the role back once it has
    ///   listened, carrying that leader's time on, so nothing on the
    ///   network steps: the worse one yields and meets the same time. The
    ///   order of leaders is the usual one in the end;
    /// - moves its own time, and the followed time it would carry on from,
    ///   on by `slept_ns`. That is served only if no leader is heard while
    ///   it listens: it continues the time served before as if the clock
    ///   had run through the sleep, off by the error in `slept_ns` (the
    ///   kernel's measure of a suspend may come from a clock that counts
    ///   whole seconds) and the clock's drift over the sleep;
    /// - says [`PtpEvent::Resumed`], and treats the next time it gives as
    ///   a step ([`PtpEvent::TimeStepped`], generation up by one).
    ///
    /// Called again before it has a time again (a second sleep), it does
    /// all this again: its time moves on by both sleeps.
    pub fn resumed(&mut self, now_ns: i64, slept_ns: i64) {
        self.follower.resumed(now_ns);
        self.peer_delay.resumed();
        // The local clock stood still, and grants ran out meanwhile.
        if let Some(unicast) = self.unicast.as_mut() {
            unicast.start_again(now_ns);
        }
        if let Some(grantor) = self.grantor.as_mut() {
            grantor.forget();
        }
        self.own_time = moved_on(self.own_time, slept_ns);
        self.followed_time = self.followed_time.map(|time| moved_on(time, slept_ns));
        self.slew = None;
        // A step held is let go: the time held stopped with the local
        // clock, and the next time given is a step whatever its size.
        self.step_hold = None;
        if self.role == Role::Leader {
            self.role = Role::Listening;
        }
        self.listen_until = Some(now_ns.saturating_add(self.listen_ns()));
        self.quiet_until = None;
        self.step_on_lock = true;
        self.rejoining = self.config.leader_capable && self.config.election.follow_first;
        self.resumes += 1;
        self.push(now_ns, PtpEvent::Resumed { slept_ns });
        // Notices that no time is given now, so the next one is compared.
        self.update_role(now_ns);
    }

    /// The link is back after it was gone (see [`crate::link`]): a clock
    /// that serves sends nothing of a serving port for as long as one that
    /// starts listens (IEEE 1588-2019 9.2), since another may lead the
    /// network it comes back to ([`ClockStatus::listening_after_link`]). It
    /// goes on giving its own time to this host meanwhile, so that what is
    /// timed here runs on. A leader it hears is followed (a worse one too
    /// with [`Election::follow_first`], to take the role back from it without
    /// a step); hearing none, it sends again. A clock that does not serve
    /// is not touched. [`PtpService`](crate::ptp_service) calls this.
    pub fn link_came_back(&mut self, now_ns: i64) {
        if self.role != Role::Leader {
            return;
        }
        let until = now_ns.saturating_add(self.listen_ns());
        self.listen_until = Some(until);
        self.quiet_until = Some(until);
        self.rejoining = self.config.election.follow_first;
    }

    /// Whether it serves and sends nothing of it
    /// ([`OrdinaryClock::link_came_back`]).
    fn quiet(&self) -> bool {
        self.quiet_until.is_some()
    }

    /// Notes the time being given while locked, so that taking over
    /// continues it; if a slew is under way it stops where it is.
    fn note_followed(&mut self, now_ns: i64) {
        if let Some(hold) = self.step_hold {
            self.followed_time = Some(ClockModel {
                local_ref: now_ns,
                ptp_ref: hold.model.ptp_ns(now_ns),
                drift: hold.model.drift,
            });
        } else if self.follower.locked() {
            self.followed_time = self.follower.clock().map(|followed| {
                let given = self.slew.map_or(followed, |slew| slew.apply(followed));
                ClockModel {
                    local_ref: now_ns,
                    ptp_ref: given.ptp_ns(now_ns),
                    drift: followed.drift,
                }
            });
        }
    }

    /// After a sleep: once locked to a worse leader and done listening,
    /// stops following it, so that this clock serves its time carried on
    /// ([`PtpEvent::Serving`] with `carried_on`); the worse one yields to
    /// it and meets the same time. A better leader is followed as ever.
    fn finish_rejoining(&mut self, now_ns: i64) {
        if !self.rejoining {
            return;
        }
        let status = self.follower.status();
        let Some(announce) = status.announce else {
            return;
        };
        let worse = status
            .leader
            .is_none_or(|leader| !self.better_than_own(&announce, leader));
        if !worse {
            self.rejoining = false;
            return;
        }
        let listened = self.listen_until.is_some_and(|until| now_ns >= until);
        if listened && self.follower.locked() {
            self.note_followed(now_ns);
            self.follower.forget_leader();
            self.rejoining = false;
        }
    }

    /// The priority1 this clock announces now: [`ClockConfig::priority1`],
    /// or the last [`OrdinaryClock::set_priority1`].
    pub fn priority1(&self) -> u8 {
        self.config.priority1
    }

    /// Announces `priority1` from now on, without starting over: for a
    /// host that pins this clock to lead (or to stand behind the one that
    /// does) while it runs, or unpins it. Says
    /// [`PtpEvent::Priority1Changed`]; the same value again does nothing.
    ///
    /// - **Serving**: the next [`OrdinaryClock::poll`] sends an Announce
    ///   with the new value at once, not at the next interval, so the
    ///   network hears it within one poll. If the change makes a clock it
    ///   hears better than this one, it yields to that clock once it
    ///   qualifies, as to any better clock. A better clock that was following
    ///   this one hears its now worse Announce and takes the role over
    ///   carrying the time on, at the second worse Announce in a row (one
    ///   stray or forged worse Announce changes nothing, SMPTE ER 1009
    ///   5.11) if it is locked, else once it is (following on meanwhile);
    ///   this clock yields once that clock's Announces qualify. No step
    ///   anywhere; both serve the same time for that moment (simulated:
    ///   taken over 1.0 s after the change when locked, at one Announce a
    ///   second; both serving for 1.0 s).
    /// - **Following a leader this now outranks**: it takes the role over
    ///   carrying the followed time on ([`PtpEvent::Serving`] with
    ///   `carried_on`), as a clock back from a sleep does, at the next poll
    ///   if it is locked and has listened, else once it has; the old leader
    ///   hears the better Announce and yields to the same time. No step.
    /// - **Following a leader still better**: it goes on following.
    ///
    /// So a host whose pinned leader comes back while another clock serves
    /// should start it at its automatic priority1, wait for
    /// [`LockState::Locked`] (or for it
    /// to serve, if it hears no one), and only then pin it: it takes the
    /// lead carrying the serving clock's time, and nothing on the network
    /// steps. Pinned from the start, it would lead before locking and step
    /// every follower to its own time.
    ///
    /// Better clocks remembered for holding this clock back from serving
    /// ([`NotServing::HeardBetterClock`]) that it now outranks are
    /// forgotten, and so is the last worse clock heard
    /// ([`ClockStatus::lesser_heard`]) if it is no longer worse. A clock that
    /// only follows ([`ClockConfig::leader_capable`] false) announces
    /// nothing, so this does nothing to it (no event either).
    pub fn set_priority1(&mut self, priority1: u8, now_ns: i64) {
        let from = self.config.priority1;
        if priority1 == from || !self.config.leader_capable {
            return;
        }
        self.config.priority1 = priority1;
        let own = self.own_announce().rank();
        self.guard
            .forget_not_better_than(own, self.config.identity.clock);
        if self
            .lesser_heard
            .is_some_and(|(heard, _)| heard.rank() < own)
        {
            self.lesser_heard = None;
        }
        if priority1 < from && self.config.election.follow_first {
            self.rejoining = true;
        }
        if self.role == Role::Leader {
            self.next_announce = now_ns;
        }
        self.push(
            now_ns,
            PtpEvent::Priority1Changed {
                from,
                to: priority1,
            },
        );
        self.update_role(now_ns);
    }

    /// This clock's port identity now (a new one after
    /// [`PtpEvent::IdentityRenewed`]).
    pub fn identity(&self) -> PortIdentity {
        self.config.identity
    }

    /// The UTC offset announced from now on ([`ClockConfig::utc_offset`]):
    /// for a host that reads its sources again. Another one than before
    /// replaces also the offset kept from a leader whose time this clock
    /// carries on; the same one again does not.
    pub fn set_utc_offset(&mut self, seconds: i16) {
        self.host_utc.get_or_insert(self.config.utc_offset);
        self.set_known_utc_offset(Some(seconds));
    }

    /// The UTC offset the host knows now, from a source that vouches for it
    /// (the kernel's, or a leap second list that has not expired), or `None`
    /// while it knows none: call it as often as the host looks.
    ///
    /// Announced on this clock's own time. While it carries on the time of a
    /// leader it followed, that leader's offset stays, for it is known to go
    /// with that time, until what the host knows changes: a leap second. A
    /// host that knows another than the leader's is said once
    /// ([`PtpEvent::UtcOffsetDisputed`]), and the offset is then not
    /// announced as valid.
    pub fn set_known_utc_offset(&mut self, known: Option<i16>) {
        self.host_knows_utc = known.is_some();
        let Some(seconds) = known else {
            return;
        };
        match self.own_leap {
            // Read before the leap second, or not read again since.
            Some(OwnLeap::Made { before, .. }) if before == seconds => return,
            // The host has made it, this clock being a little behind.
            Some(OwnLeap::Ahead { after, .. }) if after == seconds => self.own_leap = None,
            _ => {}
        }
        if self.host_utc.is_some_and(|was| was != seconds) {
            self.carried_utc = None;
        }
        self.host_utc = Some(seconds);
        self.config.utc_offset = seconds;
    }

    /// The leap second the host knows of for the end of the UTC day now
    /// running, from a source that vouches for it, or `None`. Call it as
    /// often as the host looks. Believed for 30 June and 31 December only.
    /// One no longer said before the host's own midnight is taken back.
    ///
    /// Announced on this clock's own time, from 12 h before that midnight
    /// (IEEE 1588-2019 9.4), while the UTC offset is announced as valid; the
    /// offset changes at the midnight. While this clock carries on the time
    /// of a leader it followed, that leader's word stands.
    pub fn set_known_leap(&mut self, leap: Option<HostLeap>, now_ns: i64) {
        // One whose time has come first: after midnight none is ahead.
        self.make_own_leap(now_ns);
        match (&mut self.own_leap, leap) {
            (Some(OwnLeap::Made { .. }), _) => return,
            // Said again.
            (Some(OwnLeap::Ahead { by, host_at, .. }), Some(leap)) if *by == leap.by => {
                *host_at = now_ns.saturating_add(leap.in_ns);
                return;
            }
            // The host has made it, and this clock's midnight is still to
            // come.
            (Some(OwnLeap::Ahead { host_at, .. }), None)
                if now_ns >= host_at.saturating_sub(LEAP_MADE_NS) =>
            {
                return
            }
            _ => self.own_leap = None,
        }
        let Some(leap) = leap else {
            return;
        };
        let flags = match leap.by {
            1 => FLAG_LEAP61,
            -1 => FLAG_LEAP59,
            _ => return,
        };
        let offset = self.config.utc_offset;
        self.own_leap =
            leap_ahead(flags, offset, self.own_time.ptp_ns(now_ns)).map(|(at_ns, by)| {
                OwnLeap::Ahead {
                    at_ns,
                    by,
                    after: offset.saturating_add(by),
                    host_at: now_ns.saturating_add(leap.in_ns),
                }
            });
    }

    /// Changes the offset at the leap second the host told of.
    fn make_own_leap(&mut self, now_ns: i64) {
        match self.own_leap {
            Some(OwnLeap::Ahead { at_ns, after, .. }) if self.own_time.ptp_ns(now_ns) >= at_ns => {
                let before = self.config.utc_offset;
                self.config.utc_offset = after;
                self.own_leap = Some(OwnLeap::Made {
                    until: now_ns.saturating_add(HOST_LEAP_NS),
                    before,
                });
            }
            Some(OwnLeap::Made { until, .. }) if now_ns >= until => self.own_leap = None,
            _ => {}
        }
    }

    /// Takes the followed leader's UTC offset and the leap second it
    /// announces.
    fn note_leaders_utc(&mut self, now_ns: i64) {
        let Some((_, announce, flags)) = self.follower.leader_announce() else {
            return;
        };
        let valid = flags & FLAG_UTC_OFFSET_VALID != 0;
        self.carried_utc = valid.then(|| CarriedUtc {
            offset: announce.utc_offset,
            // No midnight is known on another timescale, nor before a lock.
            leap: (flags & FLAG_PTP_TIMESCALE != 0)
                .then(|| self.clock().or(self.followed_time))
                .flatten()
                .and_then(|time| leap_ahead(flags, announce.utc_offset, time.ptp_ns(now_ns))),
            host_late_until: None,
            disputed: false,
            doubtful: flags & (FLAG_LEAP59 | FLAG_LEAP61) != 0
                && self
                    .clock()
                    .or(self.followed_time)
                    .is_some_and(|time| no_leap_day(announce.utc_offset, time.ptp_ns(now_ns))),
            said: false,
        });
    }

    /// Applies the leap second a leader announced when its time comes, and
    /// says when the host knows another offset than the leader gave.
    fn carry_utc_on(&mut self, now_ns: i64) {
        let time = match self.role {
            Role::Leader => Some(self.own_time),
            _ => self.followed_time,
        };
        let Some(carried) = self.carried_utc.as_mut() else {
            return;
        };
        if let (Some((at_ns, by)), Some(time)) = (carried.leap, time) {
            if time.ptp_ns(now_ns) >= at_ns {
                carried.offset = carried.offset.saturating_add(by);
                carried.leap = None;
                carried.host_late_until = Some(now_ns.saturating_add(HOST_LEAP_NS));
            }
        }
        if carried.host_late_until.is_some_and(|until| now_ns < until) {
            return;
        }
        let host = self.host_utc.filter(|_| self.host_knows_utc);
        carried.disputed = host.is_some_and(|host| host != carried.offset);
        if carried.said || self.role != Role::Leader {
            return;
        }
        if let (true, Some(host_s)) = (carried.disputed, host) {
            carried.said = true;
            let leaders_s = carried.offset;
            self.push(now_ns, PtpEvent::UtcOffsetDisputed { leaders_s, host_s });
        }
    }

    /// The flags this clock's Announces carry now.
    fn announce_flags(&self, now_ns: i64) -> u16 {
        let own = self.config.announce_flags();
        let Some(carried) = self.carried_utc else {
            let leap = match self.own_leap {
                Some(OwnLeap::Ahead { at_ns, by, .. })
                    if own & FLAG_UTC_OFFSET_VALID != 0
                        && self.own_time.ptp_ns(now_ns)
                            >= at_ns - i64::from(by) * 1_000_000_000 - LEAP_SAID_NS =>
                {
                    if by > 0 {
                        FLAG_LEAP61
                    } else {
                        FLAG_LEAP59
                    }
                }
                _ => 0,
            };
            return own | leap;
        };
        let leap = match carried.leap {
            Some((_, by)) if by > 0 => FLAG_LEAP61,
            Some(_) => FLAG_LEAP59,
            None => 0,
        };
        let disputed = if carried.disputed || carried.doubtful {
            FLAG_UTC_OFFSET_VALID
        } else {
            0
        };
        (own & !disputed) | leap
    }

    /// Without the option of 17.8, says a better leader whose Announce
    /// interval is not this clock's: once for each leader and interval, and
    /// at most once a minute, whatever is heard.
    fn note_leaders_interval(&mut self, header: &Header, now_ns: i64) {
        let own_log = self.config.log_announce_interval();
        let stated = (header.source, header.log_interval);
        if self.config.election.stated_interval
            || header.log_interval == own_log
            // What unicast ones carry (Table 42).
            || header.log_interval == 0x7f
            || self.interval_said.is_some_and(|(said, at)| {
                said == stated || now_ns.saturating_sub(at) < INTERVAL_SAID_NS
            })
        {
            return;
        }
        self.interval_said = Some((stated, now_ns));
        self.push(
            now_ns,
            PtpEvent::AnnounceIntervalDiffers {
                leader: header.source.clock,
                stated_log: header.log_interval,
                own_log,
            },
        );
    }

    /// Whether the Announces from now on state the UTC offset as valid
    /// ([`ClockConfig::utc_offset_valid`]): for a host that asks again
    /// whether its system clock is kept to UTC and its offset is known.
    pub fn set_utc_offset_valid(&mut self, valid: bool) {
        self.config.utc_offset_valid = valid;
    }

    /// Whether it is the grandmaster, serving time
    /// ([`ClockStatus::serving`]).
    pub(crate) fn serves(&self) -> bool {
        self.role == Role::Leader
    }

    /// When [`OrdinaryClock::poll`] next has a message to send, local time,
    /// for a caller that would sleep until then; `None` with none planned.
    /// Time-outs are not in it, so poll a few times a second at least.
    pub fn next_due_ns(&self) -> Option<i64> {
        let sends = self.role == Role::Leader && !self.quiet();
        let own = sends.then(|| self.next_sync.min(self.next_announce));
        [
            own,
            self.follower.delay_req_due_ns(),
            self.peer_delay.request_due_ns(),
            self.unicast
                .as_ref()
                .and_then(|unicast| unicast.next_due_ns()),
            self.grantor
                .as_ref()
                .filter(|_| !self.quiet())
                .and_then(|grantor| grantor.next_due_ns()),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Returns what is due to be sent. Call every few milliseconds.
    pub fn poll(&mut self, now_ns: i64) -> Vec<Transmit> {
        if self.unicast.is_some() {
            let out = self.poll_by_address(now_ns);
            self.note_followed(now_ns);
            self.update_role(now_ns);
            return out;
        }
        let mut out = Vec::new();
        // Also notices a leader that has gone quiet.
        if let Some((bytes, sequence)) = self.follower.poll_delay_req(now_ns) {
            out.push(Transmit {
                port: Port::Event,
                bytes: with_minor_version(bytes, self.config.ptp_minor_version),
                report: Some(Sent::DelayReq(sequence)),
                group: Group::Primary,
                to: None,
            });
        }
        // Independent of the port's state (11.4.1).
        if let Some((bytes, sequence)) = self.peer_delay.poll(now_ns) {
            out.push(Transmit {
                port: Port::Event,
                bytes: with_minor_version(bytes, self.config.ptp_minor_version),
                report: Some(Sent::PdelayReq(sequence)),
                group: Group::PeerDelay,
                to: None,
            });
        }
        // An answer is used once its window is over, here.
        self.take_link_delay();
        self.note_followed(now_ns);
        self.update_role(now_ns);
        if self.role != Role::Leader {
            self.poll_clients(now_ns, &mut out);
            return out;
        }
        if self.quiet() {
            return out;
        }

        if now_ns >= self.next_announce {
            let log = self.announce_log_interval();
            self.next_announce = now_ns + (1_000_000_000i64 << log.clamp(0, 4));
            self.announce_sequence = self.announce_sequence.wrapping_add(1);
            let header = self.header(
                ptp::ANNOUNCE,
                self.announce_flags(now_ns),
                self.announce_sequence,
                log,
            );
            if let Some(bytes) = self.write(&header, &Message::Announce(self.own_announce())) {
                if self.announced.len() >= ANNOUNCES_REMEMBERED {
                    self.announced.pop_front();
                }
                self.announced
                    .push_back((self.announce_sequence, announce_hash(&bytes)));
                self.announces_sent += 1;
                out.push(Transmit {
                    port: Port::General,
                    bytes,
                    report: None,
                    group: Group::Primary,
                    to: None,
                });
            }
        }
        if now_ns >= self.next_sync {
            let log = self.config.log_sync_interval();
            self.next_sync = now_ns + log_interval_ns(log);
            self.sync_sequence = self.sync_sequence.wrapping_add(1);
            // Two-step: the Sync carries no time; the Follow_Up that
            // follows says exactly when it left.
            let header = self.header(ptp::SYNC, ptp::FLAG_TWO_STEP, self.sync_sequence, log);
            if let Some(bytes) = self.write(&header, &Message::Sync { origin_ns: 0 }) {
                out.push(Transmit {
                    port: Port::Event,
                    bytes,
                    report: Some(Sent::Sync(self.sync_sequence)),
                    group: Group::Primary,
                    to: None,
                });
            }
        }
        // After the group's, which are on time whoever is served beside.
        self.poll_clients(now_ns, &mut out);
        out
    }

    /// Reports a message's send, by the local times just before and just
    /// after the call that sent it, and returns anything that must follow
    /// it: as [`OrdinaryClock::sent`], with the departure taken as the
    /// middle of the two. A Sync's Follow_Up is returned however long the
    /// send took; one that took over [`LATE_SEND_NS`] is counted
    /// ([`ClockStatus::late_sync_stamps`]) and said
    /// ([`PtpEvent::LateSyncStamps`]). This is what `PtpService` calls.
    pub fn sent_between(&mut self, what: Sent, before_ns: i64, after_ns: i64) -> Vec<Transmit> {
        let took_ns = after_ns.saturating_sub(before_ns);
        self.departure_took(took_ns);
        // Off by half of the call at most.
        let half_ns = took_ns.max(0) / 2;
        if let Sent::DelayReq(sequence) = what {
            let middle_ns = before_ns.saturating_add(took_ns / 2);
            self.follower
                .delay_req_sent_within(sequence, middle_ns, half_ns);
            return Vec::new();
        }
        if let Sent::PdelayReq(_) = what {
            self.pdelay_stamp_ns = half_ns;
        }
        let out = self.sent(what, before_ns.saturating_add(took_ns / 2));
        if let (Sent::Sync(_), false, true) = (what, out.is_empty(), took_ns > LATE_SEND_NS) {
            self.late_sync_stamps += 1;
            let (count, slowest) = self.late_unsaid;
            self.late_unsaid = (count + 1, slowest.max(took_ns));
            let due = self
                .late_said_at
                .is_none_or(|at| after_ns.saturating_sub(at) >= LATE_SYNC_EVENT_INTERVAL_NS);
            if due {
                let (count, slowest_send_ns) = std::mem::take(&mut self.late_unsaid);
                self.late_said_at = Some(after_ns);
                self.push(
                    after_ns,
                    PtpEvent::LateSyncStamps {
                        count,
                        slowest_send_ns,
                    },
                );
            }
        }
        out
    }

    /// As [`OrdinaryClock::sent`], for a departure the kernel stamped: the
    /// send call's length says nothing of its error, so none is counted in
    /// the variance stated ([`crate::steadiness`]).
    pub(crate) fn sent_stamped(&mut self, what: Sent, tx_local_ns: i64) -> Vec<Transmit> {
        if let Sent::PdelayReq(_) = what {
            self.pdelay_stamp_ns = 0;
        }
        self.departure_took(0);
        self.sent(what, tx_local_ns)
    }

    /// Reports when a message left. Returns anything that must follow it.
    pub fn sent(&mut self, what: Sent, tx_local_ns: i64) -> Vec<Transmit> {
        match what {
            Sent::DelayReq(sequence) => {
                self.follower.delay_req_sent(sequence, tx_local_ns);
                Vec::new()
            }
            Sent::PdelayReq(sequence) => {
                self.peer_delay.request_sent(sequence, tx_local_ns);
                self.take_link_delay();
                Vec::new()
            }
            Sent::PdelayResp(sequence) => self
                .peer_delay
                .response_sent(sequence, tx_local_ns)
                .map(|bytes| Transmit {
                    port: Port::General,
                    bytes: with_minor_version(bytes, self.config.ptp_minor_version),
                    report: None,
                    group: Group::PeerDelay,
                    to: None,
                })
                .into_iter()
                .collect(),
            // A Sync that left before the clock stopped serving (it slept
            // in between, say) gets no Follow_Up: its time is not known.
            Sent::Sync(_) | Sent::UnicastSync { .. }
                if self.role != Role::Leader || self.quiet() =>
            {
                Vec::new()
            }
            Sent::UnicastSync { client, sequence } => {
                let served = self.grantor.as_ref().and_then(|g| g.client(client));
                let header = self.header(ptp::FOLLOW_UP, 0, sequence, NO_INTERVAL);
                let message = Message::FollowUp {
                    precise_origin_ns: self.own_time.ptp_ns(tx_local_ns),
                };
                served
                    .zip(ptp::write(&header, &message))
                    .map(|(to, bytes)| self.to_address(to, Port::General, bytes))
                    .into_iter()
                    .collect()
            }
            Sent::Sync(sequence) => {
                let header =
                    self.header(ptp::FOLLOW_UP, 0, sequence, self.config.log_sync_interval());
                let message = Message::FollowUp {
                    precise_origin_ns: self.own_time.ptp_ns(tx_local_ns),
                };
                self.write(&header, &message)
                    .map(|bytes| Transmit {
                        port: Port::General,
                        bytes,
                        report: None,
                        group: Group::Primary,
                        to: None,
                    })
                    .into_iter()
                    .collect()
            }
        }
    }

    /// The last Sync of the leader followed measured since this was last
    /// asked, for a servo steering the network card's clock: only while
    /// following, locked, and not holding a step back
    /// ([`ClockConfig::max_step_ns`]), so that the card is steered to the
    /// time this clock gives and to nothing else.
    pub(crate) fn take_sync_measurement(&mut self) -> Option<crate::follower::SyncMeasurement> {
        let measurement = self.follower.take_measurement()?;
        (self.role == Role::Follower && self.step_hold.is_none() && self.follower.locked()).then(
            || {
                let at = measurement.rx_local_ns;
                let given = self.clock();
                let left = given
                    .zip(measurement.given)
                    .map(|(given, followed)| given.ptp_ns(at).saturating_sub(followed.ptp_ns(at)));
                crate::follower::SyncMeasurement {
                    given,
                    slew_left_ns: left.unwrap_or(0),
                    ..measurement
                }
            },
        )
    }

    /// The map from local time to PTP time: this clock's own when leader,
    /// the followed clock's once locked, otherwise nothing. While a slew is
    /// under way ([`PtpEvent::Slewing`]) it is the followed clock's less
    /// what is left of the slew; ask again at least every few milliseconds
    /// (each [`OrdinaryClock::poll`]), as a model kept past the slew's end
    /// overshoots at [`SLEW_RATE`].
    pub fn clock(&self) -> Option<ClockModel> {
        match self.role {
            Role::Leader => Some(self.own_time),
            Role::Follower if self.step_hold.is_some() => self.step_hold.map(|hold| hold.model),
            Role::Follower if self.follower.locked() => {
                let followed = self.follower.clock()?;
                Some(self.slew.map_or(followed, |slew| slew.apply(followed)))
            }
            _ => None,
        }
    }

    /// A snapshot of the clock, for display and for hosts.
    pub fn status(&self) -> ClockStatus {
        let counts = self.follower.counts();
        let logs = match self.role {
            Role::Follower => self.follower.leader_log_intervals(),
            _ => (None, None),
        };
        ClockStatus {
            role: self.role,
            identity: self.config.identity.clock,
            follower: self.follower.status(),
            generation: self.generation,
            follow_ups_withheld: 0,
            follow_ups_withheld_beyond_run: 0,
            listening_after_link: self.quiet(),
            late_sync_stamps: self.late_sync_stamps,
            resumes: self.resumes,
            stale_discarded: 0,
            no_sync: self.no_sync,
            lesser_heard: self.lesser_heard.map(|(announce, _)| announce),
            leader_minor_version: match self.role {
                Role::Follower => self.follower.leader_minor_version(),
                _ => None,
            },
            ptp_minor_version: self.config.ptp_minor_version & 0x0f,
            syncs_refused: self.follower.syncs_refused(),
            duplicate_syncs: self.follower.duplicate_syncs(),
            delay_resps_refused: self.follower.delay_resps_refused(),
            leader_contested: self.follower.leader_contested(),
            forged_announces: self.forged_announces,
            path_delay_changes: self.path_delay_changes,
            grandmaster_quality: match self.role {
                Role::Follower => self.follower.grandmaster_quality(),
                _ => None,
            },
            delay_reqs_refused: self.delay_reqs.refused,
            management: self.management.counts,
            quality: self.quality(),
            steadiness: Steadiness {
                variance_s2: self.follower.variance_s2(),
                kept_s2: self.steadiness.map(|(variance, _)| variance),
                measured_against: self.steadiness.map(|(_, grandmaster)| grandmaster),
            },
            offset_ns: match self.role {
                Role::Follower => self.follower.last_offset_ns(),
                _ => None,
            },
            off_link_discarded: 0,
            arrivals_unchecked: 0,
            another_program: false,
            refused_grandmasters: {
                let mut shown = [None; REFUSED_KEPT];
                let mut refused: Vec<RefusedGrandmaster> =
                    self.refused.iter().map(|(r, _)| *r).collect();
                refused.sort_by_key(|r| std::cmp::Reverse(r.last_heard_ns));
                for (slot, r) in shown.iter_mut().zip(refused) {
                    *slot = Some(r);
                }
                shown
            },
            step_held: self.step_hold.map(|hold| hold.by_ns),
            delay_reqs_sent: counts.delay_reqs_sent,
            delay_resps_missing: counts.delay_resps_missing,
            leader_syncs: counts.leader_syncs,
            leader_announces: counts.leader_announces + self.leader_announces_withheld,
            leader_sync_log_interval: logs.0,
            leader_announce_log_interval: logs.1,
            peer_delay: self.peer_delay.status(),
            not_serving: if self.clash {
                Some(NotServing::IdentityClash)
            } else if !self.config.leader_capable {
                Some(NotServing::FollowOnly)
            } else if self.held {
                Some(NotServing::HeardBetterClock)
            } else {
                None
            },
        }
    }
}

#[cfg(test)]
mod tests {
    mod by_address;
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    mod multicast_unchanged;
    mod served_by_address;
    mod standards;

    use super::*;

    const TICK_NS: i64 = 5_000_000;
    const PATH_NS: i64 = 80_000;

    fn config(last: u8, leader_capable: bool, priority1: u8) -> ClockConfig {
        let identity = PortIdentity {
            clock: ClockIdentity([0xaa, 0, 0, 0xff, 0xfe, 0, 0, last]),
            port: 1,
        };
        let mut config = if leader_capable {
            ClockConfig::preferred(0, identity, priority1, 128)
        } else {
            ClockConfig::follow_only(0, identity)
        };
        // As these tests have always expected the Announce flags.
        config.utc_offset_valid = true;
        config
    }

    fn identity(last: u8) -> PortIdentity {
        config(last, true, 128).identity
    }

    /// Which event messages a clock times, so that the card's stamps are
    /// judged by those alone.
    #[test]
    fn a_clock_times_its_leaders_syncs_and_what_it_answers() {
        let message = |kind: u8, from: PortIdentity, domain: u8| {
            let mut bytes = vec![0u8; 44];
            (bytes[0], bytes[1], bytes[4]) = (kind, 0x12, domain);
            bytes[20..28].copy_from_slice(&from.clock.0);
            bytes[28..30].copy_from_slice(&from.port.to_be_bytes());
            bytes
        };
        // As [`foreign_announce`] makes it.
        let clock = ClockIdentity([0x02, 0x11, 0x22, 0xff, 0xfe, 0, 0, 7]);
        let (leader, other) = (PortIdentity { clock, port: 1 }, identity(8));
        let other_port = PortIdentity { port: 2, ..leader };
        let mut clock = OrdinaryClock::new(config(1, false, 255), ClockModel::fixed(0, 0));
        assert!(!clock.times(&message(ptp::SYNC, leader, 0)), "no leader");
        for n in 0..4u16 {
            let at = i64::from(n) * 1_000_000_000;
            clock.handle_message(&foreign_announce(7, 100, n), at);
            clock.poll(at);
        }
        assert_eq!(clock.status().follower.leader, Some(leader));
        assert!(clock.times(&message(ptp::SYNC, leader, 0)));
        for from in [other, other_port] {
            assert!(!clock.times(&message(ptp::SYNC, from, 0)));
        }
        assert!(!clock.times(&message(ptp::SYNC, leader, 1)), "domain 1");
        assert!(!clock.times(&message(ptp::SYNC, leader, 0)[..20]));
        // Another follower's request is the leader's to time.
        assert!(!clock.times(&message(ptp::DELAY_REQ, other, 0)));
        assert!(!clock.times(&message(ptp::PDELAY_REQ, other, 0)));

        let mut leads = OrdinaryClock::new(config(1, true, 1), ClockModel::fixed(0, 0));
        leads.poll(0);
        leads.poll(LISTEN_NS);
        assert!(leads.serves());
        assert!(leads.times(&message(ptp::DELAY_REQ, other, 0)));
        assert!(!leads.times(&message(ptp::DELAY_REQ, other, 1)));
        assert!(!leads.times(&message(ptp::SYNC, other, 0)));
    }

    #[test]
    fn a_clock_under_the_st_2059_2_profile_only_follows_and_says_so() {
        let mut asked = config(1, true, 1);
        asked.profile = PtpProfile::St2059_2;
        let mut clock = OrdinaryClock::new(asked, ClockModel::fixed(0, 0));
        // Never serves, however long it hears nothing.
        for at in [0, LISTEN_NS, 10 * LISTEN_NS] {
            assert!(clock.poll(at).is_empty(), "{at}");
        }
        let status = clock.status();
        assert_eq!(status.role, Role::Listening);
        assert_eq!(status.not_serving, Some(NotServing::FollowOnly));
        // The same clock under AES67 serves once it has listened.
        let mut aes67 = OrdinaryClock::new(config(1, true, 1), ClockModel::fixed(0, 0));
        assert!(aes67.poll(0).is_empty());
        assert!(!aes67.poll(LISTEN_NS).is_empty());
    }

    /// A thread that sleeps until the time given misses nothing and wakes
    /// for nothing.
    #[test]
    fn what_is_due_next_goes_at_that_time_and_not_before() {
        let mut clock = OrdinaryClock::new(config(1, true, 1), ClockModel::fixed(0, 0));
        assert_eq!(clock.next_due_ns(), None);
        assert!(clock.poll(0).is_empty());
        assert!(!clock.poll(LISTEN_NS).is_empty());
        let mut syncs = 0;
        while let Some(due) = clock
            .next_due_ns()
            .filter(|&at| at < LISTEN_NS + 2_000_000_000)
        {
            assert!(clock.poll(due - 1).is_empty(), "{due}");
            let sent = clock.poll(due);
            assert!(!sent.is_empty(), "{due}");
            syncs += sent.iter().filter(|t| t.port == Port::Event).count();
        }
        assert_eq!(syncs, 15);
    }

    /// SMPTE ER 1009:2023 5.8, 5.9 and section 7 (backlog F62): the
    /// counts show in the status; with answering off, nothing is
    /// answered and every message is counted ignored.
    #[test]
    fn management_is_counted_in_the_status_and_can_be_turned_off() {
        use ptp::management::id;
        for on in [true, false] {
            let mut asked = config(1, true, 128);
            asked.answers_management = on;
            let mut clock = OrdinaryClock::new(asked, ClockModel::fixed(0, 0));
            let reply = clock.handle_message(&management_get(0, id::DEFAULT_DATA_SET), 0);
            assert_eq!(reply.len(), usize::from(on));
            let counts = clock.status().management;
            assert_eq!(counts.received, 1);
            assert_eq!(
                (counts.answered, counts.ignored),
                (u64::from(on), u64::from(!on))
            );
        }
    }

    /// SMPTE ER 1009:2023 5.8, 5.9 (backlog F62): no answer goes to a
    /// forged source that is not one host (a group, the broadcast,
    /// 0.0.0.0 or loopback, but for a port on loopback).
    #[test]
    fn management_is_not_answered_to_a_source_that_is_not_one_host() {
        use ptp::management::id;
        let request = management_get(0, id::DEFAULT_DATA_SET);
        for (port, from, answered) in [
            (
                Ipv4Addr::new(192, 0, 2, 1),
                Ipv4Addr::new(192, 0, 2, 9),
                true,
            ),
            (Ipv4Addr::new(192, 0, 2, 1), ptp::MULTICAST, false),
            (Ipv4Addr::new(192, 0, 2, 1), Ipv4Addr::BROADCAST, false),
            (Ipv4Addr::new(192, 0, 2, 1), Ipv4Addr::UNSPECIFIED, false),
            (Ipv4Addr::new(192, 0, 2, 1), Ipv4Addr::LOCALHOST, false),
            (Ipv4Addr::LOCALHOST, Ipv4Addr::UNSPECIFIED, true),
            (Ipv4Addr::LOCALHOST, Ipv4Addr::LOCALHOST, true),
            (Ipv4Addr::LOCALHOST, ptp::MULTICAST, false),
        ] {
            let mut clock = OrdinaryClock::new(config(1, true, 128), ClockModel::fixed(0, 0));
            clock.set_port_addresses(port, None);
            let reply = clock.handle_message_from(&request, 0, Some(from));
            assert_eq!(reply.len(), usize::from(answered), "{port} {from}");
            assert_eq!(clock.status().management.ignored, u64::from(!answered));
        }
    }

    /// IEEE 1588-2008 D.2, 2019 C.2: an answer goes to the request's UDP
    /// source port, so one from port 0 cannot be answered. It is counted
    /// ignored, not answered, and takes none of the rate: more of them
    /// than the whole burst leave a request from a real port answered.
    #[test]
    fn a_management_request_from_port_0_is_ignored_and_costs_no_rate() {
        use ptp::management::id;
        use std::net::SocketAddrV4;
        let request = management_get(0, id::DEFAULT_DATA_SET);
        let host = Ipv4Addr::new(192, 0, 2, 9);
        let mut clock = OrdinaryClock::new(config(1, true, 128), ClockModel::fixed(0, 0));
        clock.set_port_addresses(Ipv4Addr::new(192, 0, 2, 1), None);
        for _ in 0..200 {
            let reply = clock.handle_datagram_from(&request, 0, Some(SocketAddrV4::new(host, 0)));
            assert!(reply.is_empty());
        }
        let counts = clock.status().management;
        assert_eq!(
            (
                counts.received,
                counts.answered,
                counts.ignored,
                counts.rate_limited
            ),
            (200, 0, 200, 0)
        );
        let reply = clock.handle_datagram_from(&request, 0, Some(SocketAddrV4::new(host, 50_123)));
        assert_eq!(reply.len(), 1);
        assert_eq!(clock.status().management.answered, 1);
    }

    /// AES67-2018 A.2.2 under [`PtpProfile::Aes67Defaults`]: a clock
    /// serving announces at logAnnounceInterval 1, every 2 s (IEEE
    /// 1588-2019 7.7.2.2, 13.3.2.14), and its port data set says so, with
    /// announceReceiptTimeout 3 (8.2.15.4). The default mode announces
    /// every second.
    #[test]
    fn under_the_annex_a_defaults_a_leader_announces_every_2_s() {
        use ptp::management::{id, PortDs};
        for (profile, log, every) in [
            (PtpProfile::Aes67Defaults, 1i8, 2_000_000_000i64),
            (PtpProfile::Aes67Media, 0, 1_000_000_000),
        ] {
            let mut asked = config(1, true, 128);
            asked.profile = profile;
            let mut clock = OrdinaryClock::new(asked, ClockModel::fixed(0, 0));
            let mut announced = Vec::new();
            let mut now = 0;
            while now <= LISTEN_NS + 20_000_000_000 {
                for sent in clock.poll(now) {
                    let (header, message) = ptp::parse(&sent.bytes).unwrap();
                    if let Message::Announce(_) = message {
                        assert_eq!(header.log_interval, log, "{profile:?}");
                        announced.push(now);
                    }
                }
                now += 125_000_000;
            }
            assert_eq!(clock.status().role, Role::Leader, "{profile:?}");
            assert!(announced.len() > 5, "{profile:?}");
            for pair in announced.windows(2) {
                assert_eq!(pair[1] - pair[0], every, "{profile:?}");
            }
            let reply = clock.handle_message(&management_get(0, id::PORT_DATA_SET), now);
            let port = PortDs::parse(&management_data(&reply, id::PORT_DATA_SET)).unwrap();
            assert_eq!(port.log_announce_interval, log, "{profile:?}");
            assert_eq!(
                port.announce_receipt_timeout,
                profile.announce_receipt_timeout(),
                "{profile:?}"
            );
        }
    }

    /// A GET from a management node (`pmc`'s port identity here).
    fn management_get(domain: u8, asked: u16) -> Vec<u8> {
        use ptp::management::{action, write, Management, Tlv, LOG_INTERVAL_NONE};
        write(&Management {
            header: Header {
                message_type: ptp::MANAGEMENT,
                domain,
                flags: 0,
                correction: 0,
                source: identity(0x99),
                sequence_id: 42,
                log_interval: LOG_INTERVAL_NONE,
            },
            target: PortIdentity::ALL,
            starting_boundary_hops: 1,
            boundary_hops: 1,
            action: action::GET,
            tlv: Tlv::Management {
                id: asked,
                data: &[],
            },
        })
        .unwrap()
    }

    fn management_data(reply: &[Transmit], asked: u16) -> Vec<u8> {
        use ptp::management::{parse, Tlv};
        assert_eq!(reply.len(), 1);
        assert_eq!(reply[0].port, Port::General);
        match parse(&reply[0].bytes).unwrap().tlv {
            Tlv::Management { id, data } if id == asked => data.to_vec(),
            other => panic!("{other:?}"),
        }
    }

    /// IEEE 1588-2019 15.5.3 (data sets read through management, 8.2 for
    /// their contents), 15.4.1.1 (the clock's domain only), 13.3.2.5 and
    /// 13.3.2.13 (sent at this clock's minor version: 2.1 and controlField
    /// 0); AES67-2023 A.2.1 and ST 2059-2:2021 6.1 (the profile identifier
    /// in CLOCK_DESCRIPTION).
    #[test]
    fn management_reads_the_data_sets_of_a_follower_and_of_a_leader() {
        use ptp::management::{
            id, parse_clock_description, port_state, CurrentDs, DefaultDs, ParentDs, PortDs,
            TimePropertiesDs, AES67_PROFILE, ST2059_2_PROFILE,
        };
        let mut network =
            Network::new(vec![clock(1, true, 100, 1_000), clock(2, true, 200, 5_000)]);
        network.run(20.0);
        let now = network.now;
        let (leader, follower) = network.clocks.split_at_mut(1);
        let (leader, follower) = (&mut leader[0], &mut follower[0]);
        assert_eq!(follower.status().role, Role::Follower);
        assert!(follower.status().locked());

        // Another domain's request is not answered.
        assert!(follower
            .handle_message(&management_get(5, id::DEFAULT_DATA_SET), now)
            .is_empty());

        let ask = |clock: &mut OrdinaryClock, asked| {
            let reply = clock.handle_message(&management_get(0, asked), now);
            // Sent as PTP 2.1: minor version 1, controlField 0.
            assert_eq!(reply[0].bytes[1], 0x12);
            assert_eq!(reply[0].bytes[32], 0);
            management_data(&reply, asked)
        };
        let default = DefaultDs::parse(&ask(follower, id::DEFAULT_DATA_SET)).unwrap();
        assert_eq!(default.priority1, 200);
        assert_eq!(default.clock_class, 248);
        assert_eq!(default.identity, identity(2).clock);
        assert!(default.two_step && !default.slave_only);
        assert_eq!(default.number_ports, 1);

        let parent = ParentDs::parse(&ask(follower, id::PARENT_DATA_SET)).unwrap();
        assert_eq!(parent.parent, identity(1));
        assert_eq!(parent.grandmaster, identity(1).clock);
        assert_eq!(parent.grandmaster_priority1, 100);
        assert_eq!(
            (parent.observed_variance, parent.observed_rate),
            (0xffff, 0x7fff_ffff)
        );

        let current = CurrentDs::parse(&ask(follower, id::CURRENT_DATA_SET)).unwrap();
        assert_eq!(current.steps_removed, 1);
        // The simulated path is 80 µs.
        assert_eq!(current.mean_path_delay >> 16, PATH_NS);

        let time = TimePropertiesDs::parse(&ask(follower, id::TIME_PROPERTIES_DATA_SET)).unwrap();
        assert_eq!(time.utc_offset, 37);
        assert_eq!(time.flags, 0x0c, "PTP timescale and UTC offset valid");
        assert_eq!(time.time_source, 0xa0);

        let port = PortDs::parse(&ask(follower, id::PORT_DATA_SET)).unwrap();
        assert_eq!(port.state, port_state::SLAVE);
        assert_eq!(port.identity, identity(2));
        assert_eq!(port.log_sync_interval, -3);
        assert_eq!(port.log_announce_interval, 0);
        assert_eq!(port.announce_receipt_timeout, 4);
        assert_eq!(port.version, 2);

        let description = ask(follower, id::CLOCK_DESCRIPTION);
        assert_eq!(
            parse_clock_description(&description).unwrap().profile,
            AES67_PROFILE
        );

        // The leader: its own data sets.
        let port = PortDs::parse(&ask(leader, id::PORT_DATA_SET)).unwrap();
        assert_eq!(port.state, port_state::MASTER);
        let parent = ParentDs::parse(&ask(leader, id::PARENT_DATA_SET)).unwrap();
        assert_eq!(parent.parent, identity(1));
        let current = CurrentDs::parse(&ask(leader, id::CURRENT_DATA_SET)).unwrap();
        assert_eq!(current.steps_removed, 0);

        // A follower under ST 2059-2 names that profile.
        let mut asked = config(3, false, 255);
        asked.profile = PtpProfile::St2059_2;
        let mut st = OrdinaryClock::new(asked, ClockModel::fixed(0, 0));
        let description = ask(&mut st, id::CLOCK_DESCRIPTION);
        assert_eq!(
            parse_clock_description(&description).unwrap().profile,
            ST2059_2_PROFILE
        );
        let default = DefaultDs::parse(&ask(&mut st, id::DEFAULT_DATA_SET)).unwrap();
        assert!(default.slave_only);
        let port = PortDs::parse(&ask(&mut st, id::PORT_DATA_SET)).unwrap();
        assert_eq!(port.state, port_state::LISTENING);
        assert_eq!(port.announce_receipt_timeout, 3);
    }

    /// `buf` with every bit set that a receiver is to ignore: the header's
    /// messageTypeSpecific and controlField, the flagField's reserved bits
    /// (octet 0 bits 3, 4 and 7, octet 1 bit 7), and what is reserved in
    /// the body of an Announce, a Pdelay_Req and a management message
    /// (IEEE 1588-2019 13.3.2.8, 13.3.2.10, 13.3.2.13, 13.5, 13.9, 15.4.1).
    fn with_reserved_set(mut buf: Vec<u8>) -> Vec<u8> {
        buf[6] |= 0x98;
        buf[7] |= 0x80;
        buf[16..20].fill(0xff);
        buf[32] = 0xff;
        match buf[0] & 0x0f {
            ptp::ANNOUNCE => buf[46] = 0xff,
            ptp::PDELAY_REQ => buf[44..54].fill(0xff),
            ptp::MANAGEMENT => {
                buf[46] |= 0xf0;
                buf[47] = 0xff;
            }
            _ => {}
        }
        buf
    }

    /// IEEE 1588-2019 13.3 (13.3.2.8, 13.3.2.10, 13.3.2.13): reserved and
    /// obsolete fields are ignored when read. Two clocks lock and time each
    /// other just the same, message for message, when every one of those
    /// fields arrives with its bits set, by either delay mechanism; and a
    /// management request is answered with the same octets.
    #[test]
    fn reserved_and_obsolete_fields_are_ignored_when_read() {
        for mechanism in [DelayMechanism::E2E, DelayMechanism::P2P] {
            let run = |reserved_set| {
                let mut network = Network::new(vec![
                    on(mechanism, clock(1, true, 128, 1_000)),
                    on(mechanism, clock(2, false, 128, 5_000)),
                ]);
                network.reserved_set = reserved_set;
                network.run(12.0);
                network
            };
            let (plain, marked) = (run(false), run(true));
            assert!(marked.clocks[1].status().locked(), "{mechanism:?}");
            assert!(plain.sent.len() > 100, "{}", plain.sent.len());
            assert!(plain.sent == marked.sent, "{mechanism:?}: sent the same");
            assert_eq!(plain.time(1), marked.time(1), "{mechanism:?}");
            assert_eq!(
                plain.clocks[1].status().follower.path_delay_ns,
                marked.clocks[1].status().follower.path_delay_ns,
                "{mechanism:?}"
            );
        }
        let request = management_get(0, ptp::management::id::PARENT_DATA_SET);
        let answer = |request: &[u8]| {
            let reply = clock(1, true, 128, 1_000).handle_message(request, 0);
            assert_eq!(reply.len(), 1);
            reply[0].bytes.clone()
        };
        let marked = with_reserved_set(request.clone());
        assert_ne!(request, marked);
        assert_eq!(answer(&request), answer(&marked));
    }

    /// IEEE 1588-2019 7.6.4.2: parentStats is FALSE while the parent's
    /// statistics are not measured, which this clock never does: following
    /// and serving alike.
    #[test]
    fn the_parents_statistics_are_marked_as_not_measured() {
        use ptp::management::{id, ParentDs};
        let mut network =
            Network::new(vec![clock(1, true, 100, 1_000), clock(2, true, 200, 5_000)]);
        network.run(20.0);
        let now = network.now;
        for (index, role) in [(0, Role::Leader), (1, Role::Follower)] {
            assert_eq!(network.role(index), role);
            let reply =
                network.clocks[index].handle_message(&management_get(0, id::PARENT_DATA_SET), now);
            let data = management_data(&reply, id::PARENT_DATA_SET);
            assert!(!ParentDs::parse(&data).unwrap().parent_stats, "{role:?}");
            // The octet itself, its reserved bits too (15.5.3.4.1).
            assert_eq!(data[10], 0, "{role:?}");
        }
    }

    /// IEEE 1588-2019 7.3.7: each kind of message a port originates has a
    /// sequenceId of its own, going up by one and over from 65535 to 0; a
    /// Follow_Up has its Sync's (9.5.10), an answer its request's (11.3,
    /// 11.4).
    #[test]
    fn each_kind_of_message_is_numbered_on_its_own_and_goes_up_by_one() {
        for mechanism in [DelayMechanism::E2E, DelayMechanism::P2P] {
            let mut network = Network::new(vec![
                on(mechanism, clock(1, true, 128, 1_000)),
                on(mechanism, clock(2, false, 128, 5_000)),
            ]);
            // The rollover of the two kinds a leader originates is met
            // within the run.
            network.clocks[0].announce_sequence = 0xfffa;
            network.clocks[0].sync_sequence = 0xffc0;
            network.run(40.0);
            let mut last = std::collections::HashMap::<(PortIdentity, u8), u16>::new();
            let mut seen = std::collections::HashMap::<u8, u32>::new();
            let mut over = Vec::new();
            for bytes in &network.sent {
                let (header, message) = ptp::parse(bytes).unwrap();
                let kind = header.message_type;
                *seen.entry(kind).or_default() += 1;
                let sequence = header.sequence_id;
                let of_request = |asker: PortIdentity, request| {
                    assert_eq!(last.get(&(asker, request)), Some(&sequence), "{kind:#x}");
                };
                match message {
                    Message::FollowUp { .. } => of_request(header.source, ptp::SYNC),
                    Message::DelayResp { requesting, .. } => of_request(requesting, ptp::DELAY_REQ),
                    Message::PdelayResp { requesting, .. }
                    | Message::PdelayRespFollowUp { requesting, .. } => {
                        of_request(requesting, ptp::PDELAY_REQ)
                    }
                    _ => {
                        if let Some(before) = last.insert((header.source, kind), sequence) {
                            assert_eq!(sequence, before.wrapping_add(1), "{kind:#x}");
                            if sequence == 0 {
                                over.push(kind);
                            }
                        }
                    }
                }
            }
            let asked = match mechanism {
                DelayMechanism::P2P => vec![
                    ptp::PDELAY_REQ,
                    ptp::PDELAY_RESP,
                    ptp::PDELAY_RESP_FOLLOW_UP,
                ],
                _ => vec![ptp::DELAY_REQ, ptp::DELAY_RESP],
            };
            for kind in [ptp::ANNOUNCE, ptp::SYNC, ptp::FOLLOW_UP]
                .into_iter()
                .chain(asked)
            {
                assert!(
                    seen.get(&kind).is_some_and(|&n| n > 10),
                    "{kind:#x}: {seen:?}"
                );
            }
            assert!(over.contains(&ptp::ANNOUNCE) && over.contains(&ptp::SYNC));
        }
    }

    /// IEEE 1588-2019 9.5.6: a Delay_Req is answered by a port in the
    /// TIME_TRANSMITTER state and discarded in any other: listening, following, and
    /// follow-only.
    #[test]
    fn a_delay_req_is_answered_only_while_serving() {
        let asks = |clock: &mut OrdinaryClock, at| clock.handle_message(&delay_req(7, 5), at);
        let mut listening = clock(1, true, 128, 1_000);
        listening.poll(0);
        assert_eq!(listening.status().role, Role::Listening);
        assert!(asks(&mut listening, S).is_empty());

        let mut network = Network::new(vec![
            clock(1, true, 100, 1_000),
            clock(2, true, 200, 5_000),
            clock(3, false, 128, 5_000),
        ]);
        network.run(20.0);
        let now = network.now;
        for index in [1, 2] {
            assert_eq!(network.role(index), Role::Follower);
            assert!(network.clocks[index].status().locked());
            assert!(asks(&mut network.clocks[index], now).is_empty(), "{index}");
        }
        assert_eq!(network.role(0), Role::Leader);
        let answer = asks(&mut network.clocks[0], now);
        assert_eq!(answer.len(), 1);
        assert_eq!(answer[0].bytes[0] & 0x0f, ptp::DELAY_RESP);

        // The one that followed answers once it serves in its place.
        network.running[0] = false;
        network.run(80.0);
        assert_eq!(network.role(1), Role::Leader);
        assert_eq!(asks(&mut network.clocks[1], network.now).len(), 1);
    }

    /// IEEE 1588-2019 9.5.1: requests to send are carried out in the order
    /// they were made (Delay_Reqs that arrive together are answered in the
    /// order they came), and a change of the data sets is whole: read at
    /// every step while leaders come and go, what management gives is
    /// always wholly one leader's, or wholly this clock's own.
    #[test]
    fn answers_go_in_the_order_asked_and_the_data_sets_change_whole() {
        use ptp::management::port_state;
        let mut leader = serving();
        let asked: Vec<(u8, u16)> = (0..40).map(|n| (7 + (n % 3) as u8, 900 - n)).collect();
        let answered: Vec<(PortIdentity, u16)> = asked
            .iter()
            .flat_map(|&(who, sequence)| {
                leader.handle_message(&delay_req(who, sequence), LISTEN_NS + 1_000)
            })
            .map(|t| match ptp::parse(&t.bytes).unwrap() {
                (header, Message::DelayResp { requesting, .. }) => (requesting, header.sequence_id),
                other => panic!("{other:?}"),
            })
            .collect();
        let expected: Vec<_> = asked.iter().map(|&(who, n)| (identity(who), n)).collect();
        assert_eq!(answered, expected);

        // Three clocks that differ in all they announce.
        let describe = |last: u8, priority1: u8, class: u8, utc_offset: i16| {
            let mut config = config(last, true, priority1);
            config.quality.clock_class = class;
            config.priority2 = priority1 + 1;
            config.utc_offset = utc_offset;
            OrdinaryClock::new(config, ClockModel::fixed(0, i64::from(last) * 1_000 * S))
        };
        let mut network = Network::new(vec![
            describe(1, 100, 135, 41),
            describe(2, 200, 248, 42),
            describe(3, 50, 52, 43),
        ]);
        network.running[2] = false;
        // Whose data sets the second clock gave, in turn.
        let mut whose: Vec<u8> = Vec::new();
        let mut watch = |network: &mut Network, seconds: i64| {
            for _ in 0..seconds * S / TICK_NS {
                network.run(TICK_NS as f64 / 1e9);
                // What management gives, without its limit of a rate.
                let sets = network.clocks[1].data_sets(network.now);
                let (parent, current) = (sets.parent, sets.current);
                let (time, port) = (sets.time_properties, sets.port);
                let who = parent.parent.clock.0[7];
                let (priority1, class) = [(100, 135), (200, 248), (50, 52)][usize::from(who) - 1];
                let label = format!("{} s: {parent:?}", network.now / S);
                assert_eq!(parent.parent, identity(who), "{label}");
                assert_eq!(parent.grandmaster, identity(who).clock, "{label}");
                assert_eq!(
                    (
                        parent.grandmaster_priority1,
                        parent.grandmaster_class,
                        parent.grandmaster_priority2
                    ),
                    (priority1, class, priority1 + 1),
                    "{label}"
                );
                assert_eq!(current.steps_removed, u16::from(who != 2), "{label}");
                let following = matches!(port.state, port_state::SLAVE | port_state::UNCALIBRATED);
                assert_eq!(following, who != 2, "{label}");
                // The first carries the third's offset on once it has
                // followed it.
                let offsets: &[i16] = match who {
                    1 => &[41, 43],
                    2 => &[41, 42, 43],
                    _ => &[43],
                };
                assert!(offsets.contains(&time.utc_offset), "{label}");
                if whose.last() != Some(&who) {
                    whose.push(who);
                }
            }
        };
        watch(&mut network, 20);
        network.running[2] = true;
        watch(&mut network, 40);
        network.running[2] = false;
        watch(&mut network, 40);
        network.running[0] = false;
        watch(&mut network, 80);
        assert!(whose.starts_with(&[2, 1, 3]), "{whose:?}");
        assert_eq!(whose.last(), Some(&2), "{whose:?}");
    }

    /// IEEE 1588-2019 9.4: the UTC offset a leader announces changes at a
    /// leap second. While it serves its own time, the first Announce after
    /// the host's figure changes has the new one; the service reads that
    /// figure once a second.
    #[test]
    fn a_new_utc_offset_is_in_the_next_announce_of_a_clock_on_its_own_time() {
        let mut network = Network::new(vec![clock(1, true, 200, 1_000)]);
        network.run(20.0);
        assert_eq!(network.role(0), Role::Leader);
        let changed = network.sent.len();
        network.clocks[0].set_utc_offset(38);
        network.run(5.0);
        let offsets = |sent: &[Vec<u8>]| -> Vec<i16> {
            sent.iter()
                .filter_map(|bytes| match ptp::parse(bytes) {
                    Ok((_, Message::Announce(announce))) => Some(announce.utc_offset),
                    _ => None,
                })
                .collect()
        };
        let (before, after) = network.sent.split_at(changed);
        assert!(offsets(before).iter().all(|&offset| offset == 37));
        assert_eq!(offsets(after), [38; 5]);
    }

    /// What a leader sends first: its Announce, header and body.
    fn first_announce(clock: &mut OrdinaryClock) -> (Header, Announce) {
        assert!(clock.poll(0).is_empty());
        let due = clock.poll(LISTEN_NS);
        let (header, message) = ptp::parse(&due[0].bytes).unwrap();
        let Message::Announce(announce) = message else {
            panic!("expected Announce first")
        };
        (header, announce)
    }

    /// Clocks on one network segment sharing a simulated local timebase.
    /// Every message reaches every other running clock `PATH_NS` later.
    struct Network {
        clocks: Vec<OrdinaryClock>,
        running: Vec<bool>,
        now: i64,
        /// Whether a sender hears its own messages too, as with multicast
        /// loopback on (which `PtpService` turns on).
        echo: bool,
        /// Announces from clock `.0` say log interval `.1`, whatever they
        /// are sent at, and only every `.2`th is delivered.
        misstate: Option<(usize, i8, u32)>,
        announces_seen: u32,
        /// When not empty, instead of every `.2`th: the gaps, in Announces
        /// sent (so in seconds), between those delivered, taken in turn.
        gaps: Vec<u32>,
        gap_turn: usize,
        next_delivered: u32,
        /// Every clock polls before anything is delivered, so two clocks
        /// that act in the same tick each send before hearing the other.
        together: bool,
        /// Messages from `.0` never reach `.1`.
        blocked: Vec<(usize, usize)>,
        /// Clocks whose Syncs and Follow_Ups reach no one; their other
        /// messages go as usual.
        no_sync: Vec<usize>,
        /// Clocks whose Delay_Resps reach no one.
        no_delay_resp: Vec<usize>,
        /// Every message delivered, as sent.
        sent: Vec<Vec<u8>>,
        /// Clock `.0` stamps each arrival up to `.1` ns late (uniform,
        /// from `seed`): a noisier machine.
        rx_noise: Vec<(usize, i64)>,
        seed: u64,
        /// Every message reaches the others with its reserved fields and
        /// bits set ([`with_reserved_set`]).
        reserved_set: bool,
    }

    impl Network {
        fn new(clocks: Vec<OrdinaryClock>) -> Self {
            let running = vec![true; clocks.len()];
            Network {
                clocks,
                running,
                now: 0,
                echo: false,
                misstate: None,
                announces_seen: 0,
                gaps: Vec::new(),
                gap_turn: 0,
                next_delivered: 1,
                together: false,
                blocked: Vec::new(),
                no_sync: Vec::new(),
                no_delay_resp: Vec::new(),
                sent: Vec::new(),
                rx_noise: Vec::new(),
                seed: 0x9e37_79b9_7f4a_7c15,
                reserved_set: false,
            }
        }

        /// How late clock `to` stamps the next arrival.
        fn noise(&mut self, to: usize) -> i64 {
            let Some(&(_, amplitude)) = self.rx_noise.iter().find(|(index, _)| *index == to) else {
                return 0;
            };
            self.seed = self
                .seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((self.seed >> 33) as i64) % (amplitude + 1)
        }

        fn deliver(&mut self, from: usize, transmits: Vec<Transmit>) {
            let mut queue: Vec<(usize, Transmit)> =
                transmits.into_iter().map(|t| (from, t)).collect();
            while !queue.is_empty() {
                let (from, mut transmit) = queue.remove(0);
                if let Some((index, log_interval, every)) = self.misstate {
                    if let (true, Ok((mut header, message @ Message::Announce(_)))) =
                        (from == index, ptp::parse(&transmit.bytes))
                    {
                        self.announces_seen += 1;
                        if self.gaps.is_empty() {
                            if !self.announces_seen.is_multiple_of(every) {
                                continue;
                            }
                        } else {
                            if self.announces_seen != self.next_delivered {
                                continue;
                            }
                            self.next_delivered += self.gaps[self.gap_turn % self.gaps.len()];
                            self.gap_turn += 1;
                        }
                        header.log_interval = log_interval;
                        transmit.bytes = ptp::write(&header, &message).unwrap();
                    }
                }
                if self.no_sync.contains(&from)
                    && ptp::parse(&transmit.bytes).is_ok_and(|(header, _)| {
                        matches!(header.message_type, ptp::SYNC | ptp::FOLLOW_UP)
                    })
                {
                    continue;
                }
                if self.no_delay_resp.contains(&from)
                    && ptp::parse(&transmit.bytes)
                        .is_ok_and(|(header, _)| header.message_type == ptp::DELAY_RESP)
                {
                    continue;
                }
                self.sent.push(transmit.bytes.clone());
                if self.reserved_set {
                    transmit.bytes = with_reserved_set(transmit.bytes);
                }
                if let Some(report) = transmit.report {
                    for follow in self.clocks[from].sent(report, self.now) {
                        queue.push((from, follow));
                    }
                }
                for to in 0..self.clocks.len() {
                    if (to != from || self.echo)
                        && self.running[to]
                        && !self.blocked.contains(&(from, to))
                    {
                        let late = self.noise(to);
                        let replies = self.clocks[to]
                            .handle_message(&transmit.bytes, self.now + PATH_NS + late);
                        queue.extend(replies.into_iter().map(|t| (to, t)));
                    }
                }
            }
        }

        fn run(&mut self, seconds: f64) {
            let until = self.now + (seconds * 1e9) as i64;
            while self.now < until {
                if self.together {
                    let due: Vec<(usize, Vec<Transmit>)> = (0..self.clocks.len())
                        .filter(|&index| self.running[index])
                        .map(|index| (index, self.clocks[index].poll(self.now)))
                        .collect();
                    for (index, due) in due {
                        self.deliver(index, due);
                    }
                } else {
                    for index in 0..self.clocks.len() {
                        if self.running[index] {
                            let due = self.clocks[index].poll(self.now);
                            self.deliver(index, due);
                        }
                    }
                }
                self.now += TICK_NS;
            }
        }

        fn time(&self, index: usize) -> i64 {
            self.clocks[index]
                .clock()
                .expect("clock has a time")
                .ptp_ns(self.now)
        }

        fn role(&self, index: usize) -> Role {
            self.clocks[index].status().role
        }
    }

    /// A clock whose own time starts at `epoch_s` seconds.
    fn clock(last: u8, leader_capable: bool, priority1: u8, epoch_s: i64) -> OrdinaryClock {
        OrdinaryClock::new(
            config(last, leader_capable, priority1),
            ClockModel::fixed(0, epoch_s * 1_000_000_000),
        )
    }

    /// An Announce from a clock that is not on the simulated network,
    /// sent once a second (log interval 0).
    fn foreign_announce(last: u8, priority1: u8, sequence: u16) -> Vec<u8> {
        foreign_announce_stating(last, priority1, sequence, 0)
    }

    /// A one-step Sync from the clock [`foreign_announce`] makes, stating
    /// log interval 0, sent at local time `now` with PTP time `now` + 1000 s.
    fn foreign_sync(last: u8, sequence: u16, now: i64) -> Vec<u8> {
        let header = Header {
            message_type: ptp::SYNC,
            domain: 0,
            flags: 0,
            correction: 0,
            source: PortIdentity {
                clock: ClockIdentity([0x02, 0x11, 0x22, 0xff, 0xfe, 0, 0, last]),
                port: 1,
            },
            sequence_id: sequence,
            log_interval: 0,
        };
        let message = Message::Sync {
            origin_ns: now + 1_000 * S,
        };
        ptp::write(&header, &message).unwrap()
    }

    /// The same, stating log interval `log`.
    fn foreign_announce_stating(last: u8, priority1: u8, sequence: u16, log: i8) -> Vec<u8> {
        let source = PortIdentity {
            clock: ClockIdentity([0x02, 0x11, 0x22, 0xff, 0xfe, 0, 0, last]),
            port: 1,
        };
        let header = Header {
            message_type: ptp::ANNOUNCE,
            domain: 0,
            flags: FLAGS_ANNOUNCE,
            correction: 0,
            source,
            sequence_id: sequence,
            log_interval: log,
        };
        let announce = Announce {
            origin_ns: 0,
            utc_offset: UTC_OFFSET_S,
            priority1,
            clock_class: CLASS_DEFAULT,
            clock_accuracy: ACCURACY_UNKNOWN,
            variance: VARIANCE_UNKNOWN,
            priority2: 128,
            grandmaster: source.clock,
            steps_removed: 0,
            time_source: TIME_SOURCE_INTERNAL_OSCILLATOR,
        };
        ptp::write(&header, &Message::Announce(announce)).unwrap()
    }

    #[test]
    fn a_single_stray_announce_does_not_unseat_a_leader() {
        let mut network = Network::new(vec![clock(1, true, 200, 1_000)]);
        network.run(7.0);
        assert_eq!(network.role(0), Role::Leader);

        // One Announce from a better clock, then nothing more from it.
        let now = network.now;
        network.clocks[0].handle_message(&foreign_announce(9, 100, 1), now);
        assert_eq!(network.role(0), Role::Leader);
        network.run(4.5);
        assert_eq!(network.role(0), Role::Leader);
        // A second one, but more than four announce intervals after the
        // first, does not qualify it either.
        let now = network.now;
        network.clocks[0].handle_message(&foreign_announce(9, 100, 2), now);
        assert_eq!(network.role(0), Role::Leader);
        network.run(2.0);
        assert_eq!(network.role(0), Role::Leader);
    }

    #[test]
    fn a_better_leader_qualifies_after_two_announces() {
        let mut network = Network::new(vec![clock(1, true, 200, 1_000)]);
        network.run(7.0);
        assert_eq!(network.role(0), Role::Leader);

        let now = network.now;
        network.clocks[0].handle_message(&foreign_announce(9, 100, 1), now);
        assert_eq!(network.role(0), Role::Leader);
        network.run(1.0);
        assert_eq!(network.role(0), Role::Leader);
        // The second, one interval later: it qualifies, and is followed.
        let now = network.now;
        network.clocks[0].handle_message(&foreign_announce(9, 100, 2), now);
        assert_eq!(network.role(0), Role::Follower);
        let grandmaster = network.clocks[0].status().follower.grandmaster;
        assert_eq!(
            grandmaster,
            Some(ClockIdentity([0x02, 0x11, 0x22, 0xff, 0xfe, 0, 0, 9]))
        );
    }

    #[test]
    fn a_better_leader_is_followed_whatever_interval_it_states() {
        for stated in [-128i8, -3, 0, 1, 4, 127] {
            for every in [1u32, 2] {
                let case = format!("stated log {stated}, one Announce every {every} s");
                // This clock serves first; the better one joins.
                let mut network =
                    Network::new(vec![clock(1, true, 200, 1_000), clock(2, true, 100, 5_000)]);
                network.misstate = Some((1, stated, every));
                network.running[1] = false;
                network.run(8.0);
                assert_eq!(network.role(0), Role::Leader, "{case}");
                network.running[1] = true;
                let mut yielded = false;
                for _ in 0..(40_000_000_000 / TICK_NS) {
                    network.run(TICK_NS as f64 / 1e9);
                    match network.role(0) {
                        Role::Leader => {
                            assert!(!yielded, "{case}: served again at {}", network.now)
                        }
                        _ => yielded = true,
                    }
                }
                assert!(yielded, "{case}: never yielded");
                assert_eq!(
                    (network.role(0), network.role(1)),
                    (Role::Follower, Role::Leader),
                    "{case}"
                );
                assert!(network.clocks[0].status().locked(), "{case}");

                // The better one serves first; this one joins, and never serves.
                let mut network =
                    Network::new(vec![clock(1, true, 200, 1_000), clock(2, true, 100, 5_000)]);
                network.misstate = Some((1, stated, every));
                network.running[0] = false;
                network.run(8.0);
                network.running[0] = true;
                for _ in 0..(40_000_000_000 / TICK_NS) {
                    network.run(TICK_NS as f64 / 1e9);
                    assert_ne!(
                        network.role(0),
                        Role::Leader,
                        "{case}: served at {}",
                        network.now
                    );
                }
                assert!(network.clocks[0].status().locked(), "{case}");
            }
        }
    }

    /// Runs `seconds`, and returns how long clocks 0 and 1 were both
    /// leader, how many times clock 0 started or stopped serving, and how
    /// many times it started. (Losing and finding a leader again, between
    /// `Follower` and `Listening`, is not counted.)
    fn run_counting(network: &mut Network, seconds: i64) -> (i64, usize, usize) {
        let (mut both_ns, mut changes, mut serves) = (0, 0, 0);
        let mut role = network.role(0);
        for _ in 0..(seconds * 1_000_000_000 / TICK_NS) {
            network.run(TICK_NS as f64 / 1e9);
            if network.role(0) == Role::Leader && network.role(1) == Role::Leader {
                both_ns += TICK_NS;
            }
            if network.role(0) != role {
                if network.role(0) == Role::Leader || role == Role::Leader {
                    changes += 1;
                }
                if network.role(0) == Role::Leader {
                    serves += 1;
                }
                role = network.role(0);
            }
        }
        (both_ns, changes, serves)
    }

    /// How long after a confirmed leader announcing every `every` s
    /// (saying log `stated`) stops, a clock that followed it serves.
    fn takeover_after(stated: i8, every: u32) -> i64 {
        let mut network =
            Network::new(vec![clock(1, true, 100, 1_000), clock(2, true, 200, 5_000)]);
        network.misstate = Some((0, stated, every));
        network.run(30.0);
        assert_eq!(network.role(1), Role::Follower);
        network.running[0] = false;
        let stopped = network.now;
        while network.role(1) != Role::Leader {
            network.run(TICK_NS as f64 / 1e9);
            assert!(network.now - stopped < 120_000_000_000, "never served");
        }
        network.now - stopped
    }

    /// How long a follow-only clock takes to lock to a leader announcing
    /// every `every` s (saying log `stated`) that is already serving.
    fn follow_only_lock_after(stated: i8, every: u32) -> i64 {
        let mut network = Network::new(vec![
            clock(1, true, 100, 1_000),
            clock(2, false, 128, 5_000),
        ]);
        network.misstate = Some((0, stated, every));
        network.running[1] = false;
        network.run(20.5);
        network.running[1] = true;
        let started = network.now;
        while !network.clocks[1].status().locked() {
            network.run(TICK_NS as f64 / 1e9);
            assert!(network.now - started < 60_000_000_000, "never locked");
        }
        network.now - started
    }

    /// `measured` lies from `floor` to just under one `interval` more:
    /// where a receipt time-out's random part (IEEE 1588-2019 9.2.6.12, as
    /// amended by 1588a-2023: uniform from 0 to one announce interval)
    /// lands a figure that was `floor` without it.
    fn assert_within_one_interval(measured: i64, floor: i64, interval: i64, what: &str) {
        assert!(
            (floor..floor + interval).contains(&measured),
            "{what}: {measured} ns, not from {floor} to {} ns",
            floor + interval
        );
    }

    #[test]
    fn a_regular_leaders_loss_and_lock_take_what_they_always_have() {
        // Pinned: for a leader that announces regularly, the time-outs of
        // 0.1.0-alpha.4 (6 s and 8 s after its last Announce, which left
        // 0.5 s and 1 s before it stopped), and the lock times measured
        // before this branch: 1.380 s then, 5 ms more now that the path
        // delay is measured afresh once 6 of the last 8 Syncs agree.
        // The time-outs now have their random part (IEEE 1588-2019
        // 9.2.6.12 as amended): uniform up to one interval more.
        let at_1_s = takeover_after(0, 1);
        let at_2_s = takeover_after(1, 2);
        let lock_2_s = follow_only_lock_after(1, 2);
        let lock_1_s = follow_only_lock_after(-2, 1);
        eprintln!(
            "measured: takeover {at_1_s} ns at 1 s, {at_2_s} ns at 2 s; \
             follow-only lock {lock_2_s} ns at 2 s, {lock_1_s} ns at 1 s"
        );
        assert_within_one_interval(at_1_s, 5_010_000_000, S, "takeover at 1 s");
        assert_within_one_interval(at_2_s, 7_010_000_000, 2 * S, "takeover at 2 s");
        // The first leader now qualifies before it is followed (9.3.2.5):
        // its second Announce, one interval after the first, starts the
        // lock, which then takes what it always has.
        assert_eq!(lock_2_s, 1_385_000_000 + 2 * S);
        assert_eq!(lock_1_s, 1_385_000_000 + S);
    }

    #[test]
    fn after_one_long_gap_a_leaders_death_is_noticed_as_soon_but_served_after_later() {
        // A regular 1 s leader loses one run of 14 Announces (a 15 s gap;
        // we serve beside it for 9 s of that, then yield again), then
        // announces every second. Following, its death is noticed 6 s after
        // its last Announce as always: the 15 s gap was an outage of a
        // leader known to announce every second, not one of its gaps.
        // Serving waits for the guard, which judges it by the largest of its
        // last four gaps: 4 x 15 s while the long one is among them, within
        // its next four Announces.
        let death = |more_announces: u32| {
            let mut network =
                Network::new(vec![clock(1, true, 100, 1_000), clock(2, true, 200, 5_000)]);
            network.misstate = Some((0, 0, 1));
            let mut gaps = vec![1u32; 20];
            gaps.push(15);
            gaps.extend(std::iter::repeat_n(1, 200));
            network.gaps = gaps;
            // Its first Announce reaches us at 6 s; the long gap ends at 41 s.
            network.run(41.0 + more_announces as f64 - 1.0 + 0.5);
            assert_eq!(network.role(1), Role::Follower);
            network.running[0] = false;
            let stopped = network.now;
            let mut cursor = 0;
            network.clocks[1].events(&mut cursor);
            let mut lost = None;
            while network.role(1) != Role::Leader {
                network.run(TICK_NS as f64 / 1e9);
                for timed in network.clocks[1].events(&mut cursor) {
                    if let PtpEvent::LeaderLost { .. } = timed.event {
                        lost.get_or_insert(timed.at_local_ns - stopped);
                    }
                }
            }
            (lost.expect("lost"), network.now - stopped)
        };
        // The loss lands up to one interval (1 s) past its old 5.505 s,
        // by the random part of the time-out (IEEE 1588-2019 9.2.6.12).
        for more in 2..=6 {
            let (lost, served) = death(more);
            eprintln!("measured: {more} Announces after: lost {lost} ns, served {served} ns");
            assert_within_one_interval(lost, 5_505_000_000, S, &format!("{more} after"));
            if more <= 4 {
                assert_eq!(served, 59_510_000_000, "{more} Announces after");
            } else {
                // Served as soon as lost, once the guard trusts its gaps.
                assert_eq!(served, lost + 5_000_000, "{more} Announces after");
            }
        }
    }

    /// One clock alone, hearing scripted Announces from clocks not on any
    /// simulated network: (arrival, last identity byte, priority1, stated
    /// log), in order and on the tick grid. Nothing sends Sync, so nothing
    /// locks; roles and events are what these measure.
    struct Alone {
        clock: OrdinaryClock,
        now: i64,
        script: Vec<(i64, u8, u8, i8)>,
        next: usize,
        sequence: u16,
        cursor: u64,
        /// Every event so far, with its time.
        events: Vec<(i64, PtpEvent)>,
    }

    impl Alone {
        fn new(clock: OrdinaryClock, script: Vec<(i64, u8, u8, i8)>) -> Self {
            Alone {
                clock,
                now: 0,
                script,
                next: 0,
                sequence: 0,
                cursor: 0,
                events: Vec::new(),
            }
        }

        /// Each scripted Announce is followed at once by a one-step Sync
        /// from the same clock: these tests are of Announce timing, and a
        /// leader that announces but sends no Sync is dropped for that
        /// ([`PtpEvent::NoSync`]), which is tested on its own.
        fn step(&mut self) {
            while self.next < self.script.len() && self.script[self.next].0 <= self.now {
                let (_, last, priority1, log) = self.script[self.next];
                self.sequence = self.sequence.wrapping_add(1);
                let bytes = foreign_announce_stating(last, priority1, self.sequence, log);
                self.clock.handle_message(&bytes, self.now);
                let sync = foreign_sync(last, self.sequence, self.now);
                self.clock.handle_message(&sync, self.now);
                self.next += 1;
            }
            for transmit in self.clock.poll(self.now) {
                if let Some(report) = transmit.report {
                    self.clock.sent(report, self.now);
                }
            }
            for timed in self.clock.events(&mut self.cursor) {
                self.events.push((timed.at_local_ns, timed.event));
            }
            self.now += TICK_NS;
        }

        fn run_until(&mut self, until: i64) {
            while self.now < until {
                self.step();
            }
        }

        /// When the first event matching `wanted` at or after `from` came.
        fn first(&self, from: i64, wanted: impl Fn(&PtpEvent) -> bool) -> Option<i64> {
            self.events
                .iter()
                .find(|(at, event)| *at >= from && wanted(event))
                .map(|(at, _)| *at)
        }
    }

    fn foreign_identity(last: u8) -> ClockIdentity {
        ClockIdentity([0x02, 0x11, 0x22, 0xff, 0xfe, 0, 0, last])
    }

    fn last_resort_clock() -> OrdinaryClock {
        OrdinaryClock::new(
            ClockConfig::last_resort(0, identity(2), true),
            ClockModel::fixed(0, 5_000_000_000_000),
        )
    }

    /// The two kinds of clock whose following these pin: one that only
    /// follows, and a clock of last resort (that would serve).
    fn both_kinds() -> [(&'static str, OrdinaryClock); 2] {
        [
            ("follow-only", clock(2, false, 128, 5_000)),
            ("last resort", last_resort_clock()),
        ]
    }

    const S: i64 = 1_000_000_000;

    #[test]
    fn a_leader_that_dies_after_two_announces_is_lost_as_in_alpha4() {
        // Announces from a better clock 9; 0.25 s states log -2, which is
        // held to 1 s.
        // The loss lands up to one interval (as held: 1 s for log -2) past
        // its alpha.4 figure, by the time-out's random part (IEEE
        // 1588-2019 9.2.6.12).
        for (interval_ns, log, lost_after, held_ns) in [
            (250_000_000i64, -2i8, 6_005_000_000i64, S),
            (S, 0, 6_005_000_000, S),
            (2 * S, 1, 8_005_000_000, 2 * S),
        ] {
            for (kind, clock) in both_kinds() {
                let case = format!("{kind}, every {interval_ns} ns");
                let last = 10 * S + interval_ns;
                let mut alone = Alone::new(clock, vec![(10 * S, 9, 100, log), (last, 9, 100, log)]);
                alone.run_until(last + TICK_NS);
                assert_eq!(alone.clock.status().role, Role::Follower, "{case}");
                alone.run_until(last + 60 * S);
                let gone = |e: &PtpEvent| {
                    *e == PtpEvent::LeaderLost {
                        grandmaster: foreign_identity(9),
                    }
                };
                let lost = alone.first(0, gone).expect("lost") - last;
                eprintln!("measured: {case}: lost {lost} ns after the last Announce");
                assert_within_one_interval(lost, lost_after, held_ns, &case);
                if kind == "last resort" {
                    // No leader and not serving yet, saying so; then
                    // serving 48 s after the dead one's last Announce, as
                    // only one gap of it is known.
                    let held = alone
                        .first(0, |e| {
                            *e == PtpEvent::NotServing(NotServing::HeardBetterClock)
                        })
                        .expect("said it was held");
                    assert_eq!(held, last + lost, "{case}");
                    let served = alone
                        .first(last, |e| matches!(e, PtpEvent::Serving { .. }))
                        .expect("served");
                    eprintln!("measured: {case}: served {} ns after", served - last);
                    assert_eq!(served, last + 48_005_000_000, "{case}");
                }
            }
        }
    }

    #[test]
    fn a_lesser_clock_heard_is_reported_for_6_s_though_not_followed() {
        let config = ClockConfig::preferred(0, identity(2), 10, 10);
        let mut clock = OrdinaryClock::new(config, ClockModel::fixed(0, 5_000_000_000_000));
        assert!(clock.status().lesser_heard.is_none());
        let bytes = foreign_announce(9, 255, 1);
        clock.handle_message(&bytes, S);
        let heard = clock.status().lesser_heard.expect("heard");
        assert_eq!(heard.grandmaster, foreign_identity(9));
        assert_eq!(heard.priority1, 255);
        assert_eq!(clock.status().follower.state, LockState::NoLeader);
        clock.poll(S + 5 * S);
        assert!(clock.status().lesser_heard.is_some());
        clock.poll(S + 7 * S);
        assert!(clock.status().lesser_heard.is_none());
    }

    #[test]
    fn held_by_the_guard_it_says_it_has_no_leader_and_is_not_serving() {
        let mut alone = Alone::new(
            last_resort_clock(),
            vec![(10 * S, 9, 100, 0), (11 * S, 9, 100, 0)],
        );
        // Lost from 6 s to 7 s after the last Announce: the time-out's
        // random part (IEEE 1588-2019 9.2.6.12) adds up to one interval.
        alone.run_until(11 * S + 7_005_000_000 + TICK_NS);
        let status = alone.clock.status();
        assert_eq!(status.role, Role::Listening);
        assert_eq!(status.follower.state, LockState::NoLeader);
        assert_eq!(status.grandmaster(), None);
        assert!(!status.locked() && !status.serving());
        assert_eq!(status.not_serving, Some(NotServing::HeardBetterClock));
        let tail: Vec<PtpEvent> = alone.events[alone.events.len() - 2..]
            .iter()
            .map(|e| e.1)
            .collect();
        assert_eq!(
            tail,
            vec![
                PtpEvent::LeaderLost {
                    grandmaster: foreign_identity(9)
                },
                PtpEvent::NotServing(NotServing::HeardBetterClock),
            ]
        );
        // Serving clears it.
        alone.run_until(11 * S + 48_005_000_000 + TICK_NS);
        let status = alone.clock.status();
        assert!(status.serving());
        assert_eq!(status.not_serving, None);
    }

    /// IEEE 1588-2019 9.2.6.12, as written (`ptp.serve-hold` off): a clock
    /// that lost its leader serves when the receipt time-out expires, not
    /// 48 to 64 s on.
    #[test]
    fn under_the_standard_election_a_lost_leader_is_not_waited_for() {
        let mut config = ClockConfig::last_resort(0, identity(2), true);
        config.election = Election::STANDARD;
        let mut alone = Alone::new(
            OrdinaryClock::new(config, ClockModel::fixed(0, 5_000_000_000_000)),
            vec![(10 * S, 9, 100, 0), (11 * S, 9, 100, 0)],
        );
        alone.run_until(11 * S + 7_005_000_000 + TICK_NS);
        let status = alone.clock.status();
        assert_eq!(status.follower.state, LockState::NoLeader);
        assert!(status.serving(), "{:?}", status.not_serving);
        assert_eq!(status.not_serving, None);
    }

    #[test]
    fn a_leader_back_from_an_outage_that_dies_soon_is_lost_in_6_s() {
        // Clock 9 announces every second from 0 to 20 s, is silent for
        // `outage` s, announces `more` times a second apart, and dies.
        for outage in [10i64, 63, 65, 200] {
            for more in 1..=4i64 {
                for (kind, clock) in both_kinds() {
                    let serving_kind = kind == "last resort";
                    // A clock serving when it returns is not unseated by
                    // its one Announce.
                    if serving_kind && more == 1 {
                        continue;
                    }
                    let case = format!("{kind}, {outage} s out, {more} more");
                    let back = 20 * S + outage * S;
                    let mut script: Vec<_> = (0..=20).map(|k| (k * S, 9, 100, 0i8)).collect();
                    script.extend((0..more).map(|k| (back + k * S, 9, 100, 0i8)));
                    let last = back + (more - 1) * S;
                    let mut alone = Alone::new(clock, script);
                    alone.run_until(last + 70 * S);
                    let gone = |e: &PtpEvent| matches!(e, PtpEvent::LeaderLost { .. });
                    let Some(lost) = alone.first(back, gone) else {
                        // Back with one Announce after the record of it
                        // has gone (its foreign-leader window is four
                        // intervals): not qualified, so not followed, and
                        // so not lost (IEEE 1588-2019 9.3.2.5).
                        assert!(more == 1 && !serving_kind, "{case}: never lost");
                        continue;
                    };
                    let lost = lost - last;
                    eprintln!("measured: {case}: lost {lost} ns after");
                    // From 6 s to 7 s: the random part of the time-out
                    // (IEEE 1588-2019 9.2.6.12).
                    assert_within_one_interval(lost, 6_005_000_000, S, &case);
                    if serving_kind {
                        // The guard: the outage is a gap while the record
                        // lasts (64 s), capped at 16 s; after that only the
                        // gaps since its return count.
                        // Otherwise it serves as soon as it loses it.
                        let wait = match (outage, more) {
                            (10, _) => 40_005_000_000,
                            (63, _) => 64_005_000_000,
                            (_, 2) => 48_005_000_000,
                            _ => lost,
                        };
                        let served = alone
                            .first(last, |e| matches!(e, PtpEvent::Serving { .. }))
                            .expect("served");
                        eprintln!("measured: {case}: served {} ns after", served - last);
                        assert_eq!(served, last + wait, "{case}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_better_leader_that_dies_soon_gives_way_at_once_to_the_one_before() {
        // A (clock 1) serves; the clock under test follows it. B (clock 3,
        // better) joins, unheard by A, announces twice and dies. The clock
        // under test follows B, and when B times out follows A again at
        // once, as A is still announcing.
        for leader_capable in [false, true] {
            let tested = if leader_capable {
                last_resort_clock()
            } else {
                clock(2, false, 128, 5_000)
            };
            let mut network = Network::new(vec![
                tested,
                clock(1, true, 120, 1_000),
                clock(3, true, 100, 9_000),
            ]);
            network.blocked = vec![(2, 1)];
            network.running[2] = false;
            network.run(20.0);
            assert!(network.clocks[0].status().locked());
            network.running[2] = true;
            while network.clocks[2].announces_sent < 2 {
                network.run(TICK_NS as f64 / 1e9);
            }
            let last_b = network.now - TICK_NS + PATH_NS;
            network.running[2] = false;
            let stopped = network.now;
            let mut events = Vec::new();
            let mut cursor = 0;
            network.clocks[0].events(&mut cursor);
            for _ in 0..(60 * S / TICK_NS) {
                network.run(TICK_NS as f64 / 1e9);
                assert_ne!(network.role(0), Role::Leader);
                events.extend(network.clocks[0].events(&mut cursor));
            }
            let case = format!("leader capable {leader_capable}");
            let at = |wanted: PtpEvent| {
                events
                    .iter()
                    .find(|t| t.event == wanted)
                    .map(|t| t.at_local_ns)
                    .unwrap_or_else(|| panic!("{case}: no {wanted:?}: {events:?}"))
            };
            let lost = at(PtpEvent::LeaderLost {
                grandmaster: identity(3).clock,
            });
            let again = at(PtpEvent::Following {
                grandmaster: identity(1).clock,
            });
            let locked = at(PtpEvent::Locked {
                grandmaster: identity(1).clock,
            });
            assert_eq!(lost, again, "{case}");
            eprintln!("measured: {case}: B lost {} ns after its last Announce, A locked {} ns after B stopped", lost - last_b, locked - stopped);
            // From 6 s to 7 s after B's last Announce: the time-out's
            // random part (IEEE 1588-2019 9.2.6.12).
            assert_within_one_interval(lost - last_b, 6_004_920_000, S, &case);
            // Locked to A within a second of losing B, as before: lost at
            // 6.0 s, locked by 7 s, before the random part. Measured now:
            // see the line printed above.
            assert!(locked - lost < S, "{case}");
        }
    }

    /// What a clock did over 600 s while a better clock 9 announced with
    /// the gaps given (in ns, taken in turn), from `start` (negative: it
    /// was announcing before this clock started).
    struct Outcome {
        /// Times it started or stopped serving after the better clock's
        /// first Announce reached it.
        changes: usize,
        /// Times it started serving after that.
        serves: usize,
        /// Time it served after that: the better clock is leader all along,
        /// so this is time with two leaders.
        both_ns: i64,
        /// Times it lost the better clock and found it again.
        lost: usize,
    }

    fn under_schedule(clock: OrdinaryClock, gaps_ns: &[i64], start: i64) -> Outcome {
        let mut script = Vec::new();
        let (mut at, mut turn) = (start, 0);
        while at < 600 * S {
            if at >= 0 {
                script.push((at, 9, 100, 0i8));
            }
            at += gaps_ns[turn % gaps_ns.len()];
            turn += 1;
        }
        let first = script[0].0;
        let mut alone = Alone::new(clock, script);
        let mut outcome = Outcome {
            changes: 0,
            serves: 0,
            both_ns: 0,
            lost: 0,
        };
        let mut role = alone.clock.status().role;
        while alone.now < 600 * S {
            alone.step();
            let now_role = alone.clock.status().role;
            if alone.now > first {
                if now_role == Role::Leader {
                    outcome.both_ns += TICK_NS;
                }
                if now_role != role && (now_role == Role::Leader || role == Role::Leader) {
                    outcome.changes += 1;
                    if now_role == Role::Leader {
                        outcome.serves += 1;
                    }
                }
            }
            role = now_role;
        }
        outcome.lost = alone
            .events
            .iter()
            .filter(|(at, e)| *at > first && matches!(e, PtpEvent::LeaderLost { .. }))
            .count();
        outcome
    }

    /// Gaps from 0.5 s to 12 s, at random (a fixed sequence), on the tick
    /// grid.
    fn random_gaps(seed: u64, count: usize) -> Vec<i64> {
        let mut x = seed;
        (0..count)
            .map(|_| {
                x = mix(x);
                let steps = (12 * S - S / 2) / TICK_NS;
                S / 2 + (x % (steps as u64 + 1)) as i64 * TICK_NS
            })
            .collect()
    }

    #[test]
    fn irregular_announcers_are_rarely_served_beside() {
        let schedules: Vec<(String, Vec<i64>)> = [
            vec![1, 7],
            vec![1, 15],
            vec![1, 31],
            vec![2, 14],
            vec![1, 1, 1, 13],
        ]
        .into_iter()
        .map(|gaps| (format!("{gaps:?} s"), gaps.iter().map(|g| g * S).collect()))
        .chain((1..=4u64).map(|seed| (format!("random {seed}"), random_gaps(seed, 400))))
        .collect();
        for (name, gaps) in &schedules {
            for (joins, start) in [("it joins", 10 * S), ("we join", -100 * S - 300_000_000)] {
                let case = format!("{name}, {joins}");
                let serving = under_schedule(last_resort_clock(), gaps, start);
                let following = under_schedule(clock(2, false, 128, 5_000), gaps, start);
                // Measured on these: at most 3 changes and 1 serve (1, 1, 1,
                // 13: it trusts three short gaps until it hears the long
                // one, and serves 9 s in it); random gaps, at most 9.9 s
                // served beside it before it qualifies (over 40 seeds, up to
                // 22.7 s; review saw 31.1 s on others: not a bound).
                // Following, both kinds lose it once, in its first long gap,
                // and know that gap from then on; at 1, 1, 1, 13 its short
                // gaps are known first, so the 13 s gap is taken for an
                // outage each time: 37 losses in 600 s.
                assert!(serving.changes <= 4, "{case}");
                assert!(serving.serves <= 1, "{case}");
                assert!(serving.both_ns <= 20 * S, "{case}");
                assert_eq!(following.both_ns, 0, "{case}");
                let most = if name.starts_with("[1, 1, 1, 13]") {
                    37
                } else {
                    1
                };
                assert!(following.lost <= most && serving.lost <= most, "{case}");
            }
        }
    }

    #[test]
    fn a_leader_with_irregular_gaps_is_yielded_to_once() {
        for stated in [-3i8, 0] {
            // 1 s then 31 s is over the 16 s cap on a gap, but 3 x 16 s
            // still outlasts 31 s: it is bounded too.
            for gaps in [
                vec![1u32, 7],
                vec![1, 15],
                vec![1, 31],
                vec![2, 14],
                vec![1, 1, 1, 13],
            ] {
                let largest_ns = *gaps.iter().max().unwrap() as i64 * 1_000_000_000;
                let bound_ns = 3 * largest_ns + 1_000_000_000;
                // Three short gaps then a long one: the guard trusts the
                // short ones until it has heard the long one, so it serves
                // once in the first long gap.
                let max_changes = if gaps.len() > 2 { 3 } else { 2 };
                for it_joins in [true, false] {
                    let case = format!(
                        "stated log {stated}, gaps {gaps:?}, {}",
                        if it_joins { "it joins" } else { "we join" }
                    );
                    let mut network =
                        Network::new(vec![clock(1, true, 200, 1_000), clock(2, true, 100, 5_000)]);
                    network.misstate = Some((1, stated, 1));
                    network.gaps = gaps.to_vec();
                    let first = if it_joins { 1 } else { 0 };
                    network.running[first] = false;
                    network.run(if it_joins { 8.0 } else { 40.0 });
                    network.running[first] = true;
                    let (both_ns, changes, serves) = run_counting(&mut network, 600);
                    assert!(
                        both_ns <= bound_ns,
                        "{case}: two leaders for {} s",
                        both_ns as f64 / 1e9
                    );
                    assert!(
                        changes <= max_changes && serves <= 1,
                        "{case}: flapped ({changes}, {serves})"
                    );
                    // It may be between losing the leader in a long gap
                    // and finding it again, but it is not serving.
                    assert_ne!(network.role(0), Role::Leader, "{case}");
                }
            }
        }
    }

    #[test]
    fn a_slow_leader_that_understates_its_interval_is_yielded_to_once() {
        for stated in [-3i8, 0] {
            for gap_s in [4i64, 8, 16] {
                // Two leaders at once only until its third Announce to reach
                // us (the first two show its real interval, the third is
                // judged by it), and before its first: no clock can know of
                // a leader it has not heard. So at most three of its
                // intervals, plus a margin for delivery and ticks.
                let bound_ns = 3 * gap_s * 1_000_000_000 + 1_000_000_000;
                for it_joins in [true, false] {
                    let case = format!(
                        "stated log {stated}, every {gap_s} s, {}",
                        if it_joins { "it joins" } else { "we join" }
                    );
                    let mut network =
                        Network::new(vec![clock(1, true, 200, 1_000), clock(2, true, 100, 5_000)]);
                    network.misstate = Some((1, stated, gap_s as u32));
                    let first = if it_joins { 1 } else { 0 };
                    network.running[first] = false;
                    network.run(if it_joins { 8.0 } else { 40.0 });
                    let before = network.role(0);
                    network.running[first] = true;
                    let (both_ns, changes, serves) = run_counting(&mut network, 200);
                    assert!(
                        both_ns <= bound_ns,
                        "{case}: two leaders for {} s",
                        both_ns as f64 / 1e9
                    );
                    if it_joins {
                        assert_eq!(before, Role::Leader, "{case}");
                        assert_eq!((changes, serves), (1, 0), "{case}: flapped");
                    } else {
                        assert!(
                            changes <= 2 && serves <= 1,
                            "{case}: flapped ({changes}, {serves})"
                        );
                    }
                    assert_eq!(
                        (network.role(0), network.role(1)),
                        (Role::Follower, Role::Leader),
                        "{case}"
                    );
                    assert!(network.clocks[0].status().locked(), "{case}");
                }
            }
        }
    }

    #[test]
    fn an_honest_slow_leader_heard_while_listening_is_never_served_beside() {
        // Log 3 (every 8 s) and log 4 (every 16 s). The leader starts at 0,
        // serves from 6 s, and its Announces reach us at 6 + n - 1 s, then
        // every n s; we start a few seconds before one of them.
        for (stated, every, we_start) in [(3i8, 8u32, 10.0), (4, 16, 18.0)] {
            let mut network =
                Network::new(vec![clock(1, true, 200, 1_000), clock(2, true, 100, 5_000)]);
            network.misstate = Some((1, stated, every));
            network.running[0] = false;
            network.run(we_start);
            network.running[0] = true;
            let (_, _, serves) = run_counting(&mut network, 200);
            assert_eq!(serves, 0, "log {stated}: served");
            assert_eq!(network.role(0), Role::Follower, "log {stated}");
            assert!(network.clocks[0].status().locked(), "log {stated}");
        }
    }

    #[test]
    fn switching_to_another_clock_when_the_leader_goes_says_it_was_lost() {
        // 0 serves; 1 follows it, and also hears clock 9 (worse than 0,
        // better than 1) announce once a second.
        let mut network =
            Network::new(vec![clock(1, true, 100, 1_000), clock(2, true, 200, 2_000)]);
        let mut sequence = 0u16;
        let tick = |network: &mut Network, sequence: &mut u16| {
            network.run(TICK_NS as f64 / 1e9);
            if network.now % 1_000_000_000 == 0 {
                *sequence += 1;
                let now = network.now;
                network.clocks[1].handle_message(&foreign_announce(9, 150, *sequence), now);
            }
        };
        while network.now < 12_000_000_000 {
            tick(&mut network, &mut sequence);
        }
        assert_eq!(network.role(1), Role::Follower);
        network.running[0] = false;
        while network.now < 20_000_000_000 {
            tick(&mut network, &mut sequence);
            assert_ne!(network.role(1), Role::Leader);
        }
        let other = ClockIdentity([0x02, 0x11, 0x22, 0xff, 0xfe, 0, 0, 9]);
        assert_eq!(network.clocks[1].status().follower.grandmaster, Some(other));
        let events = all_events(&network.clocks[1]);
        let lost = events
            .iter()
            .position(|e| {
                *e == PtpEvent::LeaderLost {
                    grandmaster: identity(1).clock,
                }
            })
            .unwrap_or_else(|| panic!("no LeaderLost: {events:?}"));
        assert_eq!(events[lost + 1], PtpEvent::Following { grandmaster: other });
    }

    #[test]
    fn losing_the_leader_does_not_serve_if_a_better_clock_was_heard() {
        // 0 serves; 1 (better than 2) and 2 follow it. When 0 goes, 1 times
        // out first and is heard, so 2 waits for it. Each time-out has its
        // own random part (IEEE 1588-2019 9.2.6.12), drawn from a generator
        // seeded by the port identity: identities 2 and 4 are chosen so
        // that 1's comes first (17.615 s against 17.815 s), as asserted
        // below.
        let mut network = Network::new(vec![
            clock(1, true, 100, 1_000),
            clock(2, true, 150, 2_000),
            clock(4, true, 200, 3_000),
        ]);
        network.run(12.0);
        assert_eq!(
            (network.role(0), network.role(1), network.role(2)),
            (Role::Leader, Role::Follower, Role::Follower)
        );
        let mut cursors = [0, 0];
        for (index, cursor) in [1, 2].into_iter().zip(cursors.iter_mut()) {
            network.clocks[index].events(cursor);
        }
        let mut lost = [None, None];
        network.running[0] = false;
        for _ in 0..(15_000_000_000 / TICK_NS) {
            network.run(TICK_NS as f64 / 1e9);
            assert_ne!(network.role(2), Role::Leader, "served at {}", network.now);
            for (k, index) in [1, 2].into_iter().enumerate() {
                for timed in network.clocks[index].events(&mut cursors[k]) {
                    if matches!(timed.event, PtpEvent::LeaderLost { .. }) {
                        lost[k].get_or_insert(timed.at_local_ns);
                    }
                }
            }
        }
        let [Some(first), Some(second)] = lost else {
            panic!("both lose 0: {lost:?}");
        };
        eprintln!("measured: 0 lost by 1 at {first} ns, by 2 at {second} ns (local)");
        assert!(first < second, "1 times out first");
        assert_eq!(
            (network.role(1), network.role(2)),
            (Role::Leader, Role::Follower)
        );
        let status = network.clocks[2].status();
        assert!(status.locked());
        assert_eq!(status.grandmaster(), Some(identity(2).clock));
        // It carried the old leader's time across: no step.
        assert_eq!(status.generation, 0);
    }

    #[test]
    fn hostile_timestamps_do_not_panic() {
        // Following (it has a worse priority), and serving (it is better and
        // has been leader a while) when they arrive.
        for priority1 in [200, 10] {
            let mut clock = clock(1, true, priority1, 1_000);
            let mut now = 0;
            while now < 2 * LISTEN_NS {
                clock.poll(now);
                now += TICK_NS;
            }
            let leader = PortIdentity {
                clock: ClockIdentity([0, 0x1d, 0xc1, 0xff, 0xfe, 0, 0, 1]),
                port: 1,
            };
            for bytes in crate::follower::tests::hostile_messages(leader) {
                for transmit in clock.handle_message(&bytes, now) {
                    let _ = transmit;
                }
                for transmit in clock.poll(now) {
                    if let Some(report) = transmit.report {
                        clock.sent(report, now);
                    }
                }
                if let Some(model) = clock.clock() {
                    model.ptp_ns(now);
                }
                let mut cursor = 0;
                clock.events(&mut cursor);
                now += 125_000_000;
            }
        }
    }

    #[test]
    fn a_last_resort_leader_announces_255_248_fe_ffff_255_a0() {
        for (valid, flags) in [(false, 0x0008), (true, 0x0008 | 0x0004)] {
            let config = ClockConfig::last_resort(0, identity(1), valid);
            let mut leader = OrdinaryClock::new(config, ClockModel::fixed(0, 0));
            let (header, announce) = first_announce(&mut leader);
            // ptpTimescale, and currentUtcOffsetValid only when the host
            // says so; never traceable, never a leap second.
            assert_eq!(header.flags, flags, "utc_offset_valid {valid}");
            assert_eq!(
                (
                    announce.priority1,
                    announce.clock_class,
                    announce.clock_accuracy,
                    announce.variance,
                    announce.priority2,
                    announce.time_source,
                ),
                (255, 248, 0xfe, 0xffff, 255, 0xa0)
            );
            assert_eq!((announce.steps_removed, announce.utc_offset), (0, 37));
            assert_eq!(announce.grandmaster, identity(1).clock);
        }
    }

    #[test]
    fn it_yields_to_the_avio_description() {
        // As measured (docs/hardware-testing.md): priority 249/120,
        // class 248; identity made up.
        let mut avio_config = config(200, true, 249);
        avio_config.priority2 = 120;
        let avio = OrdinaryClock::new(avio_config, ClockModel::fixed(0, 7_000_000_000_000));
        let last_resort = OrdinaryClock::new(
            ClockConfig::last_resort(0, identity(1), false),
            ClockModel::fixed(0, 1_000_000_000_000),
        );
        // The last resort is serving before the AVIO appears.
        let mut network = Network::new(vec![last_resort, avio]);
        network.running[1] = false;
        network.run(8.0);
        assert_eq!(network.role(0), Role::Leader);
        network.running[1] = true;
        network.run(12.0);
        assert_eq!(
            (network.role(0), network.role(1)),
            (Role::Follower, Role::Leader)
        );
        assert!(network.clocks[0].status().locked());
        assert!((network.time(0) - network.time(1)).abs() < 100);
    }

    /// A clock serving by quality, its own time starting at `epoch_s`.
    fn by_quality(last: u8, epoch_s: i64) -> OrdinaryClock {
        OrdinaryClock::new(
            ClockConfig::by_quality(0, identity(last), false),
            ClockModel::fixed(0, epoch_s * 1_000_000_000),
        )
    }

    #[test]
    fn a_clock_serving_by_quality_announces_its_true_quality_at_the_computer_priorities() {
        assert_eq!((COMPUTER_PRIORITY1, DEFAULT_PRIORITY), (250, 128));
        let free = ClockQuality::free_running();
        assert_eq!(
            (
                free.clock_class,
                free.clock_accuracy,
                free.offset_scaled_log_variance,
                free.time_source
            ),
            (248, 0xfe, 0xffff, 0xa0)
        );
        assert_eq!(ClockQuality::default(), free);
        for (valid, flags) in [(false, 0x0008), (true, 0x0008 | 0x0004)] {
            let config = ClockConfig::by_quality(4, identity(1), valid);
            assert!(config.leader_capable);
            assert_eq!((config.domain, config.quality), (4, free));
            let mut leader = OrdinaryClock::new(config, ClockModel::fixed(0, 0));
            let (header, announce) = first_announce(&mut leader);
            assert_eq!((header.flags, header.domain), (flags, 4));
            assert_eq!(
                (
                    announce.priority1,
                    announce.clock_class,
                    announce.clock_accuracy,
                    announce.variance,
                    announce.priority2,
                    announce.time_source,
                ),
                (250, 248, 0xfe, 0xffff, 128, 0xa0)
            );
        }
        // Every constructor states the same, true, quality.
        for config in [
            ClockConfig::last_resort(0, identity(1), false),
            ClockConfig::preferred(0, identity(1), 10, 20),
            ClockConfig::follow_only(0, identity(1)),
        ] {
            assert_eq!(config.quality, free);
        }
    }

    /// Review M2: the offset announced is the one configured (the
    /// service takes it from this machine's sources), not a constant; once
    /// a leader stating its offset as valid was followed, the leader's is
    /// carried on when this clock takes over.
    #[test]
    fn the_utc_offset_announced_is_configured_or_the_leaders() {
        /// The next Announce `index` sends after the network's now.
        fn next_announce(network: &mut Network, index: usize) -> Announce {
            let start = network.now;
            for step in 1..=400 {
                for t in network.clocks[index].poll(start + step * 10_000_000) {
                    if let Ok((_, Message::Announce(a))) = ptp::parse(&t.bytes) {
                        return a;
                    }
                }
            }
            panic!("no Announce in 4 s")
        }
        let mut first = config(1, true, 200);
        first.utc_offset = 38;
        let mut network = Network::new(vec![OrdinaryClock::new(
            first,
            ClockModel::fixed(0, 1_000 * S),
        )]);
        assert_eq!(first_announce(&mut network.clocks[0]).1.utc_offset, 38);
        // A clock at the default offset follows a leader stating 36,
        // valid, and announces 36 once it serves in its place.
        let mut leader = config(1, true, 2);
        leader.utc_offset = 36;
        let mut network = Network::new(vec![
            OrdinaryClock::new(leader, ClockModel::fixed(0, 1_000 * S)),
            clock(2, true, 200, 5_000),
        ]);
        network.run(20.0);
        assert_eq!(network.role(1), Role::Follower);
        network.running[0] = false;
        network.run(80.0);
        assert_eq!(network.role(1), Role::Leader);
        assert_eq!(next_announce(&mut network, 1).utc_offset, 36);
    }

    #[test]
    fn the_utc_offset_validity_follows_the_host_as_it_changes() {
        let mut leader = OrdinaryClock::new(
            ClockConfig::by_quality(0, identity(1), true),
            ClockModel::fixed(0, 0),
        );
        let (header, _) = first_announce(&mut leader);
        assert_eq!(header.flags, 0x0008 | 0x0004);
        // The system clock stopped being kept: the next Announce says so.
        leader.set_utc_offset_valid(false);
        let mut flags = None;
        let mut now = LISTEN_NS;
        while flags.is_none() {
            now += TICK_NS;
            for transmit in leader.poll(now) {
                if let Ok((header, Message::Announce(_))) = ptp::parse(&transmit.bytes) {
                    flags = Some(header.flags);
                }
            }
        }
        assert_eq!(flags, Some(0x0008));
    }

    #[test]
    fn the_quality_announced_is_the_quality_configured() {
        let mut config = ClockConfig::by_quality(0, identity(1), false);
        config.quality = ClockQuality {
            clock_class: 6,
            clock_accuracy: 0x21,
            offset_scaled_log_variance: 0x4e5d,
            time_source: 0x20,
        };
        let mut leader = OrdinaryClock::new(config, ClockModel::fixed(0, 0));
        let (_, announce) = first_announce(&mut leader);
        assert_eq!(
            (
                announce.clock_class,
                announce.clock_accuracy,
                announce.variance,
                announce.time_source
            ),
            (6, 0x21, 0x4e5d, 0x20)
        );
    }

    #[test]
    fn a_gps_grandmaster_at_128_leads_a_computer_whatever_the_identities() {
        // A GPS-locked grandmaster: class 6, accuracy 100 ns, at 128/128,
        // with a higher identity than the computer's (at 250/128).
        let mut gps = config(200, true, DEFAULT_PRIORITY);
        gps.quality = ClockQuality {
            clock_class: 6,
            clock_accuracy: 0x21,
            offset_scaled_log_variance: 0x4e5d,
            time_source: 0x20,
        };
        let gps = OrdinaryClock::new(gps, ClockModel::fixed(0, 7_000_000_000_000));
        // The computer serves alone first, then yields once it hears it.
        let mut network = Network::new(vec![by_quality(1, 1_000), gps]);
        network.running[1] = false;
        network.run(8.0);
        assert_eq!(network.role(0), Role::Leader);
        network.running[1] = true;
        network.run(12.0);
        assert_eq!(
            (network.role(0), network.role(1)),
            (Role::Follower, Role::Leader)
        );
        assert!(network.clocks[0].status().locked());
        // The computer joining later never leads: it hears the grandmaster
        // while it listens.
        let mut gps = config(200, true, DEFAULT_PRIORITY);
        gps.quality.clock_class = 6;
        let gps = OrdinaryClock::new(gps, ClockModel::fixed(0, 7_000_000_000_000));
        let mut network = Network::new(vec![by_quality(1, 1_000), gps]);
        network.running[0] = false;
        network.run(8.0);
        network.running[0] = true;
        for _ in 0..40 {
            network.run(0.5);
            assert_ne!(network.role(0), Role::Leader);
        }
        assert_eq!(network.role(1), Role::Leader);
    }

    #[test]
    fn computers_serving_by_quality_split_on_identity_and_lead_clocks_of_last_resort() {
        // Two alike: the lower identity leads.
        let mut network = Network::new(vec![by_quality(2, 5_000), by_quality(1, 1_000)]);
        network.run(12.0);
        assert_eq!(
            (network.role(0), network.role(1)),
            (Role::Follower, Role::Leader)
        );
        // At the same priority1, a better stated quality beats the lower
        // identity.
        let mut better = ClockConfig::by_quality(0, identity(2), false);
        better.quality.clock_accuracy = 0x2b;
        let better = OrdinaryClock::new(better, ClockModel::fixed(0, 5_000_000_000_000));
        let mut network = Network::new(vec![better, by_quality(1, 1_000)]);
        network.run(12.0);
        assert_eq!(
            (network.role(0), network.role(1)),
            (Role::Leader, Role::Follower)
        );
        // An older engine's clock of last resort (255/255) follows one
        // serving by quality, even with the lower identity.
        let last_resort = OrdinaryClock::new(
            ClockConfig::last_resort(0, identity(1), false),
            ClockModel::fixed(0, 1_000_000_000_000),
        );
        let mut network = Network::new(vec![last_resort, by_quality(2, 5_000)]);
        network.run(12.0);
        assert_eq!(
            (network.role(0), network.role(1)),
            (Role::Follower, Role::Leader)
        );
    }

    #[test]
    fn a_computer_measures_its_steadiness_against_a_better_clock_and_keeps_it_when_it_leads() {
        // A grandmaster at priority1 128, and a computer serving by
        // quality, which stamps arrivals up to 30 ns late: with none at
        // all the variance measured would be 0, which states nothing
        // (0xFFFF), not the best figure.
        let mut network = Network::new(vec![clock(1, true, 128, 1_000), by_quality(2, 5_000)]);
        network.rx_noise.push((1, 30));
        network.run(15.0);
        assert_eq!(network.role(1), Role::Follower);
        // Not measured yet: not computed.
        assert_eq!(
            network.clocks[1].quality().offset_scaled_log_variance,
            0xffff
        );
        assert_eq!(network.clocks[1].status().steadiness.kept_s2, None);
        network.run(60.0);
        let status = network.clocks[1].status();
        let measured = status.quality.offset_scaled_log_variance;
        assert!(measured < 0x8000, "{measured:#x}");
        assert_eq!(status.steadiness.measured_against, Some(identity(1).clock));
        let kept = status.steadiness.kept_s2.unwrap();
        assert!(kept < 1e-15, "{kept}");
        // What is announced is the figure kept, held within 7.6.3.3's
        // hysteresis of the last estimate.
        let latest = i32::from(crate::steadiness::offset_scaled_log_variance(kept));
        assert!(
            (i32::from(measured) - latest).abs() < crate::steadiness::HYSTERESIS,
            "{measured:#x} {latest:#x}"
        );
        assert!(status.offset_ns.is_some());
        // The grandmaster goes: the computer leads, and announces the
        // steadiness it measured.
        network.running[0] = false;
        network.run(30.0);
        assert_eq!(network.role(1), Role::Leader);
        assert_eq!(network.clocks[1].own_announce().variance, measured);
        assert_eq!(network.clocks[1].status().steadiness.kept_s2, Some(kept));
        assert_eq!(network.clocks[1].status().offset_ns, None);
    }

    /// A clock that only follows measures it against the leader it follows,
    /// here a computer at priority1 250, though it reports 128 itself.
    #[test]
    fn a_clock_that_only_follows_measures_its_steadiness_against_any_leader() {
        let mut follower = OrdinaryClock::new(
            ClockConfig::follow_only(0, identity(9)),
            ClockModel::fixed(0, 3_000_000_000_000),
        );
        assert_eq!(follower.own_announce().priority1, DEFAULT_PRIORITY);
        follower.config.utc_offset_valid = true;
        let mut network = Network::new(vec![by_quality(2, 5_000), follower]);
        network.rx_noise.push((1, 30));
        network.run(75.0);
        assert_eq!(network.role(1), Role::Follower);
        let measured = network.clocks[1].status().steadiness;
        assert_eq!(measured.measured_against, Some(identity(2).clock));
        assert!(measured.kept_s2.is_some());
    }

    #[test]
    fn the_steadier_computer_leads_when_the_better_clock_goes_and_they_never_swap() {
        // A grandmaster at 128; two computers, the one with the better
        // identity (2) stamping arrivals up to 200 µs late, the other (3)
        // up to 5 µs; and a clock that only follows.
        let mut network = Network::new(vec![
            clock(1, true, 128, 1_000),
            by_quality(2, 5_000),
            by_quality(3, 7_000),
            clock(9, false, 128, 3_000),
        ]);
        network.rx_noise = vec![(1, 200_000), (2, 5_000)];
        network.run(90.0);
        let noisy = network.clocks[1].status();
        let steady = network.clocks[2].status();
        let (noisy_v, steady_v) = (
            noisy.quality.offset_scaled_log_variance,
            steady.quality.offset_scaled_log_variance,
        );
        assert!(steady_v < noisy_v, "{steady_v:#x} {noisy_v:#x}");
        assert!(noisy_v < 0xffff);
        let follower_generation = network.clocks[3].status().generation;
        // The grandmaster goes: the steadier computer leads, whatever its
        // identity, and everything follows it without a step.
        network.running[0] = false;
        network.run(40.0);
        assert_eq!(
            (network.role(1), network.role(2), network.role(3)),
            (Role::Follower, Role::Leader, Role::Follower)
        );
        let follower = network.clocks[3].status();
        assert_eq!(follower.grandmaster(), Some(identity(3).clock));
        assert_eq!(
            follower.generation, follower_generation,
            "the follower stepped"
        );
        assert_eq!(network.clocks[2].status().generation, steady.generation);
        assert!((network.time(3) - network.time(2)).abs() < 100_000);
        // And it stays so: the noisy one, following a peer, takes no new
        // value, and the leader's is frozen.
        for _ in 0..10 {
            network.run(30.0);
            assert_eq!(network.role(2), Role::Leader);
            assert_eq!(network.role(1), Role::Follower);
            assert_eq!(
                network.clocks[1].quality().offset_scaled_log_variance,
                noisy_v
            );
            assert_eq!(
                network.clocks[2].quality().offset_scaled_log_variance,
                steady_v
            );
        }
        assert_eq!(network.clocks[3].status().generation, follower_generation);
    }

    #[test]
    fn steadiness_measured_against_a_peer_is_not_announced() {
        let mut network = Network::new(vec![by_quality(1, 1_000), by_quality(2, 5_000)]);
        network.running[1] = false;
        network.run(10.0);
        network.running[1] = true;
        network.run(90.0);
        assert_eq!(network.role(1), Role::Follower);
        let status = network.clocks[1].status();
        // Measured, as it is against any leader, but no evidence that it
        // is the steadier of the two: not announced.
        assert!(status.steadiness.variance_s2.is_some());
        assert_eq!(status.steadiness.kept_s2, None);
        assert_eq!(status.quality.offset_scaled_log_variance, 0xffff);
        assert_eq!(network.role(0), Role::Leader);
    }

    /// A computer that measured its steadiness with the kernel's stamps,
    /// then serves and loses them, states the calls' own error, once.
    #[test]
    fn a_leader_that_loses_the_kernels_stamps_announces_the_wider_variance() {
        let mut clock = by_quality(1, 1_000);
        clock.departure_took(0);
        // As measured against a better clock: 1 µs of receive scatter.
        clock.steadiness = Some((2e-12, identity(9).clock));
        clock.reported_variance.update(2e-12);
        clock.stated_with_stamps = Some(1e-12);
        let measured = clock.quality().offset_scaled_log_variance;
        // A stamp missed now and then changes nothing.
        for _ in 0..crate::steadiness::MAX_DEPARTURES {
            clock.departure_took(0);
            clock.departure_took(400_000);
        }
        assert_eq!(clock.quality().offset_scaled_log_variance, measured);
        // None any more: (200 µs)² in it.
        for _ in 0..crate::steadiness::MAX_DEPARTURES {
            clock.departure_took(400_000);
        }
        let wider = clock.quality().offset_scaled_log_variance;
        assert_eq!(
            wider,
            crate::steadiness::offset_scaled_log_variance(4e-8 + 2e-12)
        );
        assert!(wider > measured, "{wider:#x} {measured:#x}");
        // And it stands again: no following each change of the calls.
        for _ in 0..crate::steadiness::MAX_DEPARTURES {
            clock.departure_took(40_000_000);
        }
        assert_eq!(clock.quality().offset_scaled_log_variance, wider);
    }

    #[test]
    fn a_variance_configured_is_announced_as_configured() {
        let mut config = ClockConfig::by_quality(0, identity(2), false);
        config.quality.offset_scaled_log_variance = 0x4e5d;
        let computer = OrdinaryClock::new(config, ClockModel::fixed(0, 5_000_000_000_000));
        let mut network = Network::new(vec![clock(1, true, 128, 1_000), computer]);
        network.run(80.0);
        assert!(network.clocks[1].status().steadiness.kept_s2.is_some());
        assert_eq!(network.clocks[1].own_announce().variance, 0x4e5d);
    }

    #[test]
    fn a_better_computer_joining_takes_over_carrying_the_time_on_so_nothing_steps() {
        // An incumbent computer (identity 2) leads, a follow-only clock
        // follows it; a computer with the better identity (1), whose own
        // time is 4000 s away, joins.
        let mut network = Network::new(vec![
            by_quality(2, 5_000),
            clock(9, false, 128, 3_000),
            by_quality(1, 1_000),
        ]);
        network.running[2] = false;
        network.run(15.0);
        assert_eq!(network.role(0), Role::Leader);
        assert!(network.clocks[1].status().locked());
        let before = network.clocks[1].status().generation;
        network.running[2] = true;
        // It follows the incumbent until locked, then takes over.
        network.run(4.0);
        assert_eq!(network.role(2), Role::Follower);
        network.run(30.0);
        assert_eq!(
            (network.role(0), network.role(1), network.role(2)),
            (Role::Follower, Role::Follower, Role::Leader)
        );
        // Nobody stepped: the follow-only clock kept its generation, and
        // all three give one time.
        let follower = network.clocks[1].status();
        assert!(follower.locked());
        assert_eq!(follower.grandmaster(), Some(identity(1).clock));
        assert_eq!(follower.generation, before, "the follower stepped");
        assert_eq!(network.clocks[0].status().generation, 0);
        assert!((network.time(1) - network.time(2)).abs() < 100_000);
        assert!((network.time(0) - network.time(2)).abs() < 100_000);
    }

    /// IEEE 1588-2019 9.3.3, as written (`ptp.follow-then-take-over`
    /// off): a better computer joining does not follow the incumbent
    /// first. Once it has listened it serves its own time, and the clock
    /// following steps to it: the step the default avoids.
    #[test]
    fn under_the_standard_election_a_better_clock_joining_serves_at_once_and_the_follower_steps() {
        let mut joining = ClockConfig::by_quality(0, identity(1), false);
        joining.election = Election::STANDARD;
        let mut network = Network::new(vec![
            by_quality(2, 5_000),
            clock(9, false, 128, 3_000),
            OrdinaryClock::new(joining, ClockModel::fixed(0, 1_000 * S)),
        ]);
        network.running[2] = false;
        network.run(15.0);
        assert_eq!(network.role(0), Role::Leader);
        let before = network.clocks[1].status().generation;
        network.running[2] = true;
        let mut followed = false;
        for _ in 0..40 {
            network.run(0.25);
            followed |= network.role(2) == Role::Follower;
        }
        assert!(!followed, "it followed the worse incumbent first");
        assert_eq!(
            (network.role(0), network.role(1), network.role(2)),
            (Role::Follower, Role::Follower, Role::Leader)
        );
        network.run(20.0);
        let follower = network.clocks[1].status();
        assert!(follower.locked());
        assert_eq!(follower.grandmaster(), Some(identity(1).clock));
        assert_ne!(follower.generation, before, "the follower did not step");
        assert!(all_events(&network.clocks[2]).contains(&PtpEvent::Serving { carried_on: false }));
    }

    #[test]
    fn the_avio_description_leads_a_computer_serving_by_quality() {
        // The AVIO as measured (docs/hardware-testing.md): priority 249/120,
        // class 248, accuracy unknown. priority1 is compared before the
        // quality (IEEE 1588-2019 9.3.4): a computer at 250 ranks behind
        // it, whatever the identities (the computer's is the lower here).
        let avio = || {
            let mut avio_config = config(200, true, 249);
            avio_config.priority2 = 120;
            OrdinaryClock::new(avio_config, ClockModel::fixed(0, 7_000_000_000_000))
        };
        // The computer serves alone first, then yields once it hears it.
        let mut network = Network::new(vec![by_quality(1, 1_000), avio()]);
        network.running[1] = false;
        network.run(8.0);
        assert_eq!(network.role(0), Role::Leader);
        network.running[1] = true;
        network.run(12.0);
        assert_eq!(
            (network.role(0), network.role(1)),
            (Role::Follower, Role::Leader)
        );
        assert!(network.clocks[0].status().locked());
        // Joining a network the AVIO leads, it never leads.
        let mut network = Network::new(vec![by_quality(1, 1_000), avio()]);
        network.running[0] = false;
        network.run(8.0);
        network.running[0] = true;
        for _ in 0..40 {
            network.run(0.5);
            assert_ne!(network.role(0), Role::Leader);
        }
        assert_eq!(network.role(1), Role::Leader);
    }

    #[test]
    fn a_gps_grandmaster_at_128_leads_the_avio_description() {
        let mut gps = config(200, true, DEFAULT_PRIORITY);
        gps.quality.clock_class = 6;
        gps.quality.clock_accuracy = 0x21;
        let gps = OrdinaryClock::new(gps, ClockModel::fixed(0, 9_000_000_000_000));
        // The AVIO has the lower identity, and leads until the appliance
        // appears.
        let mut avio_config = config(3, true, 249);
        avio_config.priority2 = 120;
        let avio = OrdinaryClock::new(avio_config, ClockModel::fixed(0, 7_000_000_000_000));
        let mut network = Network::new(vec![avio, gps]);
        network.running[1] = false;
        network.run(8.0);
        assert_eq!(network.role(0), Role::Leader);
        network.running[1] = true;
        network.run(12.0);
        assert_eq!(
            (network.role(0), network.role(1)),
            (Role::Follower, Role::Leader)
        );
    }

    #[test]
    fn two_last_resort_clocks_split_on_identity_only() {
        let mut low = OrdinaryClock::new(
            ClockConfig::last_resort(0, identity(1), false),
            ClockModel::fixed(0, 1_000_000_000_000),
        );
        let mut high = OrdinaryClock::new(
            ClockConfig::last_resort(0, identity(2), true),
            ClockModel::fixed(0, 5_000_000_000_000),
        );
        // Everything that ranks them is equal but the identity.
        let (_, a) = first_announce(&mut low);
        let (_, b) = first_announce(&mut high);
        let (a, b) = (a.rank(), b.rank());
        assert_eq!((a.0, a.1, a.2, a.3, a.4), (b.0, b.1, b.2, b.3, b.4));
        assert!(a.5 < b.5);

        let mut network = Network::new(vec![
            OrdinaryClock::new(
                ClockConfig::last_resort(0, identity(2), true),
                ClockModel::fixed(0, 5_000_000_000_000),
            ),
            OrdinaryClock::new(
                ClockConfig::last_resort(0, identity(1), false),
                ClockModel::fixed(0, 1_000_000_000_000),
            ),
        ]);
        network.run(12.0);
        assert_eq!(
            (network.role(0), network.role(1)),
            (Role::Follower, Role::Leader)
        );
    }

    /// Every event the clock has, from the start.
    fn all_events(clock: &OrdinaryClock) -> Vec<PtpEvent> {
        let mut cursor = 0;
        clock
            .events(&mut cursor)
            .into_iter()
            .map(|t| t.event)
            .collect()
    }

    fn ns_clock(last: u8, priority1: u8, epoch_ns: i64) -> OrdinaryClock {
        OrdinaryClock::new(
            config(last, true, priority1),
            ClockModel::fixed(0, epoch_ns),
        )
    }

    /// Runs `seconds` in 5 ms steps, and returns for each clock the
    /// largest jump in the time it gives from one tick to the next, the
    /// time in ms until the first step in which clock `leader` serves (if
    /// it does), and how many ms more than one clock served.
    fn run_handing_over(
        network: &mut Network,
        leader: usize,
        seconds: f64,
    ) -> (Vec<i64>, Option<u64>, u64) {
        let mut held: Vec<Option<ClockModel>> = network.clocks.iter().map(|c| c.clock()).collect();
        let mut largest = vec![0i64; network.clocks.len()];
        let (mut took_over_ms, mut both_ms) = (None, 0);
        let steps = (seconds * 200.0) as u64;
        for step in 0..steps {
            let until = network.now + 5_000_000;
            while network.now < until {
                network.run(TICK_NS as f64 / 1e9);
                for (i, c) in network.clocks.iter().enumerate() {
                    if let Some(model) = c.clock() {
                        if let Some(before) = held[i] {
                            let jump = model.ptp_ns(network.now) - before.ptp_ns(network.now);
                            if jump.abs() > largest[i].abs() {
                                largest[i] = jump;
                            }
                        }
                        held[i] = Some(model);
                    }
                }
            }
            if network.role(leader) == Role::Leader {
                took_over_ms.get_or_insert(step * 5);
            }
            let leaders = (0..network.clocks.len())
                .filter(|&i| network.role(i) == Role::Leader)
                .count();
            if leaders > 1 {
                both_ms += 5;
            }
        }
        (largest, took_over_ms, both_ms)
    }

    /// Whether clock `index` said [`PtpEvent::TimeStepped`] at any time.
    fn stepped(network: &Network, index: usize) -> bool {
        all_events(&network.clocks[index])
            .iter()
            .any(|e| matches!(e, PtpEvent::TimeStepped { .. }))
    }

    /// The Announce priority1s clock `index` sent in `sent[from..]`.
    fn announced_priority1(network: &Network, from: usize, index: u8) -> Vec<u8> {
        network.sent[from..]
            .iter()
            .filter_map(|bytes| match ptp::parse(bytes) {
                Ok((header, Message::Announce(announce))) if header.source == identity(index) => {
                    Some(announce.priority1)
                }
                _ => None,
            })
            .collect()
    }

    /// Runs `seconds`, and returns the largest jump, in the time clock
    /// `index` gives, from one tick to the next; while it gives none,
    /// the last model it gave is held, as a host would.
    fn run_watching(network: &mut Network, index: usize, seconds: f64) -> i64 {
        let mut held: Option<ClockModel> = network.clocks[index].clock();
        let mut largest = 0i64;
        let until = network.now + (seconds * 1e9) as i64;
        while network.now < until {
            network.run(TICK_NS as f64 / 1e9);
            if let Some(model) = network.clocks[index].clock() {
                if let Some(before) = held {
                    let jump = model.ptp_ns(network.now) - before.ptp_ns(network.now);
                    if jump.abs() > largest.abs() {
                        largest = jump;
                    }
                }
                held = Some(model);
            }
        }
        largest
    }

    #[test]
    fn serving_from_a_seed_continues_it_exactly() {
        let seed = ClockModel {
            local_ref: 123_456_789,
            ptp_ref: 1_797_000_000_123_000_000,
            drift: 12e-6,
        };
        let mut network = Network::new(vec![OrdinaryClock::new(
            ClockConfig::last_resort(0, identity(1), false),
            seed,
        )]);
        network.run(8.0);
        assert_eq!(network.role(0), Role::Leader);
        // The seed itself, not a copy rebased somewhere.
        assert_eq!(network.clocks[0].clock(), Some(seed));
        assert_eq!(network.time(0), seed.ptp_ns(network.now));
        assert_eq!(network.clocks[0].status().generation, 0);
        assert_eq!(
            all_events(&network.clocks[0]),
            vec![PtpEvent::Serving { carried_on: false }]
        );
    }

    #[test]
    fn yielding_emits_one_time_step_of_the_true_size() {
        // A last resort serving 1,000 s; a better leader at 5,000 s joins.
        let last_resort = OrdinaryClock::new(
            ClockConfig::last_resort(0, identity(1), false),
            ClockModel::fixed(0, 1_000_000_000_000),
        );
        let mut network = Network::new(vec![last_resort, clock(2, true, 100, 5_000)]);
        network.running[1] = false;
        network.run(8.0);
        network.running[1] = true;
        let jump = run_watching(&mut network, 0, 15.0);
        assert_eq!(network.role(0), Role::Follower);

        let events = all_events(&network.clocks[0]);
        let steps: Vec<i64> = events
            .iter()
            .filter_map(|e| match e {
                PtpEvent::TimeStepped { by_ns } => Some(*by_ns),
                _ => None,
            })
            .collect();
        assert_eq!(steps.len(), 1, "{events:?}");
        let true_size = 4_000_000_000_000;
        assert!((steps[0] - true_size).abs() < 1_000, "step {}", steps[0]);
        // The step reported is the one the time given actually took.
        assert!((jump - steps[0]).abs() < 1_000, "jump {jump}");
        assert_eq!(network.clocks[0].status().generation, 1);
        let grandmaster = identity(2).clock;
        assert_eq!(
            events,
            vec![
                PtpEvent::Serving { carried_on: false },
                PtpEvent::Following { grandmaster },
                PtpEvent::TimeStepped { by_ns: steps[0] },
                PtpEvent::Locked { grandmaster },
            ]
        );
    }

    #[test]
    fn a_yield_within_the_slew_limit_slews_and_beyond_it_steps() {
        let leader_epoch = 5_000_000_000_000;
        for (offset_ns, slews) in [
            (SLEW_LIMIT_NS - 100_000, true),
            (-(SLEW_LIMIT_NS - 100_000), true),
            (SLEW_LIMIT_NS + 100_000, false),
            (-(SLEW_LIMIT_NS + 100_000), false),
        ] {
            // The last resort runs `offset_ns` behind the better leader.
            let last_resort = OrdinaryClock::new(
                ClockConfig::last_resort(0, identity(1), false),
                ClockModel::fixed(0, leader_epoch - offset_ns),
            );
            let mut network = Network::new(vec![last_resort, ns_clock(2, 100, leader_epoch)]);
            network.running[1] = false;
            network.run(8.0);
            network.running[1] = true;
            let jump = run_watching(&mut network, 0, 20.0);
            assert_eq!(network.role(0), Role::Follower);
            let events = all_events(&network.clocks[0]);
            let status = network.clocks[0].status();
            if slews {
                let by = events
                    .iter()
                    .find_map(|e| match e {
                        PtpEvent::Slewing { by_ns, duration_ns } => Some((*by_ns, *duration_ns)),
                        _ => None,
                    })
                    .unwrap_or_else(|| panic!("offset {offset_ns}: {events:?}"));
                assert!((by.0 - offset_ns).abs() < 1_000, "slew {by:?}");
                assert!((by.1 - (offset_ns.abs() as f64 / SLEW_RATE) as i64).abs() < 20_000_000);
                assert!(!events
                    .iter()
                    .any(|e| matches!(e, PtpEvent::TimeStepped { .. })));
                assert_eq!(status.generation, 0);
                // No jump, ever, in the time given: it moves at SLEW_RATE.
                assert!(jump.abs() < 1_000, "offset {offset_ns}: jump {jump}");
            } else {
                assert!(!events.iter().any(|e| matches!(e, PtpEvent::Slewing { .. })));
                let step = events
                    .iter()
                    .find_map(|e| match e {
                        PtpEvent::TimeStepped { by_ns } => Some(*by_ns),
                        _ => None,
                    })
                    .unwrap_or_else(|| panic!("offset {offset_ns}: {events:?}"));
                assert!((step - jump).abs() < 1_000, "step {step}, jump {jump}");
                assert!(
                    (jump - offset_ns).abs() < 1_000,
                    "offset {offset_ns}: jump {jump}"
                );
                assert_eq!(status.generation, 1);
            }
            // Either way it ends on the leader's time.
            assert!(
                (network.time(0) - network.time(1)).abs() < 100,
                "offset {offset_ns}: {} ns apart",
                network.time(0) - network.time(1)
            );
        }
    }

    /// A leader slewed while it is followed: said in the state, and nothing that
    /// a stream goes by changes. There is a time throughout, it never jumps, no
    /// event comes and the generation stays.
    #[test]
    fn a_slewed_leader_is_said_and_no_stream_is_disturbed() {
        for ppm in [185e-6, -185e-6] {
            let leader = ns_clock(2, 100, 5_000_000_000_000);
            let follower = ClockConfig::follow_only(0, identity(1));
            let follower = OrdinaryClock::new(follower, ClockModel::fixed(0, 0));
            let mut network = Network::new(vec![follower, leader]);
            network.run(40.0);
            let before = network.clocks[0].status();
            assert_eq!(before.follower.state, LockState::Locked);
            let told = all_events(&network.clocks[0]).len();
            let own = network.clocks[1].own_time;
            network.clocks[1].own_time = ClockModel {
                local_ref: network.now,
                ptp_ref: own.ptp_ns(network.now),
                drift: own.drift + ppm,
            };
            let (mut unsure, mut last) = (0, None::<ClockModel>);
            for _ in 0..4_000 {
                network.run(0.01);
                let status = network.clocks[0].status();
                assert!(status.locked());
                unsure += u32::from(status.follower.state == LockState::Unsure);
                // What another network is told of it is no better.
                let told = network.clocks[0].home_word(network.now).spread_ns;
                assert!(Some(told) >= status.follower.time_error_ns);
                let model = network.clocks[0].clock().expect("a time throughout");
                let jump = last.map_or(0, |last| {
                    model.ptp_ns(network.now) - last.ptp_ns(network.now)
                });
                // A path delay measured meanwhile, as ever; the correction itself
                // goes out by 2 us at a look.
                assert!(jump.abs() < 100_000, "{ppm}: a jump of {jump} ns");
                last = Some(model);
            }
            assert!((100..1_000).contains(&unsure), "{ppm}: {unsure} looks");
            let after = network.clocks[0].status();
            assert_eq!(after.follower.state, LockState::Locked);
            assert_eq!(after.generation, before.generation);
            assert_eq!(all_events(&network.clocks[0]).len(), told);
            assert!((network.time(0) - network.time(1)).abs() < 2_000);
        }
    }

    #[test]
    fn a_served_time_is_never_slewed() {
        // A last resort 0.9 ms behind a better leader yields and slews; the
        // better leader leaves while the slew is under way.
        let leader_epoch = 5_000_000_000_000;
        let last_resort = OrdinaryClock::new(
            ClockConfig::last_resort(0, identity(1), false),
            ClockModel::fixed(0, leader_epoch - 900_000),
        );
        let mut network = Network::new(vec![last_resort, ns_clock(2, 100, leader_epoch)]);
        network.running[1] = false;
        network.run(8.0);
        network.running[1] = true;
        while !all_events(&network.clocks[0])
            .iter()
            .any(|e| matches!(e, PtpEvent::Slewing { .. }))
        {
            network.run(TICK_NS as f64 / 1e9);
            assert!(network.now < 40_000_000_000, "never slewed");
        }
        network.run(1.0);
        network.running[1] = false;
        while network.role(0) != Role::Leader {
            network.run(TICK_NS as f64 / 1e9);
        }
        // Serving now, part-way through what was a 9 s slew: the time served
        // runs at the rate followed, and does not move on.
        let served = network.clocks[0].clock().unwrap();
        assert!(served.drift.abs() < 1e-6, "drift {}", served.drift);
        let before = all_events(&network.clocks[0]).len();
        for _ in 0..(15_000_000_000 / TICK_NS) {
            network.run(TICK_NS as f64 / 1e9);
            assert_eq!(network.clocks[0].clock(), Some(served));
        }
        assert_eq!(all_events(&network.clocks[0]).len(), before);
    }

    #[test]
    fn retaking_after_the_better_leader_leaves_carries_its_time() {
        let last_resort = OrdinaryClock::new(
            ClockConfig::last_resort(0, identity(1), false),
            ClockModel::fixed(0, 1_000_000_000_000),
        );
        let mut network = Network::new(vec![last_resort, clock(2, true, 100, 5_000)]);
        network.running[1] = false;
        network.run(8.0);
        network.running[1] = true;
        network.run(10.0);
        assert_eq!(network.role(0), Role::Follower);

        network.running[1] = false;
        let jump = run_watching(&mut network, 0, 7.0);
        assert_eq!(network.role(0), Role::Leader);
        let better_time = 5_000_000_000_000 + network.now;
        assert!(
            (network.time(0) - better_time).abs() < 200,
            "{} ns off",
            network.time(0) - better_time
        );
        assert!(jump.abs() < 200, "jump {jump}");
        let grandmaster = identity(2).clock;
        let events = all_events(&network.clocks[0]);
        assert_eq!(
            events[events.len() - 2..],
            [
                PtpEvent::LeaderLost { grandmaster },
                PtpEvent::Serving { carried_on: true },
            ]
        );
        // Taking over carried the time on: no second step.
        assert_eq!(network.clocks[0].status().generation, 1);
    }

    #[test]
    fn events_are_numbered_and_read_once_per_cursor() {
        let mut network = Network::new(vec![clock(1, true, 200, 1_000)]);
        network.run(8.0);
        let mut cursor = 0;
        let first = network.clocks[0].events(&mut cursor);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].sequence, 1);
        assert_eq!(first[0].at_local_ns, LISTEN_NS);
        assert_eq!(cursor, 1);
        assert!(network.clocks[0].events(&mut cursor).is_empty());
        // Another reader with its own cursor sees the same.
        let mut other = 0;
        assert_eq!(network.clocks[0].events(&mut other), first);
    }

    /// An Announce that claims to come from `identity`, with `sequence`.
    fn announce_as(identity: PortIdentity, sequence: u16) -> Vec<u8> {
        let mut bytes = foreign_announce(0, 255, sequence);
        let header = Header {
            message_type: ptp::ANNOUNCE,
            domain: 0,
            flags: FLAGS_ANNOUNCE,
            correction: 0,
            source: identity,
            sequence_id: sequence,
            log_interval: 0,
        };
        let (_, message) = ptp::parse(&bytes).unwrap();
        let Message::Announce(mut announce) = message else {
            unreachable!()
        };
        announce.grandmaster = identity.clock;
        bytes = ptp::write(&header, &Message::Announce(announce)).unwrap();
        bytes
    }

    fn leaders(network: &Network) -> usize {
        (0..network.clocks.len())
            .filter(|&i| network.running[i] && network.role(i) == Role::Leader)
            .count()
    }

    /// A clock serving alone for `seconds`, hearing each message it sends
    /// `copies` times. Returns it, the time reached, and the numbers of the
    /// Announces it sent.
    fn serve_hearing_itself(copies: usize, seconds: i64) -> (OrdinaryClock, i64, Vec<u16>) {
        serve_hearing_itself_changed(copies, seconds, |_| {})
    }

    /// The same, with each copy heard changed by `change` on the way.
    fn serve_hearing_itself_changed(
        copies: usize,
        seconds: i64,
        change: impl Fn(&mut Vec<u8>),
    ) -> (OrdinaryClock, i64, Vec<u16>) {
        let mut leader = clock(1, true, 128, 1_000);
        let mut announced = Vec::new();
        let mut now = 0;
        while now < seconds * 1_000_000_000 {
            let mut queue = leader.poll(now);
            while let Some(transmit) = queue.pop() {
                if let Some(report) = transmit.report {
                    queue.extend(leader.sent(report, now));
                }
                if let Ok((header, Message::Announce(_))) = ptp::parse(&transmit.bytes) {
                    announced.push(header.sequence_id);
                }
                for copy in 0..copies {
                    let at = now + 10_000 * (copy as i64 + 1);
                    let mut bytes = transmit.bytes.clone();
                    change(&mut bytes);
                    queue.extend(leader.handle_message(&bytes, at));
                }
            }
            now += TICK_NS;
        }
        (leader, now, announced)
    }

    /// Runs a lone clock on for `for_ns`, polling every tick.
    fn idle(clock: &mut OrdinaryClock, now: &mut i64, for_ns: i64) {
        let until = *now + for_ns;
        while *now < until {
            *now += TICK_NS;
            for transmit in clock.poll(*now) {
                if let Some(report) = transmit.report {
                    clock.sent(report, *now);
                }
            }
        }
    }

    #[test]
    fn twins_started_in_the_same_nanosecond_number_apart() {
        let first = |seed: u64| {
            let mut config = config(1, true, 128);
            config.sequence_seed = seed;
            let mut clock = OrdinaryClock::new(config, ClockModel::fixed(0, 1_000));
            first_announce(&mut clock).0.sequence_id
        };
        assert_eq!(first(7), first(7));
        assert_ne!(first(7), first(8));
    }

    #[test]
    fn our_own_announce_heard_three_times_is_no_clash() {
        // Two interfaces on one network, a bridge, or a loop: each Announce
        // comes back three times. It is still this clock's own.
        let (leader, _, announced) = serve_hearing_itself(3, 20);
        assert!(announced.len() >= 14);
        let status = leader.status();
        assert!(status.serving());
        assert_eq!(status.not_serving, None);
    }

    #[test]
    fn our_own_announce_changed_on_the_way_is_no_sign_of_a_twin() {
        // A transparent clock adds to the correction field; something on
        // the way flips a flag bit.
        let (leader, _, announced) = serve_hearing_itself_changed(2, 20, |bytes| {
            bytes[8..16].copy_from_slice(&(12_345i64 << 16).to_be_bytes());
            bytes[7] ^= 0x20;
        });
        assert!(announced.len() >= 14);
        assert!(leader.twin_heard.is_empty());
        assert!(leader.status().serving());
    }

    #[test]
    fn our_own_announces_replayed_late_are_no_clash() {
        let mut leader = clock(1, true, 128, 1_000);
        let mut sent = Vec::new();
        let mut now = 0;
        while now < 40_000_000_000 {
            now += TICK_NS;
            for transmit in leader.poll(now) {
                if let Some(report) = transmit.report {
                    leader.sent(report, now);
                }
                if let Ok((_, Message::Announce(_))) = ptp::parse(&transmit.bytes) {
                    leader.handle_message(&transmit.bytes, now + 10_000);
                    sent.push((now, transmit.bytes));
                }
            }
            // Each Announce comes back again 20 s after it left.
            let late: Vec<Vec<u8>> = sent
                .iter()
                .filter(|(at, _)| *at == now - 20_000_000_000)
                .map(|(_, bytes)| bytes.clone())
                .collect();
            for bytes in late {
                leader.handle_message(&bytes, now);
            }
        }
        // Well past the 16 s of Announces kept byte for byte.
        assert!(sent.len() >= 30);
        assert!(leader.twin_heard.is_empty());
        let status = leader.status();
        assert!(status.serving());
        assert_eq!(status.not_serving, None);
    }

    #[test]
    fn one_forged_announce_with_our_identity_is_no_clash() {
        let (mut leader, mut now, announced) = serve_hearing_itself(1, 13);
        let other = announced.last().unwrap().wrapping_add(1_000);
        leader.handle_message(&announce_as(identity(1), other), now);
        assert!(leader.status().serving());
        idle(&mut leader, &mut now, 17_000_000_000);
        let status = leader.status();
        assert!(status.serving());
        assert_eq!(status.not_serving, None);
        assert!(!all_events(&leader)
            .iter()
            .any(|e| matches!(e, PtpEvent::NotServing(_))));
    }

    #[test]
    fn a_flood_of_forged_announces_with_our_identity_is_held_in_a_few_words() {
        let (mut leader, mut now, announced) = serve_hearing_itself(1, 13);
        let first = announced.last().unwrap().wrapping_add(1_000);
        // 100,000 in a second, each a number it never sent.
        for k in 0..100_000u32 {
            let sequence = first.wrapping_add((k % 30_000) as u16);
            leader.handle_message(&announce_as(identity(1), sequence), now);
            now += 10_000;
            assert!(leader.twin_heard.len() <= CLASH_EVIDENCE);
        }
        // A clash, as two would make.
        assert_eq!(leader.status().not_serving, Some(NotServing::IdentityClash));
    }

    #[test]
    fn an_announce_with_our_identity_we_did_not_send_stops_serving() {
        let (mut leader, mut now, announced) = serve_hearing_itself(1, 13);
        assert!(leader.status().serving());
        let mut cursor = 0;
        leader.events(&mut cursor);

        // A twin: Announces with this clock's identity, numbered apart from
        // its own, once a second.
        let other = announced.last().unwrap().wrapping_add(1_000);
        leader.handle_message(&announce_as(identity(1), other), now);
        idle(&mut leader, &mut now, 1_000_000_000);
        leader.handle_message(&announce_as(identity(1), other.wrapping_add(1)), now);
        let status = leader.status();
        assert_ne!(status.role, Role::Leader);
        assert!(!status.serving());
        assert_eq!(status.not_serving, Some(NotServing::IdentityClash));
        assert!(leader.clock().is_none());
        let events: Vec<PtpEvent> = leader
            .events(&mut cursor)
            .into_iter()
            .map(|t| t.event)
            .collect();
        assert_eq!(
            events,
            vec![PtpEvent::NotServing(NotServing::IdentityClash)]
        );

        // Content that differs from what it sent under the same number is
        // a twin too.
        let (mut leader, now, announced) = serve_hearing_itself(1, 13);
        let last = *announced.last().unwrap();
        let mut forged = announce_as(identity(1), last);
        leader.handle_message(&forged, now);
        forged = announce_as(identity(1), last.wrapping_sub(1));
        leader.handle_message(&forged, now + 500_000_000);
        assert_eq!(leader.status().not_serving, Some(NotServing::IdentityClash));

        // A clock that has sent nothing yet does not start serving while
        // it hears one.
        let mut listening = clock(1, true, 128, 1_000);
        let mut now = 0;
        for second in 0..10u16 {
            listening.handle_message(&announce_as(identity(1), 7 + second), now);
            idle(&mut listening, &mut now, 1_000_000_000);
            assert_eq!(listening.status().role, Role::Listening);
        }
        assert_eq!(
            listening.status().not_serving,
            Some(NotServing::IdentityClash)
        );
    }

    /// Review M1 and the #157 duplicate rule: a clock whose identity this
    /// program made takes a new one, random, when a twin is heard, and
    /// serves under it once it has listened; a forger repeating the old
    /// identity then changes nothing, nor does one who follows the new one.
    /// An Announce of the clock `last`, whose time has come through `path`.
    fn announce_through(last: u8, sequence: u16, path: &[u8]) -> Vec<u8> {
        let mut bytes = foreign_announce(last, 1, sequence);
        let path = path.iter().map(|&last| identity(last).clock);
        path.fold(Path::default(), |path, clock| path.and(clock))
            .append(&mut bytes);
        bytes
    }

    /// A clock that follows clock 9 and is locked, with a leading port beside
    /// it or without: given the same, it gives the same.
    #[test]
    fn a_leading_port_changes_nothing_at_home() {
        let run = |leads: bool| {
            let mut home = clock(5, true, 250, 100);
            home.set_leads(leads.then_some(true));
            let (mut now, mut said) = (S, Vec::new());
            for n in 0..400u16 {
                now += S / 8;
                if n % 8 == 0 {
                    // A path that has not come through this clock changes nothing.
                    let through = announce_through(9, n / 8, &[9, 7]);
                    said.extend(home.handle_message(&through, now));
                }
                said.extend(home.handle_message(&foreign_sync(9, n, now), now));
                for transmit in home.poll(now) {
                    if let Some(what) = transmit.report {
                        home.sent(what, now);
                    }
                    said.push(transmit);
                }
                if leads {
                    let _ = home.home_word(now);
                }
            }
            let sent: Vec<_> = said.into_iter().map(|t| t.bytes).collect();
            (sent, format!("{:?}{:?}", home.status(), home.clock()))
        };
        assert_eq!(run(true), run(false));
    }

    #[test]
    fn its_own_other_port_heard_at_home_is_no_twin_while_it_leads() {
        let port_2 = |own: PortIdentity| PortIdentity { port: 2, ..own };
        for leads in [true, false] {
            let (mut leader, mut now, _) = serve_hearing_itself(1, 13);
            leader.config.renew_identity = true;
            leader.set_leads(leads.then_some(true));
            let own = leader.identity();
            for n in 0..4u16 {
                leader.handle_message(&announce_as(port_2(own), 40_000 + n), now);
                idle(&mut leader, &mut now, 500_000_000);
            }
            // Without a leading port it is a twin, as before.
            assert_eq!(leader.identity() == own, leads);
            assert_eq!(!leader.home_word(now).own_ports.is_empty(), leads);
        }
    }

    #[test]
    fn a_leader_that_offers_this_clock_its_own_time_is_left_while_it_leads() {
        for leads in [true, false] {
            let mut home = clock(5, false, 250, 100);
            home.set_leads(leads.then_some(true));
            let mut now = S;
            for n in 0..3 {
                home.handle_message(&announce_through(9, n, &[9]), now);
                now += S;
            }
            let word = home.home_word(now);
            let leader = word.leader.expect("follows it");
            assert_eq!(leader.path.clocks().len(), usize::from(leads));
            home.handle_message(&announce_through(9, 3, &[9, 5, 7]), now);
            // One such Announce changes nothing.
            assert!(home.status().follower.leader.is_some());
            home.handle_message(&announce_through(9, 4, &[9, 5, 7]), now + S);
            assert_eq!(home.status().follower.leader.is_none(), leads);
            assert_eq!(home.home_word(now + S).circle_ns.is_some(), leads);
        }
    }

    /// A list that cannot be read says nothing of a circle: home goes on as
    /// it does without a leading port.
    #[test]
    fn a_leader_whose_list_cannot_be_read_is_followed_all_the_same() {
        let odd = |sequence, kind: u8| {
            let mut bytes = foreign_announce(9, 1, sequence);
            match kind {
                0 => (0..33)
                    .fold(Path::default(), |path, n| path.and(identity(100 + n).clock))
                    .append(&mut bytes),
                _ => {
                    // It states more octets than there are.
                    bytes.extend([0, 8, 0, 16, 1, 2, 3, 4]);
                    bytes[2..4].copy_from_slice(&72u16.to_be_bytes());
                }
            }
            bytes
        };
        for kind in 0..2 {
            let mut home = clock(5, false, 250, 100);
            home.set_leads(Some(true));
            for n in 0..6 {
                home.handle_message(&odd(n, kind), S + i64::from(n) * S);
            }
            let word = home.home_word(6 * S);
            assert!(word.leader.is_some(), "{kind}");
            assert_eq!(word.circle_ns, None);
        }
    }

    #[test]
    fn a_flood_of_names_does_not_push_out_the_leaders_path() {
        let mut home = clock(5, false, 250, 100);
        home.set_leads(Some(true));
        for n in 0..3 {
            home.handle_message(&announce_through(9, n, &[9, 7]), S + i64::from(n) * S);
        }
        for n in 0..1_000u16 {
            let mut other = identity(9);
            other.clock.0[1..3].copy_from_slice(&n.to_be_bytes());
            home.handle_message(&announce_as(other, n), 3 * S);
        }
        let leader = home.home_word(3 * S).leader.expect("follows it");
        assert_eq!(leader.path.clocks().len(), 2);
        assert_eq!(home.led.as_ref().unwrap().paths.len(), PATHS_KEPT);
    }

    /// How long a silent leader is believed: longer while another clock is
    /// there to take over.
    #[test]
    fn homes_word_says_when_its_leader_was_last_heard() {
        let mut home = clock(5, false, 250, 100);
        home.set_leads(Some(true));
        for n in 0..32u16 {
            let now = S + i64::from(n) * S / 8;
            if n % 8 == 0 {
                home.handle_message(&foreign_announce(9, 1, n / 8), now);
            }
            home.handle_message(&foreign_sync(9, n, now), now);
        }
        let last = S + 31 * S / 8;
        let heard = |home: &OrdinaryClock, now| {
            let leader = home.home_word(now).leader.expect("follows it");
            (leader.sync_ns, leader.patience_ns)
        };
        assert_eq!(heard(&home, last + 3 * S), (last, DOUBT_NS));
        home.handle_message(&foreign_announce(8, 2, 1), last + 3 * S);
        assert_eq!(heard(&home, last + 3 * S), (last, STANDBY_NS));
    }

    #[test]
    fn homes_word_says_what_is_left_of_a_slew() {
        let slew = Slew {
            start_ns: S,
            by_ns: -900_000,
        };
        assert_eq!(slew.left_ns(S), 900_000);
        assert_eq!(slew.left_ns(5 * S), 500_000);
        assert_eq!(slew.left_ns(20 * S), 0);
    }

    #[test]
    fn a_twin_makes_a_clock_take_a_new_identity_once() {
        let (mut leader, mut now, announced) = serve_hearing_itself(1, 13);
        leader.config.renew_identity = true;
        let old = leader.identity();
        let mut cursor = 0;
        leader.events(&mut cursor);
        let other = announced.last().unwrap().wrapping_add(1_000);
        leader.handle_message(&announce_as(old, other), now);
        idle(&mut leader, &mut now, 500_000_000);
        leader.handle_message(&announce_as(old, other.wrapping_add(1)), now);
        let new = leader.identity();
        assert_ne!(new, old);
        // The old one was on no Administrator CID: the default one.
        assert_eq!(new.clock.0[..3], [0x3a, 0xa3, 0xf8]);
        let events: Vec<PtpEvent> = leader
            .events(&mut cursor)
            .into_iter()
            .map(|t| t.event)
            .collect();
        assert!(
            events.contains(&PtpEvent::IdentityRenewed {
                from: old.clock,
                to: new.clock
            }),
            "{events:?}"
        );
        // The old identity forged on: no clash now. It serves again.
        for k in 0..20u16 {
            leader.handle_message(&announce_as(old, other.wrapping_add(2 + k)), now);
            idle(&mut leader, &mut now, 1_000_000_000);
        }
        assert!(
            leader.status().serving(),
            "{:?}",
            leader.status().not_serving
        );
        assert_eq!(leader.identity(), new);

        // A forger that follows the new identity too, an Announce a second
        // for two hours (review of #160, B2: this kept the clock out for
        // three). An identity drawn at random is nobody else's, so what
        // carries it is forged: dropped, counted, and the clock serves on.
        let mut sequence = other.wrapping_add(100);
        let start = now;
        while now - start < 7_200_000_000_000 {
            sequence = sequence.wrapping_add(1);
            leader.handle_message(&announce_as(new, sequence), now);
            idle(&mut leader, &mut now, 1_000_000_000);
            assert!(leader.status().serving(), "after {} s", (now - start) / S);
        }
        assert_eq!(leader.identity(), new);
        assert_eq!(leader.status().forged_announces, 7_200);
        // Off (an identity given), or with an allow-list: today's rule, no
        // change.
        for listed in [false, true] {
            let (mut given, mut now, announced) = serve_hearing_itself(1, 13);
            if listed {
                given.config.renew_identity = true;
                given.config.allowed_grandmasters = Some(AllowedGrandmasters::new(&[]).unwrap());
            }
            let id = given.identity();
            let other = announced.last().unwrap().wrapping_add(1_000);
            given.handle_message(&announce_as(id, other), now);
            idle(&mut given, &mut now, 500_000_000);
            given.handle_message(&announce_as(id, other.wrapping_add(1)), now);
            assert_eq!(given.identity(), id);
            assert_eq!(given.status().not_serving, Some(NotServing::IdentityClash));
        }
    }

    /// Review of #160, B3: a leader's UTC offset is announced only while
    /// its time is carried on, and only the last leader's.
    #[test]
    fn a_leaders_utc_offset_is_forgotten_with_its_time() {
        let announced = |clock: &OrdinaryClock| clock.own_announce().utc_offset;
        // A leader stating 99, followed but never locked to (no Syncs):
        // when it goes, the clock serves on its own time.
        let mut network = Network::new(vec![clock(1, true, 2, 1_000), clock(2, true, 200, 5_000)]);
        network.clocks[0].config.utc_offset = 99;
        network.no_sync = vec![0];
        network.run(12.0);
        assert_eq!(network.role(1), Role::Follower);
        network.running[0] = false;
        network.run(80.0);
        assert_eq!(network.role(1), Role::Leader);
        assert!(!all_events(&network.clocks[1]).contains(&PtpEvent::Serving { carried_on: true }));
        assert_eq!(announced(&network.clocks[1]), UTC_OFFSET_S);

        // A leader that says its offset is valid, then one that does not.
        let mut network = Network::new(vec![clock(1, true, 2, 1_000), clock(2, true, 200, 5_000)]);
        network.clocks[0].config.utc_offset = 36;
        network.run(20.0);
        assert_eq!(announced(&network.clocks[1]), 36);
        network.clocks[0].config.utc_offset_valid = false;
        network.run(5.0);
        assert_eq!(announced(&network.clocks[1]), UTC_OFFSET_S);
    }

    /// The day after 31 December 2026, in days since 1970: a leap second can
    /// be at the end of the day before it.
    const LEAP_DAY_END: i64 = 20_819;

    /// A follower that takes over in the last minutes of a UTC day, the
    /// leader having stated `flags` more: what it announces then, UTC offset
    /// and flags, at each of so many `seconds`.
    fn announced_over_midnight(
        flags: u16,
        host: Option<i16>,
        seconds: usize,
    ) -> (Vec<(i16, u16)>, OrdinaryClock) {
        // UTC 23:56:00 at the start.
        let start_s = LEAP_DAY_END * 86_400 - 240 + 37;
        let mut network = Network::new(vec![
            clock(1, true, 2, start_s),
            clock(2, true, 200, start_s + 7),
        ]);
        network.clocks[1].set_known_utc_offset(host);
        network.clocks[1].set_utc_offset_valid(host.is_some());
        network.run(20.0);
        assert_eq!(network.role(0), Role::Leader);
        // The leader announces the leap second as one that carries it does.
        network.clocks[0].carried_utc =
            leap_ahead(flags, 37, start_s * 1_000_000_000).map(|leap| CarriedUtc {
                offset: 37,
                leap: Some(leap),
                host_late_until: None,
                disputed: false,
                doubtful: false,
                said: false,
            });
        network.run(20.0);
        assert_eq!(network.role(1), Role::Follower);
        network.running[0] = false;
        while network.role(1) != Role::Leader {
            network.run(1.0);
        }
        let announced = (0..seconds)
            .map(|_| {
                network.run(1.0);
                let clock = &network.clocks[1];
                (
                    clock.own_announce().utc_offset,
                    clock.announce_flags(network.now),
                )
            })
            .collect();
        (announced, network.clocks.remove(1))
    }

    /// The leader had announced a leap second for the midnight: the clock
    /// that carries its time on announces it too, and at that midnight the
    /// offset is the next one and the flag goes, though the host knows
    /// nothing. Without a flag nothing changes.
    #[test]
    fn a_leap_second_the_lost_leader_announced_is_applied_at_its_midnight() {
        for (flag, after) in [(FLAG_LEAP61, 38), (FLAG_LEAP59, 36)] {
            let (announced, clock) = announced_over_midnight(flag, None, 240);
            let base = FLAG_PTP_TIMESCALE;
            assert_eq!(announced[0], (37, base | flag));
            assert_eq!(*announced.last().unwrap(), (after, base));
            // Once, both together.
            let changes = announced.windows(2).filter(|w| w[0] != w[1]).count();
            assert_eq!(changes, 1, "{announced:?}");
            assert!(!disputed(&clock));
        }
        let (announced, _) = announced_over_midnight(0, None, 240);
        assert!(announced.iter().all(|&a| a == announced[0]));
    }

    fn disputed(clock: &OrdinaryClock) -> bool {
        all_events(clock)
            .iter()
            .any(|e| matches!(e, PtpEvent::UtcOffsetDisputed { .. }))
    }

    /// The host learns of the leap second a minute late, as it may: nothing
    /// is said, and the offset does not go back and forth.
    #[test]
    fn a_host_late_to_know_a_leap_second_disputes_nothing() {
        let (announced, mut clock) = announced_over_midnight(FLAG_LEAP61, Some(37), 240);
        let valid = FLAG_PTP_TIMESCALE | FLAG_UTC_OFFSET_VALID;
        assert_eq!(*announced.last().unwrap(), (38, valid));
        assert!(!disputed(&clock));
        clock.set_known_utc_offset(Some(38));
        assert_eq!(clock.own_announce().utc_offset, 38);
        assert_eq!(clock.announce_flags(0), valid);
    }

    /// When the offset changes, by the flags: to the end of the UTC day, and
    /// not for a flag left standing just after midnight.
    #[test]
    fn a_leap_second_is_at_the_end_of_the_utc_day() {
        let s = 1_000_000_000;
        let midnight = LEAP_DAY_END * DAY_NS + 37 * s;
        let noon = midnight - DAY_NS / 2;
        assert_eq!(leap_ahead(FLAG_LEAP61, 37, noon), Some((midnight + s, 1)));
        assert_eq!(leap_ahead(FLAG_LEAP59, 37, noon), Some((midnight - s, -1)));
        assert_eq!(leap_ahead(0, 37, noon), None);
        assert_eq!(leap_ahead(FLAG_LEAP59 | FLAG_LEAP61, 37, noon), None);
        assert_eq!(leap_ahead(FLAG_LEAP61, 37, midnight + 5 * s), None);
        // The end of 30 June, and no other day.
        let june = noon - 184 * DAY_NS;
        assert_eq!(
            leap_ahead(FLAG_LEAP61, 37, june),
            Some((midnight + s - 184 * DAY_NS, 1))
        );
        for days in (1..184).chain(185..365) {
            assert_eq!(leap_ahead(FLAG_LEAP61, 37, noon - days * DAY_NS), None);
        }
    }

    /// The offset of the leader followed goes with its time until what the
    /// host knows changes. The service says what the host knows every
    /// second, changed or not and known or not; and one that knows another
    /// from the start replaces nothing: said once, not announced as valid.
    #[test]
    fn a_carried_utc_offset_stays_until_the_hosts_changes() {
        let taken_over = |host: &[Option<i16>]| {
            let mut network =
                Network::new(vec![clock(1, true, 100, 1_000), clock(2, true, 200, 5_000)]);
            network.run(20.0);
            network.running[0] = false;
            for &known in host {
                network.clocks[1].set_known_utc_offset(known);
                network.run(40.0);
            }
            assert_eq!(network.role(1), Role::Leader);
            let clock = network.clocks.remove(1);
            let valid = clock.announce_flags(0) & FLAG_UTC_OFFSET_VALID != 0;
            let said = all_events(&clock)
                .iter()
                .filter(|e| matches!(e, PtpEvent::UtcOffsetDisputed { .. }))
                .count();
            (clock.own_announce().utc_offset, valid, said)
        };
        let (a, b) = (Some(37), Some(38));
        assert_eq!(taken_over(&[a, a, a]), (37, true, 0));
        assert_eq!(taken_over(&[a, None, a]), (37, true, 0));
        // A leap second.
        assert_eq!(taken_over(&[a, a, b]), (38, true, 0));
        assert_eq!(taken_over(&[a, None, b]), (38, true, 0));
        // Another from the start, whether or not it is known all the time.
        assert_eq!(taken_over(&[b, b, b]), (37, false, 1));
        assert_eq!(taken_over(&[b, None, b, None, b]), (37, false, 1));
        // First known late: no change of a known one.
        assert_eq!(taken_over(&[None, None, b]), (37, false, 1));
    }

    /// The UTC offset announced follows the host's at a leap second, on this
    /// clock's own time and on that of a leader it followed (IEEE 1588-2019
    /// 9.4).
    #[test]
    fn the_utc_offset_announced_changes_at_a_leap_second() {
        let announced = |network: &mut Network| {
            let before = network.sent.len();
            network.run(1.5);
            network.sent[before..]
                .iter()
                .rev()
                .find_map(|b| match ptp::parse(b) {
                    Ok((h, Message::Announce(a))) if h.source == identity(2) => Some(a.utc_offset),
                    _ => None,
                })
        };
        let clocks = || vec![clock(1, true, 100, 1_000), clock(2, true, 200, 5_000)];
        // On its own time.
        let mut network = Network::new(clocks());
        network.running[0] = false;
        network.run(20.0);
        assert_eq!(announced(&mut network), Some(37));
        network.clocks[1].set_utc_offset(38);
        assert_eq!(announced(&mut network), Some(38));
        // On the time of a leader it followed.
        let mut network = Network::new(clocks());
        network.run(20.0);
        network.running[0] = false;
        network.run(80.0);
        assert_eq!(announced(&mut network), Some(37));
        network.clocks[1].set_utc_offset(38);
        assert_eq!(announced(&mut network), Some(38), "carried on");
    }

    #[test]
    fn a_clash_clears_once_the_twin_goes() {
        let (mut leader, mut now, announced) = serve_hearing_itself(1, 13);
        let other = announced.last().unwrap().wrapping_add(1_000);
        for k in 0..5u16 {
            leader.handle_message(&announce_as(identity(1), other.wrapping_add(k)), now);
            idle(&mut leader, &mut now, 1_000_000_000);
        }
        assert_eq!(leader.status().not_serving, Some(NotServing::IdentityClash));
        // The twin is gone (its last came 1 s ago): after three announce
        // intervals without it the clock elects itself again, listening
        // first.
        idle(&mut leader, &mut now, 1_500_000_000);
        assert_eq!(leader.status().not_serving, Some(NotServing::IdentityClash));
        idle(&mut leader, &mut now, 1_000_000_000);
        assert_eq!(leader.status().not_serving, None);
        assert_eq!(leader.status().role, Role::Listening);
        idle(&mut leader, &mut now, 16_500_000_000);
        assert!(leader.status().serving());
    }

    #[test]
    fn a_clash_never_leaves_two_leaders() {
        // (seed of the first, seed of the second, when the second starts):
        // the second joining a running leader; both at once.
        for (seed_a, seed_b, b_starts) in
            [(1_000, 5_000, 7.0), (1_000, 5_000, 0.0), (1_234, 987, 0.0)]
        {
            let case = format!("case {seed_a}/{seed_b}/{b_starts}");
            let mut network = Network::new(vec![
                clock(1, true, 128, seed_a),
                clock(1, true, 128, seed_b),
            ]);
            network.echo = true;
            network.together = b_starts == 0.0;
            if b_starts > 0.0 {
                network.running[1] = false;
                network.run(b_starts);
                network.running[1] = true;
            }
            // Two may serve at once until each has heard two Announces
            // from the other; after that, never.
            network.run(LISTEN_NS as f64 / 1e9 + 3.0);
            let mut one_leader_since = None;
            for _ in 0..(60_000_000_000 / TICK_NS) {
                network.run(TICK_NS as f64 / 1e9);
                let leaders = leaders(&network);
                assert!(leaders <= 1, "{case}: two leaders at {} ns", network.now);
                if leaders == 1 {
                    one_leader_since.get_or_insert(network.now);
                } else {
                    one_leader_since = None;
                }
            }
            // And the network is not left without one: one of the two
            // serves, and stays serving, while the other stands aside.
            let since = one_leader_since.unwrap_or_else(|| panic!("{case}: no leader at the end"));
            assert!(network.now - since > 20_000_000_000, "{case}");
            if b_starts > 0.0 {
                // The one already serving carries on.
                assert_eq!(network.role(0), Role::Leader, "{case}");
            } else {
                // Both stopped, and one came back.
                for (index, clock) in network.clocks.iter().enumerate() {
                    assert!(
                        all_events(clock)
                            .contains(&PtpEvent::NotServing(NotServing::IdentityClash)),
                        "{case}: clock {index} never stopped"
                    );
                }
            }
        }
    }

    #[test]
    fn a_follow_only_clock_says_why_it_does_not_serve() {
        let status = clock(1, false, 128, 1_000).status();
        assert_eq!(status.not_serving, Some(NotServing::FollowOnly));
        assert!(!status.serving());
    }

    #[test]
    fn alone_it_listens_then_becomes_grandmaster() {
        // Six seconds: three of the AES67 default announce interval (2 s),
        // so one lost Announce from a real leader is not enough to serve
        // beside it.
        let mut network = Network::new(vec![clock(1, true, 128, 1_000)]);
        network.run(5.9);
        assert_eq!(network.role(0), Role::Listening);
        assert!(network.clocks[0].clock().is_none());
        network.run(0.2);
        assert_eq!(network.role(0), Role::Leader);
        let status = network.clocks[0].status();
        assert!(status.locked());
        assert_eq!(status.grandmaster(), Some(status.identity));
        assert_eq!(network.time(0), 1_000_000_000_000 + network.now);
    }

    /// `buf` with the sdoId nibble (octet 0 high) or alternateTimeTransmitterFlag
    /// (octet 0 bit 0, so the high byte of flagField) set.
    fn with_sdo(mut buf: Vec<u8>) -> Vec<u8> {
        buf[0] |= 0x10;
        buf
    }

    fn with_alternate_time_transmitter(mut buf: Vec<u8>) -> Vec<u8> {
        buf[6] |= 0x01;
        buf
    }

    #[test]
    fn messages_of_another_sdo_or_marked_alternate_time_transmitter_are_not_used() {
        // Two Announces with distinct sequenceIds, a second apart: the
        // first leader qualifies before it is followed (IEEE 1588-2019
        // 9.3.2.5).
        let announces = [foreign_announce(7, 100, 1), foreign_announce(7, 100, 2)];
        let sync = foreign_sync(7, 1, 0);
        for (case, mark) in [
            ("plain", (|b| b) as fn(Vec<u8>) -> Vec<u8>),
            ("sdo", with_sdo),
            ("alternate", with_alternate_time_transmitter),
        ] {
            let heard = case == "plain";
            let sync = mark(sync.clone());
            // Followed (or not) by a follower.
            let mut c = clock(1, false, 128, 1_000);
            for (k, announce) in announces.iter().enumerate() {
                c.handle_message(&mark(announce.clone()), k as i64 * S);
            }
            assert_eq!(c.status().follower.leader.is_some(), heard, "{case}");
            // A Sync of a leader followed is not measured either.
            let mut c = clock(1, false, 128, 1_000);
            for (k, announce) in announces.iter().enumerate() {
                c.handle_message(announce, k as i64 * S);
            }
            let before = c.status().follower.sync_count;
            c.handle_message(&sync, 1_000);
            let after = c.status().follower.sync_count;
            assert_eq!(after > before, heard, "sync {case}");
        }
    }

    #[test]
    fn a_worse_announce_of_another_sdo_or_marked_alternate_time_transmitter_is_not_remembered() {
        let worse = foreign_announce(7, 255, 1);
        for (case, bytes, heard) in [
            ("plain", worse.clone(), true),
            ("sdo", with_sdo(worse.clone()), false),
            (
                "alternate",
                with_alternate_time_transmitter(worse.clone()),
                false,
            ),
        ] {
            let mut c = clock(1, true, 100, 1_000);
            c.handle_message(&bytes, 0);
            assert_eq!(c.status().lesser_heard.is_some(), heard, "{case}");
        }
    }

    #[test]
    fn a_follow_only_clock_never_becomes_leader() {
        let mut network = Network::new(vec![clock(1, false, 128, 1_000)]);
        network.run(20.0);
        assert_eq!(network.role(0), Role::Listening);
        assert!(network.clocks[0].poll(network.now).is_empty());
    }

    /// IEEE 1588-2008 7.6.2.4 Table 5 and 9.2.2; 1588-2019 7.6.2.5 Table
    /// 4 (backlog F70): a follow-only clock (`--no-serve`, and any clock
    /// under the ST 2059-2 follow-only profile) reports clockClass 255 in
    /// its DEFAULT_DATA_SET, in its PARENT_DATA_SET while it follows no
    /// one, and in its status; and it never sends an Announce, alone or
    /// following. A clock that may serve keeps its configured 248. Its
    /// priority1 and priority2 are the profiles' 128 (1588-2019 I.3.2).
    #[test]
    fn a_follow_only_clock_reports_class_255_and_never_announces() {
        use ptp::management::{id, DefaultDs, ParentDs};
        let ask = |clock: &mut OrdinaryClock, asked, now| {
            let reply = clock.handle_message(&management_get(0, asked), now);
            management_data(&reply, asked)
        };
        let mut st = config(3, true, 128);
        st.profile = PtpProfile::St2059_2;
        for (case, config) in [("no serve", config(3, false, 128)), ("ST 2059-2", st)] {
            let mut alone = OrdinaryClock::new(config, ClockModel::fixed(0, 0));
            let default = DefaultDs::parse(&ask(&mut alone, id::DEFAULT_DATA_SET, 0)).unwrap();
            assert!(default.slave_only, "{case}");
            assert_eq!((default.priority1, default.priority2), (128, 128), "{case}");
            assert_eq!(default.clock_class, 255, "{case}");
            let parent = ParentDs::parse(&ask(&mut alone, id::PARENT_DATA_SET, 0)).unwrap();
            assert_eq!(parent.grandmaster_class, 255, "{case}");
            assert_eq!(alone.status().quality.clock_class, 255, "{case}");

            // Alone, then following a leader: nothing it sends is an
            // Announce.
            let mut network = Network::new(vec![OrdinaryClock::new(
                config,
                ClockModel::fixed(0, 5_000_000_000),
            )]);
            network.run(20.0);
            network.clocks.push(clock(1, true, 100, 1_000));
            network.running.push(true);
            network.run(20.0);
            assert_eq!(network.role(0), Role::Follower, "{case}");
            assert!(network.clocks[0].status().locked(), "{case}");
            let own = config.identity;
            let announced = network.sent.iter().any(|bytes| {
                matches!(
                    ptp::parse(bytes),
                    Ok((header, Message::Announce(_))) if header.source == own
                )
            });
            assert!(!announced, "{case}");
            let now = network.now;
            let default =
                DefaultDs::parse(&ask(&mut network.clocks[0], id::DEFAULT_DATA_SET, now)).unwrap();
            assert_eq!(default.clock_class, 255, "{case}");
            // Following, its parent's quality is the leader's.
            let parent =
                ParentDs::parse(&ask(&mut network.clocks[0], id::PARENT_DATA_SET, now)).unwrap();
            assert_eq!(parent.grandmaster_class, 248, "{case}");
        }
        let mut serving = clock(1, true, 128, 1_000);
        let default = DefaultDs::parse(&ask(&mut serving, id::DEFAULT_DATA_SET, 0)).unwrap();
        assert!(!default.slave_only);
        assert_eq!(default.clock_class, 248);
    }

    /// A Delay_Req from `last`'s port 1, numbered `sequence`.
    fn delay_req(last: u8, sequence: u16) -> Vec<u8> {
        ptp::write(
            &Header {
                message_type: ptp::DELAY_REQ,
                domain: 0,
                flags: 0,
                correction: 0,
                source: config(last, false, 128).identity,
                sequence_id: sequence,
                log_interval: 0x7f,
            },
            &Message::DelayReq { origin_ns: 0 },
        )
        .unwrap()
    }

    /// A clock serving, from `LISTEN_NS`.
    fn serving() -> OrdinaryClock {
        let mut leader = clock(1, true, 128, 1_000);
        leader.poll(0);
        leader.poll(LISTEN_NS);
        assert_eq!(leader.status().role, Role::Leader);
        leader
    }

    #[test]
    fn delay_reqs_at_128_a_second_are_all_answered() {
        // The fastest either profile lets a follower ask (ST 2059-2's
        // logMinDelayReqInterval at its least, -7), for 10 s.
        let mut leader = serving();
        let step = 1_000_000_000 / 128;
        let mut answered = 0;
        for n in 0..1280u16 {
            let at = LISTEN_NS + i64::from(n) * step;
            leader.poll(at);
            answered += leader.handle_message(&delay_req(7, n), at).len();
        }
        assert_eq!(answered, 1280);
        assert_eq!(leader.status().delay_reqs_refused, 0);
    }

    #[test]
    fn delay_reqs_beyond_the_rate_are_not_answered() {
        // One requester asking 10 000 times in a second.
        let mut leader = serving();
        let mut answered = 0;
        for n in 0..10_000u16 {
            let at = LISTEN_NS + i64::from(n) * 100_000;
            leader.poll(at);
            answered += leader.handle_message(&delay_req(7, n), at).len();
        }
        assert!(answered <= 128 + 32, "{answered} answered");
        assert_eq!(leader.status().delay_reqs_refused, 10_000 - answered as u64);

        // 200 requesters asking 50 times a second each, for 2 s: 20 000
        // in all, at most 1024 a second (and 256 at once) answered from
        // the shared total, and as each becomes established, at most 2 a
        // second (and 4 at once) more from its own reserve.
        let mut leader = serving();
        let mut answered = 0;
        for n in 0..100u16 {
            for requester in 0..200u16 {
                let at = LISTEN_NS + i64::from(n) * 20_000_000 + i64::from(requester) * 1_000;
                let last = (requester % 250) as u8;
                let mut bytes = delay_req(last, n);
                // A distinct port number for each requester.
                bytes[28..30].copy_from_slice(&(requester + 1).to_be_bytes());
                leader.poll(at);
                answered += leader.handle_message(&bytes, at).len();
            }
        }
        let reserves = 200 * (DELAY_REQ_BURST_RESERVED + 2 * DELAY_REQ_RATE_RESERVED) as usize;
        assert!(answered <= 2 * 1024 + 256 + reserves, "{answered} answered");
        assert!(answered >= 2 * 1024 - 64, "{answered} answered");
    }

    #[test]
    fn a_host_changing_identity_at_each_request_cannot_starve_another() {
        // From one address, 10 000 requests a second, each from a new port
        // identity; beside it a follower at 128 a second from another.
        let mut leader = serving();
        let forger = Some(Ipv4Addr::new(192, 0, 2, 66));
        let follower = Some(Ipv4Addr::new(192, 0, 2, 7));
        let mut answered = 0;
        for n in 0..10_000u32 {
            let at = LISTEN_NS + i64::from(n) * 100_000;
            leader.poll(at);
            let mut bytes = delay_req(9, n as u16);
            bytes[28..30].copy_from_slice(&(n as u16).to_be_bytes());
            bytes[27] = (n >> 16) as u8;
            leader.handle_message_from(&bytes, at, forger);
            if n % 78 == 0 {
                answered += leader
                    .handle_message_from(&delay_req(7, n as u16), at, follower)
                    .len();
            }
        }
        assert_eq!(answered, 10_000usize.div_ceil(78));
    }

    /// Security review 2 part 3, F-25: requests at 10 000 a second, each
    /// from a new (spoofed) address and a new port identity, drained the
    /// one total, so a follower already answered was refused.
    #[test]
    fn a_flood_from_spoofed_addresses_and_identities_cannot_starve_an_established_follower() {
        let mut leader = serving();
        let follower = Some(Ipv4Addr::new(192, 0, 2, 7));
        let mut sequence = 0u16;
        let mut ask = |leader: &mut OrdinaryClock, at: i64| {
            sequence = sequence.wrapping_add(1);
            leader
                .handle_message_from(&delay_req(7, sequence), at, follower)
                .len()
        };
        // Established: answered once a second for 3 s.
        for k in 0..3 {
            let at = LISTEN_NS + k * 1_000_000_000;
            leader.poll(at);
            assert_eq!(ask(&mut leader, at), 1);
        }
        // Then 10 s of the flood, the follower still asking once a second.
        let start = LISTEN_NS + 3_000_000_000;
        let (mut answered, mut flood_answered) = (0, 0);
        for n in 0..100_000u32 {
            let at = start + i64::from(n) * 100_000;
            leader.poll(at);
            let mut bytes = delay_req(9, n as u16);
            bytes[28..30].copy_from_slice(&(n as u16).to_be_bytes());
            bytes[27] = (n >> 16) as u8;
            let spoofed = Ipv4Addr::from(0x0a00_0000 | n);
            flood_answered += leader.handle_message_from(&bytes, at, Some(spoofed)).len();
            if n % 10_000 == 5_000 {
                answered += ask(&mut leader, at);
            }
        }
        assert_eq!(answered, 10);
        // The flood still had no more than the shared total.
        assert!(flood_answered <= 10 * 1024 + 256, "{flood_answered}");
        assert!(leader.status().delay_reqs_refused > 80_000);
    }

    fn limit_identity(n: u16) -> PortIdentity {
        PortIdentity {
            clock: ClockIdentity([0, 0, 0, 0, 0, 0, 0, 1]),
            port: n,
        }
    }

    /// Records are bounded, in a table made once: an established requester
    /// is not pushed out by new ones, nor is the table grown past its size.
    #[test]
    fn the_delay_req_records_stay_bounded_and_keep_the_established() {
        let mut limit = DelayReqLimit::default();
        let n = DELAY_REQ_REQUESTERS as u16;
        // 256 requesters established over 1 s.
        for round in 0..3i64 {
            for k in 0..n {
                let at = round * 500_000_000 + i64::from(k);
                assert!(limit.admit(limit_identity(k), None, at), "{round} {k}");
            }
        }
        assert!(limit
            .requesters
            .iter()
            .all(|r| r.established(1_000_000_000)));
        // 1000 new ones: answered from the total, untracked.
        for k in 1000..2000u16 {
            limit.admit(limit_identity(k), None, 1_100_000_000);
        }
        assert_eq!(limit.requesters.len(), DELAY_REQ_REQUESTERS);
        assert_eq!(limit.requesters.capacity(), DELAY_REQ_REQUESTERS);
        assert!(limit.requesters.iter().all(|r| r.identity.port < n));
        // Idle past 64 s, they give way.
        assert!(limit.admit(limit_identity(5000), None, 70_000_000_000));
        assert!(limit.requesters.iter().any(|r| r.identity.port == 5000));
        assert!(limit.requesters.len() <= DELAY_REQ_REQUESTERS);
        assert_eq!(limit.requesters.capacity(), DELAY_REQ_REQUESTERS);
    }

    /// Review round 1, M-5: only answered requests keep a record from
    /// going idle. An established record whose every request since is
    /// refused is forgotten 64 s after its last answer, and its place
    /// taken, though it kept asking.
    #[test]
    fn refused_requests_do_not_keep_a_record_alive() {
        let mut limit = DelayReqLimit::default();
        let n = DELAY_REQ_REQUESTERS as u16;
        for round in 0..3i64 {
            for k in 0..n {
                assert!(limit.admit(limit_identity(k), None, round * 500_000_000 + i64::from(k)));
            }
        }
        // Every 10 s to 60 s: the others answered; requester 0 refused
        // (its buckets, and the total, emptied first).
        for t in 1..=6i64 {
            let at = t * 10_000_000_000;
            for k in 1..n {
                assert!(limit.admit(limit_identity(k), None, at + i64::from(k)));
            }
            let at = at + i64::from(n);
            limit.all = Some(Bucket {
                tokens: 0,
                at_ns: at,
            });
            let zero = limit
                .requesters
                .iter_mut()
                .find(|r| r.identity.port == 0)
                .unwrap();
            zero.own = Bucket {
                tokens: 0,
                at_ns: at,
            };
            zero.reserved = Bucket {
                tokens: 0,
                at_ns: at,
            };
            assert!(!limit.admit(limit_identity(0), None, at));
        }
        // At 70 s a new requester finds requester 0 idle (last answered at
        // 1 s), not the others (60 s).
        assert!(limit.admit(limit_identity(9000), None, 70_000_000_000));
        assert!(limit.requesters.iter().all(|r| r.identity.port != 0));
        assert!(limit.requesters.iter().any(|r| r.identity.port == 9000));
    }

    /// Review round 1, I-3: a host sending under an established
    /// follower's port identity from its own (real) address, at 250 a
    /// second (within that address's 256), emptied that follower's own
    /// bucket (128 a second), and the follower went unanswered. The
    /// requester is the identity from one address now.
    #[test]
    fn requests_under_a_followers_identity_from_another_address_do_not_starve_it() {
        let mut leader = serving();
        let follower = Some(Ipv4Addr::new(192, 0, 2, 7));
        let forger = Some(Ipv4Addr::new(192, 0, 2, 66));
        let mut sequence = 0u16;
        let mut answered = 0;
        for k in 0..3 {
            let at = LISTEN_NS + k * 1_000_000_000;
            leader.poll(at);
            sequence = sequence.wrapping_add(1);
            answered += leader
                .handle_message_from(&delay_req(7, sequence), at, follower)
                .len();
        }
        assert_eq!(answered, 3);
        let start = LISTEN_NS + 3_000_000_000;
        let mut asked = 0;
        answered = 0;
        for n in 0..256i64 {
            let at = start + n * (1_000_000_000 / 250);
            leader.poll(at);
            sequence = sequence.wrapping_add(1);
            leader.handle_message_from(&delay_req(7, sequence), at, forger);
            if n % 32 == 31 {
                sequence = sequence.wrapping_add(1);
                asked += 1;
                answered += leader
                    .handle_message_from(&delay_req(7, sequence), at + 1, follower)
                    .len();
            }
        }
        assert_eq!((asked, answered), (8, 8));
    }

    /// Review round 1, I-4: with 64 records, a leader with 200 followers
    /// protected 64 of them; the other 136, untracked, went unanswered in
    /// a flood from spoofed addresses. All 200 are established now.
    #[test]
    fn two_hundred_established_followers_are_all_answered_through_a_flood() {
        let mut leader = serving();
        let followers = 200u32;
        let request = |n: u32, sequence: u16| {
            let mut bytes = delay_req(7, sequence);
            bytes[28..30].copy_from_slice(&(n as u16 + 1).to_be_bytes());
            bytes
        };
        let address = |n: u32| Some(Ipv4Addr::from(0xc000_0200 | n));
        // Each answered once a second for 3 s, spread over the second.
        for k in 0..3u16 {
            for n in 0..followers {
                let at = LISTEN_NS + i64::from(k) * 1_000_000_000 + i64::from(n) * 4_000_000;
                leader.poll(at);
                let answers = leader.handle_message_from(&request(n, k), at, address(n));
                assert_eq!(answers.len(), 1, "{k} {n}");
            }
        }
        // 2 s of a flood at 10 000 a second, each from a new address and
        // identity; each follower asks once a second through it.
        let start = LISTEN_NS + 3_000_000_000;
        let mut answered = 0;
        for i in 0..20_000u32 {
            let at = start + i64::from(i) * 100_000;
            leader.poll(at);
            let mut bytes = delay_req(9, i as u16);
            bytes[28..30].copy_from_slice(&(i as u16).to_be_bytes());
            bytes[27] = (i >> 16) as u8;
            let spoofed = Ipv4Addr::from(0x0a00_0000 | i);
            leader.handle_message_from(&bytes, at, Some(spoofed));
            // Follower n asks at 4n ms into each second.
            if i % 40 == 1 {
                let n = (i / 40) % 250;
                if n < followers {
                    answered += leader
                        .handle_message_from(&request(n, 100 + (i / 10_000) as u16), at, address(n))
                        .len();
                }
            }
        }
        assert_eq!(answered, 2 * followers as usize);
    }

    /// Review round 1 re-review, R-1: requests spoofing an established
    /// follower's address under new identities, at 400 a second, emptied
    /// that address's bucket (256 a second), and the follower was refused
    /// although its reserve was full. Its reserve pays without the
    /// address's bucket now.
    #[test]
    fn spoofing_a_followers_address_under_other_identities_does_not_starve_it() {
        let mut leader = serving();
        let victim = Some(Ipv4Addr::new(192, 0, 2, 7));
        let mut sequence = 0u16;
        for k in 0..3 {
            let at = LISTEN_NS + k * 1_000_000_000;
            leader.poll(at);
            sequence = sequence.wrapping_add(1);
            assert_eq!(
                leader
                    .handle_message_from(&delay_req(7, sequence), at, victim)
                    .len(),
                1
            );
        }
        let start = LISTEN_NS + 3_000_000_000;
        let (mut asked, mut answered) = (0, 0);
        // 6 s of it; the follower asks once a second, as it would.
        for n in 0..2_400u32 {
            let at = start + i64::from(n) * (1_000_000_000 / 400);
            leader.poll(at);
            let mut bytes = delay_req(9, n as u16);
            bytes[28..30].copy_from_slice(&(n as u16).to_be_bytes());
            leader.handle_message_from(&bytes, at, victim);
            if n % 400 == 399 {
                sequence = sequence.wrapping_add(1);
                asked += 1;
                answered += leader
                    .handle_message_from(&delay_req(7, sequence), at + 1, victim)
                    .len();
            }
        }
        assert_eq!((asked, answered), (6, 6));
        assert!(leader.status().delay_reqs_refused > 0);
    }

    /// At most 8 requesters are recorded for one address; with all 8
    /// established and live, more identities from it are answered
    /// untracked, from the shared total and the address's bucket, and
    /// never establish a reserve.
    #[test]
    fn requester_records_for_one_address_are_capped() {
        let mut limit = DelayReqLimit::default();
        let one = Some(Ipv4Addr::new(192, 0, 2, 66));
        let cap = DELAY_REQ_PER_SOURCE as u16;
        for round in 0..3i64 {
            for k in 0..cap {
                let at = round * 500_000_000 + i64::from(k);
                assert!(limit.admit(limit_identity(k), one, at), "{round} {k}");
            }
        }
        for k in cap..20 {
            for round in 0..3i64 {
                let at = 1_100_000_000 + round * 500_000_000 + i64::from(k);
                limit.admit(limit_identity(k), one, at);
            }
        }
        let held = limit.requesters.iter().filter(|r| r.source == one).count();
        assert_eq!(held, DELAY_REQ_PER_SOURCE);
        assert!(limit.requesters.iter().all(|r| r.identity.port < cap));
        // Another address is not held back by it.
        let other = Some(Ipv4Addr::new(192, 0, 2, 67));
        assert!(limit.admit(limit_identity(0), other, 2_200_000_000));
        assert_eq!(limit.requesters.len(), DELAY_REQ_PER_SOURCE + 1);
    }

    /// Empties the shared total and `address`'s bucket at `at`, so that
    /// only a reserve can pay.
    fn drain(limit: &mut DelayReqLimit, address: Ipv4Addr, at: i64) {
        limit.all = Some(Bucket {
            tokens: 0,
            at_ns: at,
        });
        for (a, bucket) in &mut limit.sources {
            if *a == address {
                *bucket = Bucket {
                    tokens: 0,
                    at_ns: at,
                };
            }
        }
    }

    /// Whether `identity` from `address` is answered at `at` from its
    /// reserve alone: what a flood leaves it.
    fn reserve_pays(limit: &mut DelayReqLimit, identity: u16, address: Ipv4Addr, at: i64) -> bool {
        drain(limit, address, at);
        limit.admit(limit_identity(identity), Some(address), at)
    }

    /// Round 2 re-review, R2-1: a host whose identity changes at each
    /// start (as one made for the run only) left a record each time, and
    /// after 8 starts its address was capped for good while the table was
    /// not full. Records idle past 64 s at the address now give way.
    #[test]
    fn a_host_restarting_with_new_identities_keeps_getting_a_reserve() {
        let mut limit = DelayReqLimit::default();
        let host = Ipv4Addr::new(192, 0, 2, 7);
        for start in 0..12u16 {
            let t0 = i64::from(start) * 70_000_000_000;
            // Asks once a second for 5 s, then stops (restarts).
            for k in 0..4i64 {
                assert!(limit.admit(limit_identity(start), Some(host), t0 + k * 1_000_000_000));
            }
            assert!(
                reserve_pays(&mut limit, start, host, t0 + 4_000_000_000),
                "start {start}"
            );
            let held = limit
                .requesters
                .iter()
                .filter(|r| r.source == Some(host))
                .count();
            assert!(held <= DELAY_REQ_PER_SOURCE);
        }
    }

    /// Round 2 re-review, R2-1: 8 requests under 8 new identities spoofing
    /// an address, never answered, filled its 8 places, and the real host
    /// there was untracked for good. Records not established give way.
    #[test]
    fn eight_spoofed_records_never_answered_do_not_lock_out_a_real_follower() {
        let mut limit = DelayReqLimit::default();
        let host = Ipv4Addr::new(192, 0, 2, 7);
        for k in 0..DELAY_REQ_PER_SOURCE as u16 {
            let at = i64::from(k);
            drain(&mut limit, host, at);
            assert!(!limit.admit(limit_identity(100 + k), Some(host), at));
        }
        assert_eq!(limit.requesters.len(), DELAY_REQ_PER_SOURCE);
        // The real follower: answered once a second, then through a flood.
        let mut at = 1_000_000_000;
        for _ in 0..3 {
            assert!(limit.admit(limit_identity(7), Some(host), at));
            at += 1_000_000_000;
        }
        assert!(reserve_pays(&mut limit, 7, host, at));
        assert!(limit
            .requesters
            .iter()
            .any(|r| r.identity.port == 7 && r.established(at)));
    }

    /// Round 2 re-review, R2-3: requests from 64 junk addresses between
    /// bursts from one address pushed that address out of the table of
    /// 64, and it came back full: answers towards it reached the shared
    /// total. An address being spent is never pushed out now, so it is
    /// held to its 256 a second and 64 at once.
    #[test]
    fn junk_addresses_between_bursts_do_not_lift_an_addresses_bound() {
        let mut limit = DelayReqLimit::default();
        let victim = Ipv4Addr::new(192, 0, 2, 7);
        let mut identity = 1000u16;
        let mut junk = 0u32;
        let mut answered = 0;
        // 40 cycles of 50 ms over 2 s: 64 requests from the victim's
        // address (new identities), then 64 from new junk addresses.
        for cycle in 0..40i64 {
            let t0 = cycle * 50_000_000;
            for k in 0..64i64 {
                identity = identity.wrapping_add(1);
                if limit.admit(limit_identity(identity), Some(victim), t0 + k * 10_000) {
                    answered += 1;
                }
            }
            for k in 0..64i64 {
                junk += 1;
                identity = identity.wrapping_add(1);
                let address = Ipv4Addr::from(0x0a00_0000 | junk);
                limit.admit(
                    limit_identity(identity),
                    Some(address),
                    t0 + 1_000_000 + k * 10_000,
                );
            }
        }
        // 2 s at 256 a second, and 64 at once.
        assert!(answered <= 2 * 256 + 64, "{answered}");
        assert!(answered >= 2 * 256 - 64, "{answered}");
    }

    #[test]
    fn what_a_leader_sends_is_well_formed() {
        let mut leader = clock(1, true, 128, 1_000);
        assert!(leader.poll(0).is_empty());
        let due = leader.poll(LISTEN_NS);
        assert_eq!(due.len(), 2);

        let (header, message) = ptp::parse(&due[0].bytes).unwrap();
        assert_eq!((due[0].port, due[0].report), (Port::General, None));
        assert_eq!(header.flags, FLAGS_ANNOUNCE);
        let Message::Announce(announce) = message else {
            panic!("expected Announce")
        };
        assert_eq!(announce.grandmaster, header.source.clock);
        assert_eq!(
            (
                announce.priority1,
                announce.clock_class,
                announce.utc_offset
            ),
            (128, 248, 37)
        );
        assert_eq!(announce.steps_removed, 0);

        let (header, message) = ptp::parse(&due[1].bytes).unwrap();
        assert_eq!(due[1].port, Port::Event);
        assert!(header.two_step());
        assert_eq!(message, Message::Sync { origin_ns: 0 });
        let Some(Sent::Sync(sequence)) = due[1].report else {
            panic!("Sync must be reported")
        };

        // The Follow_Up carries the departure time on the leader's clock.
        let follow_up = leader.sent(Sent::Sync(sequence), LISTEN_NS + 40_000);
        let (header, message) = ptp::parse(&follow_up[0].bytes).unwrap();
        assert_eq!(header.sequence_id, sequence);
        assert_eq!(
            message,
            Message::FollowUp {
                precise_origin_ns: 1_000_000_000_000 + LISTEN_NS + 40_000
            }
        );

        // A delay request is answered with its arrival time.
        let requester = config(7, false, 128).identity;
        let request = ptp::write(
            &Header {
                message_type: ptp::DELAY_REQ,
                domain: 0,
                flags: 0,
                correction: 0,
                source: requester,
                sequence_id: 99,
                log_interval: 0x7f,
            },
            &Message::DelayReq { origin_ns: 0 },
        )
        .unwrap();
        let reply = leader.handle_message(&request, LISTEN_NS + 1_000_000);
        let (header, message) = ptp::parse(&reply[0].bytes).unwrap();
        assert_eq!((reply[0].port, header.sequence_id), (Port::General, 99));
        assert_eq!(
            message,
            Message::DelayResp {
                receive_ns: 1_000_000_000_000 + LISTEN_NS + 1_000_000,
                requesting: requester
            }
        );
        // Sync repeats eight times a second, Announce once.
        assert_eq!(leader.poll(LISTEN_NS + 124_000_000).len(), 0);
        assert_eq!(leader.poll(LISTEN_NS + 125_000_000).len(), 1);
    }

    #[test]
    fn a_follower_locks_to_a_grandmaster_and_measures_the_path() {
        let mut network = Network::new(vec![
            clock(1, true, 128, 1_000),
            clock(2, false, 128, 5_000),
        ]);
        network.run(10.0);
        assert_eq!(
            (network.role(0), network.role(1)),
            (Role::Leader, Role::Follower)
        );
        let status = network.clocks[1].status();
        assert!(status.locked());
        assert_eq!(
            status.grandmaster(),
            Some(network.clocks[0].status().identity)
        );
        assert!((status.follower.path_delay_ns.unwrap() - PATH_NS).abs() < 50);
        assert!((network.time(1) - network.time(0)).abs() < 100);
    }

    /// `clock`, with its port on `mechanism` (and the AES67 media
    /// profile, as ever).
    fn on(mechanism: DelayMechanism, mut clock: OrdinaryClock) -> OrdinaryClock {
        let mut config = clock.config;
        config.delay_mechanism = Some(mechanism);
        clock = OrdinaryClock::new(config, clock.own_time);
        clock
    }

    fn kinds(network: &Network) -> Vec<u8> {
        network
            .sent
            .iter()
            .filter_map(|bytes| ptp::parse(bytes).ok().map(|(h, _)| h.message_type))
            .collect()
    }

    /// IEEE 1588-2019 11.4: two clocks on P2P ports, a leader and a
    /// follower, each measure the link (80 µs) by Pdelay exchanges, the
    /// follower locks with it as its path delay (11.4.2 f) and gives the
    /// leader's time, and no Delay_Req goes (9.5.11: only an E2E port
    /// sends one). Both answer, leader and follower alike (11.4.1).
    #[test]
    fn two_clocks_on_p2p_ports_measure_the_link_and_lock() {
        let mut network = Network::new(vec![
            on(DelayMechanism::P2P, clock(1, true, 128, 1_000)),
            on(DelayMechanism::P2P, clock(2, false, 128, 5_000)),
        ]);
        network.run(12.0);
        assert_eq!(
            (network.role(0), network.role(1)),
            (Role::Leader, Role::Follower)
        );
        let follower = network.clocks[1].status();
        assert!(follower.locked());
        assert_eq!(follower.follower.path_delay_ns, Some(PATH_NS));
        assert!((network.time(1) - network.time(0)).abs() < 100);
        for (index, clock) in network.clocks.iter().enumerate() {
            let peer = clock.peer_delay();
            assert_eq!(peer.mechanism, DelayMechanism::P2P);
            assert_eq!(peer.mean_link_delay_ns, Some(PATH_NS), "clock {index}");
            assert_eq!(peer.peer, Some(identity(2 - index as u8)));
            // One a second (log 0), each answered at once.
            assert!((11..=13).contains(&peer.requests_sent), "{peer:?}");
            // The last perhaps not yet used: its window is not over.
            assert!(
                (peer.requests_sent - 1..=peer.requests_sent).contains(&peer.responses_used),
                "{peer:?}"
            );
            assert_eq!(peer.responses_missing + peer.responses_refused, 0);
            assert!(peer.requests_answered >= 11, "{peer:?}");
            // The simulated clocks run at one rate: the ratio is 1.
            let ratio = peer.neighbor_rate_ratio.unwrap();
            assert!((ratio - 1.0).abs() < 1e-9, "{ratio}");
        }
        let kinds = kinds(&network);
        assert!(!kinds.contains(&ptp::DELAY_REQ));
        assert!(!kinds.contains(&ptp::DELAY_RESP));
        for kind in [
            ptp::PDELAY_REQ,
            ptp::PDELAY_RESP,
            ptp::PDELAY_RESP_FOLLOW_UP,
        ] {
            assert!(kinds.contains(&kind), "{kind}");
        }
    }

    /// The peer delay messages go to the peer delay group, the event ones
    /// timed (their departures reported), with the fields 11.4.2 asks.
    #[test]
    fn what_a_p2p_port_sends_goes_to_the_peer_delay_group() {
        let mut clock = on(DelayMechanism::P2P, clock(2, false, 128, 5_000));
        let out = clock.poll(0);
        let request = out
            .iter()
            .find(|t| t.report == Some(Sent::PdelayReq(1)))
            .expect("a Pdelay_Req at once");
        assert_eq!(
            (request.port, request.group),
            (Port::Event, Group::PeerDelay)
        );
        let (header, message) = ptp::parse(&request.bytes).unwrap();
        assert_eq!(header.message_type, ptp::PDELAY_REQ);
        assert_eq!((header.correction, header.log_interval), (0, 0x7f));
        assert_eq!(message, Message::PdelayReq { origin_ns: 0 });
        // Sent as this clock's PTP 2.1: minor version 1, controlField 0.
        assert_eq!((request.bytes[1], request.bytes[32]), (0x12, 0));
        assert_eq!(request.bytes.len(), 54);

        // Answering another port's request.
        let asking = Header {
            message_type: ptp::PDELAY_REQ,
            domain: 0,
            flags: 0,
            correction: 77,
            source: identity(9),
            sequence_id: 500,
            log_interval: 0x7f,
        };
        let req = ptp::write(&asking, &Message::PdelayReq { origin_ns: 0 }).unwrap();
        let reply = clock.handle_message(&req, 1_000);
        assert_eq!(reply.len(), 1);
        assert_eq!(
            (reply[0].port, reply[0].group),
            (Port::Event, Group::PeerDelay)
        );
        assert_eq!(reply[0].report, Some(Sent::PdelayResp(500)));
        let follow = clock.sent(Sent::PdelayResp(500), 3_000);
        assert_eq!(follow.len(), 1);
        assert_eq!(
            (follow[0].port, follow[0].group),
            (Port::General, Group::PeerDelay)
        );
        let (resp_header, resp) = ptp::parse(&reply[0].bytes).unwrap();
        let (follow_header, follow_up) = ptp::parse(&follow[0].bytes).unwrap();
        let (
            Message::PdelayResp {
                request_receipt_ns: t2,
                requesting: r1,
            },
            Message::PdelayRespFollowUp {
                response_origin_ns: t3,
                requesting: r2,
            },
        ) = (resp, follow_up)
        else {
            panic!("{resp:?} {follow_up:?}")
        };
        assert_eq!((r1, r2), (identity(9), identity(9)));
        // Not locked: on its own timescale, 5000 s at local 0.
        assert_eq!((t2, t3), (5_000_000_001_000, 5_000_000_003_000));
        assert!(resp_header.two_step());
        assert_eq!((resp_header.correction, follow_header.correction), (0, 77));
        assert_eq!(clock.peer_delay().requests_answered, 1);
    }

    /// One mechanism a link (IEEE 1588-2008 J.3.3, J.4.3; AES67-2023
    /// A.2.3, notes): a P2P follower of an E2E leader is not answered and
    /// never locks; the leader answers no Pdelay_Req and counts them, and
    /// a P2P leader answers no Delay_Req.
    #[test]
    fn ports_of_the_two_mechanisms_do_not_measure_each_other() {
        let mut network = Network::new(vec![
            clock(1, true, 128, 1_000),
            on(DelayMechanism::P2P, clock(2, false, 128, 5_000)),
        ]);
        network.run(12.0);
        assert_eq!(network.role(1), Role::Follower);
        assert!(!network.clocks[1].status().locked());
        assert_eq!(network.clocks[1].status().follower.path_delay_ns, None);
        assert!(network.clocks[0].peer_delay().other_mechanism >= 11);
        assert_eq!(network.clocks[0].peer_delay().requests_answered, 0);
        assert!(network.clocks[1].peer_delay().responses_missing >= 10);

        let mut network = Network::new(vec![
            on(DelayMechanism::P2P, clock(1, true, 128, 1_000)),
            clock(2, false, 128, 5_000),
        ]);
        network.run(12.0);
        assert!(!network.clocks[1].status().locked());
        assert!(!kinds(&network).contains(&ptp::DELAY_RESP));
        assert!(network.clocks[0].peer_delay().other_mechanism >= 1);
    }

    /// portDS through management (IEEE 1588-2019 8.2.15.3.3, 8.2.15.4.4,
    /// 8.2.15.4.5; 15.5.3.7.1): delayMechanism P2P (2), meanLinkDelay the
    /// link measured, logMinPdelayReqInterval as configured; and the
    /// follower's currentDS.meanPathDelay is the link delay (11.4.2 f).
    /// One Pdelay_Req of `clock` at `at`, answered one-step by each of
    /// `answers` (peer, link delay); then polled past the window.
    fn pdelay_round(clock: &mut OrdinaryClock, at: i64, answers: &[(u8, i64)]) {
        let out = clock.poll(at);
        let (bytes, sequence) = out
            .iter()
            .find_map(|t| match t.report {
                Some(Sent::PdelayReq(sequence)) => Some((t.bytes.clone(), sequence)),
                _ => None,
            })
            .expect("a Pdelay_Req is due");
        clock.sent(Sent::PdelayReq(sequence), at);
        let (req, _) = ptp::parse(&bytes).unwrap();
        for &(from, delay) in answers {
            let header = ptp::Header {
                message_type: ptp::PDELAY_RESP,
                flags: 0,
                correction: 0,
                source: identity(from),
                ..req
            };
            let resp = ptp::write(
                &header,
                &Message::PdelayResp {
                    request_receipt_ns: 0,
                    requesting: clock.config.identity,
                },
            )
            .unwrap();
            clock.handle_message(&resp, at + 2 * delay);
        }
        clock.poll(at + RESPONSE_WINDOW_TEST_NS);
    }

    const RESPONSE_WINDOW_TEST_NS: i64 = SECOND_NS;
    const SECOND_NS: i64 = 1_000_000_000;

    /// The delay the follower uses follows a change of peer at once (its
    /// own filter emptied with the peer delay's), and is not taken from a
    /// second responder; portDS.meanLinkDelay gives the delay in use while
    /// answers are held.
    #[test]
    fn the_follower_uses_the_new_peers_delay_and_none_of_a_second_responder() {
        use ptp::management::{id, PortDs};
        // A request every 2 s: the poll ending one's window is not the
        // next one's.
        let mut base = clock(1, false, 128, 1_000);
        base.config.log_min_pdelay_req_interval = Some(1);
        let mut c = on(DelayMechanism::P2P, base);
        let used = |c: &OrdinaryClock| c.status().follower.path_delay_ns;
        let mut at = SECOND_NS;
        let mut next = |c: &mut OrdinaryClock, answers: &[(u8, i64)]| {
            pdelay_round(c, at, answers);
            at += 2 * SECOND_NS;
        };
        for _ in 0..4 {
            next(&mut c, &[(2, 300)]);
        }
        assert_eq!(used(&c), Some(300));
        // Another peer, a longer link: used at once, not kept under 300.
        next(&mut c, &[(3, 1_000)]);
        assert_eq!(used(&c), Some(1_000));
        // A second responder, then its 300 ns heard alone after the hold:
        // never used; the follower keeps 1 000 throughout.
        next(&mut c, &[(3, 1_000), (2, 300)]);
        for _ in 0..16 {
            next(&mut c, &[(3, 1_000)]);
        }
        next(&mut c, &[(2, 300)]);
        assert_eq!(used(&c), Some(1_000));
        assert_eq!(c.peer_delay().clean_rounds_needed, 15);
        assert_eq!(c.peer_delay().mean_link_delay_ns, None);
        let now = at;
        let port = PortDs::parse(&management_data(
            &c.handle_message(&management_get(0, id::PORT_DATA_SET), now),
            id::PORT_DATA_SET,
        ))
        .unwrap();
        assert_eq!(port.mean_link_delay, 1_000 << 16, "the delay in use");
    }

    #[test]
    fn management_reads_the_peer_delay_fields() {
        use ptp::management::{id, CurrentDs, PortDs, DELAY_MECHANISM_P2P};
        let mut slow = clock(2, false, 128, 5_000);
        slow.config.log_min_pdelay_req_interval = Some(1);
        let mut network = Network::new(vec![
            on(DelayMechanism::P2P, clock(1, true, 128, 1_000)),
            on(DelayMechanism::P2P, slow),
        ]);
        network.run(12.0);
        let now = network.now;
        let ask = |clock: &mut OrdinaryClock, asked| {
            management_data(&clock.handle_message(&management_get(0, asked), now), asked)
        };
        let leader = PortDs::parse(&ask(&mut network.clocks[0], id::PORT_DATA_SET)).unwrap();
        assert_eq!(leader.delay_mechanism, DELAY_MECHANISM_P2P);
        assert_eq!(leader.mean_link_delay, PATH_NS << 16);
        assert_eq!(leader.log_min_pdelay_req_interval, 0);
        let follower = PortDs::parse(&ask(&mut network.clocks[1], id::PORT_DATA_SET)).unwrap();
        assert_eq!(follower.delay_mechanism, DELAY_MECHANISM_P2P);
        assert_eq!(follower.mean_link_delay, PATH_NS << 16);
        assert_eq!(follower.log_min_pdelay_req_interval, 1);
        assert!((5..=7).contains(&network.clocks[1].peer_delay().requests_sent));
        let current = CurrentDs::parse(&ask(&mut network.clocks[1], id::CURRENT_DATA_SET)).unwrap();
        assert_eq!(current.mean_path_delay, PATH_NS << 16);
    }

    /// IEEE 1588-2008 J.3.2 and J.4.2's configurable ranges, at both ends
    /// ([`PortIntervals`]): the Announce, Sync and Delay_Resp headers state
    /// the intervals configured and the messages go at them; portDS gives
    /// them through management; a clock that may serve listens
    /// announceReceiptTimeout of its own Announce intervals first; the
    /// follower keeps to the Delay_Req interval the leader states.
    #[test]
    fn the_ieee_1588_default_profiles_take_their_ranges_at_each_end() {
        use ptp::management::{id, PortDs};
        // (logAnnounceInterval, logSyncInterval, logMinDelayReqInterval,
        // announceReceiptTimeout)
        for (profile, (announce, sync, delay_req, timeout)) in [
            (PtpProfile::Ieee1588E2E, (0i8, -1i8, 0i8, 2u8)),
            (PtpProfile::Ieee1588E2E, (4, 1, 5, 10)),
            (PtpProfile::Ieee1588P2P, (0, -1, 0, 2)),
            (PtpProfile::Ieee1588P2P, (4, 1, 5, 10)),
        ] {
            let configured = |last, leader_capable| {
                let mut config = config(last, leader_capable, 128);
                config.profile = profile;
                config.intervals.log_announce_interval = Some(announce);
                config.intervals.log_sync_interval = Some(sync);
                config.intervals.log_min_delay_req_interval = Some(delay_req);
                config.intervals.announce_receipt_timeout = Some(timeout);
                OrdinaryClock::new(config, ClockModel::fixed(0, 1_000_000_000_000))
            };
            let what = format!("{profile:?} {announce} {sync} {delay_req} {timeout}");
            let listen = i64::from(timeout) * (S << announce);
            let listen = listen.max(6 * S);
            let mut network = Network::new(vec![configured(1, true), configured(2, false)]);
            // Not serving a moment before its listening ends; serving after.
            network.run((listen - 50_000_000) as f64 / 1e9);
            assert_ne!(
                network.role(0),
                Role::Leader,
                "{what}: listened {listen} ns"
            );
            network.run(0.1);
            assert_eq!(network.role(0), Role::Leader, "{what}");
            // Followed and locked within 160 s; then measured over 320 s.
            network.run(160.0);
            assert!(network.clocks[1].status().locked(), "{what}: locked");
            let served_from = network.sent.len();
            let span_s = 320.0;
            network.run(span_s);
            assert_eq!(network.role(1), Role::Follower, "{what}");
            assert!(network.clocks[1].status().locked(), "{what}");
            let heard: Vec<Header> = network.sent[served_from..]
                .iter()
                .filter_map(|b| ptp::parse(b).ok().map(|(h, _)| h))
                .collect();
            let count = |kind| heard.iter().filter(|h| h.message_type == kind).count() as f64;
            let logs = |kind| {
                heard
                    .iter()
                    .filter(|h| h.message_type == kind)
                    .map(|h| h.log_interval)
                    .collect::<std::collections::BTreeSet<_>>()
            };
            let expected = |log: i8| span_s / 2f64.powi(log.into());
            assert_eq!(logs(ptp::ANNOUNCE), [announce].into(), "{what}");
            assert_eq!(logs(ptp::SYNC), [sync].into(), "{what}");
            assert!(
                (count(ptp::ANNOUNCE) - expected(announce)).abs() <= 1.0,
                "{what}: {} Announces",
                count(ptp::ANNOUNCE)
            );
            assert!(
                (count(ptp::SYNC) - expected(sync)).abs() <= 1.0,
                "{what}: {} Syncs",
                count(ptp::SYNC)
            );
            if profile == PtpProfile::Ieee1588E2E {
                assert_eq!(logs(ptp::DELAY_RESP), [delay_req].into(), "{what}");
                // Once it holds a path delay, the follower asks at random
                // with the interval stated as the mean (9.5.11.2): within
                // half to twice the expected count here.
                let asked = count(ptp::DELAY_REQ);
                let mean = expected(delay_req);
                assert!(
                    asked >= mean / 2.0 && asked <= 2.0 * mean,
                    "{what}: {asked} Delay_Reqs, about {mean}"
                );
            } else {
                assert_eq!(count(ptp::DELAY_REQ), 0.0, "{what}");
            }
            let now = network.now;
            for (index, clock) in network.clocks.iter_mut().enumerate() {
                let reply = clock.handle_message(&management_get(0, id::PORT_DATA_SET), now);
                let port = PortDs::parse(&management_data(&reply, id::PORT_DATA_SET)).unwrap();
                assert_eq!(
                    (
                        port.log_announce_interval,
                        port.log_sync_interval,
                        port.log_min_delay_req_interval,
                        port.announce_receipt_timeout
                    ),
                    (announce, sync, delay_req, timeout),
                    "{what}: clock {index}"
                );
            }
        }
    }

    /// [`PortIntervals`] apply under the AES67 profiles, held to AES67-2023
    /// A.2.2's ranges, and under IEEE 1588's default ones, held to J.3.2's
    /// and J.4.2's, and under ST 2059-2 to 6.5.2's.
    #[test]
    fn port_intervals_apply_under_the_aes67_and_ieee_1588_default_profiles() {
        let mut aes67 = config(1, true, 128);
        aes67.intervals.log_announce_interval = Some(3);
        aes67.intervals.announce_receipt_timeout = Some(9);
        assert_eq!(aes67.log_announce_interval(), 3);
        assert_eq!(aes67.announce_receipt_timeout(), 9);
        assert_eq!(aes67.log_sync_interval(), -3);
        // A.2.2: logSyncInterval -4 to 1; logMinDelayReqInterval from
        // logSyncInterval to logSyncInterval + 5.
        let mut held = aes67;
        held.intervals.log_sync_interval = Some(-7);
        held.intervals.log_min_delay_req_interval = Some(5);
        assert_eq!(held.log_sync_interval(), -4);
        assert_eq!(held.log_min_delay_req_interval(), 1);
        held.intervals.log_sync_interval = Some(1);
        held.intervals.log_min_delay_req_interval = None;
        assert_eq!(
            held.log_min_delay_req_interval(),
            1,
            "the default 0 is below 1"
        );
        let mut st = aes67;
        st.profile = PtpProfile::St2059_2;
        assert_eq!(st.log_announce_interval(), 1, "held to 6.5.2's range");
        let mut j = config(1, true, 128);
        j.intervals.log_announce_interval = Some(3);
        j.intervals.announce_receipt_timeout = Some(9);
        j.profile = PtpProfile::Ieee1588E2E;
        assert_eq!(
            (j.log_announce_interval(), j.announce_receipt_timeout()),
            (3, 9)
        );
        j.intervals.log_announce_interval = Some(9);
        j.intervals.log_sync_interval = Some(-7);
        j.intervals.log_min_delay_req_interval = Some(-3);
        j.intervals.announce_receipt_timeout = Some(200);
        assert_eq!(
            (
                j.log_announce_interval(),
                j.log_sync_interval(),
                j.log_min_delay_req_interval(),
                j.announce_receipt_timeout()
            ),
            (4, -1, 0, 10)
        );
        j.intervals = PortIntervals::default();
        assert_eq!(
            (
                j.log_announce_interval(),
                j.log_sync_interval(),
                j.log_min_delay_req_interval(),
                j.announce_receipt_timeout()
            ),
            (1, 0, 0, 3)
        );
    }

    /// IEEE 1588-2008 J.3 and J.4 as delivered (J.3.2, J.4.2): Syncs once a
    /// second (logSyncInterval 0), Announces every 2 s, receipt time-out
    /// 3, the profile identifier in CLOCK_DESCRIPTION, E2E under J.3 and
    /// P2P under J.4 by default.
    #[test]
    fn the_ieee_1588_default_profiles_serve_at_their_defaults() {
        use ptp::management::{id, parse_clock_description, PortDs};
        for (profile, mechanism, profile_id) in [
            (
                PtpProfile::Ieee1588E2E,
                DelayMechanism::E2E,
                PROFILE_1588_2019_E2E,
            ),
            (
                PtpProfile::Ieee1588P2P,
                DelayMechanism::P2P,
                PROFILE_1588_2019_P2P,
            ),
        ] {
            let configured = |last, leader_capable| {
                let mut config = config(last, leader_capable, 128);
                config.profile = profile;
                OrdinaryClock::new(config, ClockModel::fixed(0, 1_000_000_000_000))
            };
            let mut network = Network::new(vec![configured(1, true), configured(2, false)]);
            network.run(30.0);
            assert_eq!(network.role(1), Role::Follower, "{profile:?}");
            assert!(network.clocks[1].status().locked(), "{profile:?}");
            assert_eq!(network.clocks[0].peer_delay().mechanism, mechanism);
            let syncs: Vec<Header> = network
                .sent
                .iter()
                .filter_map(|b| ptp::parse(b).ok())
                .filter(|(h, _)| h.message_type == ptp::SYNC)
                .map(|(h, _)| h)
                .collect();
            assert!(syncs.iter().all(|h| h.log_interval == 0));
            // Serving from about 6 s: one a second.
            assert!(
                (20..=26).contains(&syncs.len()),
                "{profile:?}: {}",
                syncs.len()
            );
            let announces = network
                .sent
                .iter()
                .filter_map(|b| ptp::parse(b).ok())
                .filter(|(h, _)| h.message_type == ptp::ANNOUNCE)
                .map(|(h, _)| h.log_interval)
                .collect::<Vec<_>>();
            assert!(!announces.is_empty() && announces.iter().all(|&log| log == 1));
            let now = network.now;
            let ask = |clock: &mut OrdinaryClock, asked| {
                management_data(&clock.handle_message(&management_get(0, asked), now), asked)
            };
            let port = PortDs::parse(&ask(&mut network.clocks[0], id::PORT_DATA_SET)).unwrap();
            assert_eq!(port.log_sync_interval, 0);
            assert_eq!(port.log_announce_interval, 1);
            assert_eq!(port.announce_receipt_timeout, 3);
            assert_eq!(port.delay_mechanism, mechanism.code());
            let data = ask(&mut network.clocks[0], id::CLOCK_DESCRIPTION);
            let description = parse_clock_description(&data).unwrap();
            assert_eq!(description.profile, profile_id);
        }
    }

    /// Registry row ptp.profile-identifier, retired: CLOCK_DESCRIPTION
    /// gives IEEE 1588-2019's identifiers for its default profiles (I.3.1,
    /// I.4.1) when the clock speaks PTP 2.1, and 2008's (J.3.1, J.4.1)
    /// when it speaks 2.0.
    #[test]
    fn the_default_profiles_identifier_follows_the_edition_spoken() {
        use ptp::management::{
            id, parse_clock_description, DEFAULT_E2E_PROFILE, DEFAULT_P2P_PROFILE,
        };
        for (profile, minor, expected) in [
            (PtpProfile::Ieee1588E2E, 1, PROFILE_1588_2019_E2E),
            (PtpProfile::Ieee1588P2P, 1, PROFILE_1588_2019_P2P),
            (PtpProfile::Ieee1588E2E, 0, DEFAULT_E2E_PROFILE),
            (PtpProfile::Ieee1588P2P, 0, DEFAULT_P2P_PROFILE),
        ] {
            let mut config = config(1, true, 128);
            config.profile = profile;
            config.ptp_minor_version = minor;
            let mut clock = OrdinaryClock::new(config, ClockModel::fixed(0, 1_000 * S));
            let data = management_data(
                &clock.handle_message(&management_get(0, id::CLOCK_DESCRIPTION), 0),
                id::CLOCK_DESCRIPTION,
            );
            let description = parse_clock_description(&data).unwrap();
            assert_eq!(description.profile, expected, "{profile:?} 2.{minor}");
        }
        assert_eq!(PROFILE_1588_2019_E2E, [0x00, 0x1b, 0x19, 0x01, 0x01, 0x00]);
        assert_eq!(PROFILE_1588_2019_P2P, [0x00, 0x1b, 0x19, 0x02, 0x01, 0x00]);
    }

    #[test]
    fn the_better_clock_wins_whichever_starts_first() {
        // Clock 1 is preferred (lower priority1). Start the other first.
        let mut network =
            Network::new(vec![clock(1, true, 100, 1_000), clock(2, true, 200, 5_000)]);
        network.running[0] = false;
        network.run(8.0);
        assert_eq!(network.role(1), Role::Leader);

        network.running[0] = true;
        network.run(12.0);
        assert_eq!(
            (network.role(0), network.role(1)),
            (Role::Leader, Role::Follower)
        );
        assert!(network.clocks[1].status().locked());
        assert!((network.time(1) - network.time(0)).abs() < 100);
    }

    #[test]
    fn equal_clocks_settle_on_one_leader() {
        let mut network =
            Network::new(vec![clock(1, true, 128, 1_000), clock(2, true, 128, 5_000)]);
        network.run(12.0);
        // Identity breaks the tie: the lower one is leader.
        assert_eq!(
            (network.role(0), network.role(1)),
            (Role::Leader, Role::Follower)
        );
        assert!((network.time(1) - network.time(0)).abs() < 100);
    }

    #[test]
    fn the_only_grandmaster_with_a_5_s_sync_gap_is_not_barred_nor_replaced_and_resumes() {
        // Clock 0 serves at priority 100; clock 1 is of last resort (255,
        // 255) and clock 2 only follows. Both follow clock 0, and no other
        // leader announces.
        let mut network = Network::new(vec![
            clock(1, true, 100, 1_000),
            OrdinaryClock::new(
                ClockConfig::last_resort(0, identity(2), true),
                ClockModel::fixed(0, 5_000_000_000_000),
            ),
            clock(3, false, 128, 9_000),
        ]);
        network.run(20.0);
        let leader = identity(1).clock;
        for index in [1, 2] {
            assert!(network.clocks[index].status().locked());
            assert_eq!(network.clocks[index].status().grandmaster(), Some(leader));
        }
        let generations = [1, 2].map(|i| network.clocks[i].status().generation);
        let mut cursors = [0u64; 3];
        for (index, cursor) in cursors.iter_mut().enumerate() {
            network.clocks[index].events(cursor);
        }

        // Its Syncs stop for 5 s; its Announces go on.
        network.no_sync.push(0);
        let stopped = network.now;
        let mut seen: Vec<Vec<(i64, PtpEvent)>> = vec![Vec::new(); 3];
        let mut unlocked_at = [None::<i64>; 3];
        while network.now < stopped + 5 * S {
            network.run(TICK_NS as f64 / 1e9);
            for index in [1, 2] {
                for timed in network.clocks[index].events(&mut cursors[index]) {
                    seen[index].push((timed.at_local_ns, timed.event));
                }
                let status = network.clocks[index].status();
                if !status.locked() && unlocked_at[index].is_none() {
                    unlocked_at[index] = Some(network.now);
                }
                // Neither serves nor follows another, nor gives a time.
                assert_eq!(status.role, Role::Follower, "clock {index}");
                assert_eq!(status.grandmaster(), Some(leader), "clock {index}");
            }
        }
        for index in [1, 2] {
            let events = &seen[index];
            let said = events
                .iter()
                .find(|(_, e)| {
                    *e == PtpEvent::NoSync {
                        grandmaster: leader,
                        barred_ns: None,
                    }
                })
                .unwrap_or_else(|| panic!("clock {index}: {events:?}"));
            // 2 s overdue, the next Announce, a second more.
            let after = said.0 - stopped;
            assert!((3 * S..=4_200_000_000).contains(&after), "{after}");
            assert!(unlocked_at[index].is_some_and(|at| at - said.0 <= TICK_NS));
            assert!(network.clocks[index].clock().is_none(), "clock {index}");
            assert!(!events
                .iter()
                .any(|(_, e)| matches!(e, PtpEvent::LeaderLost { .. } | PtpEvent::Serving { .. })));
            assert_eq!(network.clocks[index].status().no_sync, 1);
        }

        // Its Syncs come back: both lock again within a few Syncs, on
        // the fit they held: no step, no new generation, no bar.
        network.no_sync.clear();
        let back = network.now;
        for second in 0..10 {
            network.run(1.0);
            for index in [1, 2] {
                for timed in network.clocks[index].events(&mut cursors[index]) {
                    seen[index].push((timed.at_local_ns, timed.event));
                }
            }
            if second == 0 {
                for index in [1, 2] {
                    assert!(network.clocks[index].status().locked(), "clock {index}");
                }
            }
        }
        for index in [1, 2] {
            let relocked = seen[index]
                .iter()
                .find(|(at, e)| *at >= back && matches!(e, PtpEvent::Locked { .. }))
                .unwrap_or_else(|| panic!("clock {index}: {:?}", seen[index]))
                .0;
            assert!(relocked - back <= S, "{} ns", relocked - back);
            assert!(!seen[index]
                .iter()
                .any(|(_, e)| matches!(e, PtpEvent::TimeStepped { .. })));
            let status = network.clocks[index].status();
            assert_eq!(status.generation, generations[index - 1]);
            assert_eq!(status.grandmaster(), Some(leader));
            assert_eq!(status.no_sync, 1);
            assert!((network.time(index) - network.time(0)).abs() < 1_000);
        }
        assert_eq!(network.role(0), Role::Leader);
    }

    #[test]
    fn a_follower_takes_over_without_a_jump_when_the_leader_dies() {
        let mut network =
            Network::new(vec![clock(1, true, 100, 1_000), clock(2, true, 200, 5_000)]);
        network.run(10.0);
        assert_eq!(network.role(1), Role::Follower);
        let leader_time = |now: i64| 1_000_000_000_000 + now;

        network.running[0] = false;
        // Its last Announce left at 9 s, so it is dropped four announce
        // intervals and at least 6 s later, plus the time-out's random part
        // of up to one interval (IEEE 1588-2019 9.2.6.12): from 15 s to
        // 16 s.
        network.run(4.9);
        // Still holding the old leader's time while waiting for it.
        assert_eq!(network.role(1), Role::Follower);
        while network.role(1) != Role::Leader {
            network.run(TICK_NS as f64 / 1e9);
            assert!(network.now <= 16_100_000_000, "not served by 16.1 s");
        }
        eprintln!("measured: served at {} ns", network.now);
        // It serves the time it had been following, not its own 5,000 s epoch.
        assert!((network.time(1) - leader_time(network.now)).abs() < 200);

        // And the old leader, returning, takes the role back.
        network.running[0] = true;
        network.run(12.0);
        assert_eq!(
            (network.role(0), network.role(1)),
            (Role::Leader, Role::Follower)
        );
    }

    #[test]
    fn last_resort_clocks_fail_over_6_to_7_s_after_the_winners_last_announce() {
        // The winner (lowest identity) serves; the others join it, so they
        // follow from their start and have listened by the time it goes.
        // The next takes over when it would drop the winner as a follower,
        // 6 s to 7 s after its last Announce, and the third follows that
        // one.
        for count in [2usize, 3] {
            let clocks = (1..=count as u8)
                .map(|last| {
                    OrdinaryClock::new(
                        ClockConfig::last_resort(0, identity(last), true),
                        ClockModel::fixed(0, last as i64 * 1_000_000_000_000),
                    )
                })
                .collect();
            let mut network = Network::new(clocks);
            network.running[1..].fill(false);
            network.run(10.0);
            network.running[1..].fill(true);
            let mut last_announce = 0;
            let mut sent = network.clocks[0].announces_sent;
            while network.now < 30 * S {
                network.run(TICK_NS as f64 / 1e9);
                if network.clocks[0].announces_sent != sent {
                    sent = network.clocks[0].announces_sent;
                    last_announce = network.now - TICK_NS + PATH_NS;
                }
            }
            assert!(network.clocks[1].status().locked(), "{count} clocks");
            network.running[0] = false;
            while network.role(1) != Role::Leader {
                network.run(TICK_NS as f64 / 1e9);
                if count == 3 {
                    assert_ne!(network.role(2), Role::Leader);
                }
            }
            let served = network.now - TICK_NS;
            eprintln!(
                "measured: {count} clocks: served {} ns after the winner's last Announce",
                served - last_announce
            );
            // From 6 s to 7 s: the receipt time-out's random part (IEEE
            // 1588-2019 9.2.6.12).
            assert_within_one_interval(
                served - last_announce,
                6_004_920_000,
                S,
                &format!("{count} clocks"),
            );
            network.run(20.0);
            assert_eq!(leaders(&network), 1, "{count} clocks");
            if count == 3 {
                assert_eq!(network.role(2), Role::Follower);
                assert_eq!(network.clocks[2].status().generation, 0);
            }
        }
    }

    #[test]
    fn a_serving_clock_announces_a_new_priority1_at_the_next_poll() {
        let mut network = Network::new(vec![clock(1, true, COMPUTER_PRIORITY1, 1_000)]);
        network.run(8.5);
        assert_eq!(network.role(0), Role::Leader);
        // Mid-interval: the last Announce went less than a second ago.
        let now = network.now;
        network.clocks[0].set_priority1(2, now);
        let due = network.clocks[0].poll(now);
        let announce = due
            .iter()
            .find_map(|t| match ptp::parse(&t.bytes) {
                Ok((_, Message::Announce(a))) => Some(a),
                _ => None,
            })
            .expect("an Announce at once");
        assert_eq!(announce.priority1, 2);
        assert_eq!(network.clocks[0].priority1(), 2);
        assert_eq!(
            all_events(&network.clocks[0]).last(),
            Some(&PtpEvent::Priority1Changed { from: 250, to: 2 })
        );
        // The same value again changes nothing and says nothing.
        let events = all_events(&network.clocks[0]).len();
        network.clocks[0].set_priority1(2, now);
        assert_eq!(all_events(&network.clocks[0]).len(), events);
    }

    #[test]
    fn a_follower_pinned_above_its_leader_takes_over_carrying_its_time() {
        // Two computers by quality: the lower identity leads.
        let mut network = Network::new(vec![
            clock(1, true, COMPUTER_PRIORITY1, 1_000),
            clock(2, true, COMPUTER_PRIORITY1, 5_000),
        ]);
        network.run(20.0);
        assert_eq!(
            (network.role(0), network.role(1)),
            (Role::Leader, Role::Follower)
        );
        let generation = network.clocks[0].status().generation;

        let now = network.now;
        network.clocks[1].set_priority1(2, now);
        // Locked and done listening: it leads at the next poll, without
        // waiting out the old leader it now outranks.
        let jump_1 = run_watching(&mut network, 1, 0.1);
        assert_eq!(network.role(1), Role::Leader);
        assert!(all_events(&network.clocks[1]).contains(&PtpEvent::Serving { carried_on: true }));
        let jump_0 = run_watching(&mut network, 0, 15.0);
        assert_eq!(
            (network.role(0), network.role(1)),
            (Role::Follower, Role::Leader)
        );
        assert!(
            jump_0.abs() < 1_000 && jump_1.abs() < 1_000,
            "{jump_0} {jump_1}"
        );
        assert!((network.time(0) - network.time(1)).abs() < 1_000);
        // The old leader yielded to the same time: no step.
        assert_eq!(network.clocks[0].status().generation, generation);
        assert_eq!(announced_priority1(&network, 0, 2).last(), Some(&2));
    }

    #[test]
    fn a_pinned_leader_unpinned_behind_another_hands_over_without_a_step() {
        let mut network = Network::new(vec![
            clock(1, true, 2, 1_000),
            clock(2, true, COMPUTER_PRIORITY1, 5_000),
        ]);
        network.run(20.0);
        assert_eq!(
            (network.role(0), network.role(1)),
            (Role::Leader, Role::Follower)
        );
        let generations = [0, 1].map(|i| network.clocks[i].status().generation);
        let now = network.now;
        // Behind the other now, whatever the identities.
        network.clocks[0].set_priority1(251, now);
        // The follower hears its leader announce worse than itself and,
        // locked, takes over at once carrying the time on; the old leader
        // yields once that clock's Announces qualify.
        let (jumps, took_over_ms, both_ms) = run_handing_over(&mut network, 1, 30.0);
        let took_over_ms = took_over_ms.expect("it took over");
        // Measured: taken over at the second worse Announce, 1 s after
        // the change (one stray worse Announce changes nothing, SMPTE ER
        // 1009 5.11), two leaders for 1.0 s (until the old leader's
        // qualification of the new one).
        assert!(took_over_ms <= 1_100, "taken over after {took_over_ms} ms");
        assert!(both_ms <= 1_500, "two leaders for {both_ms} ms");
        assert_eq!(
            (network.role(0), network.role(1)),
            (Role::Follower, Role::Leader)
        );
        assert!(all_events(&network.clocks[1]).contains(&PtpEvent::Serving { carried_on: true }));
        assert!(jumps.iter().all(|j| j.abs() < 1_000), "{jumps:?}");
        assert!((network.time(0) - network.time(1)).abs() < 1_000);
        assert_eq!(
            [0, 1].map(|i| network.clocks[i].status().generation),
            generations
        );
        assert!(!stepped(&network, 0) && !stepped(&network, 1));
    }

    #[test]
    fn a_leader_lowered_before_the_better_clock_has_locked_hands_over_without_a_step() {
        let mut network = Network::new(vec![
            clock(1, true, 2, 1_000),
            clock(2, true, COMPUTER_PRIORITY1, 5_000),
        ]);
        // Clock 1 has started following but has not locked yet.
        let mut ran = 0.0;
        while network.clocks[1].status().follower.state != LockState::Locking {
            network.run(0.05);
            ran += 0.05;
            assert!(ran < 20.0, "never followed");
        }
        assert_eq!(network.role(0), Role::Leader);
        let now = network.now;
        network.clocks[0].set_priority1(251, now);
        let (jumps, took_over_ms, both_ms) = run_handing_over(&mut network, 1, 40.0);
        let took_over_ms = took_over_ms.expect("it took over");
        // Measured: taken over 830 ms after the change (once locked), two
        // leaders for 1.0 s.
        assert!(took_over_ms <= 3_000, "taken over after {took_over_ms} ms");
        assert!(both_ms <= 1_500, "two leaders for {both_ms} ms");
        assert_eq!(
            (network.role(0), network.role(1)),
            (Role::Follower, Role::Leader)
        );
        // It went on following until locked, then carried the time on: the
        // old leader, and so everything that followed it, never stepped.
        assert!(all_events(&network.clocks[1]).contains(&PtpEvent::Serving { carried_on: true }));
        assert!(jumps[0].abs() < 1_000, "{jumps:?}");
        assert_eq!(network.clocks[0].status().generation, 0);
        assert!(!stepped(&network, 0));
        assert!((network.time(0) - network.time(1)).abs() < 1_000);
    }

    #[test]
    fn a_pinned_primary_and_backup_lead_in_turn_over_clocks_by_quality() {
        // Primary 2, backup 3, two computers by quality at 250; the
        // computers have the better identities, which must not matter.
        let mut network = Network::new(vec![
            clock(1, true, COMPUTER_PRIORITY1, 1_000),
            clock(2, true, COMPUTER_PRIORITY1, 2_000),
            clock(8, true, 3, 3_000),
            clock(9, true, 2, 4_000),
        ]);
        network.run(20.0);
        let roles = |n: &Network| (0..4).map(|i| n.role(i)).collect::<Vec<_>>();
        use Role::{Follower as F, Leader as M};
        assert_eq!(roles(&network), [F, F, F, M]);
        // The primary goes: the backup leads, carrying its time.
        network.running[3] = false;
        network.run(20.0);
        assert_eq!(roles(&network)[..3], [F, F, M]);
        assert!(all_events(&network.clocks[2]).contains(&PtpEvent::Serving { carried_on: true }));
        // Pinned at run time: a computer by quality becomes the backup and
        // the old backup is unpinned; the new backup takes over.
        let now = network.now;
        network.clocks[0].set_priority1(3, now);
        network.clocks[2].set_priority1(COMPUTER_PRIORITY1, now);
        network.run(20.0);
        assert_eq!(roles(&network)[..3], [M, F, F]);
        assert!((network.time(0) - network.time(1)).abs() < 1_000);
    }

    #[test]
    fn a_worse_clock_heard_that_a_lowered_clock_no_longer_outranks_is_forgotten() {
        let mut network = Network::new(vec![
            clock(1, true, 2, 1_000),
            clock(2, true, COMPUTER_PRIORITY1, 5_000),
        ]);
        network.run(20.0);
        let now = network.now;
        // A clock off the network at 100: worse than this one's 2.
        network.clocks[0].handle_message(&foreign_announce(9, 100, 1), now);
        assert!(network.clocks[0].status().lesser_heard.is_some());
        // Still worse than 50: kept.
        network.clocks[0].set_priority1(50, now);
        assert!(network.clocks[0].status().lesser_heard.is_some());
        // Better than 251: forgotten.
        network.clocks[0].set_priority1(251, now);
        assert_eq!(network.clocks[0].status().lesser_heard, None);
    }

    #[test]
    fn priority1_changed_in_quick_succession_leaves_one_leader_and_no_step() {
        // An unlocked follower pinned and unpinned before it locks.
        let mut network = Network::new(vec![
            clock(1, true, COMPUTER_PRIORITY1, 1_000),
            clock(2, true, COMPUTER_PRIORITY1, 5_000),
        ]);
        let mut ran = 0.0;
        while network.clocks[1].status().follower.state != LockState::Locking {
            network.run(0.05);
            ran += 0.05;
            assert!(ran < 20.0, "never followed");
        }
        for p in [2, COMPUTER_PRIORITY1] {
            let now = network.now;
            network.clocks[1].set_priority1(p, now);
            network.run(0.01);
        }
        let (jumps, ..) = run_handing_over(&mut network, 0, 30.0);
        assert_eq!(
            (network.role(0), network.role(1)),
            (Role::Leader, Role::Follower)
        );
        assert!(jumps.iter().all(|j| j.abs() < 1_000), "{jumps:?}");
        assert_eq!(network.clocks[0].status().generation, 0);
        assert!(!stepped(&network, 0));

        // A leader lowered and pinned again before the other takes over.
        let mut network = Network::new(vec![
            clock(1, true, 2, 1_000),
            clock(2, true, COMPUTER_PRIORITY1, 5_000),
        ]);
        network.run(20.0);
        let generations = [0, 1].map(|i| network.clocks[i].status().generation);
        for p in [251, 2] {
            let now = network.now;
            network.clocks[0].set_priority1(p, now);
            network.run(0.001);
        }
        let (jumps, ..) = run_handing_over(&mut network, 0, 30.0);
        let leaders = (0..2).filter(|&i| network.role(i) == Role::Leader).count();
        assert_eq!(leaders, 1, "{:?}", (network.role(0), network.role(1)));
        assert!(jumps.iter().all(|j| j.abs() < 1_000), "{jumps:?}");
        assert!((network.time(0) - network.time(1)).abs() < 1_000);
        assert_eq!(
            [0, 1].map(|i| network.clocks[i].status().generation),
            generations
        );
        assert!(!stepped(&network, 0) && !stepped(&network, 1));
    }

    #[test]
    fn a_clock_that_only_follows_is_not_changed_by_a_priority1() {
        let leader = clock(1, true, COMPUTER_PRIORITY1, 1_000);
        let mut network = Network::new(vec![leader, clock(2, false, 0, 5_000)]);
        network.run(15.0);
        let now = network.now;
        let before = network.clocks[1].priority1();
        network.clocks[1].set_priority1(1, now);
        assert_eq!(network.clocks[1].priority1(), before);
        assert!(!all_events(&network.clocks[1])
            .iter()
            .any(|e| matches!(e, PtpEvent::Priority1Changed { .. })));
        network.run(15.0);
        assert_eq!(
            (network.role(0), network.role(1)),
            (Role::Leader, Role::Follower)
        );
        assert!(announced_priority1(&network, 0, 2).is_empty());
    }

    /// A follow-only clock, compared with the follower published in
    /// 0.1.0-alpha.4 (main at 25ec4fb, tested on hardware). The comments
    /// give the figure the review measured on that commit, with a leader
    /// sending Sync every 0.125 s. Anything that changes these changes
    /// what a follow-only user sees.
    mod against_alpha4 {
        use super::*;

        /// A leader (clock 1, priority 100) whose Announces say log `log`
        /// and are delivered with `gaps` between them (in Announces sent,
        /// one a second), and a follow-only clock 2 that
        /// follows it from the start.
        fn followed(log: i8, gaps: Vec<u32>) -> Network {
            let mut network = Network::new(vec![
                clock(1, true, 100, 1_000),
                clock(2, false, 128, 5_000),
            ]);
            network.misstate = Some((0, log, 1));
            network.gaps = gaps;
            network
        }

        /// Runs `seconds` and returns how many times clock 2 lost its
        /// leader and how long it gave no time after it first locked.
        fn watch(network: &mut Network, seconds: i64) -> (usize, i64) {
            let mut cursor = 0;
            network.clocks[1].events(&mut cursor);
            let (mut lost, mut unlocked_ns) = (0, 0);
            let mut ever_locked = network.clocks[1].status().locked();
            for _ in 0..(seconds * S / TICK_NS) {
                network.run(TICK_NS as f64 / 1e9);
                let locked = network.clocks[1].status().locked();
                ever_locked |= locked;
                if ever_locked && !locked {
                    unlocked_ns += TICK_NS;
                }
                lost += network.clocks[1]
                    .events(&mut cursor)
                    .iter()
                    .filter(|t| matches!(t.event, PtpEvent::LeaderLost { .. }))
                    .count();
            }
            (lost, unlocked_ns)
        }

        #[test]
        fn a_leader_is_lost_four_intervals_after_its_last_announce_and_at_least_6_s() {
            // alpha.4: 6.0 s at 0.25 s and 1 s, 8.0 s at 2 s, 16.0 s at 4 s.
            // Now up to one interval (as held: 1 s for log -2) more, the
            // time-out's random part (IEEE 1588-2019 9.2.6.12).
            for (interval_ns, log, lost_after, held_ns) in [
                (S / 4, -2i8, 6_005_000_000i64, S),
                (S, 0, 6_005_000_000, S),
                (2 * S, 1, 8_005_000_000, 2 * S),
                (4 * S, 2, 16_005_000_000, 4 * S),
            ] {
                let script: Vec<_> = (0..10)
                    .map(|k| (10 * S + k * interval_ns, 9, 100, log))
                    .collect();
                let last = script[9].0;
                let mut alone = Alone::new(clock(2, false, 128, 5_000), script);
                alone.run_until(last + 30 * S);
                let gone = |e: &PtpEvent| matches!(e, PtpEvent::LeaderLost { .. });
                let case = format!("every {interval_ns} ns");
                let lost = alone.first(0, gone).expect("lost") - last;
                eprintln!("measured: {case}: lost {lost} ns after the last Announce");
                assert_within_one_interval(lost, lost_after, held_ns, &case);
            }
        }

        #[test]
        fn missed_announces_keep_the_lock_as_long_as_before() {
            // alpha.4: at 1 s, kept through 5 Announces missed in a row,
            // dropped at 6; at 2 s, kept through 3, dropped at 4.
            for (log, every, kept, dropped) in [(0i8, 1u32, 5u32, 6u32), (1, 2, 3, 4)] {
                for (missed, lost_expected) in [(kept, 0usize), (dropped, 1)] {
                    let mut gaps = vec![every; 60 / every as usize];
                    gaps.push(every * (missed + 1));
                    gaps.extend(std::iter::repeat_n(every, 200));
                    let mut network = followed(log, gaps);
                    network.run(60.0);
                    assert!(network.clocks[1].status().locked());
                    let (lost, _) = watch(&mut network, 60);
                    assert_eq!(lost, lost_expected, "log {log}, {missed} missed");
                }
            }
        }

        #[test]
        fn a_leader_that_says_1_s_and_sends_less_often_is_kept() {
            // alpha.4, sending every 4 s: 0 drops in 600 s. Every 8 s and
            // 16 s (not measured on alpha.4, which dropped them in each
            // gap): it was dropped once, at the first gap, when it was
            // followed on its first Announce. Now it is followed once it
            // qualifies (IEEE 1588-2019 9.3.2.5), on its second Announce,
            // by when its gap is known: 0 drops.
            for every in [4u32, 8, 16] {
                let mut network = followed(0, vec![every]);
                network.run(4.0);
                let (lost, unlocked_ns) = watch(&mut network, 600);
                let status = network.clocks[1].status();
                eprintln!(
                    "measured: every {every} s: {lost} drops, {unlocked_ns} ns unlocked, locked {}",
                    status.locked()
                );
                assert_eq!(lost, 0, "every {every} s");
                assert!(status.locked(), "every {every} s");
                assert_eq!(status.grandmaster(), Some(identity(1).clock));
                assert!(
                    unlocked_ns < 16 * S,
                    "every {every} s: {unlocked_ns} ns unlocked"
                );
            }
        }

        #[test]
        fn a_better_leader_is_followed_once_it_qualifies() {
            // alpha.4: A stops as B (better) appears; B was followed on its
            // first Announce. Now B must qualify first (two Announces in
            // its window), so that a better identity heard once unseats
            // nobody: it is followed on its second.
            let mut network = Network::new(vec![
                clock(1, true, 120, 1_000),
                clock(2, false, 128, 5_000),
                clock(3, true, 100, 9_000),
            ]);
            network.running[2] = false;
            network.run(20.0);
            assert!(network.clocks[1].status().locked());
            network.running[2] = true;
            while network.clocks[2].announces_sent < 1 {
                network.run(TICK_NS as f64 / 1e9);
            }
            network.running[0] = false;
            network.run(2.0 * TICK_NS as f64 / 1e9);
            assert_eq!(
                network.clocks[1].status().follower.grandmaster,
                Some(identity(1).clock)
            );
            while network.clocks[2].announces_sent < 2 {
                network.run(TICK_NS as f64 / 1e9);
            }
            network.run(2.0 * TICK_NS as f64 / 1e9);
            assert_eq!(
                network.clocks[1].status().follower.grandmaster,
                Some(identity(3).clock)
            );
        }
    }

    /// A Sync whose send was slow: its Follow_Up still goes, counted.
    mod slow_sends {
        use super::*;

        const S: i64 = 1_000_000_000;

        /// A clock serving its own time, 1000 s at local time 0, and the
        /// number of the Sync it sends at `LISTEN_NS`.
        fn serving() -> (OrdinaryClock, u16) {
            let mut clock =
                OrdinaryClock::new(config(1, true, 128), ClockModel::fixed(0, 1_000 * S));
            assert!(clock.poll(0).is_empty());
            let due = clock.poll(LISTEN_NS);
            let Some(Sent::Sync(sequence)) = due[1].report else {
                panic!("expected a Sync to report")
            };
            (clock, sequence)
        }

        /// The Follow_Up's number and time, from what `sent_between` gave.
        fn follow_up(out: &[Transmit]) -> (u16, i64) {
            assert_eq!(out.len(), 1);
            assert_eq!(out[0].port, Port::General);
            let (header, message) = ptp::parse(&out[0].bytes).unwrap();
            let Message::FollowUp { precise_origin_ns } = message else {
                panic!("expected a Follow_Up, got {message:?}")
            };
            (header.sequence_id, precise_origin_ns)
        }

        fn late_events(clock: &OrdinaryClock) -> Vec<PtpEvent> {
            clock
                .events(&mut 0)
                .into_iter()
                .map(|timed| timed.event)
                .filter(|event| matches!(event, PtpEvent::LateSyncStamps { .. }))
                .collect()
        }

        #[test]
        fn a_slow_sync_send_still_gets_its_follow_up_with_the_software_time() {
            let (mut clock, sequence) = serving();
            // Sent 5 ms slowly: the departure is taken as the middle of
            // the send, as for any other.
            let before = LISTEN_NS + 1_000;
            let out = clock.sent_between(Sent::Sync(sequence), before, before + 5_000_000);
            assert_eq!(follow_up(&out), (sequence, 1_000 * S + before + 2_500_000));
            let status = clock.status();
            assert_eq!(status.late_sync_stamps, 1);
            assert_eq!(status.follow_ups_withheld, 0);
            assert_eq!(
                late_events(&clock),
                [PtpEvent::LateSyncStamps {
                    count: 1,
                    slowest_send_ns: 5_000_000
                }]
            );
        }

        #[test]
        fn a_send_within_the_bound_is_not_counted() {
            let (mut clock, sequence) = serving();
            let before = LISTEN_NS;
            let out = clock.sent_between(Sent::Sync(sequence), before, before + LATE_SEND_NS);
            assert_eq!(
                follow_up(&out),
                (sequence, 1_000 * S + before + LATE_SEND_NS / 2)
            );
            assert_eq!(clock.status().late_sync_stamps, 0);
            assert!(late_events(&clock).is_empty());
        }

        #[test]
        fn every_slow_send_is_counted_and_said_at_most_every_ten_seconds() {
            let (mut clock, mut sequence) = serving();
            let mut now = LISTEN_NS;
            let slow = |clock: &mut OrdinaryClock, now: i64, sequence: u16, took: i64| {
                let out = clock.sent_between(Sent::Sync(sequence), now, now + took);
                assert_eq!(follow_up(&out).0, sequence);
            };
            slow(&mut clock, now, sequence, 300_000);
            // Ten more in the next 10 s (less a tick): counted, not said.
            for took in [
                400_000, 2_000_000, 300_000, 300_000, 300_000, 300_000, 300_000, 300_000, 300_000,
                300_000,
            ] {
                now += SYNC_INTERVAL_NS;
                let due = clock.poll(now);
                if let Some(Sent::Sync(next)) = due.iter().find_map(|t| t.report) {
                    sequence = next;
                }
                slow(&mut clock, now, sequence, took);
            }
            assert_eq!(clock.status().late_sync_stamps, 11);
            assert_eq!(late_events(&clock).len(), 1);
            // The next, 11 s after the first said: it and the ten before
            // it, and the slowest of them.
            now = LISTEN_NS + 11 * S;
            let due = clock.poll(now);
            if let Some(Sent::Sync(next)) = due.iter().find_map(|t| t.report) {
                sequence = next;
            }
            slow(&mut clock, now, sequence, 250_000);
            assert_eq!(clock.status().late_sync_stamps, 12);
            assert_eq!(
                late_events(&clock)[1],
                PtpEvent::LateSyncStamps {
                    count: 11,
                    slowest_send_ns: 2_000_000
                }
            );
        }

        #[test]
        fn a_slow_delay_req_send_is_reported_and_not_counted() {
            let mut clock = OrdinaryClock::new(config(2, false, 128), ClockModel::fixed(0, 0));
            assert!(clock
                .sent_between(Sent::DelayReq(1), S, S + 5_000_000)
                .is_empty());
            assert_eq!(clock.status().late_sync_stamps, 0);
        }
    }

    /// minorVersionPTP: what is written, and what is accepted.
    mod minor_version {
        use super::*;

        const S: i64 = 1_000_000_000;

        /// A leader (priority1 100) and a follow-only clock, writing
        /// minorVersionPTP `leader_minor` and `follower_minor`.
        fn pair(leader_minor: u8, follower_minor: u8) -> Network {
            let mut leader = config(1, true, 100);
            leader.ptp_minor_version = leader_minor;
            let mut follower = config(2, false, 128);
            follower.ptp_minor_version = follower_minor;
            Network::new(vec![
                OrdinaryClock::new(leader, ClockModel::fixed(0, 1_000 * S)),
                OrdinaryClock::new(follower, ClockModel::fixed(0, 0)),
            ])
        }

        #[test]
        fn every_message_sent_carries_the_minor_version_configured() {
            // Octet 1: minorVersionPTP in the high four bits, versionPTP
            // (2) in the low four.
            for (minor, octet) in [(0, 0x02), (1, 0x12)] {
                let mut network = pair(minor, minor);
                network.run(10.0);
                assert_eq!(network.role(1), Role::Follower);
                assert!(network.clocks[1].status().locked(), "minor {minor}");
                let types: std::collections::BTreeSet<u8> =
                    network.sent.iter().map(|bytes| bytes[0] & 0x0f).collect();
                assert_eq!(
                    types,
                    [
                        ptp::SYNC,
                        ptp::DELAY_REQ,
                        ptp::FOLLOW_UP,
                        ptp::DELAY_RESP,
                        ptp::ANNOUNCE
                    ]
                    .into(),
                );
                for bytes in &network.sent {
                    assert_eq!(bytes[1], octet, "type {:#x}", bytes[0] & 0x0f);
                }
            }
        }

        /// The fields IEEE 1588-2019 reserved, retired or changed, as each
        /// message type is sent at `minor`: every one that is not in use
        /// is 0, and controlField is as the edition asks.
        fn assert_fields_of_the_edition(sent: &[Vec<u8>], minor: u8) {
            let mut seen = std::collections::BTreeSet::new();
            for bytes in sent {
                let kind = bytes[0] & 0x0f;
                seen.insert(kind);
                let what = format!("minor {minor}, type {kind:#x}");
                // majorSdoId (13.3.2.1) and minorSdoId (13.3.2.2): 0,
                // the sdoId of the default and AES67 profiles.
                assert_eq!(bytes[0] >> 4, 0, "{what}");
                assert_eq!(bytes[5], 0, "{what}");
                // messageTypeSpecific (13.3.2.10): sent as 0.
                assert_eq!(&bytes[16..20], &[0; 4], "{what}");
                // controlField (13.3.2.13): 0 at 2.1, which does not
                // offer the version 1 hardware option (C.4.2); at 2.0
                // the 2008 edition's values, as Table 41 still lists.
                let control = match (minor, kind) {
                    (1, _) => 0,
                    (_, ptp::SYNC) => 0,
                    (_, ptp::DELAY_REQ) => 1,
                    (_, ptp::FOLLOW_UP) => 2,
                    (_, ptp::DELAY_RESP) => 3,
                    _ => 5,
                };
                assert_eq!(bytes[32], control, "{what}");
                // flagField (13.3.2.8, Table 37): octet 0 bit 7 (the 2008
                // security bit, now reserved), the profile-specific bits
                // 5 and 6 and alternateTimeTransmitterFlag are FALSE; only
                // twoStepFlag (Sync) and unicastFlag are ever set there.
                // Octet 1 is for Announce only, and of it
                // synchronizationUncertain (bit 6, new in 2019, optional
                // and not implemented) and bit 7 are FALSE.
                let flags = u16::from_be_bytes([bytes[6], bytes[7]]);
                let allowed = match kind {
                    ptp::SYNC => 0x0200 | 0x0400,
                    ptp::ANNOUNCE => 0x0400 | 0x003f,
                    _ => 0x0400,
                };
                assert_eq!(flags & !allowed, 0, "{what}: flags {flags:#06x}");
                // logMessageInterval (Table 42): 0x7F for Delay_Req.
                if kind == ptp::DELAY_REQ {
                    assert_eq!(bytes[33], 0x7f, "{what}");
                }
                if kind == ptp::ANNOUNCE {
                    // correctionField zero (Table 38); the reserved octet
                    // at offset 46 (Table 43) zero.
                    assert_eq!(&bytes[8..16], &[0; 8], "{what}");
                    assert_eq!(bytes[46], 0, "{what}");
                }
                // No TLV is appended to any message (13.4).
                let length = u16::from_be_bytes([bytes[2], bytes[3]]) as usize;
                let body = match kind {
                    ptp::ANNOUNCE => 30,
                    ptp::DELAY_RESP => 20,
                    _ => 10,
                };
                assert_eq!((length, bytes.len()), (34 + body, 34 + body), "{what}");
            }
            assert_eq!(seen.len(), 5, "minor {minor}: {seen:?}");
        }

        #[test]
        fn every_field_sent_is_as_its_edition_asks() {
            for minor in [0, 1] {
                let mut network = pair(minor, minor);
                network.run(10.0);
                assert!(network.clocks[1].status().locked(), "minor {minor}");
                assert_fields_of_the_edition(&network.sent, minor);
            }
        }

        #[test]
        fn the_default_is_ieee_1588_2019() {
            let identity = identity(1);
            for config in [
                ClockConfig::last_resort(0, identity, false),
                ClockConfig::preferred(0, identity, 100, 128),
                ClockConfig::follow_only(0, identity),
                ClockConfig::by_quality(0, identity, false),
            ] {
                assert_eq!(config.ptp_minor_version, 1);
                let clock = OrdinaryClock::new(config, ClockModel::fixed(0, 0));
                assert_eq!(clock.status().ptp_minor_version, 1);
            }
        }

        #[test]
        fn the_status_says_the_minor_version_sent() {
            for minor in [0, 1] {
                let network = pair(minor, minor);
                for clock in &network.clocks {
                    assert_eq!(clock.status().ptp_minor_version, minor);
                }
            }
        }

        /// Two computers serving by quality (identities 1 and 2, so the
        /// first leads at equal quality) writing `first` and `second`, and
        /// a follow-only clock writing `third`.
        fn by_quality_trio(first: u8, second: u8, third: u8) -> Network {
            let mut clocks = Vec::new();
            for (last, minor) in [(1, first), (2, second)] {
                let mut config = ClockConfig::by_quality(0, identity(last), false);
                config.ptp_minor_version = minor;
                clocks.push(OrdinaryClock::new(
                    config,
                    ClockModel::fixed(0, last as i64 * 1_000 * S),
                ));
            }
            let mut follower = config(3, false, 128);
            follower.ptp_minor_version = third;
            clocks.push(OrdinaryClock::new(follower, ClockModel::fixed(0, 0)));
            Network::new(clocks)
        }

        #[test]
        fn on_a_mixed_network_the_best_clock_leads_whatever_its_minor_version() {
            // Every mix of 2.0 and 2.1: the leader is chosen by the data
            // sets alone (IEEE 1588-2019 9.3.4), never by the version.
            for (first, second, third) in [
                (0, 1, 1),
                (1, 0, 0),
                (0, 1, 0),
                (1, 0, 1),
                (0, 0, 1),
                (1, 1, 0),
            ] {
                let what = format!("2.{first}, 2.{second}, follower 2.{third}");
                let mut network = by_quality_trio(first, second, third);
                network.run(20.0);
                assert_eq!(
                    (network.role(0), network.role(1), network.role(2)),
                    (Role::Leader, Role::Follower, Role::Follower),
                    "{what}"
                );
                for index in [1, 2] {
                    let status = network.clocks[index].status();
                    assert!(status.locked(), "{what}: clock {index}");
                    assert_eq!(status.grandmaster(), Some(identity(1).clock), "{what}");
                    assert_eq!(status.leader_minor_version, Some(first), "{what}");
                }
                assert!((network.time(1) - network.time(0)).abs() < 1_000, "{what}");
                assert!((network.time(2) - network.time(0)).abs() < 1_000, "{what}");
                // The leader goes: the other computer takes over, carrying
                // the time on, and the follower follows it at its version.
                let (before, stopped) = (network.time(2), network.now);
                network.running[0] = false;
                while network.role(1) != Role::Leader {
                    network.run(TICK_NS as f64 / 1e9);
                    assert!(network.now - stopped < 120 * S, "{what}: never served");
                }
                network.run(10.0);
                assert_eq!(network.role(1), Role::Leader, "{what}");
                let status = network.clocks[2].status();
                assert_eq!(status.role, Role::Follower, "{what}");
                assert!(status.locked(), "{what}");
                assert_eq!(status.grandmaster(), Some(identity(2).clock), "{what}");
                assert_eq!(status.leader_minor_version, Some(second), "{what}");
                let carried = network.time(2) - before - (network.now - stopped);
                assert!(carried.abs() < 1_000_000, "{what}: stepped {carried} ns");
                assert!((network.time(2) - network.time(1)).abs() < 1_000, "{what}");
                // What each sent is as its own edition asks.
                for (index, minor) in [(0, first), (1, second), (2, third)] {
                    let own = identity(index as u8 + 1).clock.0;
                    let sent: Vec<Vec<u8>> = network
                        .sent
                        .iter()
                        .filter(|bytes| bytes[20..28] == own)
                        .cloned()
                        .collect();
                    assert!(!sent.is_empty(), "{what}: clock {index}");
                    for bytes in &sent {
                        assert_eq!(bytes[1], minor << 4 | 2, "{what}: clock {index}");
                    }
                }
            }
        }

        #[test]
        fn a_better_clock_of_either_minor_version_takes_the_lead_from_the_other() {
            // A preferred clock (priority1 100) joins a network led by a
            // computer at 250 of the other version: it leads, and both
            // others follow it.
            for (leader, joiner) in [(0, 1), (1, 0)] {
                let what = format!("led at 2.{leader}, joined at 2.{joiner}");
                let mut network = by_quality_trio(leader, leader, leader);
                let mut better = config(9, true, 100);
                better.ptp_minor_version = joiner;
                network
                    .clocks
                    .push(OrdinaryClock::new(better, ClockModel::fixed(0, 7_000 * S)));
                network.running.push(false);
                network.run(20.0);
                assert_eq!(network.role(0), Role::Leader, "{what}");
                network.running[3] = true;
                network.run(30.0);
                assert_eq!(network.role(3), Role::Leader, "{what}");
                for (index, clock) in network.clocks.iter().take(3).enumerate() {
                    let status = clock.status();
                    assert_eq!(status.role, Role::Follower, "{what}: clock {index}");
                    assert!(status.locked(), "{what}: clock {index}");
                    assert_eq!(status.grandmaster(), Some(identity(9).clock), "{what}");
                    assert_eq!(status.leader_minor_version, Some(joiner), "{what}");
                }
            }
        }

        #[test]
        fn clocks_of_either_minor_version_follow_each_other() {
            for (leader, follower) in [(1, 0), (0, 1)] {
                let mut network = pair(leader, follower);
                network.run(10.0);
                let status = network.clocks[1].status();
                assert_eq!(status.role, Role::Follower);
                assert!(status.locked(), "leader {leader}, follower {follower}");
                assert_eq!(status.leader_minor_version, Some(leader));
            }
        }

        #[test]
        fn any_minor_version_of_ptp_2_is_accepted_and_other_versions_are_not() {
            // The first leader is followed once qualified (IEEE 1588-2019
            // 9.3.2.5): two Announces with distinct sequenceIds.
            for (octet, followed) in [
                (0x02, true),
                (0x12, true),
                (0x22, true),
                (0xf2, true),
                (0x01, false),
                (0x11, false),
                (0x03, false),
                (0x13, false),
            ] {
                let mut clock = OrdinaryClock::new(config(2, false, 128), ClockModel::fixed(0, 0));
                for sequence in [1, 2] {
                    let mut bytes = foreign_announce(9, 100, sequence);
                    bytes[1] = octet;
                    clock.handle_message(&bytes, i64::from(sequence) * S);
                }
                let status = clock.status();
                assert_eq!(
                    status.role == Role::Follower,
                    followed,
                    "octet 1 = {octet:#04x}"
                );
                let minor = followed.then_some(octet >> 4);
                assert_eq!(status.leader_minor_version, minor, "{octet:#04x}");
            }
        }
    }
    /// The PTP controls from the SMPTE ER 1009 review: two worse Announces
    /// in a row before a takeover (S3, ER 1009 5.11), the grandmaster
    /// allow-list (F61, 5.2), the step guard (F66, 5.12) and the counters
    /// (F65, 5.4 to 5.7).
    mod er1009 {
        use super::*;

        const S: i64 = 1_000_000_000;
        const MS: i64 = 1_000_000;

        /// A leader pinned at priority1 2 and a computer by quality
        /// following it, locked.
        fn leader_and_follower() -> Network {
            let mut network = Network::new(vec![
                clock(1, true, 2, 1_000),
                clock(2, true, COMPUTER_PRIORITY1, 5_000),
            ]);
            network.run(20.0);
            assert_eq!(
                (network.role(0), network.role(1)),
                (Role::Leader, Role::Follower)
            );
            assert!(network.clocks[1].status().locked());
            network
        }

        /// An Announce under `source`'s port identity naming `grandmaster`
        /// at `priority1`.
        fn announce_naming(
            source: PortIdentity,
            grandmaster: ClockIdentity,
            priority1: u8,
            sequence: u16,
        ) -> Vec<u8> {
            let (header, message) = ptp::parse(&announce_as(source, sequence)).unwrap();
            let Message::Announce(mut announce) = message else {
                unreachable!()
            };
            announce.grandmaster = grandmaster;
            announce.priority1 = priority1;
            ptp::write(&header, &Message::Announce(announce)).unwrap()
        }

        /// An Announce under the leader's port identity, worse than the
        /// follower (priority1 255).
        fn worse_from_leader(sequence: u16) -> Vec<u8> {
            announce_naming(identity(1), identity(1).clock, 255, sequence)
        }

        fn deliver_to(network: &mut Network, to: usize, bytes: &[u8]) {
            let now = network.now;
            network.clocks[to].handle_message(bytes, now);
        }

        fn served(network: &Network, index: usize) -> bool {
            all_events(&network.clocks[index])
                .iter()
                .any(|e| matches!(e, PtpEvent::Serving { .. }))
        }

        fn allow(ids: &[ClockIdentity]) -> Option<AllowedGrandmasters> {
            Some(AllowedGrandmasters::new(ids).unwrap())
        }

        fn refused_said(clock: &OrdinaryClock, grandmaster: ClockIdentity) -> usize {
            all_events(clock)
                .iter()
                .filter(|e| **e == PtpEvent::GrandmasterRefused { grandmaster })
                .count()
        }

        #[test]
        fn one_stray_worse_announce_from_the_leader_changes_nothing() {
            let mut network = leader_and_follower();
            deliver_to(&mut network, 1, &worse_from_leader(0x7000));
            network.run(5.0);
            assert_eq!(network.role(1), Role::Follower);
            assert!(!served(&network, 1));
            // A copy (the same sequenceId) is not a second one.
            deliver_to(&mut network, 1, &worse_from_leader(0x7100));
            deliver_to(&mut network, 1, &worse_from_leader(0x7100));
            network.run(5.0);
            assert!(!served(&network, 1));
            // A better Announce from the leader between two worse ones
            // starts the count again.
            deliver_to(&mut network, 1, &worse_from_leader(0x7200));
            network.run(1.1);
            deliver_to(&mut network, 1, &worse_from_leader(0x7201));
            network.run(5.0);
            assert!(!served(&network, 1));
            assert_eq!(network.role(1), Role::Follower);
            assert!(network.clocks[1].status().locked());
        }

        #[test]
        fn two_worse_announces_in_a_row_from_the_leader_hand_over_carrying_the_time() {
            let mut network = leader_and_follower();
            deliver_to(&mut network, 1, &worse_from_leader(0x7000));
            assert_eq!(network.role(1), Role::Follower);
            deliver_to(&mut network, 1, &worse_from_leader(0x7001));
            assert_eq!(network.role(1), Role::Leader);
            assert!(
                all_events(&network.clocks[1]).contains(&PtpEvent::Serving { carried_on: true })
            );
        }

        /// Review I2 (IEEE 1588-2019 9.3.3, 9.3.4 Figures 34 and 35): an
        /// Announce from another port naming this clock as its
        /// grandmaster is compared by stepsRemoved, not by the figures it
        /// states, and the grandmaster itself (0 steps) wins. A relay
        /// still announcing this clock's old, better figures does not
        /// make it follow its own time.
        #[test]
        fn an_announce_naming_this_clock_as_grandmaster_never_unseats_it() {
            // Steps 0 from a port below this one's: Figure 35 alone would
            // prefer it (review of #160, B1).
            for steps in [0u16, 1, 5] {
                let mut network = Network::new(vec![clock(1, true, 200, 1_000)]);
                network.run(7.0);
                assert_eq!(network.role(0), Role::Leader);
                let relay = PortIdentity {
                    clock: foreign_identity(9),
                    port: 1,
                };
                for sequence in 0..3u16 {
                    let bytes = announce_naming(relay, identity(1).clock, 100, sequence);
                    let (header, message) = ptp::parse(&bytes).unwrap();
                    let Message::Announce(mut announce) = message else {
                        unreachable!()
                    };
                    announce.steps_removed = steps;
                    deliver_to(
                        &mut network,
                        0,
                        &ptp::write(&header, &Message::Announce(announce)).unwrap(),
                    );
                    network.run(1.0);
                }
                assert_eq!(network.role(0), Role::Leader, "steps {steps}");
                assert!(network.clocks[0].status().serving());
            }
        }

        /// Review of #160: random Announces among two clocks. Whatever is
        /// sent, no clock ever follows itself (by the port it follows or the
        /// grandmaster that port names); and when the noise stops, one clock
        /// leads and the other follows it.
        #[test]
        fn random_announces_never_make_a_clock_follow_itself_nor_leave_two_leaders() {
            // More by hand: ANYWAY_STREAM_ELECTION_WORLDS=3000, in release.
            let worlds = std::env::var("ANYWAY_STREAM_ELECTION_WORLDS")
                .map_or(30u64, |n| n.parse().expect("a number"));
            let mut followed_a_forgery = 0;
            for world in crate::seeds::seeds(0, worlds) {
                let mut state = 0x5eed_0000 + world;
                let mut draw = move |below: u64| {
                    state = mix(state.wrapping_add(0x9e37_79b9_7f4a_7c15));
                    state % below
                };
                let election = match world % 3 {
                    0 => Election::ANYWAY,
                    1 => Election::STANDARD,
                    _ => Election::new(draw(2) == 0, draw(2) == 0, draw(2) == 0),
                };
                let clocks: Vec<OrdinaryClock> = [1u8, 2]
                    .map(|last| {
                        let mut c = config(last, true, 100 + 50 * last);
                        c.election = election;
                        c.renew_identity = world % 2 == 0;
                        if world % 5 == 4 {
                            c.allowed_grandmasters = allow(&[identity(1).clock, identity(2).clock]);
                        }
                        OrdinaryClock::new(c, ClockModel::fixed(0, i64::from(last) * 1_000 * S))
                    })
                    .into();
                let mut network = Network::new(clocks);
                network.echo = true;
                network.run(draw(20) as f64);
                let check = |network: &Network, at: &str| {
                    for (i, clock) in network.clocks.iter().enumerate() {
                        let own = clock.identity().clock;
                        let status = clock.follower.status();
                        assert_ne!(
                            status.leader.map(|m| m.clock),
                            Some(own),
                            "{world} {at} {i}"
                        );
                        assert_ne!(
                            status.announce.map(|a| a.grandmaster),
                            Some(own),
                            "world {world}, {at}: clock {i} follows itself"
                        );
                    }
                };
                // A few attackers keep their identity long enough to qualify.
                for step in 0..300 {
                    let ids = [
                        network.clocks[0].identity().clock,
                        network.clocks[1].identity().clock,
                        ClockIdentity([0; 8]),
                        ClockIdentity([0xff; 8]),
                        foreign_identity(draw(3) as u8),
                    ];
                    let source = PortIdentity {
                        clock: ids[draw(5) as usize],
                        port: draw(3) as u16,
                    };
                    let bytes = announce_as(source, draw(65_536) as u16);
                    let (header, message) = ptp::parse(&bytes).unwrap();
                    let Message::Announce(mut announce) = message else {
                        unreachable!()
                    };
                    let edge = |v: u64| [0u8, 1, 128, 254, 255][v as usize % 5];
                    announce.grandmaster = ids[draw(5) as usize];
                    announce.steps_removed = [0, 0, 1, 2, 254, 255][draw(6) as usize];
                    announce.priority1 = edge(draw(5));
                    announce.clock_class = edge(draw(5));
                    announce.clock_accuracy = edge(draw(5));
                    announce.priority2 = edge(draw(5));
                    announce.variance = draw(65_536) as u16;
                    let bytes = ptp::write(&header, &Message::Announce(announce)).unwrap();
                    for to in 0..2 {
                        if draw(4) > 0 {
                            deliver_to(&mut network, to, &bytes);
                            check(&network, "on arrival");
                        }
                    }
                    network.run(draw(10) as f64 / 10.0);
                    check(&network, &format!("step {step}"));
                    followed_a_forgery += u32::from(network.clocks.iter().any(|c| {
                        c.follower.status().leader.is_some_and(|m| {
                            network.clocks.iter().all(|other| other.identity() != m)
                        })
                    }));
                }
                // Quiet: every hold and time-out ends, then one leads.
                network.run(200.0);
                check(&network, "after");
                assert_eq!(leaders(&network), 1, "world {world}: {election:?}");
                let leader = usize::from(network.role(1) == Role::Leader);
                assert_eq!(network.role(1 - leader), Role::Follower, "world {world}");
                assert_eq!(
                    network.clocks[1 - leader].follower.status().leader,
                    Some(network.clocks[leader].identity()),
                    "world {world}"
                );
            }
            // The noise was worth something: forged leaders were followed.
            assert!(followed_a_forgery > 50, "{followed_a_forgery}");
        }

        /// IEEE 1588-2019 9.3.3, as written (`ptp.two-worse-announces`
        /// off): the first worse Announce from the leader is a state
        /// decision, and the follower takes over at once, carrying the
        /// time on.
        #[test]
        fn under_the_standard_election_the_first_worse_announce_hands_over() {
            let mut follower = config(2, true, COMPUTER_PRIORITY1);
            follower.election = Election::STANDARD;
            let mut network = Network::new(vec![
                clock(1, true, 2, 1_000),
                OrdinaryClock::new(follower, ClockModel::fixed(0, 5_000 * S)),
            ]);
            network.run(20.0);
            assert_eq!(network.role(1), Role::Follower);
            assert!(network.clocks[1].status().locked());
            deliver_to(&mut network, 1, &worse_from_leader(0x7000));
            assert_eq!(network.role(1), Role::Leader);
            assert!(
                all_events(&network.clocks[1]).contains(&PtpEvent::Serving { carried_on: true })
            );
            // Only that departure: the other two leave this case alone.
            follower.election = Election::new(true, true, false);
            let mut network = Network::new(vec![
                clock(1, true, 2, 1_000),
                OrdinaryClock::new(follower, ClockModel::fixed(0, 5_000 * S)),
            ]);
            network.run(20.0);
            deliver_to(&mut network, 1, &worse_from_leader(0x7000));
            assert_eq!(network.role(1), Role::Leader);
        }

        #[test]
        fn an_unlisted_better_clock_is_not_followed_and_is_said_at_most_once_a_minute() {
            let mut network = Network::new(vec![clock(1, true, 200, 1_000)]);
            network.clocks[0].set_allowed_grandmasters(allow(&[]), 0);
            network.run(7.0);
            // Its own identity counts as listed: it serves.
            assert_eq!(network.role(0), Role::Leader);
            let stranger = foreign_identity(9);
            let mut sequence = 0;
            let mut announce_for = |network: &mut Network, seconds: u16| {
                for _ in 0..seconds {
                    sequence += 1;
                    let now = network.now;
                    network.clocks[0].handle_message(&foreign_announce(9, 100, sequence), now);
                    network.run(1.0);
                }
            };
            announce_for(&mut network, 30);
            assert_eq!(network.role(0), Role::Leader);
            assert_eq!(refused_said(&network.clocks[0], stranger), 1);
            let status = network.clocks[0].status();
            let shown: Vec<RefusedGrandmaster> = status
                .refused_grandmasters
                .iter()
                .flatten()
                .copied()
                .collect();
            assert_eq!(shown.len(), 1);
            assert_eq!(shown[0].grandmaster, stranger);
            assert_eq!(shown[0].announce.priority1, 100);
            // Still announcing a minute on: said again.
            announce_for(&mut network, 32);
            assert_eq!(refused_said(&network.clocks[0], stranger), 2);
            // Forgotten a minute after it was last heard.
            network.run(61.0);
            let status = network.clocks[0].status();
            assert!(status.refused_grandmasters.iter().all(Option::is_none));
            // The list off again: it qualifies and is followed as ever.
            let now = network.now;
            network.clocks[0].set_allowed_grandmasters(None, now);
            announce_for(&mut network, 2);
            assert_eq!(network.role(0), Role::Follower);
        }

        #[test]
        fn a_listed_better_clock_is_followed() {
            let mut network = Network::new(vec![clock(1, true, 200, 1_000)]);
            network.clocks[0].set_allowed_grandmasters(allow(&[foreign_identity(9)]), 0);
            network.run(7.0);
            assert_eq!(network.role(0), Role::Leader);
            for sequence in 1..=2 {
                let now = network.now;
                network.clocks[0].handle_message(&foreign_announce(9, 100, sequence), now);
                network.run(1.0);
            }
            assert_eq!(network.role(0), Role::Follower);
            assert_eq!(
                network.clocks[0].status().follower.grandmaster,
                Some(foreign_identity(9))
            );
        }

        #[test]
        fn a_flood_of_unlisted_identities_is_held_in_a_few_words() {
            let mut network = Network::new(vec![clock(1, true, 200, 1_000)]);
            network.clocks[0].set_allowed_grandmasters(allow(&[]), 0);
            network.run(7.0);
            for last in 0..=255u8 {
                let now = network.now;
                network.clocks[0].handle_message(&foreign_announce(last, 100, 1), now);
            }
            let status = network.clocks[0].status();
            assert_eq!(
                status.refused_grandmasters.iter().flatten().count(),
                REFUSED_KEPT
            );
            let said = all_events(&network.clocks[0])
                .iter()
                .filter(|e| matches!(e, PtpEvent::GrandmasterRefused { .. }))
                .count();
            assert!(said <= REFUSED_SAID_PER_MINUTE, "{said}");
            assert_eq!(network.role(0), Role::Leader);
        }

        #[test]
        fn an_unlisted_better_clock_does_not_hold_back_a_clock_from_serving() {
            // Followed, lost, then held back by the guard for 48 s.
            let mut alone = Alone::new(
                last_resort_clock(),
                vec![(10 * S, 9, 100, 0), (11 * S, 9, 100, 0)],
            );
            // Lost 6 s to 7 s after the last Announce (the time-out's
            // random part, IEEE 1588-2019 9.2.6.12).
            alone.run_until(11 * S + 7_005_000_000 + TICK_NS);
            assert_eq!(
                alone.clock.status().not_serving,
                Some(NotServing::HeardBetterClock)
            );
            let now = alone.now;
            alone.clock.set_allowed_grandmasters(allow(&[]), now);
            alone.run_until(now + 2 * TICK_NS);
            let status = alone.clock.status();
            assert!(status.serving());
            assert_eq!(status.not_serving, None);
            // From the start: never held, never followed.
            let mut fresh = last_resort_clock();
            fresh.set_allowed_grandmasters(allow(&[]), 0);
            fresh.poll(0);
            fresh.handle_message(&foreign_announce(9, 100, 1), S);
            assert_eq!(fresh.status().role, Role::Listening);
            fresh.poll(LISTEN_NS);
            assert!(fresh.status().serving());
        }

        #[test]
        fn a_followed_leader_no_longer_listed_is_left_carrying_its_time() {
            let mut network = leader_and_follower();
            let generation = network.clocks[1].status().generation;
            let now = network.now;
            network.clocks[1].set_allowed_grandmasters(allow(&[]), now);
            assert_eq!(network.role(1), Role::Leader);
            let jump = run_watching(&mut network, 1, 10.0);
            assert!(jump.abs() < 1_000, "{jump}");
            assert_eq!(network.role(1), Role::Leader);
            assert!(
                all_events(&network.clocks[1]).contains(&PtpEvent::Serving { carried_on: true })
            );
            assert_eq!(network.clocks[1].status().generation, generation);
            assert_eq!(refused_said(&network.clocks[1], identity(1).clock), 1);
        }

        #[test]
        fn a_leader_naming_an_unlisted_grandmaster_twice_in_a_row_is_left() {
            let mut network = leader_and_follower();
            let now = network.now;
            network.clocks[1].set_allowed_grandmasters(allow(&[identity(1).clock]), now);
            assert_eq!(network.role(1), Role::Follower);
            let stranger = foreign_identity(9);
            // One, then the leader's own: nothing changes.
            deliver_to(
                &mut network,
                1,
                &announce_naming(identity(1), stranger, 2, 0x7000),
            );
            network.run(3.0);
            assert_eq!(network.role(1), Role::Follower);
            assert!(network.clocks[1].status().locked());
            // Two in a row: left.
            for sequence in [0x7100, 0x7101] {
                deliver_to(
                    &mut network,
                    1,
                    &announce_naming(identity(1), stranger, 2, sequence),
                );
            }
            let status = network.clocks[1].status();
            assert_eq!(status.follower.leader, None);
            assert_ne!(status.role, Role::Leader);
            // Held back from serving: the listed grandmaster that port
            // announced may still be there.
            assert_eq!(status.not_serving, Some(NotServing::HeardBetterClock));
            assert_eq!(refused_said(&network.clocks[1], stranger), 1);
            // It is: its next Announces, naming the listed grandmaster,
            // qualify it again.
            network.run(3.0);
            let status = network.clocks[1].status();
            assert_eq!(status.follower.grandmaster, Some(identity(1).clock));
        }

        /// One waiting to take over from the leader that names this clock as its grandmaster twice
        /// in a row: it is not followed, as this clock would follow its own time. Another port
        /// saying the same changes nothing of who waits.
        #[test]
        fn the_one_waiting_to_take_over_that_names_this_clock_is_let_go_of() {
            for from_the_one_waiting in [true, false] {
                let mut network = leader_and_follower();
                let port = |last| PortIdentity {
                    clock: foreign_identity(last),
                    port: 1,
                };
                let better = port(9);
                // It waits until it has a map of its own: it sends no Sync.
                for sequence in 0..3u16 {
                    let bytes = announce_naming(better, better.clock, 1, sequence);
                    deliver_to(&mut network, 1, &bytes);
                    network.run(0.1);
                }
                let waiting = network.clocks[1].follower.candidate_port();
                assert_eq!(waiting, Some(better));
                let says = if from_the_one_waiting {
                    better
                } else {
                    port(8)
                };
                let own = network.clocks[1].config.identity.clock;
                for sequence in 0x7000..0x7002u16 {
                    let bytes = announce_naming(says, own, 1, sequence);
                    deliver_to(&mut network, 1, &bytes);
                }
                let waiting = network.clocks[1].follower.candidate_port();
                let right = (!from_the_one_waiting).then_some(better);
                assert_eq!(waiting, right, "{from_the_one_waiting}");
                assert_eq!(network.role(1), Role::Follower);
            }
        }

        /// Moves the time clock 0 serves on by `by_ns`.
        fn step_leader(network: &mut Network, by_ns: i64) {
            network.clocks[0].own_time = moved_on(network.clocks[0].own_time, by_ns);
        }

        fn held(clock: &OrdinaryClock) -> Vec<(ClockIdentity, i64)> {
            all_events(clock)
                .into_iter()
                .filter_map(|e| match e {
                    PtpEvent::StepHeld { grandmaster, by_ns } => Some((grandmaster, by_ns)),
                    _ => None,
                })
                .collect()
        }

        fn steps(clock: &OrdinaryClock) -> Vec<i64> {
            all_events(clock)
                .into_iter()
                .filter_map(|e| match e {
                    PtpEvent::TimeStepped { by_ns } => Some(by_ns),
                    _ => None,
                })
                .collect()
        }

        #[test]
        fn with_a_max_step_a_step_of_the_same_grandmaster_is_held_until_accepted() {
            let mut network = leader_and_follower();
            let now = network.now;
            network.clocks[1].set_max_step(Some(10 * MS), now);
            let generation = network.clocks[1].status().generation;
            step_leader(&mut network, S);
            network.run(10.0);
            let said = held(&network.clocks[1]);
            assert_eq!(said.len(), 1, "{said:?}");
            assert_eq!(said[0].0, identity(1).clock);
            assert!((said[0].1 - S).abs() < MS, "{said:?}");
            assert!(steps(&network.clocks[1]).is_empty());
            let status = network.clocks[1].status();
            assert_eq!(status.generation, generation);
            assert!(status.step_held.is_some_and(|by| (by - S).abs() < MS));
            assert_eq!(status.role, Role::Follower);
            // The old time is held: a second behind the leader's.
            let behind = network.time(0) - network.time(1);
            assert!((behind - S).abs() < MS, "{behind}");
            network.run(5.0);
            assert_eq!(held(&network.clocks[1]).len(), 1);
            // Accepted: followed, as a step.
            let now = network.now;
            network.clocks[1].accept_step(now);
            network.run(0.05);
            let stepped = steps(&network.clocks[1]);
            assert_eq!(stepped.len(), 1, "{stepped:?}");
            assert!((stepped[0] - S).abs() < MS, "{stepped:?}");
            let status = network.clocks[1].status();
            assert_eq!(status.step_held, None);
            assert_eq!(status.generation, generation + 1);
            assert!((network.time(0) - network.time(1)).abs() < 10_000);
        }

        #[test]
        fn without_a_max_step_or_within_it_a_step_is_followed_as_before() {
            for limit in [None, Some(2 * S)] {
                let mut network = leader_and_follower();
                let now = network.now;
                network.clocks[1].set_max_step(limit, now);
                step_leader(&mut network, S);
                network.run(10.0);
                assert!(held(&network.clocks[1]).is_empty(), "{limit:?}");
                assert_eq!(steps(&network.clocks[1]).len(), 1, "{limit:?}");
                assert_eq!(network.clocks[1].status().step_held, None);
            }
        }

        #[test]
        fn a_held_step_that_goes_back_is_released_without_a_step() {
            let mut network = leader_and_follower();
            let now = network.now;
            network.clocks[1].set_max_step(Some(10 * MS), now);
            step_leader(&mut network, S);
            network.run(10.0);
            assert!(network.clocks[1].status().step_held.is_some());
            step_leader(&mut network, -S);
            network.run(10.0);
            assert_eq!(network.clocks[1].status().step_held, None);
            assert!(steps(&network.clocks[1]).is_empty());
            assert!((network.time(0) - network.time(1)).abs() < 10_000);
        }

        #[test]
        fn a_sleep_lets_a_held_step_go_and_the_time_after_it_is_a_step() {
            let mut network = leader_and_follower();
            let now = network.now;
            network.clocks[1].set_max_step(Some(10 * MS), now);
            step_leader(&mut network, S);
            network.run(10.0);
            assert!(network.clocks[1].status().step_held.is_some());
            let now = network.now;
            network.clocks[1].resumed(now, 0);
            assert_eq!(network.clocks[1].status().step_held, None);
            network.run(5.0);
            assert_eq!(network.clocks[1].status().step_held, None);
            assert_eq!(steps(&network.clocks[1]).len(), 1);
            assert!((network.time(0) - network.time(1)).abs() < 10_000);
        }

        #[test]
        fn announces_of_the_leader_not_acted_on_are_counted_too() {
            let mut network = leader_and_follower();
            let before = network.clocks[1].status().leader_announces;
            deliver_to(&mut network, 1, &worse_from_leader(0x7000));
            assert_eq!(network.clocks[1].status().leader_announces, before + 1);
        }

        #[test]
        fn turning_the_max_step_off_follows_a_held_step() {
            let mut network = leader_and_follower();
            let now = network.now;
            network.clocks[1].set_max_step(Some(10 * MS), now);
            step_leader(&mut network, S);
            network.run(10.0);
            assert!(network.clocks[1].status().step_held.is_some());
            let now = network.now;
            network.clocks[1].set_max_step(None, now);
            network.run(0.05);
            assert_eq!(steps(&network.clocks[1]).len(), 1);
            assert_eq!(network.clocks[1].status().step_held, None);
        }

        #[test]
        fn a_new_grandmaster_is_followed_whatever_the_max_step() {
            let mut network = Network::new(vec![
                clock(1, true, 2, 1_000),
                clock(2, true, COMPUTER_PRIORITY1, 5_000),
                clock(3, true, 1, 9_000),
            ]);
            network.running[2] = false;
            network.run(20.0);
            assert!(network.clocks[1].status().locked());
            let now = network.now;
            network.clocks[1].set_max_step(Some(10 * MS), now);
            network.running[2] = true;
            network.run(30.0);
            let status = network.clocks[1].status();
            assert_eq!(status.follower.grandmaster, Some(identity(3).clock));
            assert!(status.locked());
            assert!(held(&network.clocks[1]).is_empty());
            assert_eq!(steps(&network.clocks[1]).len(), 1);
        }

        #[test]
        fn the_counters_say_what_the_leader_sends_and_what_it_leaves_unanswered() {
            let mut network = leader_and_follower();
            let before = network.clocks[1].status();
            assert!(before.delay_reqs_sent >= 10, "{}", before.delay_reqs_sent);
            assert_eq!(before.delay_resps_missing, 0);
            assert_eq!(before.leader_sync_log_interval, Some(SYNC_LOG_INTERVAL));
            assert_eq!(
                before.leader_announce_log_interval,
                Some(network.clocks[0].announce_log_interval())
            );
            network.run(10.0);
            let after = network.clocks[1].status();
            // 8 Syncs a second and one Announce, as stated.
            let syncs = after.leader_syncs - before.leader_syncs;
            let announces = after.leader_announces - before.leader_announces;
            assert!((79..=81).contains(&syncs), "{syncs}");
            assert!((9..=11).contains(&announces), "{announces}");
            assert_eq!(after.delay_resps_missing, 0);
            // The leader stops answering.
            network.no_delay_resp.push(0);
            network.run(10.0);
            let unanswered = network.clocks[1].status();
            let sent = unanswered.delay_reqs_sent - after.delay_reqs_sent;
            let missing = unanswered.delay_resps_missing - after.delay_resps_missing;
            assert!(sent >= 5, "{sent}");
            assert!(
                missing + 1 >= sent && missing <= sent,
                "{missing} of {sent}"
            );
            // A clock serving states no leader's intervals.
            let leader = network.clocks[0].status();
            assert_eq!(leader.leader_sync_log_interval, None);
            assert_eq!(leader.leader_announce_log_interval, None);
        }
    }
}

/// Clocks whose machines sleep: the local clock of a sleeping clock stops
/// while the others' run on, as on a real network.
#[cfg(test)]
mod sleep_tests {
    use super::*;

    const TICK_NS: i64 = 5_000_000;
    const PATH_NS: i64 = 80_000;
    const S: i64 = 1_000_000_000;
    const MS: i64 = 1_000_000;
    /// The leader's time at the start; PTP time is this plus the time run.
    const EPOCH: i64 = 1_797_000_000 * S;
    const SLEPT: i64 = 276 * S;

    fn identity(last: u8) -> PortIdentity {
        PortIdentity {
            clock: ClockIdentity([0xaa, 0, 0, 0xff, 0xfe, 0, 0, last]),
            port: 1,
        }
    }

    fn preferred(last: u8) -> OrdinaryClock {
        let config = ClockConfig::preferred(0, identity(last), 100, 128);
        OrdinaryClock::new(config, ClockModel::fixed(0, EPOCH))
    }

    fn last_resort(last: u8) -> OrdinaryClock {
        let config = ClockConfig::last_resort(0, identity(last), true);
        OrdinaryClock::new(config, ClockModel::fixed(0, EPOCH))
    }

    fn follow_only(last: u8) -> OrdinaryClock {
        // Its own time is far off, to show when it is ever used.
        OrdinaryClock::new(
            ClockConfig::follow_only(0, identity(last)),
            ClockModel::fixed(0, 0),
        )
    }

    /// A message a clock sent: who, when (true time), what.
    struct Sent {
        from: usize,
        at: i64,
        bytes: Vec<u8>,
    }

    /// Clocks on one segment. True time `t` runs for all; clock `i` reads
    /// `t - lag[i]` locally, and its lag grows while it sleeps.
    struct Sim {
        clocks: Vec<OrdinaryClock>,
        lag: Vec<i64>,
        asleep: Vec<bool>,
        t: i64,
        log: Vec<Sent>,
    }

    impl Sim {
        fn new(clocks: Vec<OrdinaryClock>) -> Sim {
            let n = clocks.len();
            Sim {
                clocks,
                lag: vec![0; n],
                asleep: vec![false; n],
                t: 0,
                log: Vec::new(),
            }
        }

        fn local(&self, index: usize) -> i64 {
            self.t - self.lag[index]
        }

        fn deliver(&mut self, from: usize, transmits: Vec<Transmit>) {
            let mut queue: Vec<(usize, Transmit)> =
                transmits.into_iter().map(|t| (from, t)).collect();
            while !queue.is_empty() {
                let (from, transmit) = queue.remove(0);
                if let Some(report) = transmit.report {
                    let local = self.local(from);
                    for follow in self.clocks[from].sent(report, local) {
                        queue.push((from, follow));
                    }
                }
                for to in 0..self.clocks.len() {
                    if to != from && !self.asleep[to] {
                        let arrival = self.local(to) + PATH_NS;
                        let replies = self.clocks[to].handle_message(&transmit.bytes, arrival);
                        queue.extend(replies.into_iter().map(|t| (to, t)));
                    }
                }
                self.log.push(Sent {
                    from,
                    at: self.t,
                    bytes: transmit.bytes,
                });
            }
        }

        fn tick(&mut self) {
            for index in 0..self.clocks.len() {
                if !self.asleep[index] {
                    let local = self.local(index);
                    let due = self.clocks[index].poll(local);
                    self.deliver(index, due);
                }
            }
            for index in 0..self.clocks.len() {
                if self.asleep[index] {
                    self.lag[index] += TICK_NS;
                }
            }
            self.t += TICK_NS;
        }

        fn run(&mut self, ns: i64) {
            let until = self.t + ns;
            while self.t < until {
                self.tick();
            }
        }

        /// Clock `index` sleeps for `ns` while the rest run on, then wakes;
        /// told of it with `reported` (as its sleep watch would say), or
        /// not at all.
        fn sleep(&mut self, index: usize, ns: i64, reported: Option<i64>) {
            self.asleep[index] = true;
            self.run(ns);
            self.asleep[index] = false;
            if let Some(slept) = reported {
                let local = self.local(index);
                self.clocks[index].resumed(local, slept);
            }
        }

        /// The time clock `index` gives less true PTP time, if it gives one.
        fn error(&self, index: usize) -> Option<i64> {
            let model = self.clocks[index].clock()?;
            Some(model.ptp_ns(self.local(index)) - (EPOCH + self.t))
        }

        fn events_since(&self, index: usize, cursor: &mut u64) -> Vec<PtpEvent> {
            self.clocks[index]
                .events(cursor)
                .into_iter()
                .map(|timed| timed.event)
                .collect()
        }

        /// Runs until `until` holds, at most `limit_ns`, checking `each`
        /// after every tick; gives how long it took.
        fn run_until(
            &mut self,
            limit_ns: i64,
            mut each: impl FnMut(&Sim),
            until: impl Fn(&Sim) -> bool,
        ) -> Option<i64> {
            let started = self.t;
            while self.t - started < limit_ns {
                self.tick();
                each(self);
                if until(self) {
                    return Some(self.t - started);
                }
            }
            None
        }
    }

    fn steps(events: &[PtpEvent]) -> Vec<i64> {
        events
            .iter()
            .filter_map(|event| match event {
                PtpEvent::TimeStepped { by_ns } => Some(*by_ns),
                _ => None,
            })
            .collect()
    }

    /// The PTP times a message from a serving clock carries: a
    /// Follow_Up's departure, a Delay_Resp's arrival.
    fn stamp(bytes: &[u8]) -> Option<i64> {
        match ptp::parse(bytes).ok()?.1 {
            Message::FollowUp { precise_origin_ns } => Some(precise_origin_ns),
            Message::DelayResp { receive_ns, .. } => Some(receive_ns),
            _ => None,
        }
    }

    /// Documents what a clock never told of a sleep does: the behaviour
    /// before this fix, and still that of a host of an `OrdinaryClock`
    /// that never calls `resumed`. It passes with or without the fix; the
    /// `a_resumed_*` tests are the tests of it.
    #[test]
    fn documents_the_old_behaviour_an_untold_follower_gives_the_old_time() {
        // With nothing said, the follower goes on giving its old fit as
        // locked, the whole sleep behind.
        let mut sim = Sim::new(vec![preferred(1), follow_only(2)]);
        sim.run(30 * S);
        assert!(sim.error(1).unwrap().abs() < MS);
        sim.sleep(1, SLEPT, None);
        sim.tick();
        assert!(sim.clocks[1].status().locked());
        let error = sim.error(1).unwrap();
        assert!((error + SLEPT).abs() < MS, "{error}");
    }

    #[test]
    fn a_resumed_follower_gives_no_time_until_relocked_then_steps_once() {
        let mut sim = Sim::new(vec![preferred(1), follow_only(2)]);
        sim.run(30 * S);
        let mut cursor = 0;
        let _ = sim.events_since(1, &mut cursor);
        let generation = sim.clocks[1].status().generation;
        sim.sleep(1, SLEPT, Some(SLEPT));

        // At once: not locked, no time, leader kept, generation unchanged.
        let status = sim.clocks[1].status();
        assert_eq!(sim.clocks[1].clock(), None);
        assert!(!status.locked());
        assert_eq!(status.role, Role::Follower);
        assert_eq!(status.follower.state, LockState::Locking);
        assert_eq!(status.grandmaster(), Some(identity(1).clock));
        assert_eq!((status.generation, status.resumes), (generation, 1));

        // It never gives a time more than 1 ms off, and relocks soon.
        let took = sim
            .run_until(
                10 * S,
                |sim| {
                    if let Some(error) = sim.error(1) {
                        assert!(error.abs() < MS, "gave a time {error} ns off");
                    }
                },
                |sim| sim.clocks[1].status().locked(),
            )
            .expect("relocked");
        assert!(took <= 3 * S, "relocked after {took} ns");
        let status = sim.clocks[1].status();
        assert_eq!(status.generation, generation + 1);
        sim.run(10 * S);
        assert!(sim.error(1).unwrap().abs() < MS);
        let events = sim.events_since(1, &mut cursor);
        assert_eq!(
            events[0],
            PtpEvent::Resumed { slept_ns: SLEPT },
            "{events:?}"
        );
        let stepped = steps(&events);
        assert_eq!(stepped.len(), 1, "{events:?}");
        assert!((stepped[0] - SLEPT).abs() < MS, "{events:?}");
        assert!(events.contains(&PtpEvent::Locked {
            grandmaster: identity(1).clock
        }));
        assert_eq!(sim.clocks[1].status().generation, generation + 1);
        eprintln!("follower relocked {took} ns after resuming: {events:?}");
    }

    #[test]
    fn a_sleep_while_relocking_from_a_sleep_is_one_more_resume_and_one_step() {
        let mut sim = Sim::new(vec![preferred(1), follow_only(2)]);
        sim.run(30 * S);
        let mut cursor = 0;
        let _ = sim.events_since(1, &mut cursor);
        sim.sleep(1, SLEPT, Some(SLEPT));
        sim.run(300 * MS);
        assert!(!sim.clocks[1].status().locked());
        sim.sleep(1, 3 * S, Some(3 * S));
        sim.run_until(10 * S, |_| {}, |sim| sim.clocks[1].status().locked())
            .expect("relocked");
        sim.run(5 * S);
        let events = sim.events_since(1, &mut cursor);
        let resumed = events
            .iter()
            .filter(|event| matches!(event, PtpEvent::Resumed { .. }))
            .count();
        assert_eq!(resumed, 2, "{events:?}");
        let stepped = steps(&events);
        assert_eq!(stepped.len(), 1, "{events:?}");
        assert!((stepped[0] - SLEPT - 3 * S).abs() < MS, "{events:?}");
        let status = sim.clocks[1].status();
        assert_eq!((status.generation, status.resumes), (1, 2));
        assert!(sim.error(1).unwrap().abs() < MS);
    }

    #[test]
    fn a_short_sleep_with_a_tiny_step_still_counts_as_a_step() {
        // Told of a sleep it did not really have (a false report, or the
        // test hook): the time it relocks to is the same, but the step is
        // still said, so hosts time afresh.
        let mut sim = Sim::new(vec![preferred(1), follow_only(2)]);
        sim.run(30 * S);
        let local = sim.local(1);
        sim.clocks[1].resumed(local, 60 * MS);
        sim.run_until(10 * S, |_| {}, |sim| sim.clocks[1].status().locked())
            .expect("relocked");
        let events = all_events(&sim.clocks[1]);
        let stepped = steps(&events);
        assert_eq!(stepped.len(), 1, "{events:?}");
        assert!(stepped[0].abs() < MS, "{events:?}");
        assert_eq!(sim.clocks[1].status().generation, 1);
        assert!(!events
            .iter()
            .any(|event| matches!(event, PtpEvent::Slewing { .. })));
    }

    fn all_events(clock: &OrdinaryClock) -> Vec<PtpEvent> {
        let mut cursor = 0;
        clock
            .events(&mut cursor)
            .into_iter()
            .map(|t| t.event)
            .collect()
    }

    /// A serving clock (0) sleeps and wakes, told or not; a follow-only
    /// clock (1) follows it throughout.
    fn serving_sleeps(reported: Option<i64>) -> Sim {
        let mut sim = Sim::new(vec![last_resort(1), follow_only(2)]);
        sim.run(30 * S);
        assert!(sim.clocks[0].status().serving());
        assert!(sim.error(1).unwrap().abs() < MS);
        sim.sleep(0, SLEPT, reported);
        sim
    }

    /// Documents what a serving clock never told of a sleep does (see
    /// the one above); passes with or without the fix.
    #[test]
    fn documents_the_old_behaviour_an_untold_serving_clock_announces_the_old_time() {
        let mut sim = serving_sleeps(None);
        let woke = sim.t;
        sim.run(30 * S);
        let stale = sim
            .log
            .iter()
            .filter(|sent| sent.from == 0 && sent.at >= woke)
            .filter_map(|sent| Some((sent.at, stamp(&sent.bytes)?)))
            .filter(|(at, stamp)| (stamp - (EPOCH + at) + SLEPT).abs() < MS)
            .count();
        assert!(stale > 0);
        // And its follower steps back by the whole sleep.
        let stepped = steps(&all_events(&sim.clocks[1]));
        assert!(
            stepped.iter().any(|by| (by + SLEPT).abs() < MS),
            "{stepped:?}"
        );
    }

    #[test]
    fn a_resumed_serving_clock_is_silent_listens_then_serves_on_without_a_stale_stamp() {
        let mut sim = serving_sleeps(Some(SLEPT));
        let woke = sim.t;
        let mut cursor = 0;
        let before = sim.events_since(0, &mut cursor);
        assert_eq!(before.last(), Some(&PtpEvent::Resumed { slept_ns: SLEPT }));
        let status = sim.clocks[0].status();
        assert!(!status.serving() && !status.locked());
        assert_eq!(status.role, Role::Listening);
        assert_eq!(status.grandmaster(), None);
        assert_eq!(sim.clocks[0].clock(), None);

        let served = sim
            .run_until(20 * S, |_| {}, |sim| sim.clocks[0].status().serving())
            .expect("serves again");
        // The full listening period, as at start.
        assert!(served >= LISTEN_NS, "served again after {served} ns");
        assert!(served <= LISTEN_NS + 2 * TICK_NS, "{served}");
        // Nothing at all while listening.
        let quiet = sim
            .log
            .iter()
            .filter(|sent| sent.from == 0 && sent.at >= woke && sent.at < woke + LISTEN_NS)
            .count();
        assert_eq!(quiet, 0);
        sim.run(30 * S);
        // Every stamp it sends after the sleep is the true time.
        let stamps: Vec<i64> = sim
            .log
            .iter()
            .filter(|sent| sent.from == 0 && sent.at >= woke)
            .filter_map(|sent| Some(stamp(&sent.bytes)? - (EPOCH + sent.at)))
            .collect();
        assert!(stamps.len() > 100, "{}", stamps.len());
        assert!(
            stamps.iter().all(|off| off.abs() <= PATH_NS),
            "{:?}",
            stamps.iter().max_by_key(|o| o.abs())
        );
        // On itself: one step of the sleep, generation up by one.
        let events = sim.events_since(0, &mut cursor);
        assert_eq!(events[0], PtpEvent::Serving { carried_on: false });
        let stepped = steps(&events);
        assert_eq!(stepped.len(), 1, "{events:?}");
        assert!((stepped[0] - SLEPT).abs() < MS, "{events:?}");
        assert_eq!(sim.clocks[0].status().generation, 1);
        // Its follower lost it during the sleep and found it again at the
        // time it had kept: no step.
        let followed = all_events(&sim.clocks[1]);
        assert!(steps(&followed).is_empty(), "{followed:?}");
        assert!(sim.error(1).unwrap().abs() < MS);
        eprintln!("serving clock served again {served} ns after resuming; follower: {followed:?}");
    }

    #[test]
    fn a_leader_that_sleeps_takes_back_from_the_one_that_took_over_with_no_step_anywhere() {
        // Two clocks of last resort, the better (lower identity) leading,
        // and a follow-only one. While the leader sleeps the other takes
        // over, carrying the time on. Its own measure of the sleep is off
        // by up to a second (a suspend timed by a clock of whole seconds),
        // which must not reach the network.
        for error in [0, 100 * MS, -100 * MS, S, -S] {
            let mut sim = Sim::new(vec![last_resort(1), last_resort(2), follow_only(3)]);
            sim.run(30 * S);
            assert!(sim.clocks[0].status().serving());
            sim.sleep(0, SLEPT, Some(SLEPT + error));
            assert!(sim.clocks[1].status().serving(), "took over meanwhile");
            assert!(sim.error(1).unwrap().abs() < MS);
            let mut cursors = [0; 3];
            for (index, cursor) in cursors.iter_mut().enumerate() {
                let _ = sim.events_since(index, cursor);
            }
            sim.run_until(
                60 * S,
                |sim| {
                    for index in 0..3 {
                        if let Some(off) = sim.error(index) {
                            assert!(off.abs() < MS, "clock {index} off by {off}, error {error}");
                        }
                    }
                },
                |_| false,
            );
            // Who serves at the end is by the usual order.
            let roles: Vec<Role> = (0..3)
                .map(|index| sim.clocks[index].status().role)
                .collect();
            assert_eq!(
                roles,
                [Role::Leader, Role::Follower, Role::Follower],
                "{error}"
            );
            assert!(sim.clocks[2].status().locked());
            assert_eq!(
                sim.clocks[2].status().grandmaster(),
                Some(identity(1).clock)
            );
            let leader = sim.events_since(0, &mut cursors[0]);
            for (index, cursor) in cursors.iter_mut().enumerate().skip(1) {
                let events = sim.events_since(index, cursor);
                assert!(
                    steps(&events)
                        .iter()
                        .all(|by| by.unsigned_abs() <= SLEW_LIMIT_NS as u64),
                    "clock {index} stepped, error {error}: {events:?}"
                );
            }
            // The leader itself steps once, by the whole sleep, against
            // the time it gave before (its own local clock stopped), and
            // takes the role back carrying the time on.
            let stepped = steps(&leader);
            assert_eq!(stepped.len(), 1, "{leader:?}");
            assert!((stepped[0] - SLEPT).abs() < MS, "{leader:?}");
            assert!(
                leader.contains(&PtpEvent::Serving { carried_on: true }),
                "{leader:?}"
            );
            eprintln!("sleep measured {error} ns off: the leader said {leader:?}");
        }
    }

    #[test]
    fn a_worse_clock_that_sleeps_follows_the_one_that_took_over() {
        // The worse clock serves alone; a better one starts while it sleeps.
        let mut sim = Sim::new(vec![last_resort(2), last_resort(1)]);
        sim.asleep[1] = true;
        sim.run(30 * S);
        assert!(sim.clocks[0].status().serving());
        sim.asleep[1] = false;
        sim.lag[1] = sim.t; // started now
        sim.sleep(0, SLEPT, Some(SLEPT));
        let mut cursor = 0;
        sim.run_until(20 * S, |_| {}, |sim| sim.clocks[0].status().locked())
            .expect("locked to the better clock");
        assert_eq!(sim.clocks[0].status().role, Role::Follower);
        let events = sim.events_since(0, &mut cursor);
        let stepped = steps(&events);
        assert_eq!(stepped.len(), 1, "{events:?}");
        assert_eq!(sim.clocks[0].status().generation, 1);
    }

    #[test]
    fn no_follow_up_leaves_for_a_sync_sent_before_serving_stopped() {
        let mut clock = last_resort(1);
        let mut now = 0;
        let mut sync = None;
        while sync.is_none() {
            sync = clock.poll(now).into_iter().find_map(|t| t.report);
            now += TICK_NS;
        }
        clock.resumed(now, SLEPT);
        assert!(clock.sent(sync.unwrap(), now).is_empty());
    }
}
