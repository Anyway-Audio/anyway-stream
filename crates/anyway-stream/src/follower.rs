// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A PTPv2 follower (follow-only ordinary clock, end-to-end delay mechanism)
//! built for software timestamps.
//!
//! It never adjusts a clock. It keeps a [`ClockModel`] that maps this
//! machine's monotonic time to PTP time, which is all a sender or receiver
//! needs and works on systems where the system clock cannot be steered.
//!
//! The caller owns the sockets: pass every received message to
//! [`Follower::handle_message`] with its arrival time, send what
//! [`Follower::poll_delay_req`] returns, and report when it left with
//! [`Follower::delay_req_sent`].

mod astray;
mod path_change;
mod way;

use std::collections::VecDeque;

use anyway_stream_proto::ptp::{self, Announce, ClockIdentity, Header, Message, PortIdentity};

use crate::clock::ClockModel;

/// Oldest Sync measurement kept, in nanoseconds.
const WINDOW_NS: i64 = 16_000_000_000;
/// The shortest Sync interval any profile in use sends at: SMPTE ST 2059-2
/// allows log -7 (128 a second); AES67's media profile goes to log -4.
const FASTEST_SYNC_NS: i64 = 1_000_000_000 >> 7;
/// Sync measurements kept for the fit: enough that [`WINDOW_NS`], not the
/// count, bounds the fit at every Sync rate up to the fastest (2048 at 128
/// a second; at 8 a second the window holds 129). With 256, as before, the
/// fit spanned under [`DRIFT_MIN_SPAN_NS`] at 128 a second and so never
/// estimated drift.
const MAX_SAMPLES: usize = (WINDOW_NS / FASTEST_SYNC_NS) as usize;
/// Shortest span of measurements from which drift is estimated.
const DRIFT_MIN_SPAN_NS: i64 = 2_000_000_000;
/// Largest drift accepted; crystals are well inside this.
const DRIFT_LIMIT: f64 = 500e-6;
/// How fast a correction of the time goes out ([`Glide`]), of the time that
/// passes: about as fast as the leader's own time moved, 185 ppm.
const GLIDE_RATE: f64 = 200e-6;
/// The time is called unsure while more than this is left of one, ns.
const GLIDE_SAID_NS: f64 = 10_000.0;
/// The time is called unsure when the exchanges with the leader say that it is
/// further off than this, ns, and so many times the usual scatter, until it is
/// half of that, and once it is for so long, ns. A copy over a gigabit network,
/// each Sync in it milliseconds late, moves the line by up to 40 us for seconds.
const WAY_OFF_NS: f64 = 50_000.0;
const WAY_OFF_SCATTERS: f64 = 4.0;
const WAY_DOUBT_NS: f64 = 20_000.0;
const WAY_OFF_FOR_NS: i64 = 1_000_000_000;
/// A measurement this far from the fit suggests the leader's time stepped.
const STEP_NS: i64 = 50_000_000;
/// Consecutive such measurements before the fit is restarted.
const STEP_STRIKES: u32 = 3;
/// Path delay measurements kept; the smallest is used.
const DELAY_WINDOW: usize = 16;
/// Nor is one kept once it is older than this, measured from the newest:
/// the span of [`DELAY_WINDOW`] measurements at 8 s, so that at a leader's
/// slowest Delay_Req interval (32 s) a rise in the path delay is believed
/// within 128 s and one interval, not 16 intervals (512 s). At 8 s or
/// faster this changes nothing.
const DELAY_KEPT_NS: i64 = 128_000_000_000;
/// The window of Sync measurements the lock is judged on: the last 8.
const LOCK_SAMPLES: usize = 8;
/// Of the last [`LOCK_SAMPLES`], how many must lie within the lock bound
/// (see [`LOCK_BOUND_NS`]) of one another for the lock to be claimed,
/// with a path delay measured after them.
const LOCK_AGREEING: usize = 6;
/// The lock bound for the first [`NARROW_BOUND_SAMPLES`] measurements
/// after a start, a wake, a new leader or a withdrawn lock: 1 ms, the
/// largest difference between two times that is slewed rather than
/// stepped ([`crate::ordinary_clock::SLEW_LIMIT_NS`]). A wired link shows
/// a few to a few hundred microseconds, so it locks within this bound,
/// and a transient after a wake cannot lock early.
const LOCK_BOUND_NS: i64 = 1_000_000;
/// Measurements (unlocked) after which, if no lock was reached, the bound
/// widens to [`WIDE_BOUND_SCATTERS`] times the RMS scatter of the last
/// [`LOCK_SAMPLES`], held to [`LOCK_BOUND_NS`] .. [`MAX_LOCK_BOUND_NS`]:
/// a noisy link (Wi-Fi) then locks, with its jitter shown. 32 is 4 s at 8
/// Syncs a second and 32 s at one a second. The widened bound and its
/// numbers are UNVERIFIED on real Wi-Fi.
const NARROW_BOUND_SAMPLES: u32 = 32;
const WIDE_BOUND_SCATTERS: f64 = 4.0;
const MAX_LOCK_BOUND_NS: i64 = 10_000_000;
/// A lock is withdrawn when more than half of a window of
/// [`LOCK_SAMPLES`] lie beyond the bound it was claimed with, in this many
/// consecutive windows, so that a short burst is ridden through.
const WITHDRAW_WINDOWS: u32 = 2;
/// Consecutive measurements [`STEP_NS`] or more from the fit that restart
/// it before a lock, or that make a lock claimed within [`LOCK_TRIAL_NS`]
/// a false one; a single one is dropped. After that, [`STEP_STRIKES`].
const FALSE_LOCK_STRIKES: u32 = 2;
/// For this long after the lock is claimed (the fit's window),
/// [`FALSE_LOCK_STRIKES`] measurements in a row [`STEP_NS`] or more from
/// the fit mean the lock was a false one: it is withdrawn at once and
/// measured afresh, and [`Follower::take_failed_lock`] says so.
const LOCK_TRIAL_NS: i64 = WINDOW_NS;
/// Announce intervals without an Announce before a leader is dropped: 4,
/// as 0.1.0-alpha.4 (tested on hardware) had it, one more than the AES67
/// media profile's default announceReceiptTimeout of 3 (range 2 to 10;
/// 1588-2008 9.2.6.11 and AES67-2018 Annex A, TO VERIFY), so that a leader
/// is kept through three lost Announces. Also TO VERIFY whether 9.2.6.11
/// counts the local port's interval or the foreign leader's (this takes
/// the longer of the two, see [`announce_interval_ns`]).
const ANNOUNCE_RECEIPT_TIMEOUT: i64 = 4;
/// The announce interval this program sends at when it serves
/// ([`crate::ordinary_clock`]): once a second.
pub(crate) const ANNOUNCE_INTERVAL_NS: i64 = 1_000_000_000;
/// The AES67 media profile's range of announce intervals, log 0 to 4
/// (1 s to 16 s; AES67-2018 Annex A, TO VERIFY). A stated interval is
/// held to it.
const MIN_LOG_ANNOUNCE: i8 = 0;
const MAX_LOG_ANNOUNCE: i8 = 4;
const MAX_ANNOUNCE_INTERVAL_NS: i64 = 16_000_000_000;
/// Never drop a leader sooner than this after its last Announce, as in
/// 0.1.0-alpha.4: a 1 s leader is kept through five lost Announces.
const MIN_RECEIPT_TIMEOUT_NS: i64 = 6_000_000_000;
/// How long the record of a clock is kept after its last Announce, for
/// qualifying it and for [`ServeGuard`]: four of the profile's longest
/// intervals (64 s), the longest window in which it could still qualify.
/// Older records are forgotten, gaps and all.
const RECORD_KEPT_NS: i64 = FOREIGN_LEADER_WINDOW * MAX_ANNOUNCE_INTERVAL_NS;
const MIN_FOREIGN_WINDOW_NS: i64 = 4_000_000_000;
/// A foreign leader qualifies when this many of its Announces arrive
/// within [`FOREIGN_LEADER_WINDOW`] of its announce intervals
/// (FOREIGN_LEADER_THRESHOLD and FOREIGN_LEADER_TIME_WINDOW, 1588-2008
/// 9.3.2.4.4 to 9.3.2.4.5, values 2 and 4; TO VERIFY).
const FOREIGN_LEADER_THRESHOLD: usize = 2;
const FOREIGN_LEADER_WINDOW: i64 = 4;
/// Foreign leaders remembered while they qualify; more is a strange network.
const MAX_FOREIGN: usize = 16;
/// An Announce that has passed through this many boundary clocks or more is
/// not considered at all (1588-2008 9.3.2.5; TO VERIFY).
const MAX_STEPS_REMOVED: u16 = 255;

/// SMPTE ST 2059-2:2021 6.5.2: announceReceiptTimeout defaults to 3.
const ST2059_2_RECEIPT_TIMEOUT: i64 = 3;
/// SMPTE ST 2059-2:2021 6.5.2: logAnnounceInterval ranges from -3 to +1
/// (125 ms to 2 s).
const ST2059_2_LOG_ANNOUNCE: std::ops::RangeInclusive<i8> = -3..=1;
/// SMPTE ST 2059-2:2021 6.5.2: logAnnounceInterval defaults to 0 (1 s).
/// Under that profile no single Announce times its leader out by a
/// shorter interval than this ([`HeldInterval`]).
const ST2059_2_DEFAULT_LOG_ANNOUNCE: i8 = 0;

/// AES67-2018 A.2.2: portDS.announceReceiptTimeout defaults to 3.
const AES67_ANNEX_A_RECEIPT_TIMEOUT: i64 = 3;
/// AES67-2018 A.2.2: portDS.logAnnounceInterval ranges from 0 to 4 (1 s
/// to 16 s).
const AES67_ANNEX_A_LOG_ANNOUNCE: std::ops::RangeInclusive<i8> = 0..=4;
/// AES67-2018 A.2.2: portDS.logAnnounceInterval defaults to 1 (2 s).
const AES67_ANNEX_A_DEFAULT_LOG_ANNOUNCE: i8 = 1;

/// The PTP profile a clock follows by: which defaults and ranges its
/// election and Announce receipt time-out use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum PtpProfile {
    /// The AES67 media profile with this program's defaults: domain 0 by
    /// default; a leader is dropped four of its intervals (stated, held to
    /// log 0 to 4, or measured, whichever is longer) and at least 6 s
    /// after its last Announce, and a random part of up to one interval
    /// more (IEEE 1588-2019 9.2.6.12); a leader is followed only once
    /// qualified (9.3.2.5), the first one too. The four intervals and the
    /// 6 s floor depart from AES67-2018 Annex A (three), deliberately; up
    /// to 0.1.0-beta.5 there was no random part and the first leader was
    /// followed on its first Announce. May serve.
    #[default]
    Aes67Media,
    /// The AES67 media profile with exactly its default values (AES67-2018
    /// A.2.2): domain 0 by default; this clock announces every 2 s (log
    /// 1); a leader is dropped three of the announce intervals it states
    /// (log 0 to 4 honoured as stated, no floor) after its last Announce,
    /// and a random part of up to one interval more (IEEE 1588-2019
    /// 9.2.6.12); a leader is followed only once qualified (two Announces
    /// within four of its intervals, 9.3.2.5). As under ST 2059-2, a
    /// leader first followed is timed by the profile's default interval
    /// (2 s) until a shorter one has been stated for a whole time-out. A
    /// clock serving by quality under it takes priority1 128
    /// ([`crate::ptp_service::PtpConfig::profile`]). May serve. The best
    /// clock leads as in [`PtpProfile::Aes67Media`]: a better clock
    /// follows the leader serving before it takes over, and a clock that
    /// could serve waits while a better one heard lately may still be
    /// there, departures from 9.3.3 that both share.
    Aes67Defaults,
    /// SMPTE ST 2059-2:2021, as a follower only (timeReceiverOnly; 6.5.2): domain
    /// 127 by default and 0 to 127 accepted; a leader is dropped three of
    /// the announce intervals it states (log -3 to +1 honoured as stated)
    /// after its last Announce, and a random part of up to one interval
    /// more (IEEE 1588-2019 9.2.6.12), with no floor; a leader is followed only
    /// once qualified (two Announces within four of its intervals, IEEE
    /// 1588-2019 9.3.2.5), the first one too. Serving under it is not
    /// offered: [`crate::ptp_service::PtpService::start_with`] refuses it.
    /// Only tried on loopback against this program's own clock; no ST
    /// 2059-2 grandmaster has been tried.
    St2059_2,
    /// IEEE 1588-2008's delay request-response default profile (J.3), with
    /// its default values (J.3.2): domain 0 by default, Announces every
    /// 2 s (log 1), Syncs every second (log 0), Delay_Req once a second
    /// (log 0), announceReceiptTimeout 3, priority1 and priority2 128
    /// when serving by quality, the delay request-response mechanism (J.3.3).
    /// A leader is timed out and qualified as under
    /// [`PtpProfile::Aes67Defaults`] (whose announce values are the same).
    /// Profile identifier 00-1B-19-00-01-00 (J.3.1). May serve.
    Ieee1588E2E,
    /// IEEE 1588-2008's peer-to-peer default profile (J.4), with its
    /// default values (J.4.2): as [`PtpProfile::Ieee1588E2E`], but the
    /// peer delay mechanism by default (J.4.3), requests once a second
    /// (logMinPdelayReqInterval 0, 0 to 5 configurable). Profile identifier
    /// 00-1B-19-00-02-00 (J.4.1). May serve.
    Ieee1588P2P,
}

impl PtpProfile {
    /// The domain a clock takes when none is given: 0 for AES67, 127 for
    /// ST 2059-2 (6.5.2).
    pub fn default_domain(self) -> u8 {
        match self {
            PtpProfile::Aes67Media
            | PtpProfile::Aes67Defaults
            | PtpProfile::Ieee1588E2E
            | PtpProfile::Ieee1588P2P => 0,
            PtpProfile::St2059_2 => 127,
        }
    }

    /// Whether `domain` is one this profile allows: 0 to 127 for every profile.
    /// IEEE 1588-2019 7.1.4 (Table 2) reserves 128 to 255 when sdoId is 0,
    /// as it is under every profile here; ST 2059-2 6.5.2 gives 0 to 127 as its
    /// range too.
    pub fn allows_domain(self, domain: u8) -> bool {
        domain <= 127
    }

    /// The profile's name, for messages: "AES67 media", "ST 2059-2", and
    /// so on.
    pub fn name(self) -> &'static str {
        match self {
            PtpProfile::Aes67Media => "AES67 media",
            PtpProfile::Aes67Defaults => "AES67 media (Annex A defaults)",
            PtpProfile::St2059_2 => "ST 2059-2",
            PtpProfile::Ieee1588E2E => "IEEE 1588 default (delay request-response)",
            PtpProfile::Ieee1588P2P => "IEEE 1588 default (peer-to-peer)",
        }
    }

    /// Whether a clock under this profile only follows (timeReceiverOnly).
    pub fn follow_only(self) -> bool {
        self == PtpProfile::St2059_2
    }

    /// Announce intervals without an Announce before the leader followed
    /// is dropped: 4 for AES67 (with a 6 s floor), 3 for AES67 with its
    /// Annex A defaults, for ST 2059-2 and for the IEEE 1588 default
    /// profiles (J.3.2, J.4.2).
    pub fn announce_receipt_timeout(self) -> u8 {
        match self {
            PtpProfile::Aes67Media => ANNOUNCE_RECEIPT_TIMEOUT as u8,
            PtpProfile::Aes67Defaults | PtpProfile::Ieee1588E2E | PtpProfile::Ieee1588P2P => {
                AES67_ANNEX_A_RECEIPT_TIMEOUT as u8
            }
            PtpProfile::St2059_2 => ST2059_2_RECEIPT_TIMEOUT as u8,
        }
    }

    /// The announce interval a clock serving under this profile states
    /// and keeps, log seconds: 0 (1 s) for AES67 as this program has
    /// always served it, 1 (2 s) for AES67 with its Annex A defaults and
    /// for the IEEE 1588 default profiles (J.3.2, J.4.2).
    /// ST 2059-2 does not serve here; 0 is its default (6.5.2).
    pub fn announce_log_interval(self) -> i8 {
        match self {
            PtpProfile::Aes67Media => 0,
            PtpProfile::Aes67Defaults | PtpProfile::Ieee1588E2E | PtpProfile::Ieee1588P2P => {
                AES67_ANNEX_A_DEFAULT_LOG_ANNOUNCE
            }
            PtpProfile::St2059_2 => ST2059_2_DEFAULT_LOG_ANNOUNCE,
        }
    }

    /// The Sync interval a clock serving under this profile states and
    /// keeps, log seconds: -3 (8 a second) for AES67 (AES67-2023 A.2.2,
    /// Table A.1), 0 (one a second) for the IEEE 1588 default profiles
    /// (J.3.2, J.4.2). ST 2059-2 does not serve here.
    pub fn sync_log_interval(self) -> i8 {
        match self {
            PtpProfile::Ieee1588E2E | PtpProfile::Ieee1588P2P => 0,
            _ => -3,
        }
    }

    /// The delay mechanism a port takes under this profile when none is
    /// asked for: peer-to-peer under IEEE 1588-2008 J.4 (J.4.3), the delay
    /// request-response mechanism under every other (AES67-2023 A.2.3,
    /// J.3.3, ST 2059-2:2021 6.5.1).
    pub fn default_delay_mechanism(self) -> crate::peer_delay::DelayMechanism {
        match self {
            PtpProfile::Ieee1588P2P => crate::peer_delay::DelayMechanism::P2P,
            _ => crate::peer_delay::DelayMechanism::E2E,
        }
    }

    /// Whether a clock serving by quality under this profile takes the
    /// profile's default priority1, 128 (AES67-2018 A.2.2; IEEE 1588-2008
    /// J.3.2, J.4.2), rather than a computer's 250.
    pub fn serves_by_quality_at_128(self) -> bool {
        matches!(
            self,
            PtpProfile::Aes67Defaults | PtpProfile::Ieee1588E2E | PtpProfile::Ieee1588P2P
        )
    }

    /// The range of announce intervals honoured exactly as stated, if the
    /// profile has one: log 0 to 4 for AES67 with its Annex A defaults,
    /// -3 to +1 for ST 2059-2; none for AES67 as this program follows it
    /// by default (held to 1 s at least, see [`announce_interval_ns`]).
    fn exact_log_range(self) -> Option<std::ops::RangeInclusive<i8>> {
        match self {
            PtpProfile::Aes67Media => None,
            // J.3.2 and J.4.2 give AES67 Annex A's range, 0 to 4.
            PtpProfile::Aes67Defaults | PtpProfile::Ieee1588E2E | PtpProfile::Ieee1588P2P => {
                Some(AES67_ANNEX_A_LOG_ANNOUNCE)
            }
            PtpProfile::St2059_2 => Some(ST2059_2_LOG_ANNOUNCE),
        }
    }

    /// The default announce interval a leader first followed is held to
    /// until it has stated a shorter one for a whole time-out
    /// ([`HeldInterval`]): none for AES67 by default, log 1 under its
    /// Annex A defaults, log 0 under ST 2059-2.
    fn held_default_log(self) -> Option<i8> {
        match self {
            PtpProfile::Aes67Media => None,
            PtpProfile::Aes67Defaults | PtpProfile::Ieee1588E2E | PtpProfile::Ieee1588P2P => {
                Some(AES67_ANNEX_A_DEFAULT_LOG_ANNOUNCE)
            }
            PtpProfile::St2059_2 => Some(ST2059_2_DEFAULT_LOG_ANNOUNCE),
        }
    }

    /// The shortest window a foreign leader qualifies within: 4 s for
    /// AES67, as ever; none beyond four intervals for AES67 with its
    /// Annex A defaults and for ST 2059-2 (IEEE 1588-2019 9.3.2.4.5).
    fn min_foreign_window_ns(self) -> i64 {
        match self {
            PtpProfile::Aes67Media => MIN_FOREIGN_WINDOW_NS,
            PtpProfile::Aes67Defaults
            | PtpProfile::St2059_2
            | PtpProfile::Ieee1588E2E
            | PtpProfile::Ieee1588P2P => 0,
        }
    }
}

/// portDS.logAnnounceInterval's range under IEEE 1588's default profiles
/// (IEEE 1588-2008 J.3.2, J.4.2).
pub const J_LOG_ANNOUNCE_INTERVAL: std::ops::RangeInclusive<i8> = 0..=4;
/// portDS.logSyncInterval's range under them (J.3.2, J.4.2).
pub const J_LOG_SYNC_INTERVAL: std::ops::RangeInclusive<i8> = -1..=1;
/// portDS.logMinDelayReqInterval's range (J.3.2).
pub const J_LOG_MIN_DELAY_REQ_INTERVAL: std::ops::RangeInclusive<i8> = 0..=5;
/// portDS.announceReceiptTimeout's range (J.3.2, J.4.2).
pub const J_ANNOUNCE_RECEIPT_TIMEOUT: std::ops::RangeInclusive<u8> = 2..=10;

/// The portDS values a port under IEEE 1588's default profiles
/// ([`PtpProfile::Ieee1588E2E`], [`PtpProfile::Ieee1588P2P`]) can be
/// given within the ranges IEEE 1588-2008 J.3.2 and J.4.2 set: each
/// `None` (the default) for the profile's default. Under another profile
/// every field must be `None` ([`PortIntervals::refusal`]).
/// logMinPdelayReqInterval is set apart, under every profile
/// (`log_min_pdelay_req_interval` in the clock's and service's configs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct PortIntervals {
    /// portDS.logAnnounceInterval: Announces every 2^this seconds when
    /// serving. 0 to 4; 1 by default.
    pub log_announce_interval: Option<i8>,
    /// portDS.logSyncInterval: Syncs every 2^this seconds when serving.
    /// -1 to 1; 0 by default.
    pub log_sync_interval: Option<i8>,
    /// portDS.logMinDelayReqInterval: the Delay_Req interval this clock
    /// states in its Delay_Resps when serving, and so the one its
    /// followers keep to at least (IEEE 1588-2019 9.5.11.2). 0 to 5 (the
    /// J.3.2 range, taken under J.4 too); 0 by default.
    pub log_min_delay_req_interval: Option<i8>,
    /// portDS.announceReceiptTimeout: a leader is lost this many of its
    /// Announce intervals after its last (plus a random part, 9.2.6.12),
    /// and a clock that may serve listens this many of its own before it
    /// does. 2 to 10; 3 by default.
    pub announce_receipt_timeout: Option<u8>,
}

/// The ranges [`PortIntervals`] are held to under one profile, with the
/// clause that gives them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntervalRanges {
    /// portDS.logAnnounceInterval.
    pub log_announce_interval: std::ops::RangeInclusive<i8>,
    /// portDS.logSyncInterval.
    pub log_sync_interval: std::ops::RangeInclusive<i8>,
    /// portDS.logMinDelayReqInterval, before the bound relative to
    /// logSyncInterval ([`IntervalRanges::delay_req_from_sync`]).
    pub log_min_delay_req_interval: std::ops::RangeInclusive<i8>,
    /// Under AES67, logMinDelayReqInterval is also logSyncInterval to
    /// logSyncInterval + 5 (AES67-2023 A.2.2).
    pub delay_req_from_sync: Option<(i8, i8)>,
    /// portDS.announceReceiptTimeout.
    pub announce_receipt_timeout: std::ops::RangeInclusive<u8>,
    /// Where the ranges come from, for messages.
    pub clause: &'static str,
}

impl IntervalRanges {
    /// The logMinDelayReqInterval range with `sync` the logSyncInterval in
    /// force.
    pub fn delay_req(&self, sync: i8) -> std::ops::RangeInclusive<i8> {
        let (lo, hi) = (
            *self.log_min_delay_req_interval.start(),
            *self.log_min_delay_req_interval.end(),
        );
        match self.delay_req_from_sync {
            Some((rlo, rhi)) => lo.max(sync.saturating_add(rlo))..=hi.min(sync.saturating_add(rhi)),
            None => lo..=hi,
        }
    }
}

impl PtpProfile {
    /// portDS.announceReceiptTimeout's range: 2 to 10 under every profile
    /// (IEEE 1588-2008 J.3.2, ST 2059-2 6.5.2).
    pub fn receipt_timeout_range(self) -> std::ops::RangeInclusive<u8> {
        J_ANNOUNCE_RECEIPT_TIMEOUT
    }

    /// The ranges the port values are held to under this profile: AES67's
    /// (AES67-2023 A.2.2) under the AES67 profiles, IEEE 1588-2008 J.3.2's
    /// and J.4.2's under the default profiles, ST 2059-2:2021 6.5.2's under
    /// that profile (which only follows here: there they are what the data
    /// sets say, and what the time-outs count where 17.8 is off).
    pub fn interval_ranges(self) -> Option<IntervalRanges> {
        match self {
            PtpProfile::Aes67Media | PtpProfile::Aes67Defaults => Some(IntervalRanges {
                log_announce_interval: AES67_LOG_ANNOUNCE_INTERVAL,
                log_sync_interval: AES67_LOG_SYNC_INTERVAL,
                log_min_delay_req_interval: AES67_LOG_MIN_DELAY_REQ_INTERVAL,
                delay_req_from_sync: Some((0, 5)),
                announce_receipt_timeout: J_ANNOUNCE_RECEIPT_TIMEOUT,
                clause: "AES67-2023 A.2.2",
            }),
            PtpProfile::Ieee1588E2E | PtpProfile::Ieee1588P2P => Some(IntervalRanges {
                log_announce_interval: J_LOG_ANNOUNCE_INTERVAL,
                log_sync_interval: J_LOG_SYNC_INTERVAL,
                log_min_delay_req_interval: J_LOG_MIN_DELAY_REQ_INTERVAL,
                delay_req_from_sync: None,
                announce_receipt_timeout: J_ANNOUNCE_RECEIPT_TIMEOUT,
                clause: "IEEE 1588-2008 J.3.2 and J.4.2",
            }),
            PtpProfile::St2059_2 => Some(IntervalRanges {
                log_announce_interval: ST2059_2_LOG_ANNOUNCE,
                log_sync_interval: ST2059_2_LOG_SYNC_INTERVAL,
                // Only the bound relative to logSyncInterval (6.5.3).
                log_min_delay_req_interval: *ST2059_2_LOG_SYNC_INTERVAL.start()
                    ..=*ST2059_2_LOG_SYNC_INTERVAL.end() + 5,
                delay_req_from_sync: Some((0, 5)),
                announce_receipt_timeout: J_ANNOUNCE_RECEIPT_TIMEOUT,
                clause: "ST 2059-2:2021 6.5.2",
            }),
        }
    }

    /// The range of logMinPdelayReqInterval with `sync` the logSyncInterval
    /// in force, and the clause that gives it: 0 to 5 (IEEE 1588-2008 J.4.2;
    /// AES67-2023 Table A.1), but under ST 2059-2 logSyncInterval to
    /// logSyncInterval + 5 (6.5.2).
    pub fn pdelay_req_range(self, sync: i8) -> (std::ops::RangeInclusive<i8>, &'static str) {
        match self {
            PtpProfile::St2059_2 => (sync..=sync.saturating_add(5), "ST 2059-2:2021 6.5.2"),
            _ => (
                crate::peer_delay::LOG_MIN_PDELAY_REQ_INTERVAL_RANGE,
                "IEEE 1588-2008 J.4.2 and AES67-2023 Table A.1",
            ),
        }
    }

    /// logMinPdelayReqInterval when none is given: 0, a request a second,
    /// but under ST 2059-2 the logSyncInterval in force (6.5.2).
    pub fn default_log_min_pdelay_req_interval(self, sync: i8) -> i8 {
        match self {
            PtpProfile::St2059_2 => sync,
            _ => crate::peer_delay::DEFAULT_LOG_MIN_PDELAY_REQ_INTERVAL,
        }
    }
}

/// portDS.logSyncInterval's range under ST 2059-2:2021 (6.5.2).
pub const ST2059_2_LOG_SYNC_INTERVAL: std::ops::RangeInclusive<i8> = -7..=-1;
/// portDS.logAnnounceInterval's range under the AES67 media profile
/// (AES67-2023 A.2.2).
pub const AES67_LOG_ANNOUNCE_INTERVAL: std::ops::RangeInclusive<i8> = 0..=4;
/// portDS.logSyncInterval's range under it (A.2.2).
pub const AES67_LOG_SYNC_INTERVAL: std::ops::RangeInclusive<i8> = -4..=1;
/// portDS.logMinDelayReqInterval's bounds under it (A.2.2), before the
/// bound relative to logSyncInterval.
pub const AES67_LOG_MIN_DELAY_REQ_INTERVAL: std::ops::RangeInclusive<i8> = -3..=5;

const RECEIPT_TIMEOUT: &str = "announceReceiptTimeout";

impl PortIntervals {
    /// Why these values are refused under `profile`: a value outside the
    /// profile's range ([`PtpProfile::interval_ranges`]). `None` when they
    /// are taken.
    pub fn refusal(&self, profile: PtpProfile) -> Option<String> {
        fn outside<T: PartialOrd + std::fmt::Display + Copy>(
            name: &str,
            value: Option<T>,
            range: &std::ops::RangeInclusive<T>,
            clause: &str,
        ) -> Option<String> {
            let value = value?;
            (!range.contains(&value)).then(|| {
                format!(
                    "{name} {value} is outside {} to {}, the range {clause} gives",
                    range.start(),
                    range.end()
                )
            })
        }
        let ranges = profile.interval_ranges()?;
        let sync = self
            .log_sync_interval
            .unwrap_or_else(|| profile.sync_log_interval());
        outside(
            "logAnnounceInterval",
            self.log_announce_interval,
            &ranges.log_announce_interval,
            ranges.clause,
        )
        .or_else(|| {
            outside(
                "logSyncInterval",
                self.log_sync_interval,
                &ranges.log_sync_interval,
                ranges.clause,
            )
        })
        .or_else(|| {
            let range = ranges.delay_req(sync);
            let why = outside(
                "logMinDelayReqInterval",
                self.log_min_delay_req_interval,
                &range,
                ranges.clause,
            )?;
            Some(match ranges.delay_req_from_sync {
                Some(_) => format!("{why}, with logSyncInterval {sync}"),
                None => why,
            })
        })
        .or_else(|| {
            outside(
                RECEIPT_TIMEOUT,
                self.announce_receipt_timeout,
                &ranges.announce_receipt_timeout,
                ranges.clause,
            )
        })
    }
}

/// The Delay_Req interval kept, log seconds: never faster than 8 a
/// second, and never faster than the leader states. A path delay changes
/// rarely, and the first request after a fresh lock goes out at once
/// whatever the interval.
const MIN_LOG_DELAY_REQ: i8 = -3;
/// The range of a stated Delay_Req interval (1588: log -7 to 5, 128 a
/// second to one in 32 s). Anything else, 0x7F ("not specified")
/// included, gives [`DELAY_REQ_START_NS`].
const STATED_LOG_DELAY_REQ: std::ops::RangeInclusive<i8> = -7..=5;
/// The Delay_Req interval before the leader has stated one, after it
/// changes or is lost, and for a stated value out of range: 1 s (log 0).
/// Also the longest wait before asking again while no path delay is
/// held, so that a lost first response cannot hold the lock back.
const DELAY_REQ_START_NS: i64 = 1_000_000_000;

/// A change of grandmaster named by the leader followed (the same port)
/// is taken once named in this many Announces in a row, and at most once
/// in [`GRANDMASTER_CHANGE_NS`]: each taken is a new description of every
/// stream sent (a new session version, announced again), so a leader that
/// names another grandmaster at each Announce costs one such change in
/// 10 s at most, not one an Announce. What waits is the report only
/// ([`Status::grandmaster`], and so the streams' descriptions): the
/// leader's Syncs are measured all along, so its time is followed at once.
/// The old grandmaster is reported one announce interval more after a
/// change; a second change within 10 s of the one before is reported up
/// to 10 s late. A change of leader (another port) is bounded by
/// qualification and the receipt time-out instead.
const GRANDMASTER_NAMED: u32 = 2;
const GRANDMASTER_CHANGE_NS: i64 = 10_000_000_000;

/// The largest path delay taken from a Delay_Resp: 10 ms, the widest lock
/// bound. One way across a LAN, through several switches and a busy
/// host's software timestamps, is well under a millisecond to a few; a
/// larger figure is not a LAN's, and would move the time given by as
/// much. One under -[`LOCK_BOUND_NS`] is refused too; one between that
/// and 0 is timestamp noise on a short path and taken as 0, as ever.
const MAX_PATH_DELAY_NS: i64 = MAX_LOCK_BOUND_NS;
/// A Delay_Resp is used only if it arrives within this long of its
/// request.
const DELAY_RESP_WINDOW_NS: i64 = 1_000_000_000;
/// A change of path delay beyond the lock bound is taken (said, and the
/// lock withdrawn) at most once in this long; a delay swinging across the
/// bound meanwhile is not used, the one the lock stands on kept.
const PATH_CHANGE_GAP_NS: i64 = 10_000_000_000;

/// By address, when the Syncs have moved beyond the lock bound: so many
/// path delays that all disagree with the one held replace it, and one that
/// agrees confirms it ([`ByAddress::doubted`]).
const DOUBTED_DELAYS: usize = 3;
/// By address, so many path delays of over [`MAX_PATH_DELAY_NS`] in a row,
/// with none held, say that the way is too long.
const TOO_LONG_DELAYS: u32 = 3;

/// How long a Delay_Req waits for the previous one's Delay_Resp before it is
/// sent regardless: 100 ms.
const DELAY_RESP_PATIENCE_NS: i64 = 100_000_000;

/// The Delay_Req interval for the logMessageInterval of a Delay_Resp
/// (see [`STATED_LOG_DELAY_REQ`]).
fn delay_req_interval_ns(stated_log: i8) -> i64 {
    if STATED_LOG_DELAY_REQ.contains(&stated_log) {
        (1e9 * 2f64.powi(stated_log.max(MIN_LOG_DELAY_REQ) as i32)) as i64
    } else {
        DELAY_REQ_START_NS
    }
}

/// What the data set comparison of IEEE 1588-2019 9.3.4 (Figures 34 and
/// 35) returns for data sets A and B.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Comparison {
    ABetter,
    ABetterByTopology,
    BBetter,
    BBetterByTopology,
    /// Figure 35's error-1: a message sent and received on one port.
    SamePort,
    /// Figure 35's error-2: the same message twice, or two messages of
    /// one sender. Never returned for two different senders.
    Duplicate,
}

impl Comparison {
    /// Whether A is better, or better by topology, than B.
    pub(crate) fn a_wins(self) -> bool {
        matches!(self, Comparison::ABetter | Comparison::ABetterByTopology)
    }
}

/// One side of a data set comparison: an Announce as received, its
/// sender (sourcePortIdentity) and the port that received it
/// (1588-2019 Table 29).
#[derive(Debug, Clone, Copy)]
pub(crate) struct DataSet<'a> {
    pub announce: &'a Announce,
    pub sender: PortIdentity,
    pub receiver: PortIdentity,
}

/// The data set comparison of IEEE 1588-2019 9.3.4, step by step.
///
/// Figure 34: two different grandmasters are compared by priority1,
/// clockClass, clockAccuracy, offsetScaledLogVariance, priority2 and
/// finally their identities, lower better at each step
/// ([`Announce::rank`] is that order). Two Announces naming the same
/// grandmaster go straight to Figure 35, whatever else they say of it:
/// stepsRemoved first (more than one apart, the fewer is better; one
/// apart, the fewer is better, or better by topology when the receiver's
/// identity is above the sender's of the longer path; error-1 when they
/// are equal), then, at equal steps, the lower sender port identity is
/// better by topology, then the lower receiving port number; error-2 if
/// both are the same.
pub(crate) fn compare_data_sets(a: DataSet, b: DataSet) -> Comparison {
    use std::cmp::Ordering::{Equal, Greater, Less};
    let key = |p: PortIdentity| (p.clock, p.port);
    if a.announce.grandmaster != b.announce.grandmaster {
        return if a.announce.rank() < b.announce.rank() {
            Comparison::ABetter
        } else {
            Comparison::BBetter
        };
    }
    let (steps_a, steps_b) = (
        u32::from(a.announce.steps_removed),
        u32::from(b.announce.steps_removed),
    );
    if steps_a > steps_b + 1 {
        return Comparison::BBetter;
    }
    if steps_a + 1 < steps_b {
        return Comparison::ABetter;
    }
    match steps_a.cmp(&steps_b) {
        // A is one step further: B wins, by topology if A's receiver is
        // above A's sender.
        Greater => match key(a.receiver).cmp(&key(a.sender)) {
            Less => Comparison::BBetter,
            Greater => Comparison::BBetterByTopology,
            Equal => Comparison::SamePort,
        },
        Less => match key(b.receiver).cmp(&key(b.sender)) {
            Less => Comparison::ABetter,
            Greater => Comparison::ABetterByTopology,
            Equal => Comparison::SamePort,
        },
        Equal => match key(a.sender).cmp(&key(b.sender)) {
            Greater => Comparison::BBetterByTopology,
            Less => Comparison::ABetterByTopology,
            Equal => match a.receiver.port.cmp(&b.receiver.port) {
                Greater => Comparison::BBetterByTopology,
                Less => Comparison::ABetterByTopology,
                Equal => Comparison::Duplicate,
            },
        },
    }
}

/// Whether `a`, sent by `a_sender`, is better than `b`, sent by
/// `b_sender`, both received on `receiver` ([`compare_data_sets`]).
fn better(
    (a, a_sender): (&Announce, PortIdentity),
    (b, b_sender): (&Announce, PortIdentity),
    receiver: PortIdentity,
) -> bool {
    compare_data_sets(
        DataSet {
            announce: a,
            sender: a_sender,
            receiver,
        },
        DataSet {
            announce: b,
            sender: b_sender,
            receiver,
        },
    )
    .a_wins()
}

/// Whether a message is none of this instance's business: its majorSdoId
/// (the high nibble of octet 0, once transportSpecific) is not 0, as the
/// domain's must match (IEEE 1588-2019 7.1.3.1); or it says it came from an
/// alternate timeTransmitter (flagField octet 0 bit 0), which Announce, Sync,
/// Follow_Up and Delay_Resp are not to be used for (9.3.2.2 e, 9.1).
pub(crate) fn not_for_us(buf: &[u8], header: &Header) -> bool {
    const ALTERNATE_TIME_TRANSMITTER: u16 = 0x0100;
    let alternate = header.flags & ALTERNATE_TIME_TRANSMITTER != 0
        && matches!(
            header.message_type,
            ptp::ANNOUNCE | ptp::SYNC | ptp::FOLLOW_UP | ptp::DELAY_RESP
        );
    buf.first().is_some_and(|octet| octet >> 4 != 0) || alternate
}

/// A starting state for a follower's generator of waits between
/// Delay_Reqs, from its port identity: fixed for one clock, so a run can be
/// repeated, and unlike another clock's, so followers do not ask in step.
fn seed_from(identity: &PortIdentity) -> u64 {
    identity
        .clock
        .0
        .iter()
        .fold(u64::from(identity.port), |seed, &b| {
            (seed ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
        })
}

/// The path delay measurements kept: at most [`DELAY_WINDOW`], none older
/// than [`DELAY_KEPT_NS`] before the newest; the smallest is used, since
/// queueing only ever adds delay.
#[derive(Debug, Default)]
struct DelayFilter {
    /// (local time of the request, delay, and what our stamp of its departure may
    /// be off).
    kept: VecDeque<(i64, i64, i64)>,
}

impl DelayFilter {
    /// Gives the one to use: that of the quickest exchange, a stamp that may be
    /// off counted against it.
    fn push(&mut self, at_ns: i64, delay_ns: i64, more_ns: i64) -> i64 {
        self.kept.push_back((at_ns, delay_ns, more_ns));
        while self.kept.len() > DELAY_WINDOW
            || self
                .kept
                .front()
                .is_some_and(|&(at, ..)| at_ns.saturating_sub(at) > DELAY_KEPT_NS)
        {
            self.kept.pop_front();
        }
        self.kept
            .iter()
            .min_by_key(|&&(_, delay, more)| delay.saturating_add(more))
            .map_or(0, |&(_, delay, _)| delay.max(0))
    }

    fn clear(&mut self) {
        self.kept.clear();
    }

    /// When the newest was measured.
    fn newest_ns(&self) -> Option<i64> {
        self.kept.back().map(|&(at, ..)| at)
    }
}

/// See [`ByAddress::doubted`].
#[derive(Debug, Default)]
struct Doubt {
    /// Path delays (local time of the request, delay) measured since; `None`
    /// for one not to be used.
    since: Vec<(i64, Option<i64>)>,
    /// It began with a path delay shorter than the one held. Queueing only
    /// ever adds, so another long one does not confirm the one held then.
    shorter: bool,
    /// Where the Syncs begin on which the lock is claimed again (local time).
    window_ns: i64,
}

/// By address: a time given further than this from where the exchanges put
/// the leader's is not right ([`Follower::track`]).
const TRACK_NS: i64 = 300_000;
/// The Syncs whose shortest stands for the way as it is now came within
/// this long of the Delay_Req.
const TRACK_SYNCS_NS: i64 = 500_000_000;

/// An exchange older than this says nothing of where the leader's time is
/// now.
const TRACK_KEPT_NS: i64 = 30_000_000_000;

/// One exchange of messages with a leader followed by address.
#[derive(Debug, Clone, Copy)]
struct Exchange {
    /// When the Delay_Req left (local time).
    at_ns: i64,
    /// The leader's time less the local one, by that Delay_Req and the
    /// Syncs about it: right on every way that is alike in both directions,
    /// however it changed before.
    offset_ns: i64,
    /// Half of how long the two took together: the length of the way, and
    /// what they waited in queues.
    way_ns: i64,
    /// How far off our own stamp in it may be.
    stamp_ns: i64,
    /// The drift of the fit then.
    drift: f64,
    /// Whether the time given then agreed with it.
    agreed: bool,
    /// Whether it counts for the way as it is now.
    this_way: bool,
}

/// The path delay that makes the time given by `fit` right by the exchange of
/// this way that waited least: queueing only ever adds to `way_ns`, while a
/// Sync held up makes the offset smaller and a Delay_Req held up makes it
/// larger. Taken against the fit as it is now, not as it was at each: it may
/// have followed since. Only exchanges of the time the fit is made over: its
/// drift is not to be stretched further back.
fn shortest_way(exchanges: &VecDeque<Exchange>, fit: &Fit) -> Option<i64> {
    let newest_ns = exchanges.back()?.at_ns;
    exchanges
        .iter()
        .filter(|e| e.this_way && newest_ns.saturating_sub(e.at_ns) <= WINDOW_NS)
        .min_by_key(|e| e.way_ns.saturating_add(e.stamp_ns))
        .map(|e| e.offset_ns.saturating_sub(fit.at(e.at_ns)).max(0))
}

/// Where the exchanges in which the time given was right put the leader's
/// time less the local one at `at_ns`.
fn expected_offset(exchanges: &VecDeque<Exchange>, at_ns: i64) -> Option<i64> {
    let kept = |e: &&Exchange| e.agreed && at_ns - e.at_ns <= TRACK_KEPT_NS;
    let good: Vec<(i64, i64)> = exchanges
        .iter()
        .filter(kept)
        .map(|e| (e.at_ns, e.offset_ns))
        .collect();
    let (&(oldest_ns, _), &(newest_ns, newest)) = (good.first()?, good.last()?);
    let value = if good.len() >= 4 && newest_ns - oldest_ns >= DRIFT_MIN_SPAN_NS {
        Sums::of(good.iter()).line(true, at_ns, newest).1
    } else {
        // Not the drift of the fit as it is now: a change of the way is in it.
        let drift = exchanges.iter().rfind(kept).map_or(0.0, |e| e.drift);
        at_ns.saturating_sub(newest_ns) as f64 * drift
    };
    Some(newest.saturating_add(value.round() as i64))
}

/// What a follower by address ([`crate::ptp_unicast`]) goes by besides; its
/// rules are in `docs/how-it-works.md`, "PTP by address". The way to its
/// leader leads through routers and may become another at any time, and the
/// leader may stop answering Delay_Reqs while its Syncs go on.
#[derive(Debug, Default)]
struct ByAddress {
    /// The interval of the Delay_Reqs that the leader followed has granted
    /// to answer (log seconds); none is sent without.
    granted: Option<i8>,
    /// Set while the path delay held is in doubt: the lock was withdrawn
    /// since it was measured, so the way, or the leader's time, moved. No
    /// lock is claimed meanwhile.
    doubted: Option<Doubt>,
    /// Path delays over [`MAX_PATH_DELAY_NS`] in a row.
    too_long: u32,
    /// The leader waiting to take over is not to yet.
    holds_candidate: bool,
    /// The last Syncs, each as it came (arrival, origin - arrival), those
    /// kept out of the fit too.
    syncs: VecDeque<(i64, i64)>,
    /// The last exchanges, as many as path delays are kept.
    exchanges: VecDeque<Exchange>,
}

/// Sync intervals without a Sync measured before a leader is taken to be
/// unusable (release gate P-B-21; OWNER DECIDES). A leader can go on
/// announcing itself, and so stay elected, while its Syncs (or the
/// Follow_Ups that give their times) never come or have stopped: a
/// device whose clock is broken, a forged Announce, a network that
/// carries one message and not the other. Without this its last fit
/// would be given as the time for as long as its Announces came.
pub(crate) const SYNC_RECEIPT_TIMEOUT: i64 = 8;
/// The AES67 media profile's range of Sync intervals, log -4 to 1
/// (62.5 ms to 2 s; AES67-2018 Annex A, TO VERIFY). A stated interval is
/// held to it, and a measured gap counts up to the longest.
const MIN_LOG_SYNC: i8 = -4;
const MAX_LOG_SYNC: i8 = 1;
const MAX_SYNC_INTERVAL_NS: i64 = 2_000_000_000;
/// The Sync interval taken before a leader's first Sync has said its own:
/// 1 s, the default profile's, so a leader is given 8 s from when it is
/// followed. Any leader in the profile's range sends one sooner.
const FIRST_SYNC_INTERVAL_NS: i64 = 1_000_000_000;
/// Never judge a leader unusable sooner than this after its last Sync: at
/// the media profile's default of 8 a second, 8 intervals would be 1 s,
/// which a burst of loss on a busy network could reach.
const MIN_SYNC_TIMEOUT_NS: i64 = 2_000_000_000;
/// How long a leader judged unusable is not followed, or counted towards
/// qualifying, when another qualified leader is there to follow instead
/// (release gate P-B-21; OWNER DECIDES): 10 s the first time, twice as
/// long each time it is barred again within [`BAR_MEMORY_NS`] of its last
/// bar ending, up to [`MAX_BAR_NS`]. Then it is heard afresh, and judged
/// again if its Syncs still do not come. The only leader known is never
/// barred: it is held, unlocked, until its Syncs come back.
const FIRST_BAR_NS: i64 = 10_000_000_000;
const MAX_BAR_NS: i64 = 60_000_000_000;
const BAR_MEMORY_NS: i64 = 600_000_000_000;
/// Leaders barred, or remembered as barred lately, at once; the one whose
/// bar ended (or ends) first gives way to a new one.
const MAX_BARRED: usize = 16;

/// Measurements of the leader followed made in a second, at most: a token
/// bucket ([`SyncBucket`]) that refills steadily at this rate and holds a
/// second's worth, one for new Syncs and one for exact copies of Syncs
/// already heard ([`Follower::duplicate_syncs`]). A measurement past it is
/// dropped and counted ([`Follower::syncs_refused`]). Only a bound on the
/// work a flood can cause. It is spent when a measurement is made: by a
/// one-step Sync, or by a two-step Sync once its Follow_Up pairs with it,
/// so two-step Syncs that no Follow_Up completes (cheap to hold) spend
/// nothing. Four times ST 2059-2's fastest rate (128 a second): no honest
/// leader reaches it, nor a network delivering every Sync twice, and a
/// forger sending 256 measurable Syncs a second, in a burst or spread
/// out, still leaves room for every Sync of an honest leader at 128 a
/// second. Above that, a flood of measurable forgeries takes a share of
/// the room in proportion to its rate; the bucket never lets a burst
/// reserve the rest of a second (security review 2 part 3, F-24).
const MAX_SYNCS_PER_SECOND: i64 = 512;
/// The spacing of [`SyncBucket`]'s tokens, and how far ahead of now it may
/// run: a full bucket.
const SYNC_TOKEN_NS: i64 = 1_000_000_000 / MAX_SYNCS_PER_SECOND;
const SYNC_BURST_NS: i64 = (MAX_SYNCS_PER_SECOND - 1) * SYNC_TOKEN_NS;
/// Two-step Syncs held for their Follow_Ups at once (each for at most
/// [`EARLY_FOLLOW_UP_NS`]), paired by sequenceId, in a list made once at
/// this size: forged two-step Syncs (no Follow_Up) arriving between the
/// leader's Sync and its Follow_Up push the leader's out only if 64 of
/// them arrive in that gap. Pairing a Follow_Up scans the list: 64
/// comparisons at most.
const PENDING_SYNCS: usize = 64;

/// A token bucket kept as the time it is next due (a generic cell rate
/// algorithm): a measurement is allowed while that time is at most
/// [`SYNC_BURST_NS`] ahead of now, and each one moves it on by
/// [`SYNC_TOKEN_NS`].
#[derive(Debug, Clone, Copy)]
struct SyncBucket {
    due_ns: i64,
}

impl Default for SyncBucket {
    fn default() -> Self {
        SyncBucket { due_ns: i64::MIN }
    }
}

impl SyncBucket {
    fn take(&mut self, at: i64) -> bool {
        let mut due = self.due_ns.max(at);
        // Further ahead than a full bucket can leave it only if local time
        // went back: start full again.
        if due.saturating_sub(at) > SYNC_BURST_NS + SYNC_TOKEN_NS {
            due = at;
        }
        if due.saturating_sub(at) > SYNC_BURST_NS {
            return false;
        }
        self.due_ns = due.saturating_add(SYNC_TOKEN_NS);
        true
    }
}

/// A contested leader ([`Follower::take_contested`]) is said at most
/// once in this long.
const CONTEST_SAID_NS: i64 = 60_000_000_000;
/// Two messages of one type and sequenceId with other content are a
/// conflict when they come within this long of each other: no leader sends
/// that, while a restart of its numbering re-uses a number only after
/// as many intervals as it went back.
const CONFLICT_NS: i64 = 100_000_000;
/// Conflicts, or new numberings begun, within [`CONTEST_WINDOW_NS`] that
/// make the leader contested.
const CONFLICTS_CONTESTED: u32 = 4;
const NUMBERINGS_CONTESTED: u32 = 16;
/// Advances of each of two numberings, both since the later began, that
/// make the leader contested.
const ADVANCES_CONTESTED: u32 = 8;
const CONTEST_WINDOW_NS: i64 = 2_000_000_000;
/// A sequenceId up to this far ahead of a numbering's last continues it
/// (Syncs lost), as does one up to this far behind (out of order, or a
/// copy).
const NUMBERING_REACH: u16 = 64;
/// Messages and numberings remembered for [`ContestWatch`].
const CONTEST_HEARD: usize = 64;
const CONTEST_NUMBERINGS: usize = 4;

/// A numbering of Syncs ([`ContestWatch`]).
#[derive(Debug, Clone, Copy)]
struct Numbering {
    last: u16,
    last_at: i64,
    /// Advances since the newest numbering began.
    advances: u32,
}

/// Detection only: Syncs under the leader's port identity that no single
/// leader sends. Two messages of one type and sequenceId with other
/// content ([`CONFLICT_NS`] apart at most), two numberings both advancing
/// at once, or many numberings begun. Exact copies, loss, reordering, a
/// wrap and a restart of the numbering are none of these. It never
/// changes what is measured.
#[derive(Debug, Clone, Default)]
struct ContestWatch {
    /// (message type, sequenceId, content, arrival) of the last messages.
    heard: VecDeque<(u8, u16, u64, i64)>,
    numberings: Vec<Numbering>,
    conflicts: VecDeque<i64>,
    begun: VecDeque<i64>,
    /// When the leader was last found contested.
    contested_at: Option<i64>,
}

/// What [`ContestWatch::hear`] found of a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Arrival {
    New,
    /// An exact copy of one heard.
    Copy,
}

impl ContestWatch {
    /// Notes a message of `kind` numbered `sequence` with `content`.
    fn hear(&mut self, kind: u8, sequence: u16, content: u64, at: i64) -> Arrival {
        let mut heard = Arrival::New;
        for &(k, seq, c, then) in &self.heard {
            if k != kind || seq != sequence {
                continue;
            }
            if c == content {
                heard = Arrival::Copy;
            } else if at.saturating_sub(then).abs() <= CONFLICT_NS {
                Self::push(&mut self.conflicts, at);
            }
        }
        if heard == Arrival::New {
            self.heard.push_back((kind, sequence, content, at));
            if self.heard.len() > CONTEST_HEARD {
                self.heard.pop_front();
            }
        }
        if kind == ptp::SYNC && heard == Arrival::New {
            self.number(sequence, at);
        }
        let conflicts = Self::recent(&mut self.conflicts, at);
        let begun = Self::recent(&mut self.begun, at);
        if conflicts >= CONFLICTS_CONTESTED || begun >= NUMBERINGS_CONTESTED {
            self.contested_at = Some(at);
        }
        heard
    }

    fn number(&mut self, sequence: u16, at: i64) {
        let reach = |n: &Numbering| {
            sequence.wrapping_sub(n.last) <= NUMBERING_REACH
                || n.last.wrapping_sub(sequence) <= NUMBERING_REACH
        };
        let Some(index) = self.numberings.iter().position(reach) else {
            if self.numberings.len() >= CONTEST_NUMBERINGS {
                let oldest = (0..self.numberings.len())
                    .min_by_key(|&i| self.numberings[i].last_at)
                    .unwrap_or(0);
                self.numberings.swap_remove(oldest);
            }
            // Each other numbering's advances count from now: a restart's
            // old numbering advances no more.
            for other in &mut self.numberings {
                other.advances = 0;
            }
            self.numberings.push(Numbering {
                last: sequence,
                last_at: at,
                advances: 0,
            });
            Self::push(&mut self.begun, at);
            return;
        };
        let numbering = &mut self.numberings[index];
        let ahead = sequence.wrapping_sub(numbering.last);
        if ahead == 0 || ahead > NUMBERING_REACH {
            // Behind: out of order, not an advance.
            return;
        }
        numbering.last = sequence;
        numbering.last_at = at;
        numbering.advances += 1;
        let advancing = self
            .numberings
            .iter()
            .filter(|n| {
                n.advances >= ADVANCES_CONTESTED
                    && at.saturating_sub(n.last_at) <= CONTEST_WINDOW_NS
            })
            .count();
        if advancing >= 2 {
            self.contested_at = Some(at);
        }
    }

    fn push(times: &mut VecDeque<i64>, at: i64) {
        times.push_back(at);
        if times.len() > CONTEST_HEARD {
            times.pop_front();
        }
    }

    fn recent(times: &mut VecDeque<i64>, at: i64) -> u32 {
        while times
            .front()
            .is_some_and(|&then| at.saturating_sub(then) > CONTEST_WINDOW_NS)
        {
            times.pop_front();
        }
        times.len() as u32
    }

    /// Whether the leader was found contested within the last window.
    fn contested(&self, at: i64) -> bool {
        self.contested_at
            .is_some_and(|then| at.saturating_sub(then) <= CONTEST_WINDOW_NS)
    }
}

/// A two-step Sync waiting for its Follow_Up.
#[derive(Debug, Clone, Copy)]
struct PendingSync {
    sequence: u16,
    /// When it arrived (local time).
    rx_ns: i64,
    correction_ns: i64,
    /// An exact copy of a Sync already heard ([`ContestWatch`]).
    copy: bool,
}

/// Follow_Ups read before their Syncs, kept at most, in a list made once
/// at this size: Sync and Follow_Up come on different sockets (ports 319
/// and 320), read by different threads, so either may be handed over
/// first. As many as [`PENDING_SYNCS`], so that forged Follow_Ups push a
/// leader's out only if 64 of them arrive before its Sync.
const EARLY_FOLLOW_UPS: usize = PENDING_SYNCS;
/// A Follow_Up read before its Sync is kept this long (local time) for the
/// Sync to come: the longest Sync interval in the media profile.
const EARLY_FOLLOW_UP_NS: i64 = MAX_SYNC_INTERVAL_NS;

/// A Follow_Up read before its Sync: its sender, sequence number, the
/// time it gives (corrected by its own correction), and when it was read.
#[derive(Clone, Copy)]
struct EarlyFollowUp {
    source: PortIdentity,
    sequence: u16,
    origin_ns: i64,
    read_ns: i64,
}

/// A leader whose Syncs did not come, as [`Follower::take_no_sync`] gives
/// it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NoSync {
    pub port: PortIdentity,
    pub grandmaster: ClockIdentity,
    /// `None`: no other qualified leader was known, so it is still
    /// followed, unlocked, its last fit held, until a Sync is measured.
    /// `Some`: another was, and is followed; this one is barred so long.
    pub barred_ns: Option<i64>,
}

/// A leader barred for sending no Sync: until when, and for how long.
#[derive(Debug, Clone, Copy)]
struct Bar {
    port: PortIdentity,
    until_ns: i64,
    length_ns: i64,
}

/// The announce interval to assume for a leader: the longest of the one it
/// states (held to the profile's range), this program's own, and the gap
/// actually measured between its last two Announces (at most the profile's
/// longest). A leader may state an interval shorter than it keeps, by
/// mistake or not; trusting that would drop it between two Announces, and
/// never let two of them qualify it. Overstating only makes this slower to
/// notice it gone.
///
/// Under [`PtpProfile::St2059_2`] and [`PtpProfile::Aes67Defaults`] an
/// interval stated within the profile's range (log -3 to +1, log 0 to 4)
/// is taken as stated, so that the time-out is three of the leader's own
/// intervals; one stated outside it is held to the range and, as for
/// AES67, lengthened by the gaps measured. For the
/// leader followed, which stated interval counts is [`HeldInterval`]'s:
/// a shorter one only once stated for a whole time-out.
fn announce_interval_ns(profile: PtpProfile, stated_log: i8, measured_gap_ns: Option<i64>) -> i64 {
    let measured = measured_gap_ns.map_or(0, |gap| gap.clamp(0, MAX_ANNOUNCE_INTERVAL_NS));
    match profile {
        PtpProfile::Aes67Media => {
            let log = stated_log.clamp(MIN_LOG_ANNOUNCE, MAX_LOG_ANNOUNCE);
            let stated = 1_000_000_000i64 << log;
            stated.max(ANNOUNCE_INTERVAL_NS).max(measured)
        }
        PtpProfile::Aes67Defaults
        | PtpProfile::St2059_2
        | PtpProfile::Ieee1588E2E
        | PtpProfile::Ieee1588P2P => {
            let range = profile.exact_log_range().unwrap_or(ST2059_2_LOG_ANNOUNCE);
            let log = stated_log.clamp(*range.start(), *range.end());
            let stated = if log >= 0 {
                1_000_000_000i64 << log
            } else {
                1_000_000_000i64 >> -log
            };
            if range.contains(&stated_log) {
                stated
            } else {
                stated.max(measured)
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Whether a [`Follower`] has a leader and a time it stands behind.
#[non_exhaustive]
pub enum LockState {
    /// No leader has announced itself in this domain.
    NoLeader,
    /// A leader is present; measurements are still being gathered.
    Locking,
    /// Enough measurements agree: see [`Follower::locked`].
    Locked,
    /// Locked, with a time given as before, but the leader's Syncs, or the way
    /// to it, say that it may be off: the leader's clock is being slewed, or
    /// the way to it has changed. [`Status::time_error_ns`] says by how much.
    Unsure,
}

impl LockState {
    /// Whether there is a time to give: [`LockState::Locked`], or
    /// [`LockState::Unsure`] of it.
    pub fn has_time(self) -> bool {
        matches!(self, LockState::Locked | LockState::Unsure)
    }
}

/// What a grandmaster's Announce says of its time (IEEE 1588-2019 7.6 and
/// 13.5): what a sender needs to say whether its stream's clock is
/// traceable (SMPTE ST 2110-10). Read from the Announce of the leader
/// followed; more fields may come.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct GrandmasterQuality {
    /// flagField timeTraceable.
    pub time_traceable: bool,
    /// flagField frequencyTraceable.
    pub frequency_traceable: bool,
    /// flagField ptpTimescale.
    pub ptp_timescale: bool,
    /// flagField currentUtcOffsetValid, and currentUtcOffset.
    pub utc_offset_valid: bool,
    /// The `currentUtcOffset` field: TAI less UTC, in seconds. Meaningful when
    /// `utc_offset_valid`.
    pub utc_offset: i16,
    /// clockQuality.clockClass.
    pub clock_class: u8,
    /// clockQuality.clockAccuracy.
    pub clock_accuracy: u8,
    /// timeSource.
    pub time_source: u8,
}

/// flagField bits (octet 1 of the two, as this program holds the field
/// big-endian in a `u16`).
const FLAG_UTC_OFFSET_VALID: u16 = 0x0004;
const FLAG_PTP_TIMESCALE: u16 = 0x0008;
const FLAG_TIME_TRACEABLE: u16 = 0x0010;
const FLAG_FREQUENCY_TRACEABLE: u16 = 0x0020;

impl GrandmasterQuality {
    /// From an Announce and the flagField of its header.
    pub fn of(announce: &Announce, flags: u16) -> Self {
        GrandmasterQuality {
            time_traceable: flags & FLAG_TIME_TRACEABLE != 0,
            frequency_traceable: flags & FLAG_FREQUENCY_TRACEABLE != 0,
            ptp_timescale: flags & FLAG_PTP_TIMESCALE != 0,
            utc_offset_valid: flags & FLAG_UTC_OFFSET_VALID != 0,
            utc_offset: announce.utc_offset,
            clock_class: announce.clock_class,
            clock_accuracy: announce.clock_accuracy,
            time_source: announce.time_source,
        }
    }

    /// Whether a stream timed by this grandmaster is to be described as
    /// traceable (`a=ts-refclk:ptp=IEEE1588-2008:traceable`), as SMPTE ST
    /// 2110-10 clause 8.2 has it: the PTP timescale in use (flagField
    /// ptpTimescale), timeTraceable set, and clockAccuracy 250 ns or
    /// better. The accuracy codes are IEEE 1588-2019's (Table 5: 0x17,
    /// 1 ps, to 0x22, 250 ns); IEEE 1588-2008, which clause 8.2 cites,
    /// is not held here, and its codes for 25 ns to 250 ns (0x20 to 0x22)
    /// are read as the same.
    pub fn signals_traceable(&self) -> bool {
        self.ptp_timescale && self.time_traceable && (0x17..=0x22).contains(&self.clock_accuracy)
    }

    /// Packed into one word, for a snapshot read without a lock.
    pub(crate) fn to_word(self) -> u64 {
        let flags = u64::from(self.time_traceable)
            | u64::from(self.frequency_traceable) << 1
            | u64::from(self.ptp_timescale) << 2
            | u64::from(self.utc_offset_valid) << 3;
        flags
            | u64::from(self.utc_offset as u16) << 8
            | u64::from(self.clock_class) << 24
            | u64::from(self.clock_accuracy) << 32
            | u64::from(self.time_source) << 40
    }

    pub(crate) fn from_word(word: u64) -> Self {
        GrandmasterQuality {
            time_traceable: word & 1 != 0,
            frequency_traceable: word & 2 != 0,
            ptp_timescale: word & 4 != 0,
            utc_offset_valid: word & 8 != 0,
            utc_offset: (word >> 8) as u16 as i16,
            clock_class: (word >> 24) as u8,
            clock_accuracy: (word >> 32) as u8,
            time_source: (word >> 40) as u8,
        }
    }
}

/// A path delay to the leader followed that has changed and stayed changed
/// ([`Status::path_delay_change`]). The path delay is the mean of both
/// directions, and no message of PTP shows which of them changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct PathDelayChange {
    /// The path delay before, ns: the one this leader was first locked to with.
    pub before_ns: i64,
    /// The path delay in use now, ns.
    pub now_ns: i64,
    /// When it changed (local time): when the first path delay was measured that
    /// was away from the old one for good.
    pub changed_at_ns: i64,
}

impl PathDelayChange {
    /// The most that the change may have put the time given off by, ns: all of
    /// it if one direction alone changed, nothing if both did alike. One
    /// direction longer by G makes the mean, and the error, larger by G / 2.
    pub fn largest_error_ns(&self) -> i64 {
        self.now_ns.saturating_sub(self.before_ns).saturating_abs()
    }
}

/// A snapshot for display and logging.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct Status {
    /// Whether a leader is followed, and its time trusted.
    pub state: LockState,
    /// The grandmaster the leader followed names. A change it names is
    /// reported once named in two Announces in a row (one announce
    /// interval late), and at most once in 10 s (a second change within
    /// 10 s is reported up to 10 s late); the leader's Syncs are measured
    /// all the while, so its time is followed at once.
    pub grandmaster: Option<ClockIdentity>,
    /// The port of the leader followed, if any.
    pub leader: Option<PortIdentity>,
    /// The leader's last Announce, if any.
    pub announce: Option<Announce>,
    /// One-way network delay to the leader: the filtered figure in use,
    /// never below zero.
    pub path_delay_ns: Option<i64>,
    /// The last delay measured to the leader by a Delay_Req, as it came
    /// out, before the filter: below zero when the stamps' errors were
    /// larger than the path's delay (it is then used as 0). `None` on a
    /// P2P port, whose own is
    /// [`crate::peer_delay::PeerDelayStatus::last_link_delay_ns`].
    pub last_path_delay_ns: Option<i64>,
    /// Delays measured by a Delay_Req that came out below zero and were
    /// used as 0.
    pub negative_path_delays: u64,
    /// Scatter of Sync arrivals around the fit (RMS). This is the timestamp
    /// noise the fit averages away, not the error of the clock itself.
    pub jitter_ns: f64,
    /// How far off the time given may be, ns, as far as the leader's Syncs and
    /// the answers to our Delay_Reqs show it. What shows in none of them is not
    /// in it: half of what the way takes longer in one direction than in the
    /// other, if that has been so for two minutes
    /// ([`Status::path_delay_change`] says when that may be). `None` while there
    /// is no time.
    pub time_error_ns: Option<i64>,
    /// The path delay to this leader has changed and stayed changed, by more
    /// than 50 us and 4 times the usual scatter of the Syncs: if one direction
    /// alone did, the time is off. It stands until the path delay is near the old
    /// one again, by half of that, for 128 s, or another leader is followed. The
    /// state says nothing of it.
    pub path_delay_change: Option<PathDelayChange>,
    /// Leader rate relative to the local clock, in parts per million.
    pub drift_ppm: f64,
    /// Sync messages from the leader followed measured since the follower
    /// started.
    pub sync_count: u64,
}

/// Gaps between a clock's Announces that count toward its interval.
const GAPS_KEPT: usize = 4;

/// The last [`GAPS_KEPT`] gaps measured between a clock's Announces. Its
/// interval is taken from the largest, so that a leader whose gaps vary
/// (1 s, then 15 s, then 1 s...) is judged by its long ones, not dropped
/// in every long gap after a short one.
#[derive(Clone, Default)]
struct Gaps(VecDeque<i64>);

impl Gaps {
    fn push(&mut self, gap_ns: i64) {
        if self.0.len() >= GAPS_KEPT {
            self.0.pop_front();
        }
        self.0.push_back(gap_ns);
    }

    fn largest(&self) -> Option<i64> {
        self.0.iter().copied().max()
    }

    /// The receipt time-out for a clock stating `stated_log`. AES67: four
    /// of its intervals (see [`announce_interval_ns`]) and at least 6 s,
    /// so as in 0.1.0-alpha.4 while no gap is measured; a measured gap can
    /// only lengthen it. ST 2059-2: three of its intervals, no floor (the
    /// leader followed is timed by its [`HeldInterval`]); the leader
    /// followed is given a random part of up to one interval more
    /// (IEEE 1588-2019 9.2.6.12, [`Follower::receipt_extra_ns`]). Under
    /// AES67's Annex A defaults and IEEE 1588's default profiles, three
    /// of them, or `receipt` when it is given (a configured
    /// portDS.announceReceiptTimeout, [`PortIntervals`]).
    fn timeout_ns(&self, profile: PtpProfile, receipt: Option<u8>, stated_log: i8) -> i64 {
        let interval = announce_interval_ns(profile, stated_log, self.largest());
        match profile {
            PtpProfile::Aes67Media => {
                (ANNOUNCE_RECEIPT_TIMEOUT * interval).max(MIN_RECEIPT_TIMEOUT_NS)
            }
            PtpProfile::Aes67Defaults | PtpProfile::Ieee1588E2E | PtpProfile::Ieee1588P2P => {
                receipt.map_or(AES67_ANNEX_A_RECEIPT_TIMEOUT, i64::from) * interval
            }
            PtpProfile::St2059_2 => receipt.map_or(ST2059_2_RECEIPT_TIMEOUT, i64::from) * interval,
        }
    }
}

/// The Announce receipt time-out of a clock stating `log`, before the
/// random part and with no gaps measured ([`Gaps::timeout_ns`]).
pub(crate) fn receipt_timeout_ns(profile: PtpProfile, receipt: Option<u8>, log: i8) -> i64 {
    Gaps::default().timeout_ns(profile, receipt, log)
}

/// How long Syncs stating `log` may stay away before they are overdue, as
/// [`SyncWatch::timeout_ns`] has it with no gaps measured.
pub(crate) fn sync_timeout_ns(log: i8) -> i64 {
    SyncWatch {
        stated_log: Some(log),
        ..SyncWatch::new(0)
    }
    .timeout_ns()
}

/// How long a clock that could serve waits, after the last Announce of a
/// better clock, when fewer than [`GAPS_TO_TRUST`] gaps between that
/// clock's Announces are known (or longer, if a follower would hold that
/// clock longer): three of the profile's longest intervals.
const CAUTIOUS_WAIT_NS: i64 = 3 * MAX_ANNOUNCE_INTERVAL_NS;
/// Gaps known of a clock before [`ServeGuard`] waits by them.
const GAPS_TO_TRUST: usize = 2;

/// A better clock heard, as [`ServeGuard`] keeps it.
struct Heard {
    port: PortIdentity,
    last_ns: i64,
    gaps: Gaps,
    stated_log: i8,
    /// How its last Announce ranks ([`Announce::rank`]).
    rank: Rank,
    /// The grandmaster its last Announce names.
    grandmaster: ClockIdentity,
}

// What the best timeTransmitter clock algorithm compares, as `Announce::rank` gives it.
pub(crate) use anyway_stream_proto::ptp::Rank;

impl Heard {
    /// How long after its last Announce it may still be there: never less
    /// than the fixed part of a [`Follower`]'s time-out for the same gaps.
    /// The follower's random part (up to one more interval, IEEE 1588-2019
    /// 9.2.6.12) is not added: a better clock still alive announces again
    /// within an interval, well inside the four waited; the random part is
    /// there to spread the followers' time-outs, and a follower still
    /// holding a dead leader for that part of an interval follows this
    /// clock once it lets go.
    fn wait_ns(&self) -> i64 {
        // Only a clock that may serve has a guard, and only under AES67.
        let follower = self
            .gaps
            .timeout_ns(PtpProfile::Aes67Media, None, self.stated_log);
        if self.gaps.0.len() < GAPS_TO_TRUST {
            follower.max(CAUTIOUS_WAIT_NS)
        } else {
            follower
        }
    }
}

/// Decides when a clock that has no leader may start serving: not while a
/// better clock heard lately may still be there. Each better clock is
/// waited for, after its last Announce, as long as a [`Follower`] would
/// hold it: four of the largest of its stated interval and its last four
/// gaps (each held to 16 s), and at least 6 s; or, while fewer than two
/// gaps are known, [`CAUTIOUS_WAIT_NS`] (48 s) if that is longer. Every
/// gap counts here, outages included, so the guard never waits less than
/// a follower beside it holds the same clock. A record is kept across
/// that clock's being followed and dropped, and forgotten
/// [`RECORD_KEPT_NS`] (64 s) after its last Announce.
///
/// This only holds back a clock that would serve; whom to follow is the
/// [`Follower`]'s, which drops a leader at its receipt time-out. Waiting
/// longer than that costs a network with no leader for a while
/// when a better clock really has gone; it spares one that announces
/// irregularly (or less often than it says) a clock serving beside it in
/// each of its long gaps.
#[derive(Default)]
pub(crate) struct ServeGuard {
    heard: Vec<Heard>,
}

impl ServeGuard {
    /// Records an Announce, arriving at `now_ns`, from a clock better than
    /// this one. One that has passed through 255 boundary clocks or more is
    /// not counted, as the [`Follower`] does not count it.
    pub(crate) fn heard(
        &mut self,
        port: PortIdentity,
        announce: &Announce,
        stated_log: i8,
        now_ns: i64,
    ) {
        if announce.steps_removed >= MAX_STEPS_REMOVED {
            return;
        }
        self.forget(now_ns);
        if let Some(record) = self.heard.iter_mut().find(|h| h.port == port) {
            record.gaps.push(now_ns.saturating_sub(record.last_ns));
            record.last_ns = now_ns;
            record.stated_log = stated_log;
            record.rank = announce.rank();
            record.grandmaster = announce.grandmaster;
            return;
        }
        // Full: a clock heard fewest times goes, the one heard longest ago
        // among them, not the first recorded: so a flood of Announces each
        // from a new identity pushes out only one another, never a clock
        // heard announcing regularly.
        if self.heard.len() >= MAX_FOREIGN {
            let victim = (0..self.heard.len())
                .min_by_key(|&i| (self.heard[i].gaps.0.len(), self.heard[i].last_ns));
            if let Some(victim) = victim {
                self.heard.remove(victim);
            }
        }
        self.heard.push(Heard {
            port,
            last_ns: now_ns,
            gaps: Gaps::default(),
            stated_log,
            rank: announce.rank(),
            grandmaster: announce.grandmaster,
        });
    }

    /// Whether a better clock may still be there at `now_ns`, so that a
    /// clock with no leader must not start serving yet.
    pub(crate) fn holds(&mut self, now_ns: i64) -> bool {
        self.forget(now_ns);
        self.heard
            .iter()
            .any(|h| now_ns.saturating_sub(h.last_ns) <= h.wait_ns())
    }

    fn forget(&mut self, now_ns: i64) {
        self.heard
            .retain(|h| now_ns.saturating_sub(h.last_ns) <= RECORD_KEPT_NS);
    }

    /// Forgets every clock whose last Announce does not rank better than
    /// `own`: for a clock whose own rank just changed (a new priority1),
    /// so that a clock it now outranks does not hold it back.
    pub(crate) fn forget_not_better_than(&mut self, own: Rank, own_identity: ClockIdentity) {
        self.heard
            .retain(|h| h.rank < own && h.grandmaster != own_identity);
    }

    /// Forgets every clock whose last Announce names a grandmaster
    /// `allowed` refuses: for a host's allow-list, under which such a clock
    /// does not hold this one back.
    pub(crate) fn forget_unlisted(&mut self, allowed: impl Fn(ClockIdentity) -> bool) {
        self.heard.retain(|h| allowed(h.grandmaster));
    }

    /// Forgets `port`: a leader found unusable ([`Follower::barred`]),
    /// which does not hold back a clock that could serve.
    pub(crate) fn forget_port(&mut self, port: PortIdentity) {
        self.heard.retain(|h| h.port != port);
    }
}

/// The announce interval (as a stated log) a leader followed, or waiting
/// to be, is timed out by. Under [`PtpProfile::Aes67Media`] it is what its
/// last Announce stated, as ever ([`announce_interval_ns`] floors it).
/// Under [`PtpProfile::St2059_2`] and [`PtpProfile::Aes67Defaults`]
/// (security review 2 part 3, F-26):
///
/// - a longer interval stated is taken at once (only slower to notice the
///   leader gone);
/// - a shorter one is taken only once every Announce under the leader's
///   identity has stated it (or something shorter still) for a whole
///   time-out reckoned by the interval held: the longest of those stated
///   is then taken. The leader's own Announces stating its real interval
///   reset that, so forged Announces stating a short interval cannot
///   drop a leader between two of its Announces;
/// - when a leader is first followed an interval shorter than the
///   profile's default (1 s under ST 2059-2, 2 s under AES67 Annex A;
///   [`PtpProfile::held_default_log`]) is held to
///   the default until it has been stated so for a time-out.
#[derive(Debug, Clone, Copy)]
struct HeldInterval {
    log: i8,
    /// Since when every Announce has stated a shorter interval than `log`,
    /// and the longest of them.
    shorter: Option<(i64, i8)>,
}

impl HeldInterval {
    fn start(profile: PtpProfile, stated_log: i8, now_ns: i64) -> Self {
        let held = HeldInterval {
            log: stated_log,
            shorter: None,
        };
        let Some(default) = profile.held_default_log() else {
            return held;
        };
        if announce_interval_ns(profile, stated_log, None)
            < announce_interval_ns(profile, default, None)
        {
            return HeldInterval {
                log: default,
                shorter: Some((now_ns, stated_log)),
            };
        }
        held
    }

    /// An Announce of the leader stating `stated_log` at `now_ns`, its
    /// time-out by the interval held being `timeout_ns`.
    fn stated(&mut self, profile: PtpProfile, stated_log: i8, now_ns: i64, timeout_ns: i64) {
        let interval = |log| announce_interval_ns(profile, log, None);
        if profile.held_default_log().is_none() || interval(stated_log) >= interval(self.log) {
            self.log = stated_log;
            self.shorter = None;
            return;
        }
        let (since, longest) = match self.shorter {
            Some((since, longest)) if interval(longest) >= interval(stated_log) => (since, longest),
            Some((since, _)) => (since, stated_log),
            None => (now_ns, stated_log),
        };
        if now_ns.saturating_sub(since) >= timeout_ns {
            self.log = longest;
            self.shorter = None;
        } else {
            self.shorter = Some((since, longest));
        }
    }
}

struct Leader {
    port: PortIdentity,
    announce: Announce,
    /// The flagField of the Announce `announce` came in.
    flags: u16,
    last_seen_ns: i64,
    timeout_ns: i64,
    /// The announce interval its time-out is reckoned by.
    interval: HeldInterval,
    /// The random part of the receipt time-out drawn at its last
    /// Announce (see [`Follower::receipt_extra_ns`]), under every profile.
    receipt_extra_ns: i64,
    gaps: Gaps,
    /// Its Syncs: when the last was measured (or, before the first, when
    /// it was followed), the gaps between them, and the log interval its
    /// last Sync stated.
    sync: SyncWatch,
    /// What its Syncs show of another host sending as it.
    watch: ContestWatch,
    /// Another grandmaster its last Announces named, and how many in a
    /// row, until it is taken ([`GRANDMASTER_CHANGE_NS`]).
    named: Option<(ClockIdentity, u32)>,
}

/// What is known of a leader's Syncs, for [`SYNC_RECEIPT_TIMEOUT`].
struct SyncWatch {
    /// When the last Sync was measured, or, before the first, when the
    /// leader was followed.
    last_ns: i64,
    measured: bool,
    gaps: Gaps,
    stated_log: Option<i8>,
    /// The first Announce of the leader that arrived with its Sync
    /// overdue. A leader that announces but sends no Sync is unusable
    /// [`SyncWatch::window_ns`] after it: time for a leader back from an
    /// outage, whose Announce came first, to send its Sync.
    strike_ns: Option<i64>,
    /// Found unusable and kept (no other leader to follow): no lock is
    /// claimed until a Sync is measured.
    silent: bool,
}

impl SyncWatch {
    fn new(now_ns: i64) -> Self {
        SyncWatch {
            last_ns: now_ns,
            measured: false,
            gaps: Gaps::default(),
            stated_log: None,
            strike_ns: None,
            silent: false,
        }
    }

    fn measured(&mut self, rx_ns: i64) {
        if self.measured {
            self.gaps.push(rx_ns.saturating_sub(self.last_ns));
        }
        self.measured = true;
        self.last_ns = rx_ns;
        self.strike_ns = None;
        self.silent = false;
    }

    /// The leader's Sync interval as taken here: the longest of the one it
    /// states (held to the profile's range) and its last four gaps (each
    /// held to 2 s), or 1 s while it has stated none.
    fn interval_ns(&self) -> i64 {
        let stated = self.stated_ns();
        let measured = self
            .gaps
            .largest()
            .map_or(0, |gap| gap.clamp(0, MAX_SYNC_INTERVAL_NS));
        stated.max(measured)
    }

    /// How long after the last Sync measured (or after being followed) a
    /// Sync is overdue: [`SYNC_RECEIPT_TIMEOUT`] intervals, and at least
    /// [`MIN_SYNC_TIMEOUT_NS`].
    fn timeout_ns(&self) -> i64 {
        (SYNC_RECEIPT_TIMEOUT * self.interval_ns()).max(MIN_SYNC_TIMEOUT_NS)
    }

    /// The interval the leader states, held to the profile's range, or 1 s.
    fn stated_ns(&self) -> i64 {
        self.stated_log.map_or(FIRST_SYNC_INTERVAL_NS, |log| {
            let log = log.clamp(MIN_LOG_SYNC, MAX_LOG_SYNC);
            if log >= 0 {
                1_000_000_000 << log
            } else {
                1_000_000_000 >> -log
            }
        })
    }

    /// How long after an Announce that came with the Sync overdue the Sync
    /// is still waited for: two intervals, and at least 1 s.
    fn window_ns(&self) -> i64 {
        (2 * self.interval_ns()).max(1_000_000_000)
    }

    /// Notes an Announce of the leader at `now_ns`.
    fn announced(&mut self, now_ns: i64) {
        if self.strike_ns.is_none() && now_ns > self.last_ns.saturating_add(self.timeout_ns()) {
            self.strike_ns = Some(now_ns);
        }
    }

    /// Whether the leader is unusable at `now_ns`: an Announce came with
    /// its Sync overdue, and still no Sync a window later. So it is there
    /// and not sending them. A leader that has gone altogether (Syncs and
    /// Announces stop together) is left to the Announce receipt time-out,
    /// as ever; one back from such an outage sends its Sync within the
    /// window of its first Announce, and goes on being followed.
    fn unusable(&self, now_ns: i64) -> bool {
        self.strike_ns
            .is_some_and(|strike| now_ns > strike.saturating_add(self.window_ns()))
    }
}

/// A clock that has announced itself but is not (yet) followed.
struct Foreign {
    port: PortIdentity,
    announce: Announce,
    /// The flagField of the Announce `announce` came in.
    flags: u16,
    /// Arrivals of its recent Announces, oldest first.
    arrivals: VecDeque<i64>,
    /// The `sequenceId` of each of those (`None` if not known), so that an
    /// Announce heard twice counts once.
    sequences: VecDeque<Option<u16>>,
    window_ns: i64,
    /// How long after its last Announce it is still taken to be there.
    timeout_ns: i64,
    /// The gaps between its recent Announces, once two have arrived. They
    /// go with it if it is followed.
    gaps: Gaps,
    /// The log interval its last Announce stated.
    stated_log: i8,
    /// A leader dropped at its time-out, kept so that if it comes back the
    /// gap that brings it back can count: only if fewer than
    /// [`GAPS_TO_TRUST`] gaps of it were known, so that a leader shown to
    /// announce often is not judged by an outage.
    dropped: bool,
}

impl Foreign {
    fn last_ns(&self) -> i64 {
        self.arrivals.back().copied().unwrap_or(i64::MIN)
    }

    fn present(&self, now_ns: i64) -> bool {
        now_ns.saturating_sub(self.last_ns()) <= self.timeout_ns
    }

    fn qualified(&self) -> bool {
        self.arrivals.len() >= FOREIGN_LEADER_THRESHOLD
    }
}

/// How old the reference of [`Sums`] may grow before the sums are made
/// afresh: four windows.
const SUMS_REBASE_NS: i64 = 4 * WINDOW_NS;

/// Running sums over the samples held, exact (integers), so that adding or
/// dropping one costs the same whatever the window holds: each sample is
/// taken as (x − x_ref, y − y_ref) from a reference set by the first
/// sample after the sums were last empty.
#[derive(Clone, Copy, Debug, Default)]
struct Sums {
    reference: Option<(i64, i64)>,
    n: i128,
    sx: i128,
    sy: i128,
    sxx: i128,
    sxy: i128,
    syy: i128,
}

impl Sums {
    fn offsets(&mut self, (x, y): (i64, i64)) -> (i128, i128) {
        let (xr, yr) = *self.reference.get_or_insert((x, y));
        (
            i128::from(x) - i128::from(xr),
            i128::from(y) - i128::from(yr),
        )
    }

    fn add(&mut self, sample: (i64, i64)) {
        let (x, y) = self.offsets(sample);
        self.n += 1;
        self.sx += x;
        self.sy += y;
        self.sxx += x * x;
        self.sxy += x * y;
        self.syy += y * y;
    }

    fn remove(&mut self, sample: (i64, i64)) {
        let (x, y) = self.offsets(sample);
        self.n -= 1;
        self.sx -= x;
        self.sy -= y;
        self.sxx -= x * x;
        self.sxy -= x * y;
        self.syy -= y * y;
        if self.n == 0 {
            *self = Sums::default();
        }
    }

    fn of<'a>(samples: impl Iterator<Item = &'a (i64, i64)>) -> Sums {
        let mut sums = Sums::default();
        for &sample in samples {
            sums.add(sample);
        }
        sums
    }

    /// The line through the points summed, as (slope, value at local time
    /// `at` less `base`), and the RMS of the points about it. The slope is
    /// 0 unless `with_drift`, and held to [`DRIFT_LIMIT`]. Values are near
    /// 1.8e18 ns, beyond what an f64 holds to the nanosecond, so they are
    /// given from `base`.
    fn line(&self, with_drift: bool, at: i64, base: i64) -> (f64, f64, f64) {
        let (xr, yr) = self.reference.unwrap_or((at, 0));
        let n = self.n.max(1);
        // Centred sums times n, exact: n·Σ(x−x̄)² and so on.
        let cxx = n * self.sxx - self.sx * self.sx;
        let cxy = n * self.sxy - self.sx * self.sy;
        let cyy = n * self.syy - self.sy * self.sy;
        let slope = if with_drift && cxx > 0 {
            (cxy as f64 / cxx as f64).clamp(-DRIFT_LIMIT, DRIFT_LIMIT)
        } else {
            0.0
        };
        let (nf, mean_x, mean_y) = (
            n as f64,
            self.sx as f64 / n as f64,
            self.sy as f64 / n as f64,
        );
        // Σ(y − ȳ − s(x − x̄))² = Cyy − 2s·Cxy + s²·Cxx, all over n.
        let residual = (cyy as f64 - 2.0 * slope * cxy as f64 + slope * slope * cxx as f64) / nf;
        let rms = (residual.max(0.0) / nf).sqrt();
        let x_at = (i128::from(at) - i128::from(xr)) as f64;
        let value = (i128::from(yr) - i128::from(base)) as f64 + mean_y + slope * (x_at - mean_x);
        (slope, value, rms)
    }
}

/// A least-squares line through (arrival time, origin time − arrival time).
#[derive(Clone, Copy, Debug)]
struct Fit {
    x0: i64,
    y0: i64,
    drift: f64,
    rms_ns: f64,
}

impl Fit {
    fn at(&self, local_ns: i64) -> i64 {
        self.y0
            .saturating_add((local_ns.saturating_sub(self.x0) as f64 * self.drift).round() as i64)
    }
}

/// What is left of a correction of the time given, made bit by bit: whoever plays
/// or sends by it follows without a jump. It is in the time alone, not in the
/// rate given, so that one who takes over does not run on at it.
#[derive(Clone, Copy, Debug)]
struct Glide {
    left_ns: f64,
    at_ns: i64,
}

impl Glide {
    /// The part due by `now_ns`; at once no more than what 50 ms make, however
    /// long ago the last was.
    fn move_on(&mut self, now_ns: i64) {
        let passed = now_ns.saturating_sub(self.at_ns).clamp(0, 50_000_000);
        self.at_ns = self.at_ns.max(now_ns);
        let part = (GLIDE_RATE * passed as f64).min(self.left_ns.abs());
        self.left_ns -= part * self.left_ns.signum();
    }
}

/// A PTP follower: the state machine described in the module's text. It
/// holds no socket and reads no clock; every time passed in is in nanoseconds
/// of the local clock.
pub struct Follower {
    domain: u8,
    identity: PortIdentity,
    profile: PtpProfile,
    /// How the path delay is measured: by Delay_Req here (E2E), or given
    /// by the port's peer delay mechanism ([`Follower::link_delay`], P2P).
    mechanism: crate::peer_delay::DelayMechanism,
    /// portDS.announceReceiptTimeout when configured
    /// ([`PortIntervals::announce_receipt_timeout`]): the profile's
    /// otherwise.
    receipt_timeout: Option<u8>,
    /// See [`Follower::set_foreign_window_floor`].
    foreign_window_floor: Option<bool>,
    /// See [`Follower::set_needs_sync`].
    needs_sync: bool,
    /// See [`Follower::set_keeps_records`].
    keeps_records: bool,
    /// See [`Follower::set_own_interval`].
    own_interval: Option<i8>,
    /// See [`Follower::set_early_delay_req`].
    early_delay_req: bool,
    /// `None` by multicast.
    by_address: Option<ByAddress>,
    leader: Option<Leader>,
    /// minorVersionPTP (the high four bits of header octet 1) of the last
    /// Announce of the leader followed, and that leader. Shown only; no
    /// rule reads it.
    leader_minor: Option<(PortIdentity, u8)>,
    /// Better clocks heard but not yet qualified to be followed.
    foreign: Vec<Foreign>,
    /// The grandmaster of a leader dropped at its receipt time-out, until
    /// [`Follower::take_lost`] reads it.
    lost: Option<ClockIdentity>,
    /// A better leader that has qualified while the one followed was
    /// healthy, waiting for its first Sync to be measured before it is
    /// followed (make before break): with its own two-step Sync waiting
    /// for its Follow_Up. Meanwhile the leader followed stays the parent,
    /// its lock kept.
    candidate: Option<(Leader, Option<PendingSync>)>,
    /// A leader whose Syncs did not come, until [`Follower::take_no_sync`]
    /// reads it.
    no_sync: Option<NoSync>,
    /// Leaders left because their Syncs did not come, while their bars
    /// last and for [`BAR_MEMORY_NS`] after.
    barred: Vec<Bar>,
    /// Two-step Syncs waiting for their Follow_Ups, oldest first, at most
    /// [`PENDING_SYNCS`].
    pending_syncs: VecDeque<PendingSync>,
    /// Follow_Ups read before their Syncs, at most [`EARLY_FOLLOW_UPS`].
    early_follow_ups: VecDeque<EarlyFollowUp>,
    /// (arrival, origin − arrival) for each Sync. Not corrected for path
    /// delay, so the fit through them reads low by exactly that delay.
    samples: VecDeque<(i64, i64)>,
    /// Running sums over `samples`, kept with them.
    sums: Sums,
    fit: Option<Fit>,
    step_strikes: u32,
    delays: DelayFilter,
    delay_ns: Option<i64>,
    delay_sequence: u16,
    /// A Delay_Req waiting for its response: sequence, departure.
    pending_delay: Option<(u16, i64)>,
    next_delay_req_ns: i64,
    delay_interval_ns: i64,
    /// State of the generator for the waits between Delay_Reqs.
    delay_req_rng: u64,
    /// State of the generator for the random part of the Announce receipt
    /// time-out.
    receipt_rng: u64,
    sync_count: u64,
    /// When (local time) the lock was last claimed: [`LOCK_AGREEING`] of
    /// the last [`LOCK_SAMPLES`] measurements agreeing; `None` while not,
    /// or once withdrawn.
    agreed_at: Option<i64>,
    /// Whether a lock has been claimed since the measurements last started
    /// afresh (start, wake, new leader, a hold past the window).
    ever_agreed: bool,
    /// The bound the lock was claimed with, which its withdrawal uses.
    lock_bound_ns: i64,
    /// Measurements since the lock was last lost or never had, for
    /// [`NARROW_BOUND_SAMPLES`].
    unlocked_samples: u32,
    /// Measurements into the current window of [`LOCK_SAMPLES`] while
    /// locked, how many of them lay beyond the bound, and consecutive
    /// windows found mostly beyond it.
    window_fill: usize,
    window_far: usize,
    /// Of those, how many lay beyond it above the fit, and below.
    window_above: usize,
    window_below: usize,
    /// The offsets from the fit in the current window, for the bound.
    window_offs: Vec<i64>,
    /// Windows in a row whose scatter asked for a narrower bound.
    narrow_windows: u32,
    far_windows: u32,
    /// The time residuals of the leader followed while locked, one a
    /// second, for this clock's steadiness ([`Follower::variance_s2`]).
    residuals: crate::steadiness::Residuals,
    /// How far the last Sync taken was from the fit, ns.
    last_offset_ns: Option<i64>,
    /// How far off the fit the measurement was that showed a lock false
    /// (see [`LOCK_TRIAL_NS`]), until [`Follower::take_failed_lock`] reads it.
    failed_lock: Option<i64>,
    /// Measurements of the leader dropped beyond [`MAX_SYNCS_PER_SECOND`].
    syncs_refused: u64,
    /// Exact copies of a Sync of the leader already heard.
    duplicate_syncs: u64,
    /// The buckets of [`MAX_SYNCS_PER_SECOND`]: new Syncs, and copies.
    sync_bucket: SyncBucket,
    copy_bucket: SyncBucket,
    /// Delay_Resps of the leader not used: a path delay out of bounds, or
    /// late for their request ([`MAX_PATH_DELAY_NS`]).
    delay_resps_refused: u64,
    /// See [`Status::last_path_delay_ns`] and
    /// [`Status::negative_path_delays`].
    last_path_delay_ns: Option<i64>,
    /// See [`Follower::refused_delay_ns`].
    refused_delay_ns: Option<i64>,
    negative_path_delays: u64,
    /// The path delay a lock was last claimed or kept with, and a change
    /// beyond the lock bound from it, until
    /// [`Follower::take_path_delay_change`] reads it.
    delay_reference: Option<i64>,
    delay_change: Option<(i64, i64)>,
    /// When the leader followed last had its grandmaster change taken.
    grandmaster_taken_at: Option<i64>,
    /// When the path delay last changed beyond the lock bound.
    delay_changed_at: Option<i64>,
    /// Times the leader followed was found contested, whether that is
    /// still to be said, and when it last was.
    contested_count: u64,
    contested_said: Option<PortIdentity>,
    contested_said_at: Option<i64>,
    /// Whether the leader was contested at its last Sync.
    was_contested: bool,
    /// See [`Follower::counts`].
    counts: Counts,
    /// The Delay_Reqs sent lately and not yet answered: sequence and
    /// departure, at most [`OUTSTANDING_DELAY_REQS`], each counted
    /// missing once [`DELAY_RESP_WINDOW_NS`] has passed unanswered.
    outstanding: VecDeque<(u16, i64)>,
    /// logMessageInterval stated in the last Announce of the leader
    /// followed, and that leader.
    leader_announce_log: Option<(PortIdentity, i8)>,
    /// The last Sync taken from the leader followed: its arrival (local)
    /// and its origin with corrections, until
    /// [`Follower::take_measurement`] reads it.
    last_measurement: Option<(i64, i64)>,
    /// Whether the Syncs say that the time given is off.
    astray: astray::Astray,
    /// What is left of a correction of the time given.
    glide: Option<Glide>,
    /// How far off the stamp of the last Delay_Req's departure may be, ns.
    stamp_ns: i64,
    /// What the exchanges with the leader say of the time given.
    way: way::Way,
    /// The usual scatter of the Syncs when nothing moved last, ns.
    steady_ns: f64,
    /// Whether they say that it is off, and since when they did, if they do.
    way_off: bool,
    way_over: Option<i64>,
    /// Whether they do so by less already.
    way_doubted: bool,
    /// Whether the path delay has changed for good.
    path_change: path_change::PathChange,
    /// The follower as it was before it told a time that is off from noise,
    /// for comparison.
    #[cfg(test)]
    as_before: bool,
}

/// One Sync of the leader followed, as measured, for a servo steering a
/// network card's clock ([`crate::timestamping::servo`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct SyncMeasurement {
    /// Its arrival, on the local clock, as given to the follower.
    pub rx_local_ns: i64,
    /// Its origin, with every correction (IEEE 1588-2019 11.3.2).
    pub origin_ns: i64,
    /// The path delay measured last, if one has been.
    pub path_delay_ns: Option<i64>,
    /// The leader's time by this Sync less the time followed, which many Syncs
    /// made; `None` unless that is locked, sure of itself and made of Syncs that
    /// scatter by [`STEADY_SCATTER_NS`] at most.
    pub from_followed_ns: Option<i64>,
    /// The time given, which the card's clock is steered to; `None` while there
    /// is none.
    pub given: Option<ClockModel>,
    /// How far that is from the time followed, ns: what is left of a slew to
    /// another leader.
    pub slew_left_ns: i64,
    /// Whether the time followed is locked and nothing says that it is off.
    pub sure: bool,
}

/// Scatter of the Syncs up to which one of them is judged by the time that all
/// of them made ([`SyncMeasurement::from_followed_ns`]): 50 µs. False ones that
/// get into it make it many times that.
const STEADY_SCATTER_NS: f64 = 50_000.0;

/// Delay_Reqs whose answers are watched for at once: more than are sent
/// in [`DELAY_RESP_WINDOW_NS`] at the fastest rate asked (8 a second, with
/// waits drawn up to twice that), so none is dropped unjudged in practice.
const OUTSTANDING_DELAY_REQS: usize = 32;

/// What the follower counted since it started, for a host to compare the
/// rates of the leader followed with the ones it states (SMPTE ER 1009
/// 5.4 to 5.7): see [`Follower::counts`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Counts {
    /// Delay_Reqs sent ([`Follower::delay_req_sent`]).
    pub delay_reqs_sent: u64,
    /// Delay_Reqs that got no Delay_Resp from the leader followed within
    /// [`DELAY_RESP_WINDOW_NS`] (1 s).
    pub delay_resps_missing: u64,
    /// Syncs from the port of whichever leader was followed when they
    /// came, before any check of their content or rate.
    pub leader_syncs: u64,
    /// Announces from the port of whichever leader was followed when they
    /// came.
    pub leader_announces: u64,
}

impl Follower {
    /// This port's identity from now on (after a new clock identity was
    /// taken).
    pub(crate) fn set_identity(&mut self, identity: PortIdentity) {
        self.identity = identity;
    }

    /// A follower under the AES67 media profile ([`PtpProfile::Aes67Media`]).
    pub fn new(domain: u8, identity: PortIdentity) -> Self {
        Follower::with_profile(domain, identity, PtpProfile::Aes67Media)
    }

    /// A follower under `profile`. The domain is taken as given, whether
    /// or not the profile allows it ([`PtpProfile::allows_domain`]).
    pub fn with_profile(domain: u8, identity: PortIdentity, profile: PtpProfile) -> Self {
        Follower {
            domain,
            identity,
            profile,
            // P2P only when its clock gives it link delays.
            mechanism: crate::peer_delay::DelayMechanism::E2E,
            receipt_timeout: None,
            foreign_window_floor: None,
            needs_sync: true,
            keeps_records: true,
            own_interval: None,
            early_delay_req: true,
            by_address: None,
            leader: None,
            leader_minor: None,
            foreign: Vec::new(),
            lost: None,
            candidate: None,
            no_sync: None,
            barred: Vec::new(),
            pending_syncs: VecDeque::with_capacity(PENDING_SYNCS),
            early_follow_ups: VecDeque::with_capacity(EARLY_FOLLOW_UPS),
            samples: VecDeque::new(),
            sums: Sums::default(),
            fit: None,
            step_strikes: 0,
            delays: DelayFilter::default(),
            delay_ns: None,
            delay_sequence: 0,
            pending_delay: None,
            next_delay_req_ns: 0,
            delay_interval_ns: DELAY_REQ_START_NS,
            delay_req_rng: seed_from(&identity),
            receipt_rng: seed_from(&identity) ^ 0x5bd1_e995_7f4a_7c15,
            sync_count: 0,
            agreed_at: None,
            ever_agreed: false,
            lock_bound_ns: LOCK_BOUND_NS,
            unlocked_samples: 0,
            window_fill: 0,
            window_far: 0,
            window_above: 0,
            window_below: 0,
            window_offs: Vec::new(),
            narrow_windows: 0,
            far_windows: 0,
            residuals: Default::default(),
            last_offset_ns: None,
            failed_lock: None,
            syncs_refused: 0,
            duplicate_syncs: 0,
            sync_bucket: SyncBucket::default(),
            copy_bucket: SyncBucket::default(),
            delay_resps_refused: 0,
            last_path_delay_ns: None,
            refused_delay_ns: None,
            negative_path_delays: 0,
            delay_reference: None,
            delay_change: None,
            grandmaster_taken_at: None,
            delay_changed_at: None,
            contested_count: 0,
            contested_said: None,
            contested_said_at: None,
            was_contested: false,
            counts: Counts::default(),
            outstanding: VecDeque::new(),
            leader_announce_log: None,
            last_measurement: None,
            astray: astray::Astray::default(),
            glide: None,
            stamp_ns: 0,
            way: way::Way::default(),
            steady_ns: 0.0,
            way_off: false,
            way_over: None,
            way_doubted: false,
            path_change: path_change::PathChange::default(),
            #[cfg(test)]
            as_before: false,
        }
    }

    /// Measures the path delay by `mechanism`: by its own Delay_Reqs
    /// (E2E), or by the link delays given it ([`Follower::link_delay`],
    /// P2P), when it sends none.
    pub(crate) fn set_delay_mechanism(&mut self, mechanism: crate::peer_delay::DelayMechanism) {
        self.mechanism = mechanism;
    }

    /// Takes a leader as lost `receipt` of its Announce intervals after
    /// its last (portDS.announceReceiptTimeout, IEEE 1588-2019 9.2.6.12),
    /// plus the random part, under the profiles whose time-out is a plain
    /// count of intervals: AES67's Annex A defaults and IEEE 1588's
    /// default profiles. Under the others it is ignored.
    pub(crate) fn set_receipt_timeout(&mut self, receipt: Option<u8>) {
        self.receipt_timeout = receipt;
    }

    /// Whether a foreign leader has the longer window to qualify in that
    /// this program gives under AES67: at least 4 s, and four of the
    /// intervals it is measured to keep when they are longer than those it
    /// states. Without it, four stated intervals (IEEE 1588-2019
    /// 9.3.2.4.5). `None` is as the profile has it: with it under
    /// [`PtpProfile::Aes67Media`], without it under every other. The
    /// setting is for the two AES67 profiles, and ignored under the rest.
    pub(crate) fn set_foreign_window_floor(&mut self, floor: Option<bool>) {
        self.foreign_window_floor = floor;
    }

    /// The profile whose rule for the foreign-leader window is in force.
    fn window_profile(&self) -> PtpProfile {
        match (self.profile, self.foreign_window_floor) {
            (PtpProfile::Aes67Media, Some(false)) => PtpProfile::Aes67Defaults,
            (PtpProfile::Aes67Defaults, Some(true)) => PtpProfile::Aes67Media,
            (profile, _) => profile,
        }
    }

    /// Whether a leader must send Syncs to be followed
    /// ([`crate::ordinary_clock::Election::needs_sync`]).
    pub(crate) fn set_needs_sync(&mut self, needs_sync: bool) {
        self.needs_sync = needs_sync;
    }

    /// Whether the leaders weighed and not chosen are remembered, so that
    /// the next best is followed at once when a leader goes, and a new one
    /// takes the place of the oldest not yet qualified. Without it, those
    /// records are deleted (IEEE 1588-2019 9.3.2.3 b), and an Announce from
    /// a new leader is discarded while the list is full (9.5.3 b).
    pub(crate) fn set_keeps_records(&mut self, keeps: bool) {
        self.keeps_records = keeps;
    }

    /// Counts the receipt time-out and the foreign-leader window in
    /// intervals of this logAnnounceInterval, the port's own (IEEE
    /// 1588-2019 9.2.6.12 and 9.3.2.4.5 as amended by 1588a-2023). `None`:
    /// in those the leader states, the option of 17.8.
    pub(crate) fn set_own_interval(&mut self, log: Option<i8>) {
        self.own_interval = log;
    }

    /// Whether a Delay_Req goes every second until a first path delay is
    /// held, also to a leader that has answered and allows fewer (IEEE
    /// 1588-2019 9.5.11.2 does not let it).
    pub(crate) fn set_early_delay_req(&mut self, early: bool) {
        self.early_delay_req = early;
    }

    /// The announce interval that counts for a leader stating `stated_log`.
    fn counted_log(&self, stated_log: i8) -> i8 {
        self.own_interval.unwrap_or(stated_log)
    }

    /// The interval a leader first followed is timed by.
    fn held_interval(&self, stated_log: i8, now_ns: i64) -> HeldInterval {
        match self.own_interval {
            // The port's own, from the start.
            Some(log) => HeldInterval { log, shorter: None },
            None => HeldInterval::start(self.profile, stated_log, now_ns),
        }
    }

    /// The last Sync measured since this was last asked, if any.
    pub(crate) fn take_measurement(&mut self) -> Option<SyncMeasurement> {
        let (rx_local_ns, origin_ns) = self.last_measurement.take()?;
        // One whose Syncs scatter widely is a line between false ones and true.
        let sure = self.locked() && !self.unsure();
        let steady = self.fit.is_some_and(|fit| fit.rms_ns <= STEADY_SCATTER_NS);
        let followed = self.clock().filter(|_| sure && steady);
        let by_this = self.delay_ns.map(|delay| origin_ns.saturating_add(delay));
        Some(SyncMeasurement {
            rx_local_ns,
            origin_ns,
            path_delay_ns: self.delay_ns,
            from_followed_ns: by_this
                .zip(followed)
                .map(|(by_this, followed)| by_this.saturating_sub(followed.ptp_ns(rx_local_ns))),
            given: self.clock(),
            slew_left_ns: 0,
            sure,
        })
    }

    /// Feeds one message from either PTP port. `rx_local_ns` is when it
    /// arrived; it only matters for Sync but should always be supplied.
    /// Messages that are malformed, PTPv1, or from another domain are ignored.
    pub fn handle_message(&mut self, buf: &[u8], rx_local_ns: i64) {
        let Ok((header, message)) = ptp::parse(buf) else {
            return;
        };
        if header.domain != self.domain
            || header.source == self.identity
            || not_for_us(buf, &header)
        {
            return;
        }
        if let Message::Announce(announce) = message {
            self.handle_announce(&header, announce, rx_local_ns);
            if self.leader.as_ref().map(|m| m.port) == Some(header.source) {
                // `parse` read octet 1's low four bits as versionPTP 2.
                self.leader_minor = Some((header.source, buf[1] >> 4));
                self.leader_announce_log = Some((header.source, header.log_interval));
                self.counts.leader_announces += 1;
            }
            return;
        }
        if self.candidate.as_ref().map(|c| c.0.port) == Some(header.source) {
            self.handle_candidate(&header, message, rx_local_ns);
            return;
        }
        if self.leader.as_ref().map(|m| m.port) != Some(header.source) {
            return;
        }
        match message {
            Message::Sync { origin_ns } => {
                self.counts.leader_syncs += 1;
                let copy = self.watch(&header, origin_ns, rx_local_ns) == Arrival::Copy;
                if let Some(leader) = self.leader.as_mut() {
                    leader.sync.stated_log = Some(header.log_interval);
                }
                if header.two_step() {
                    match self.take_early_follow_up(header.source, header.sequence_id, rx_local_ns)
                    {
                        Some(origin) => {
                            if self.sync_admitted(copy, rx_local_ns) {
                                self.add_sample(
                                    origin.saturating_add(header.correction_ns()),
                                    rx_local_ns,
                                );
                            }
                        }
                        None => self.keep_pending_sync(PendingSync {
                            sequence: header.sequence_id,
                            rx_ns: rx_local_ns,
                            correction_ns: header.correction_ns(),
                            copy,
                        }),
                    }
                } else if self.sync_admitted(copy, rx_local_ns) {
                    self.add_sample(
                        origin_ns.saturating_add(header.correction_ns()),
                        rx_local_ns,
                    );
                }
            }
            Message::FollowUp { precise_origin_ns } => {
                self.watch(&header, precise_origin_ns, rx_local_ns);
                match self.take_pending_sync(header.sequence_id, rx_local_ns) {
                    Some(sync) => {
                        self.forget_early_follow_ups(header.source);
                        if self.sync_admitted(sync.copy, rx_local_ns) {
                            let origin = precise_origin_ns
                                .saturating_add(sync.correction_ns)
                                .saturating_add(header.correction_ns());
                            self.add_sample(origin, sync.rx_ns);
                        }
                    }
                    // Read before its Sync: kept for it.
                    None => self.keep_early_follow_up(&header, precise_origin_ns, rx_local_ns),
                }
            }
            Message::DelayResp {
                receive_ns,
                requesting,
            } => {
                if requesting != self.identity {
                    return;
                }
                // Answered, for the count of those missing, whether or not
                // it is used.
                if let Some(index) = self.outstanding.iter().position(|&(sequence, tx)| {
                    sequence == header.sequence_id
                        && (0..=DELAY_RESP_WINDOW_NS).contains(&rx_local_ns.saturating_sub(tx))
                }) {
                    self.outstanding.remove(index);
                }
                let Some((sequence, tx)) = self.pending_delay else {
                    return;
                };
                if sequence != header.sequence_id {
                    return;
                }
                // An answer must come within a window of its request.
                let after = rx_local_ns.saturating_sub(tx);
                if !(0..=DELAY_RESP_WINDOW_NS).contains(&after) {
                    self.delay_resps_refused += 1;
                    return;
                }
                self.pending_delay = None;
                // The leader states how often it will accept requests.
                self.delay_interval_ns = delay_req_interval_ns(header.log_interval);
                self.add_delay(receive_ns.saturating_sub(header.correction_ns()), tx);
            }
            _ => {}
        }
    }

    /// The grandmaster of the leader last dropped at its receipt time-out,
    /// once: whether or not another was followed straight after.
    pub(crate) fn take_lost(&mut self) -> Option<ClockIdentity> {
        self.lost.take()
    }

    /// Makes room for one more record of a foreign leader when
    /// [`MAX_FOREIGN`] are held: one that has not qualified goes first,
    /// the one heard longest ago among them, so that a flood of Announces
    /// each from a new identity (one each, never qualifying) cannot push
    /// out a qualified leader ready to take over. Only if every record has
    /// qualified does the one heard longest ago go. Without
    /// [`Follower::set_keeps_records`] nothing goes (9.5.3 b); says whether
    /// there is room.
    fn make_room(&mut self) -> bool {
        if self.foreign.len() < MAX_FOREIGN {
            return true;
        }
        if !self.keeps_records {
            return false;
        }
        let victim = (0..self.foreign.len())
            .min_by_key(|&i| (self.foreign[i].qualified(), self.foreign[i].last_ns()));
        if let Some(victim) = victim {
            self.foreign.remove(victim);
        }
        true
    }

    /// Records an Announce from a clock not followed, and says whether that
    /// clock has now qualified.
    fn qualify(&mut self, header: &Header, announce: Announce, now_ns: i64) -> bool {
        let source = header.source;
        let stated_log = self.counted_log(header.log_interval);
        // Not kept beyond its window, a record of a clock gone quiet takes
        // no room in the list: it counts no Announce any more (9.3.2.4.3).
        let keeps = self.keeps_records;
        self.foreign.retain(|f| {
            let kept_ns = if keeps { RECORD_KEPT_NS } else { f.window_ns };
            now_ns.saturating_sub(f.last_ns()) <= kept_ns
        });
        let index = match self.foreign.iter().position(|f| f.port == source) {
            Some(index) => index,
            None => {
                if !self.make_room() {
                    return false;
                }
                self.foreign.push(Foreign {
                    port: source,
                    announce,
                    flags: header.flags,
                    arrivals: VecDeque::new(),
                    sequences: VecDeque::new(),
                    window_ns: MIN_FOREIGN_WINDOW_NS,
                    timeout_ns: MIN_RECEIPT_TIMEOUT_NS,
                    gaps: Gaps::default(),
                    stated_log,
                    dropped: false,
                });
                self.foreign.len() - 1
            }
        };
        let window = self.window_profile();
        let record = &mut self.foreign[index];
        // The gap being judged cannot size its own window, but the gap
        // before it can: so a leader that announces less often than it
        // says qualifies on its third Announce.
        let window_ns = (FOREIGN_LEADER_WINDOW
            * announce_interval_ns(window, stated_log, record.gaps.largest()))
        .max(window.min_foreign_window_ns());
        // The same Announce again (a copy by another path, a replay) is not
        // a second one: qualifying counts distinct sequenceIds (9.3.2.5).
        let again = record
            .arrivals
            .iter()
            .zip(&record.sequences)
            .any(|(&at, &sequence)| {
                sequence == Some(header.sequence_id) && now_ns.saturating_sub(at) <= window_ns
            });
        if again {
            return record.qualified();
        }
        if let Some(&last) = record.arrivals.back() {
            if !record.dropped || record.gaps.0.len() < GAPS_TO_TRUST {
                record.gaps.push(now_ns.saturating_sub(last));
            }
        }
        record.dropped = false;
        record.timeout_ns = record
            .gaps
            .timeout_ns(self.profile, self.receipt_timeout, stated_log);
        record.announce = announce;
        record.flags = header.flags;
        record.stated_log = stated_log;
        record.window_ns = window_ns;
        record.arrivals.push_back(now_ns);
        record.sequences.push_back(Some(header.sequence_id));
        while record
            .arrivals
            .front()
            .is_some_and(|&t| now_ns - t > record.window_ns)
        {
            record.arrivals.pop_front();
            record.sequences.pop_front();
        }
        while record.arrivals.len() > FOREIGN_LEADER_THRESHOLD {
            record.arrivals.pop_front();
            record.sequences.pop_front();
        }
        record.arrivals.len() >= FOREIGN_LEADER_THRESHOLD
    }

    /// A Sync or Follow_Up of the leader waiting to take over: its first
    /// Sync measured (with its Follow_Up, if two-step) makes it the leader
    /// followed, measured afresh from that Sync.
    fn handle_candidate(&mut self, header: &Header, message: Message, rx_ns: i64) {
        if self.by_address.as_ref().is_some_and(|b| b.holds_candidate) {
            if let (Some((candidate, pending)), Message::Sync { .. }) =
                (self.candidate.as_mut(), message)
            {
                candidate.sync.stated_log = Some(header.log_interval);
                candidate.sync.measured(rx_ns);
                *pending = None;
            }
            return;
        }
        // A two-step Sync whose Follow_Up was read first is complete.
        if matches!(message, Message::Sync { .. }) && header.two_step() {
            if let Some(origin) =
                self.take_early_follow_up(header.source, header.sequence_id, rx_ns)
            {
                let Some((candidate, _)) = self.candidate.take() else {
                    return;
                };
                self.reset_measurements();
                self.leader = Some(candidate);
                if let Some(leader) = self.leader.as_mut() {
                    leader.sync.stated_log = Some(header.log_interval);
                }
                self.add_sample(origin.saturating_add(header.correction_ns()), rx_ns);
                return;
            }
        }
        let Some((candidate, pending)) = self.candidate.as_mut() else {
            return;
        };
        let origin = match message {
            Message::Sync { origin_ns } => {
                candidate.sync.stated_log = Some(header.log_interval);
                if header.two_step() {
                    *pending = Some(PendingSync {
                        sequence: header.sequence_id,
                        rx_ns,
                        correction_ns: header.correction_ns(),
                        copy: false,
                    });
                    return;
                }
                (origin_ns.saturating_add(header.correction_ns()), rx_ns)
            }
            Message::FollowUp { precise_origin_ns } => match *pending {
                Some(sync) if sync.sequence == header.sequence_id => (
                    precise_origin_ns
                        .saturating_add(sync.correction_ns)
                        .saturating_add(header.correction_ns()),
                    sync.rx_ns,
                ),
                _ => {
                    self.keep_early_follow_up(header, precise_origin_ns, rx_ns);
                    return;
                }
            },
            _ => return,
        };
        let (candidate, _) = self.candidate.take().expect("checked above");
        self.reset_measurements();
        self.leader = Some(candidate);
        self.add_sample(origin.0, origin.1);
    }

    /// Whether the leader followed is healthy at `now_ns`: its Syncs are
    /// measured and none is overdue. A better leader that qualifies then
    /// waits for its own first Sync before it is followed.
    fn healthy(&self, now_ns: i64) -> bool {
        self.leader.as_ref().is_some_and(|m| {
            m.sync.measured
                && !m.sync.silent
                && now_ns <= m.sync.last_ns.saturating_add(m.sync.timeout_ns())
        })
    }

    /// Follows the leader waiting to take over, if there is one, else
    /// [`Follower::best_foreign`]: when the leader followed is left.
    fn follow_next(&mut self, now_ns: i64) {
        match self.candidate.take() {
            Some((candidate, _)) => self.leader = Some(candidate),
            None => self.follow_best_foreign(now_ns),
        }
    }

    fn handle_announce(&mut self, header: &Header, announce: Announce, now_ns: i64) {
        if announce.steps_removed >= MAX_STEPS_REMOVED || self.barred(header.source, now_ns) {
            return;
        }
        let stated_log = self.counted_log(header.log_interval);
        if let Some((candidate, _)) = self
            .candidate
            .as_mut()
            .filter(|(c, _)| c.port == header.source)
        {
            candidate
                .gaps
                .push(now_ns.saturating_sub(candidate.last_seen_ns));
            let held = candidate.gaps.timeout_ns(
                self.profile,
                self.receipt_timeout,
                candidate.interval.log,
            );
            candidate
                .interval
                .stated(self.profile, stated_log, now_ns, held);
            let log = candidate.interval.log;
            candidate.timeout_ns =
                candidate
                    .gaps
                    .timeout_ns(self.profile, self.receipt_timeout, log);
            let gaps = candidate.gaps.clone();
            let extra = self.receipt_extra_ns(log, &gaps);
            let Some((candidate, _)) = self.candidate.as_mut() else {
                return;
            };
            candidate.receipt_extra_ns = extra;
            candidate.announce = announce;
            candidate.flags = header.flags;
            candidate.last_seen_ns = now_ns;
            candidate.sync.announced(now_ns);
            return;
        }
        let current = self
            .leader
            .as_ref()
            .is_some_and(|m| m.port == header.source);
        if !current {
            // Counted even when no better than the leader followed, so that
            // if that leader goes, this one is ready to take its place.
            let qualified = self.qualify(header, announce, now_ns);
            let receiver = self.identity;
            let is_better = self.leader.as_ref().is_none_or(|m| {
                better((&announce, header.source), (&m.announce, m.port), receiver)
            });
            if !is_better {
                if qualified && !self.keeps_records {
                    // Weighed, and not chosen (9.3.2.3 b).
                    self.foreign.retain(|f| f.port != header.source);
                }
                return;
            }
            // A clock must qualify before it is followed, the first leader
            // too (IEEE 1588-2019 9.3.2.5: only qualified Announces enter
            // the comparison), under every profile: so that a better
            // identity heard once, as from a sender that changes its
            // identity at each Announce, unseats nobody. Up to
            // 0.1.0-beta.5 the AES67 mode followed the first Announce heard
            // when no leader was followed, for lock time.
            if !qualified {
                return;
            }
            // What the record measured carries over; with only this one
            // Announce heard, its stated interval is all there is.
            let record = self.foreign.iter().find(|f| f.port == header.source);
            let gaps = record.map(|f| f.gaps.clone()).unwrap_or_default();
            let interval = self.held_interval(header.log_interval, now_ns);
            let timeout_ns = gaps.timeout_ns(self.profile, self.receipt_timeout, interval.log);
            let receipt_extra_ns = self.receipt_extra_ns(interval.log, &gaps);
            let next = Leader {
                port: header.source,
                announce,
                flags: header.flags,
                last_seen_ns: now_ns,
                timeout_ns,
                interval,
                receipt_extra_ns,
                gaps,
                sync: SyncWatch::new(now_ns),
                watch: ContestWatch::default(),
                named: None,
            };
            // Make before break: while the leader followed is healthy, the
            // better one waits for its first Sync, the lock kept meanwhile
            // (only one waits: the best).
            if self.needs_sync && self.healthy(now_ns) {
                let best_waiting = self.candidate.as_ref().is_none_or(|(c, _)| {
                    better((&announce, header.source), (&c.announce, c.port), receiver)
                });
                if best_waiting || !self.keeps_records {
                    self.foreign.retain(|f| f.port != header.source);
                }
                if best_waiting {
                    self.candidate = Some((next, None));
                }
                return;
            }
            self.foreign.retain(|f| f.port != header.source);
            self.candidate = None;
            self.reset_measurements();
            self.leader = Some(next);
            return;
        }
        let Some(leader) = self.leader.as_mut() else {
            return;
        };
        leader.gaps.push(now_ns.saturating_sub(leader.last_seen_ns));
        let held = leader
            .gaps
            .timeout_ns(self.profile, self.receipt_timeout, leader.interval.log);
        leader
            .interval
            .stated(self.profile, stated_log, now_ns, held);
        let log = leader.interval.log;
        leader.timeout_ns = leader
            .gaps
            .timeout_ns(self.profile, self.receipt_timeout, log);
        let gaps = leader.gaps.clone();
        let extra = self.receipt_extra_ns(log, &gaps);
        let Some(leader) = self.leader.as_mut() else {
            return;
        };
        leader.receipt_extra_ns = extra;
        leader.last_seen_ns = now_ns;
        leader.sync.announced(now_ns);
        if announce.grandmaster == leader.announce.grandmaster {
            leader.named = None;
            leader.announce = announce;
            leader.flags = header.flags;
            return;
        }
        // Another grandmaster named: taken (with the rest of the Announce)
        // once named twice in a row, and at most once in
        // GRANDMASTER_CHANGE_NS; until then the Announces naming it wait.
        let count = match leader.named {
            Some((named, count)) if named == announce.grandmaster => count + 1,
            _ => 1,
        };
        leader.named = Some((announce.grandmaster, count));
        let spaced = self
            .grandmaster_taken_at
            .is_none_or(|at| now_ns.saturating_sub(at) >= GRANDMASTER_CHANGE_NS);
        if count >= GRANDMASTER_NAMED && spaced {
            leader.named = None;
            leader.announce = announce;
            leader.flags = header.flags;
            self.grandmaster_taken_at = Some(now_ns);
        }
    }

    /// After the machine slept: everything measured is on a local clock
    /// that stopped, so it goes; the leader is kept, and measured afresh,
    /// its Syncs waited for as if it had just been followed at `now_ns`.
    pub(crate) fn resumed(&mut self, now_ns: i64) {
        self.reset_measurements();
        if let Some(leader) = self.leader.as_mut() {
            leader.sync = SyncWatch::new(now_ns);
        }
        if let Some((candidate, pending)) = self.candidate.as_mut() {
            candidate.sync = SyncWatch::new(now_ns);
            *pending = None;
        }
    }

    /// Whether `port` is barred at `now_ns` for sending no Sync (see
    /// [`FIRST_BAR_NS`]): its Announces are not heard.
    pub(crate) fn barred(&self, port: PortIdentity, now_ns: i64) -> bool {
        self.barred
            .iter()
            .any(|bar| bar.port == port && now_ns < bar.until_ns)
    }

    /// The leader last found sending no Sync ([`SYNC_RECEIPT_TIMEOUT`]),
    /// and whether it was barred, once.
    pub(crate) fn take_no_sync(&mut self) -> Option<NoSync> {
        self.no_sync.take()
    }

    /// Bars `port` from `now_ns`, and gives for how long: [`FIRST_BAR_NS`],
    /// or twice its last bar (at most [`MAX_BAR_NS`]) if that ended less
    /// than [`BAR_MEMORY_NS`] ago.
    fn bar(&mut self, port: PortIdentity, now_ns: i64) -> i64 {
        self.barred
            .retain(|bar| now_ns < bar.until_ns.saturating_add(BAR_MEMORY_NS));
        let length_ns = match self.barred.iter().position(|bar| bar.port == port) {
            Some(index) => {
                let last = self.barred.swap_remove(index);
                last.length_ns.saturating_mul(2).min(MAX_BAR_NS)
            }
            None => FIRST_BAR_NS,
        };
        if self.barred.len() >= MAX_BARRED {
            let soonest = (0..self.barred.len()).min_by_key(|&i| self.barred[i].until_ns);
            if let Some(soonest) = soonest {
                self.barred.swap_remove(soonest);
            }
        }
        self.barred.push(Bar {
            port,
            until_ns: now_ns.saturating_add(length_ns),
            length_ns,
        });
        self.foreign.retain(|f| f.port != port);
        length_ns
    }

    /// Stops following the leader without counting it lost, for a clock
    /// that takes the role over from it, carrying its time on.
    pub(crate) fn forget_leader(&mut self) {
        self.leader = None;
        self.candidate = None;
        self.reset_measurements();
    }

    /// Keeps a Follow_Up read before its Sync (see [`EARLY_FOLLOW_UPS`]),
    /// dropping those kept past [`EARLY_FOLLOW_UP_NS`] and, when full, the
    /// oldest.
    fn keep_early_follow_up(&mut self, header: &Header, precise_origin_ns: i64, read_ns: i64) {
        self.early_follow_ups
            .retain(|e| read_ns.saturating_sub(e.read_ns) <= EARLY_FOLLOW_UP_NS);
        if self.early_follow_ups.len() >= EARLY_FOLLOW_UPS {
            self.early_follow_ups.pop_front();
        }
        self.early_follow_ups.push_back(EarlyFollowUp {
            source: header.source,
            sequence: header.sequence_id,
            origin_ns: precise_origin_ns.saturating_add(header.correction_ns()),
            read_ns,
        });
    }

    /// The time given by a Follow_Up from `source` with `sequence` read
    /// before its Sync, read at `now_ns`, if one is kept and not stale.
    fn take_early_follow_up(
        &mut self,
        source: PortIdentity,
        sequence: u16,
        now_ns: i64,
    ) -> Option<i64> {
        self.early_follow_ups
            .retain(|e| now_ns.saturating_sub(e.read_ns) <= EARLY_FOLLOW_UP_NS);
        let index = self
            .early_follow_ups
            .iter()
            .position(|e| e.source == source && e.sequence == sequence)?;
        let origin_ns = self.early_follow_ups.remove(index).map(|e| e.origin_ns);
        self.forget_early_follow_ups(source);
        origin_ns
    }

    /// Drops what is kept of `source`'s Follow_Ups once one of its Syncs
    /// pairs, so that one leader's cannot push out another's (a leader
    /// waiting to take over) while both send.
    fn forget_early_follow_ups(&mut self, source: PortIdentity) {
        self.early_follow_ups.retain(|e| e.source != source);
    }

    fn reset_measurements(&mut self) {
        self.pending_syncs.clear();
        self.early_follow_ups.clear();
        self.pending_delay = None;
        self.samples.clear();
        self.sums = Sums::default();
        self.fit = None;
        self.step_strikes = 0;
        self.forget_delay();
        self.astray.clear();
        self.glide = None;
        self.way.clear();
        self.steady_ns = 0.0;
        self.way_off = false;
        self.way_over = None;
        self.way_doubted = false;
        if let Some(by_address) = &mut self.by_address {
            by_address.too_long = 0;
            by_address.syncs.clear();
            by_address.exchanges.clear();
        }
        // A leader followed afresh states its own interval.
        self.delay_interval_ns = DELAY_REQ_START_NS;
        self.agreed_at = None;
        self.ever_agreed = false;
        self.unlocked_samples = 0;
        self.residuals.clear();
        self.last_offset_ns = None;
        self.window_fill = 0;
        self.window_far = 0;
        self.window_above = 0;
        self.window_below = 0;
        self.window_offs.clear();
        self.narrow_windows = 0;
        self.far_windows = 0;
    }

    /// The grandmaster followed and how far off the fit (nanoseconds) the
    /// measurement was that showed its lock false (see [`LOCK_TRIAL_NS`]),
    /// once.
    pub(crate) fn take_failed_lock(&mut self) -> Option<(ClockIdentity, i64)> {
        let off_ns = self.failed_lock.take()?;
        let grandmaster = self.leader.as_ref()?.announce.grandmaster;
        Some((grandmaster, off_ns))
    }

    /// The residuals from the fit of the last [`LOCK_SAMPLES`]
    /// measurements, oldest first, and their median; `None` while fewer
    /// are held.
    fn residuals(&self) -> Option<(Vec<i64>, i64)> {
        let fit = self.fit.as_ref()?;
        let n = self.samples.len();
        if n < LOCK_SAMPLES {
            return None;
        }
        let residuals: Vec<i64> = self
            .samples
            .range(n - LOCK_SAMPLES..)
            .map(|&(x, y)| y.saturating_sub(fit.at(x)))
            .collect();
        let mut sorted = residuals.clone();
        sorted.sort_unstable();
        let median = sorted[LOCK_SAMPLES / 2];
        Some((residuals, median))
    }

    /// The bound a lock would be claimed with now (see
    /// [`NARROW_BOUND_SAMPLES`]).
    fn bound_now(&self, residuals: &[i64], median: i64) -> i64 {
        if self.unlocked_samples < NARROW_BOUND_SAMPLES {
            return LOCK_BOUND_NS;
        }
        let mean_square = residuals
            .iter()
            .map(|&r| ((r - median) as f64).powi(2))
            .sum::<f64>()
            / residuals.len() as f64;
        ((WIDE_BOUND_SCATTERS * mean_square.sqrt()) as i64).clamp(LOCK_BOUND_NS, MAX_LOCK_BOUND_NS)
    }

    /// While locked, counts a measurement `off_ns` from the fit into the
    /// current window of [`LOCK_SAMPLES`], and withdraws the lock when more
    /// than half of [`WITHDRAW_WINDOWS`] windows in a row lay beyond its
    /// bound. Gives whether this one did, and the lock still stands.
    fn judge_window(&mut self, signed_off_ns: i64) -> bool {
        let far = signed_off_ns.saturating_abs() > self.lock_bound_ns;
        self.window_fill += 1;
        self.window_far += usize::from(far);
        self.window_above += usize::from(far && signed_off_ns > 0);
        self.window_below += usize::from(far && signed_off_ns < 0);
        self.window_offs.push(signed_off_ns);
        if self.window_fill >= LOCK_SAMPLES {
            // All beyond the bound on one side, and agreeing with each other
            // within it, is a step of the leader's time, not noise (a burst
            // of delay is one-sided too, but jittery): one window is enough.
            let spread = self.window_offs.iter().max().copied().unwrap_or(0)
                - self.window_offs.iter().min().copied().unwrap_or(0);
            let stepped = (self.window_above == LOCK_SAMPLES || self.window_below == LOCK_SAMPLES)
                && spread <= self.lock_bound_ns;
            let mostly_far = self.window_far * 2 > LOCK_SAMPLES;
            if mostly_far {
                self.far_windows += 1;
            } else {
                self.far_windows = 0;
                self.retune_bound();
            }
            self.window_fill = 0;
            self.window_far = 0;
            self.window_above = 0;
            self.window_below = 0;
            self.window_offs.clear();
            if stepped || self.far_windows >= WITHDRAW_WINDOWS {
                self.agreed_at = None;
                self.unlocked_samples = 0;
                self.far_windows = 0;
                self.astray.clear();
                self.glide = None;
                self.doubt_delay(false);
                // Measured from here on as when locking; this one too.
                return false;
            }
        }
        far
    }

    /// At the end of a window not mostly beyond the bound: the bound
    /// follows that window's scatter as at the lock, but by at most a
    /// factor of two, so one quiet or one noisy window does not swing it.
    fn retune_bound(&mut self) {
        let mut sorted = self.window_offs.clone();
        sorted.sort_unstable();
        let median = sorted[sorted.len() / 2];
        let mean_square = sorted
            .iter()
            .map(|&r| ((r - median) as f64).powi(2))
            .sum::<f64>()
            / sorted.len() as f64;
        let wanted = ((WIDE_BOUND_SCATTERS * mean_square.sqrt()) as i64)
            .clamp(LOCK_BOUND_NS, MAX_LOCK_BOUND_NS);
        // Widening is at once; narrowing waits for a second quiet window in
        // a row, so one quiet window before a burst does not halve it.
        self.narrow_windows = if wanted < self.lock_bound_ns {
            self.narrow_windows + 1
        } else {
            0
        };
        if wanted < self.lock_bound_ns && self.narrow_windows < 2 {
            return;
        }
        self.lock_bound_ns = wanted
            .clamp(self.lock_bound_ns / 2, self.lock_bound_ns.saturating_mul(2))
            .clamp(LOCK_BOUND_NS, MAX_LOCK_BOUND_NS);
    }

    /// After a measurement at `rx_ns`: claims the lock, or withdraws it
    /// (see [`LOCK_AGREEING`] and [`WITHDRAW_WINDOWS`]).
    fn judge_agreement(&mut self, rx_ns: i64) {
        if self.agreed_at.is_none() {
            self.unlocked_samples = self.unlocked_samples.saturating_add(1);
        }
        let Some((residuals, median)) = self.residuals() else {
            // Too few measurements: as good as a fresh start.
            self.agreed_at = None;
            self.ever_agreed = false;
            return;
        };
        if self.agreed_at.is_some() {
            return;
        }
        // Judged on measurements made since the lock was lost or never had.
        if self.unlocked_samples < LOCK_SAMPLES as u32 {
            return;
        }
        let bound = self.bound_now(&residuals, median);
        let near = |r: i64| r.saturating_sub(median).saturating_abs() <= bound;
        if residuals.iter().filter(|&&r| near(r)).count() < LOCK_AGREEING {
            return;
        }
        // Those that disagree with the window's agreeing measurements are
        // dropped. Before the first lock since a fresh start, so is
        // everything before the window (a measurement queued over a sleep,
        // a leader settling), and the path delay is measured afresh
        // against what is kept. A relock after a withdrawal keeps the
        // older measurements that agree, drift and path delay with them.
        let fresh = !self.ever_agreed;
        let window_start = self.samples.len() - LOCK_SAMPLES;
        let fit = self.fit.expect("residuals need a fit");
        if let Some(doubt) = self.by_address.as_mut().and_then(|b| b.doubted.as_mut()) {
            doubt.window_ns = self.samples[window_start].0;
        }
        let mut index = 0;
        self.samples.retain(|&(x, y)| {
            let keep = (index >= window_start || !fresh) && near(y.saturating_sub(fit.at(x)));
            index += 1;
            keep
        });
        self.sums = Sums::of(self.samples.iter());
        self.fit = Some(self.compute_fit());
        if fresh {
            self.forget_delay();
            self.next_delay_req_ns = self.next_delay_req_ns.min(rx_ns);
        } else if self.delay_doubted() {
            // Only what is asked from here on tells of the way as it is.
            self.pending_delay = None;
            self.next_delay_req_ns = self.next_delay_req_ns.min(rx_ns);
        }
        self.agreed_at = Some(rx_ns);
        self.ever_agreed = true;
        self.lock_bound_ns = bound;
        self.window_fill = 0;
        self.window_far = 0;
        self.window_above = 0;
        self.window_below = 0;
        self.window_offs.clear();
        self.narrow_windows = 0;
        self.far_windows = 0;
    }

    /// A measurement of the leader followed, about to be made at `at` (a
    /// one-step Sync, or a two-step one paired with its Follow_Up): whether
    /// to make it. At most [`MAX_SYNCS_PER_SECOND`] are, and as many exact
    /// copies; the rest are dropped and counted. Every Sync has already
    /// been watched for another host sending as the leader
    /// ([`ContestWatch`]), whether or not it is measured.
    fn sync_admitted(&mut self, copy: bool, at: i64) -> bool {
        let bucket = if copy {
            &mut self.copy_bucket
        } else {
            &mut self.sync_bucket
        };
        if !bucket.take(at) {
            self.syncs_refused += 1;
            return false;
        }
        if copy {
            self.duplicate_syncs += 1;
        }
        true
    }

    /// Holds a two-step Sync for its Follow_Up: at most [`PENDING_SYNCS`],
    /// the oldest giving way, and none older than [`EARLY_FOLLOW_UP_NS`].
    fn keep_pending_sync(&mut self, sync: PendingSync) {
        self.pending_syncs
            .retain(|p| sync.rx_ns.saturating_sub(p.rx_ns) <= EARLY_FOLLOW_UP_NS);
        if self.pending_syncs.len() >= PENDING_SYNCS {
            self.pending_syncs.pop_front();
        }
        self.pending_syncs.push_back(sync);
    }

    /// The held two-step Sync numbered `sequence` (the oldest so numbered),
    /// for a Follow_Up read at `now_ns`.
    fn take_pending_sync(&mut self, sequence: u16, now_ns: i64) -> Option<PendingSync> {
        self.pending_syncs
            .retain(|p| now_ns.saturating_sub(p.rx_ns) <= EARLY_FOLLOW_UP_NS);
        let index = self
            .pending_syncs
            .iter()
            .position(|p| p.sequence == sequence)?;
        self.pending_syncs.remove(index)
    }

    /// Notes a Sync or Follow_Up of the leader followed for
    /// [`ContestWatch`], and counts each time the leader becomes contested,
    /// said at most once in [`CONTEST_SAID_NS`].
    fn watch(&mut self, header: &Header, origin_ns: i64, at: i64) -> Arrival {
        let Some(leader) = self.leader.as_mut() else {
            return Arrival::New;
        };
        // The content: what an exact copy repeats and another sender's
        // message would not.
        let content = (origin_ns as u64)
            ^ (header.correction_ns() as u64).rotate_left(21)
            ^ u64::from(header.flags).rotate_left(42)
            ^ u64::from(header.log_interval as u8).rotate_left(58);
        let heard = leader
            .watch
            .hear(header.message_type, header.sequence_id, content, at);
        let contested = leader.watch.contested(at);
        let port = leader.port;
        if contested && !self.was_contested {
            self.contested_count += 1;
            let quiet = self
                .contested_said_at
                .is_none_or(|then| at.saturating_sub(then) >= CONTEST_SAID_NS);
            if quiet {
                self.contested_said = Some(port);
                self.contested_said_at = Some(at);
            }
        }
        self.was_contested = contested;
        heard
    }

    /// Records a Sync that left the leader at `origin_ns` (PTP time) and
    /// arrived at `rx_ns` (local time).
    fn add_sample(&mut self, origin_ns: i64, rx_ns: i64) {
        self.last_measurement = Some((rx_ns, origin_ns));
        if let Some(leader) = self.leader.as_mut() {
            leader.sync.measured(rx_ns);
        }
        let y = origin_ns.saturating_sub(rx_ns);
        if let Some(by_address) = &mut self.by_address {
            by_address.syncs.push_back((rx_ns, y));
            if by_address.syncs.len() > LOCK_SAMPLES {
                by_address.syncs.pop_front();
            }
        }
        if let Some(fit) = &self.fit {
            let off_ns = y.saturating_sub(fit.at(rx_ns));
            let scatter_ns = fit.rms_ns;
            // Every Sync taken while locked counts towards this clock's
            // steadiness, those the fit is about to refuse too.
            if self.locked() {
                self.residuals.add(rx_ns, y, off_ns);
            }
            let on_trial = self
                .agreed_at
                .is_some_and(|at| rx_ns.saturating_sub(at) <= LOCK_TRIAL_NS);
            if off_ns.saturating_abs() > STEP_NS && (self.agreed_at.is_none() || on_trial) {
                // Not yet locked, or only just: the fit starts again from
                // the second such measurement in a row. A lock claimed
                // this lately was a false one, and is said so.
                self.step_strikes += 1;
                if self.step_strikes < FALSE_LOCK_STRIKES {
                    return;
                }
                if on_trial && self.locked() {
                    self.failed_lock = Some(off_ns);
                }
                self.reset_measurements();
            } else if off_ns.saturating_abs() > STEP_NS {
                self.step_strikes += 1;
                if self.step_strikes < STEP_STRIKES {
                    return;
                }
                // The leader's time really moved: start again from here.
                self.reset_measurements();
            } else {
                self.step_strikes = 0;
            }
            if self.agreed_at.is_some() {
                self.astray.hear(rx_ns, off_ns, scatter_ns);
            }
            let usual_ns = self.astray.usual_ns();
            self.way.sync(rx_ns, y, usual_ns, self.delay_ns);
            if self.agreed_at.is_some() && self.judge_window(off_ns) {
                // Beyond the lock's bound: counted towards withdrawing it,
                // not let pull the time given.
                self.sync_count += 1;
                return;
            }
        }
        self.sync_count += 1;
        self.samples.push_back((rx_ns, y));
        self.sums.add((rx_ns, y));
        // Summed from a reference over a minute old: summed afresh from
        // the oldest held (a pass every minute), so the sums stay small.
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
            if let Some(old) = self.samples.pop_front() {
                self.sums.remove(old);
            }
        }
        self.fit = Some(self.compute_fit());
        self.move_on(rx_ns);
        self.start_line_again(rx_ns);
        self.judge_agreement(rx_ns);
        self.judge_way();
        if let Some(fit) = &self.fit {
            self.last_offset_ns = Some(y.saturating_sub(fit.at(rx_ns)));
        }
    }

    /// The receive-path variance (IEEE 1588-2019 7.6.3.2, s², at τ = 1 s)
    /// of this machine's clock against the leader followed, measured while
    /// locked to it, outliers counted: `None` until half a minute of it is
    /// measured (see [`crate::steadiness`]; what a clock states adds its
    /// departures). Forgotten when the leader changes or its
    /// time moves.
    pub fn variance_s2(&self) -> Option<f64> {
        self.residuals.variance_s2()
    }

    /// How far the last Sync taken into the fit was from it, ns: the
    /// scatter of one measurement around the time the follower gives,
    /// mostly noise around 0. Not a servo's offset from leader, which
    /// other PTP software shows (this follower steers no clock; its fit is
    /// the time given). `None` before a fit.
    pub fn last_offset_ns(&self) -> Option<i64> {
        self.last_offset_ns
    }

    /// The least-squares line through the samples held, then again
    /// without those more than twice the scatter from it (a packet delayed
    /// in a switch or in this machine's network stack lands far from the
    /// line). The first line comes from the running sums, at no cost that
    /// grows with the window; only the second reads the samples, once.
    fn compute_fit(&self) -> Fit {
        let &(x0, y_last) = self.samples.back().expect("at least one sample");
        let span_ns = x0 - self.samples.front().map_or(x0, |&(x, _)| x);
        let with_drift = self.samples.len() >= 4 && span_ns >= DRIFT_MIN_SPAN_NS;

        let (mut slope, mut value, mut scatter) = self.sums.line(with_drift, x0, y_last);
        if scatter > 0.0 {
            // One pass: the points within twice the scatter, summed.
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
        Fit {
            x0,
            y0: y_last.saturating_add(value.round() as i64),
            drift: slope,
            rms_ns: scatter,
        }
    }

    /// The fit as it was made before the running sums (0.1.0-beta.1):
    /// passes over the samples, kept to check the sums against.
    #[cfg(test)]
    fn compute_fit_by_passes(&self) -> Fit {
        let &(x0, y_base) = self.samples.back().expect("at least one sample");
        let points: Vec<(f64, f64)> = self
            .samples
            .iter()
            .map(|&(x, y)| ((x - x0) as f64, y.saturating_sub(y_base) as f64))
            .collect();
        let span_ns = x0 - self.samples.front().map_or(x0, |&(x, _)| x);
        let with_drift = points.len() >= 4 && span_ns >= DRIFT_MIN_SPAN_NS;

        let line = |points: &[(f64, f64)]| -> (f64, f64) {
            let n = points.len() as f64;
            let mean_x = points.iter().map(|p| p.0).sum::<f64>() / n;
            let mean_y = points.iter().map(|p| p.1).sum::<f64>() / n;
            let sxx: f64 = points.iter().map(|p| (p.0 - mean_x).powi(2)).sum();
            let sxy: f64 = points.iter().map(|p| (p.0 - mean_x) * (p.1 - mean_y)).sum();
            let slope = if with_drift && sxx > 0.0 {
                (sxy / sxx).clamp(-DRIFT_LIMIT, DRIFT_LIMIT)
            } else {
                0.0
            };
            (slope, mean_y - slope * mean_x)
        };
        let rms = |points: &[(f64, f64)], (slope, intercept): (f64, f64)| -> f64 {
            let sum: f64 = points
                .iter()
                .map(|p| (p.1 - (intercept + slope * p.0)).powi(2))
                .sum();
            (sum / points.len() as f64).sqrt()
        };

        let mut fitted = line(&points);
        let mut scatter = rms(&points, fitted);
        // Fit again without the stragglers: a packet delayed in a switch or
        // in this machine's network stack lands far from the line.
        if scatter > 0.0 {
            let (slope, intercept) = fitted;
            let kept: Vec<(f64, f64)> = points
                .iter()
                .copied()
                .filter(|p| (p.1 - (intercept + slope * p.0)).abs() <= 2.0 * scatter)
                .collect();
            if kept.len() >= 4 && kept.len() < points.len() {
                fitted = line(&kept);
                scatter = rms(&kept, fitted);
            }
        }
        Fit {
            x0,
            y0: y_base.saturating_add(fitted.1.round() as i64),
            drift: fitted.0,
            rms_ns: scatter,
        }
    }

    /// Records a delay exchange: our request left at `tx_ns` (local time)
    /// and reached the leader at `receive_ns` (PTP time).
    fn add_delay(&mut self, receive_ns: i64, tx_ns: i64) {
        let Some(fit) = self.fit.filter(|_| self.agreed_at.is_some()) else {
            return;
        };
        let outward_ns = receive_ns.saturating_sub(tx_ns);
        self.way.delay_req(tx_ns, outward_ns, self.stamp_ns);
        if self.by_address.is_some() {
            self.exchanged(&fit, outward_ns, tx_ns);
            return;
        }
        // The fit reads (true offset − delay), and the request measures
        // (true offset + delay), so the difference is twice the delay.
        let delay = outward_ns.saturating_sub(fit.at(tx_ns)) / 2;
        if let Some(held) = self.delay_ns {
            self.astray.hear_delay(delay.saturating_sub(held));
        }
        if self.note_delay(delay) {
            self.take_delay(tx_ns, delay, self.stamp_ns);
        }
    }

    /// When the leader's clock has moved: a line through the Syncs since then
    /// only, and the time on its way there.
    fn start_line_again(&mut self, now_ns: i64) {
        #[cfg(test)]
        if self.as_before {
            return;
        }
        let Some(from_ns) = self.astray.start_again_ns() else {
            return;
        };
        // Only an exchange as quick as ever tells it from a way that changed.
        if !self.way.quick_since(from_ns) {
            return;
        }
        let since = self.samples.iter().filter(|&&(x, _)| x >= from_ns).count();
        if since < LOCK_SAMPLES || since == self.samples.len() || self.agreed_at.is_none() {
            return;
        }
        // It moved after the Sync before those, or as that came.
        let earlier = self.samples.iter().rev().find(|&&(x, _)| x < from_ns);
        let moved_ns = earlier.map_or(from_ns, |&(x, _)| x);
        let was = self
            .fit
            .map(|fit| fit.at(now_ns).saturating_add(self.delay_ns.unwrap_or(0)));
        let whole = (self.samples.clone(), self.sums);
        self.samples.retain(|&(x, _)| x >= from_ns);
        self.sums = Sums::of(self.samples.iter());
        let fit = self.compute_fit();
        if !self.astray.as_good(fit.rms_ns) {
            (self.samples, self.sums) = whole;
            return;
        }
        self.fit = Some(fit);
        // Measured against the line that was off, the path delays since are off
        // by half of that. More than that they are not: then it is those before
        // that are not right.
        let off_ns = self.astray.last_off_ns().saturating_abs();
        self.astray.started_again();
        let before = |&(at_ns, ..): &(i64, i64, i64)| at_ns < moved_ns;
        let kept = &mut self.delays.kept;
        let least = kept
            .iter()
            .filter(|d| before(d))
            .min_by_key(|&&(_, delay, more)| delay.saturating_add(more))
            .map(|&(_, delay, _)| delay.max(0));
        let held = self.delay_ns.unwrap_or(0);
        if let Some(least) = least.filter(|least| least.saturating_sub(held) <= off_ns) {
            kept.retain(before);
            self.delay_ns = Some(least);
        }
        let by_ns = was.map_or(0, |was| {
            was.saturating_sub(fit.at(now_ns))
                .saturating_sub(self.delay_ns.unwrap_or(0))
        });
        let left_ns = self.glide.map_or(0.0, |glide| glide.left_ns) + by_ns as f64;
        self.glide = Some(Glide {
            left_ns,
            at_ns: now_ns,
        });
    }

    /// A correction under way goes on; called at every poll.
    fn move_on(&mut self, now_ns: i64) {
        if let Some(glide) = &mut self.glide {
            glide.move_on(now_ns);
            if glide.left_ns == 0.0 {
                self.glide = None;
            }
        }
    }

    fn left_ns(&self) -> f64 {
        self.glide.map_or(0.0, |glide| glide.left_ns)
    }

    /// Notes a path delay as it was measured: whether it is one to use.
    fn note_delay(&mut self, delay: i64) -> bool {
        if !(-LOCK_BOUND_NS..=MAX_PATH_DELAY_NS).contains(&delay) {
            self.delay_resps_refused += 1;
            self.refused_delay_ns = Some(delay);
            return false;
        }
        self.last_path_delay_ns = Some(delay);
        self.refused_delay_ns = None;
        if delay < 0 {
            self.negative_path_delays += 1;
        }
        true
    }

    /// By address: what an exchange says of the way. `delay` is the path
    /// delay that makes the time given right by it, and `way` how long the way
    /// was, where that is one to use: the two are apart while the time given
    /// has not followed a change yet. It is taken, unless the one held is in
    /// doubt; one over a way too long counts too, so that a way that has become
    /// so is not taken for the short one it was.
    fn judge_delay(&mut self, tx_ns: i64, delay: i64, usable: bool, too_long: bool) {
        let alike_ns = self.track_ns();
        let Some(by_address) = &mut self.by_address else {
            return;
        };
        if usable {
            // The first after a way that was too long is measured against
            // Syncs that may not have shown the change yet.
            let after_long = by_address.too_long > 0 && self.delay_ns.is_none();
            if after_long && by_address.doubted.is_none() {
                by_address.doubted = Some(Doubt {
                    shorter: true,
                    ..Doubt::default()
                });
            }
            by_address.too_long = 0;
        } else if too_long {
            by_address.too_long = by_address.too_long.saturating_add(1);
        }
        let long_in_a_row = by_address.too_long;
        let held = self.delay_reference;
        let bound = self.lock_bound_ns;
        let agrees = |delay: i64| held.is_some_and(|held| (delay - held).abs() <= bound);
        let Some(doubt) = &mut by_address.doubted else {
            if usable {
                let _ = self.delays.push(tx_ns, delay.max(0), 0);
                let smallest = self
                    .fit
                    .as_ref()
                    .and_then(|fit| shortest_way(&by_address.exchanges, fit))
                    .unwrap_or(delay.max(0));
                if held.is_none() || agrees(smallest) {
                    self.delay_ns = Some(smallest);
                    self.delay_reference = held.or(Some(smallest));
                } else {
                    // Measured against Syncs that may not have shown the
                    // change yet: it says that the way is another, not how
                    // long it is.
                    self.delays.kept.pop_back();
                    self.agreed_at = None;
                    self.unlocked_samples = 0;
                    self.far_windows = 0;
                    self.doubt_delay(held.is_some_and(|held| smallest < held));
                }
            } else if long_in_a_row as usize >= DELAY_WINDOW {
                // None of the last sixteen is one to use.
                self.forget_delay();
            }
            return;
        };
        let mut late = false;
        // The leader's time is where it was: the way has changed, and this is
        // how long it is.
        if let (true, Some(fit), Some(last)) = (usable, &self.fit, by_address.exchanges.back()) {
            let expected = expected_offset(&by_address.exchanges, tx_ns);
            let right = last.offset_ns.saturating_sub(fit.at(last.at_ns));
            if last.at_ns == tx_ns
                && expected.is_some_and(|expected| (last.offset_ns - expected).abs() <= alike_ns)
            {
                self.settle_doubt(&[(tx_ns, right)], bound);
                return;
            }
            // The Delay_Req came when it should have, so the leader's time did
            // not move: it is the Syncs that are late.
            let this_way = by_address.exchanges.iter().filter(|e| e.this_way);
            let shortest_ns = this_way.map(|e| e.way_ns).min();
            late = expected.zip(shortest_ns).is_some_and(|(expected, way_ns)| {
                (last.offset_ns - expected + last.way_ns - way_ns).abs() <= alike_ns
            });
        }
        if usable && !doubt.shorter && !late && agrees(delay.max(0)) {
            // The way is as it was: the leader's time moved, or it was noise.
            by_address.doubted = None;
            self.delay_ns = Some(self.delays.push(tx_ns, delay.max(0), 0));
            return;
        }
        doubt.since.push((tx_ns, usable.then_some(delay)));
        if doubt.since.len() < DOUBTED_DELAYS {
            return;
        }
        let since: Vec<_> = std::mem::take(&mut doubt.since)
            .into_iter()
            .filter_map(|(at, delay)| Some((at, delay?)))
            .collect();
        self.settle_doubt(&since, bound);
    }

    /// By address, in doubt and so without a lock: the path delay is the
    /// shortest of these, or none. Beyond `bound` from the one held it is that
    /// of another way, and the Syncs of the way before go: a line through both
    /// has a drift that is no clock's.
    fn settle_doubt(&mut self, delays: &[(i64, i64)], bound: i64) {
        let held = self.delay_reference;
        let window_ns = self
            .by_address
            .as_ref()
            .and_then(|b| b.doubted.as_ref())
            .map_or(0, |doubt| doubt.window_ns);
        self.start_way(delays);
        let (Some(held), Some(delay), Some(&(at_ns, _))) = (held, self.delay_ns, delays.last())
        else {
            return;
        };
        if (delay - held).abs() <= bound {
            return;
        }
        self.delay_change = Some((held, delay));
        self.delay_changed_at = Some(at_ns);
        while self.samples.len() > LOCK_SAMPLES && self.samples[0].0 < window_ns {
            self.samples.pop_front();
        }
        self.sums = Sums::of(self.samples.iter());
        let fit = self.compute_fit();
        self.fit = Some(fit);
        let exchanges = self.by_address.as_ref().map(|b| &b.exchanges);
        let delay = exchanges.and_then(|exchanges| shortest_way(exchanges, &fit));
        self.delay_ns = delay.or(self.delay_ns);
        self.delay_reference = self.delay_ns;
    }

    /// By address: these path delays (local time, delay) are those of the way
    /// as it is; none before them counts.
    fn start_way(&mut self, delays: &[(i64, i64)]) {
        self.forget_delay();
        for &(at_ns, delay) in delays {
            let smallest = self.delays.push(at_ns, delay.max(0), 0);
            self.delay_ns = Some(smallest);
            self.delay_reference = Some(smallest);
            if let Some(by_address) = &mut self.by_address {
                for exchange in &mut by_address.exchanges {
                    exchange.this_way |= exchange.at_ns == at_ns;
                }
            }
        }
    }

    /// How far from one another the offsets of two exchanges may be and say the
    /// same: [`TRACK_NS`], and more on a noisy way.
    fn track_ns(&self) -> i64 {
        (self.lock_bound_ns / 4).max(TRACK_NS)
    }

    /// By address: an exchange. `outward_ns` is the leader's time at which the
    /// Delay_Req came less the local time `tx_ns` it left at. The shortest of
    /// the Syncs about it, each taken to `tx_ns` by the drift of the fit, and it
    /// together give the length of the way and, whatever that is, the offset, if
    /// it is alike in both directions.
    fn exchanged(&mut self, fit: &Fit, outward_ns: i64, tx_ns: i64) {
        let given = self
            .delay_ns
            .filter(|_| self.locked())
            .map(|held| fit.at(tx_ns).saturating_add(held));
        let alike_ns = self.track_ns();
        let Some(by_address) = &mut self.by_address else {
            return;
        };
        let near = |&&(at, _): &&(i64, i64)| (at - tx_ns).abs() <= TRACK_SYNCS_NS;
        let then = |&(at, y): &(i64, i64)| {
            y.saturating_add((tx_ns.saturating_sub(at) as f64 * fit.drift) as i64)
        };
        let shortest = by_address.syncs.iter().filter(near).map(then).max();
        let Some(inward) = shortest.or(by_address.syncs.back().map(then)) else {
            return;
        };
        let way = outward_ns.saturating_sub(inward) / 2;
        let offset_ns = inward.saturating_add(way);
        let agreed = given.is_some_and(|given| (offset_ns - given).abs() <= alike_ns);
        let exchanges = &mut by_address.exchanges;
        if let Some(expected) = expected_offset(exchanges, tx_ns) {
            let elsewhere = (offset_ns - expected).abs() > 2 * alike_ns;
            let given_is_there = given.is_some_and(|given| (given - expected).abs() <= alike_ns);
            // Agreeing with the time given, and elsewhere than those before:
            // the leader's time moved. And where neither is where those before
            // say, and a few in a row say the same, those are of no more use.
            let last = || exchanges.iter().rev().take(LOCK_AGREEING / 2);
            let alike = last().count() == LOCK_AGREEING / 2
                && last().all(|e| (e.offset_ns - offset_ns).abs() <= alike_ns);
            if elsewhere && (agreed || alike && !given_is_there) {
                for exchange in exchanges.iter_mut() {
                    exchange.agreed = false;
                }
                if alike {
                    let first = exchanges.len() - LOCK_AGREEING / 2;
                    for (n, exchange) in exchanges.iter_mut().enumerate() {
                        exchange.agreed = n >= first;
                    }
                }
            }
        }
        exchanges.push_back(Exchange {
            at_ns: tx_ns,
            offset_ns,
            way_ns: way,
            stamp_ns: self.stamp_ns,
            drift: fit.drift,
            agreed,
            this_way: false,
        });
        if exchanges.len() > DELAY_WINDOW {
            exchanges.pop_front();
        }
        let usable = (-LOCK_BOUND_NS..=MAX_PATH_DELAY_NS).contains(&way);
        if let Some(last) = exchanges.back_mut() {
            last.this_way = usable;
        }
        self.note_delay(way);
        let delay = offset_ns.saturating_sub(fit.at(tx_ns));
        self.judge_delay(tx_ns, delay, usable, way > MAX_PATH_DELAY_NS);
        if usable {
            self.track(tx_ns);
        }
    }

    /// By address: whether the time given has been drawn away from the
    /// leader's by a way that changed by less than the Syncs show, several
    /// times over or little by little. Then this exchange is where those
    /// before it put the leader's time, and the time given is not: the path
    /// delay makes up for it. Where the exchange itself is elsewhere, one
    /// direction alone took longer (this side's own busy line, say) and the
    /// time stays, until all exchanges that are kept say that it is off the
    /// same way.
    fn track(&mut self, tx_ns: i64) {
        if !self.locked() {
            return;
        }
        let alike_ns = self.track_ns();
        let (Some(fit), Some(held), Some(by_address)) =
            (self.fit, self.delay_ns, self.by_address.as_mut())
        else {
            return;
        };
        let exchanges = &mut by_address.exchanges;
        let Some(&last) = exchanges.back().filter(|e| e.at_ns == tx_ns) else {
            return;
        };
        // The path delay that would make the time given right.
        let right = |e: &Exchange| e.offset_ns.saturating_sub(fit.at(e.at_ns));
        if let Some(expected) = expected_offset(exchanges, tx_ns) {
            let given_off = fit.at(tx_ns).saturating_add(held) - expected;
            let exchange_off = last.offset_ns - expected;
            if given_off.abs() > alike_ns && 3 * exchange_off.abs() <= given_off.abs() {
                if let Some(last) = exchanges.back_mut() {
                    last.agreed = true;
                }
                self.take_way(&[(tx_ns, right(&last))]);
            }
            return;
        }
        let off = |e: &Exchange| right(e) - held;
        let all_off = exchanges.iter().all(|e| off(e) > alike_ns)
            || exchanges.iter().all(|e| off(e) < -alike_ns);
        if exchanges.len() == DELAY_WINDOW && all_off {
            let all: Vec<_> = exchanges.iter().map(|e| (e.at_ns, right(e))).collect();
            self.take_way(&all);
        }
    }

    /// By address, while locked: as [`Follower::start_way`]. A move of the time
    /// given beyond the lock's bound is a new lock.
    fn take_way(&mut self, delays: &[(i64, i64)]) {
        let held = self.delay_ns;
        self.start_way(delays);
        let (Some(held), Some(smallest), Some(&(at_ns, _))) = (held, self.delay_ns, delays.last())
        else {
            return;
        };
        if (smallest - held).abs() > self.lock_bound_ns {
            self.delay_change = Some((held, smallest));
            self.delay_changed_at = Some(at_ns);
            self.agreed_at = None;
            self.unlocked_samples = 0;
            self.far_windows = 0;
            // The next exchange, on the fit the lock is claimed with, says
            // whether it still holds.
            self.doubt_delay(false);
        }
    }

    /// The path delay goes: the next measured is the one used.
    fn forget_delay(&mut self) {
        self.delays.clear();
        self.delay_ns = None;
        self.delay_reference = None;
        if let Some(by_address) = &mut self.by_address {
            by_address.doubted = None;
            // This is another way, with a quickest of its own.
            self.way.clear();
            for exchange in &mut by_address.exchanges {
                exchange.this_way = false;
            }
        }
    }

    /// By address, when the lock is withdrawn as the Syncs, or the path
    /// delay, moved; `shorter` as in [`Doubt`].
    fn doubt_delay(&mut self, shorter: bool) {
        let held = self.delay_ns.is_some();
        if let Some(by_address) = self.by_address.as_mut().filter(|_| held) {
            by_address.doubted = Some(Doubt {
                shorter,
                ..Doubt::default()
            });
            self.pending_delay = None;
        }
    }

    fn delay_doubted(&self) -> bool {
        self.by_address
            .as_ref()
            .is_some_and(|by_address| by_address.doubted.is_some())
    }

    /// A link delay measured by the port's peer delay mechanism at
    /// `at_ns` (local), for a P2P port: the path delay to the leader is
    /// taken as it (IEEE 1588-2019 11.4.2 f: the timeReceiver port's
    /// currentDS.meanDelay is its meanLinkDelay; on a path through
    /// peer-to-peer transparent clocks the links beyond are in the Syncs'
    /// correction fields, 11.1). Ignored on an E2E port. Filtered, and its
    /// changes judged, as a Delay_Resp's delay is.
    /// Our own stamp in it may be off by `stamp_ns`.
    pub(crate) fn link_delay(&mut self, at_ns: i64, delay_ns: i64, stamp_ns: i64) {
        if self.mechanism != crate::peer_delay::DelayMechanism::P2P {
            return;
        }
        self.way.link(at_ns, delay_ns, stamp_ns);
        if !(-LOCK_BOUND_NS..=MAX_PATH_DELAY_NS).contains(&delay_ns) {
            return;
        }
        self.take_delay(at_ns, delay_ns, stamp_ns);
    }

    /// The link delays kept go (another peer, or one not known): the next
    /// measured is the one used. The delay in use stays until then.
    pub(crate) fn forget_link_delays(&mut self) {
        self.delays.clear();
    }

    fn take_delay(&mut self, tx_ns: i64, delay: i64, stamp_ns: i64) {
        let delay = self.delays.push(tx_ns, delay, stamp_ns);
        self.delay_ns = Some(delay);
        // The delay the lock stands on: a move beyond the lock bound from
        // it withdraws the lock, which is claimed again on the next Syncs
        // with the new delay, and is said, so that the time given never
        // moves by it unannounced.
        // At most one such change in PATH_CHANGE_GAP_NS: within it, the
        // delay the lock stands on is kept (not the new one used).
        match self.delay_reference {
            Some(reference)
                if (delay - reference).abs() > self.lock_bound_ns
                    && self
                        .delay_changed_at
                        .is_some_and(|at| tx_ns.saturating_sub(at) < PATH_CHANGE_GAP_NS) =>
            {
                self.delay_ns = Some(reference);
            }
            Some(reference) if (delay - reference).abs() > self.lock_bound_ns => {
                self.delay_change = Some((reference, delay));
                self.delay_changed_at = Some(tx_ns);
                self.delay_reference = Some(delay);
                if self.agreed_at.is_some() {
                    self.agreed_at = None;
                    self.astray.clear();
                    self.glide = None;
                    self.unlocked_samples = 0;
                    self.far_windows = 0;
                }
            }
            Some(_) => {}
            None => self.delay_reference = Some(delay),
        }
    }

    /// Returns a Delay_Req to send to the leader's event port when one is
    /// due, with its sequence number. Also drops a leader that has gone
    /// quiet, so call this regularly even when nothing is received.
    pub fn poll_delay_req(&mut self, now_local_ns: i64) -> Option<(Vec<u8>, u16)> {
        // The leader waiting to take over: gone quiet, it is forgotten; its
        // Syncs not coming, it is barred (the leader followed is there).
        if self
            .candidate
            .as_ref()
            .is_some_and(|(c, _)| now_local_ns - c.last_seen_ns > c.timeout_ns + c.receipt_extra_ns)
        {
            self.candidate = None;
        }
        if self
            .candidate
            .as_ref()
            .is_some_and(|(c, _)| c.sync.unusable(now_local_ns))
        {
            let (dropped, _) = self.candidate.take().expect("checked above");
            let barred_ns = self.bar(dropped.port, now_local_ns);
            self.no_sync = Some(NoSync {
                port: dropped.port,
                grandmaster: dropped.announce.grandmaster,
                barred_ns: Some(barred_ns),
            });
        }
        if self
            .leader
            .as_ref()
            .is_some_and(|m| now_local_ns - m.last_seen_ns > m.timeout_ns + m.receipt_extra_ns)
        {
            let dropped = self.leader.take().expect("checked above");
            self.lost = Some(dropped.announce.grandmaster);
            self.reset_measurements();
            self.foreign
                .retain(|f| now_local_ns.saturating_sub(f.last_ns()) <= RECORD_KEPT_NS);
            // Kept, for 64 s, should it come back (see `Foreign::dropped`).
            if self.keeps_records && self.make_room() {
                self.foreign.push(Foreign {
                    port: dropped.port,
                    announce: dropped.announce,
                    flags: dropped.flags,
                    arrivals: VecDeque::from([dropped.last_seen_ns]),
                    sequences: VecDeque::from([None]),
                    window_ns: MIN_FOREIGN_WINDOW_NS,
                    timeout_ns: dropped.timeout_ns,
                    gaps: dropped.gaps,
                    // Set again by its next Announce, before it is used.
                    stated_log: 0,
                    dropped: true,
                });
            }
            self.follow_next(now_local_ns);
        }
        // Announcing, but its Syncs have not come: no lock is claimed on
        // its old fit. If another qualified leader is there, it is left
        // for that one and barred a while. If not, it is kept, unlocked,
        // its last fit held, until a Sync is measured: so that the only
        // grandmaster, in a gap of its Syncs, is neither barred nor
        // replaced by a clock of last resort while it announces.
        if self
            .leader
            .as_ref()
            .is_some_and(|m| m.sync.unusable(now_local_ns))
        {
            let another = self.candidate.is_some() || self.best_foreign(now_local_ns).is_some();
            if self.needs_sync && another {
                let dropped = self.leader.take().expect("checked above");
                self.reset_measurements();
                let barred_ns = self.bar(dropped.port, now_local_ns);
                self.no_sync = Some(NoSync {
                    port: dropped.port,
                    grandmaster: dropped.announce.grandmaster,
                    barred_ns: Some(barred_ns),
                });
                self.follow_next(now_local_ns);
            } else if let Some(leader) = self.leader.as_mut().filter(|m| !m.sync.silent) {
                leader.sync.silent = true;
                self.no_sync = Some(NoSync {
                    port: leader.port,
                    grandmaster: leader.announce.grandmaster,
                    barred_ns: None,
                });
            }
        }
        // By address, one that is not measured any more is not believed for
        // ever: the way may have changed by less than the Syncs show.
        if self.by_address.is_some()
            && self
                .delays
                .newest_ns()
                .is_some_and(|at| now_local_ns.saturating_sub(at) > DELAY_KEPT_NS)
        {
            self.forget_delay();
        }
        // Nor is a clock that has gone quiet called locked for longer than its
        // granted intervals say. The time-outs above grow with the gaps that
        // loss made, as by multicast nobody knows the interval for certain.
        if self.by_address.is_some() {
            let (profile, receipt) = (self.profile, self.receipt_timeout);
            if let Some(leader) = self.leader.as_mut() {
                let quiet = |since: i64, most: i64| now_local_ns.saturating_sub(since) > most;
                let log = leader.interval.log;
                if quiet(
                    leader.last_seen_ns,
                    receipt_timeout_ns(profile, receipt, log),
                ) && quiet(
                    leader.sync.last_ns,
                    sync_timeout_ns(leader.sync.stated_log.unwrap_or(0)),
                ) {
                    leader.sync.silent = true;
                }
            }
        }
        // By address, with nobody left to follow, whoever was barred is heard:
        // it may be good again, and is no worse than none.
        if self.by_address.is_some()
            && self.leader.is_none()
            && self.best_foreign(now_local_ns).is_none()
        {
            for bar in &mut self.barred {
                bar.until_ns = bar.until_ns.min(now_local_ns);
            }
        }
        self.move_on(now_local_ns);
        self.count_missing(now_local_ns);
        self.leader.as_ref()?;
        // A P2P port sends no Delay_Req: its delay is the link's.
        if self.mechanism != crate::peer_delay::DelayMechanism::E2E {
            return None;
        }
        if self.fit.is_none() || now_local_ns < self.next_delay_req_ns {
            return None;
        }
        // Followed by address, a leader is asked only while it has granted
        // answers, and at the interval it granted.
        let granted_ns = match &self.by_address {
            None => None,
            Some(by_address) => Some(delay_req_interval_ns(by_address.granted?)),
        };
        // Only one request is tracked: a short draw waits for the last
        // one's answer, up to [`DELAY_RESP_PATIENCE_NS`]; then it goes at once.
        if self
            .pending_delay
            .is_some_and(|(_, tx)| now_local_ns.saturating_sub(tx) < DELAY_RESP_PATIENCE_NS)
        {
            return None;
        }
        // No path delay held yet: ask again within 1 s if this one's
        // response is lost.
        let wait_ns = if let Some(granted_ns) = granted_ns {
            // Within 30 % of the interval granted, and that on average
            // (IEEE 1588-2019 16.1.1): 0.8 to 1.2 of it.
            granted_ns * 4 / 5 + self.draw_delay_req_wait(granted_ns / 5)
        } else if self.delay_ns.is_none() && self.early_delay_req {
            self.delay_interval_ns.min(DELAY_REQ_START_NS)
        } else {
            // Spread at random, with the interval as the mean (IEEE
            // 1588-2019 9.5.11.2), so followers do not ask in step.
            self.draw_delay_req_wait(self.delay_interval_ns)
        };
        self.next_delay_req_ns = now_local_ns + wait_ns;
        self.delay_sequence = self.delay_sequence.wrapping_add(1);
        let header = Header {
            message_type: ptp::DELAY_REQ,
            domain: self.domain,
            flags: 0,
            correction: 0,
            source: self.identity,
            sequence_id: self.delay_sequence,
            log_interval: 0x7f,
        };
        let bytes = ptp::write(&header, &Message::DelayReq { origin_ns: 0 })?;
        Some((bytes, self.delay_sequence))
    }

    /// When the next Delay_Req is due, local time; `None` while none is to
    /// be sent. One due already waits for the last one's answer.
    pub(crate) fn delay_req_due_ns(&self) -> Option<i64> {
        (self.leader.is_some()
            && self.mechanism == crate::peer_delay::DelayMechanism::E2E
            && self.by_address.as_ref().is_none_or(|b| b.granted.is_some())
            && self.fit.is_some())
        .then_some(self.next_delay_req_ns)
    }

    /// For a clock that follows by address ([`crate::ptp_unicast`]):
    /// whether the leader followed has granted answers to Delay_Reqs, and
    /// at which interval (log seconds). None is sent without.
    pub(crate) fn set_delay_contract(&mut self, granted: Option<i8>) {
        self.by_address.get_or_insert_default().granted = granted;
    }

    /// Whether the leader waiting to take over is to wait although its
    /// Syncs come, as nothing says yet that a path delay to it can be
    /// measured.
    pub(crate) fn hold_candidate(&mut self, holds: bool) {
        self.by_address.get_or_insert_default().holds_candidate = holds;
    }

    /// Whether a path delay is held, and not in doubt.
    pub(crate) fn has_delay(&self) -> bool {
        self.delay_ns.is_some() && !self.delay_doubted()
    }

    /// How long ago a path delay was last measured, while one is held.
    pub(crate) fn delay_age_ns(&self, now_ns: i64) -> Option<i64> {
        let at = self.delays.newest_ns()?;
        Some(now_ns.saturating_sub(at).max(0))
    }

    /// The last path delay measured to the leader followed, when it was one not
    /// to use: over 10 ms, or under -1 ms.
    pub(crate) fn refused_delay_ns(&self) -> Option<i64> {
        self.refused_delay_ns
    }

    /// Whether the way to the leader followed is too long to take its time
    /// over.
    pub(crate) fn way_too_long(&self) -> bool {
        self.delay_ns.is_none()
            && self
                .by_address
                .as_ref()
                .is_some_and(|by_address| by_address.too_long >= TOO_LONG_DELAYS)
    }

    /// Leaves the leader followed, from which no time can be taken, for
    /// another qualified one, if there is one, and bars it for a while like
    /// one that sends no Sync. Gives whether it did.
    pub(crate) fn give_up_for_another(&mut self, now_ns: i64) -> bool {
        if self.candidate.is_none() && self.best_foreign(now_ns).is_none() {
            return false;
        }
        let Some(left) = self.leader.take() else {
            return false;
        };
        self.reset_measurements();
        self.bar(left.port, now_ns);
        self.follow_next(now_ns);
        true
    }

    /// The leader waiting to take over gives no time either: it is barred.
    pub(crate) fn refuse_candidate(&mut self, now_ns: i64) {
        if let Some((candidate, _)) = self.candidate.take() {
            self.bar(candidate.port, now_ns);
        }
    }

    /// The sequenceId of the last Delay_Req made, and going on from
    /// another (7.3.7: one pool an address).
    pub(crate) fn delay_sequence(&self) -> u16 {
        self.delay_sequence
    }

    pub(crate) fn set_delay_sequence(&mut self, last: u16) {
        self.delay_sequence = last;
    }

    /// Stops following `port`, which withdrew its time, if another
    /// qualified leader is there to follow at once; otherwise it is kept
    /// until its receipt time-out, as one that went quiet.
    pub(crate) fn leave_for_another(&mut self, port: PortIdentity, now_ns: i64) {
        self.foreign.retain(|f| f.port != port);
        if self.candidate_port() == Some(port) {
            self.candidate = None;
        }
        let followed = self.leader.as_ref().is_some_and(|m| m.port == port);
        if followed && (self.candidate.is_some() || self.best_foreign(now_ns).is_some()) {
            self.leave_leader(now_ns);
        }
    }

    /// The wait to the next Delay_Req: uniform from 0 to twice `interval_ns`,
    /// so its mean is `interval_ns`.
    fn draw_delay_req_wait(&mut self, interval_ns: i64) -> i64 {
        self.delay_req_rng = self.delay_req_rng.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut x = self.delay_req_rng;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^= x >> 31;
        // 0 to 2 x interval, both ends included.
        let span = (2 * interval_ns.max(0)) as u128 + 1;
        ((x as u128 * span) >> 64) as i64
    }

    /// The random part of the Announce receipt time-out, drawn afresh each
    /// time the time-out restarts (IEEE 1588-2019 9.2.6.12 as amended by
    /// 1588a-2023: uniform from 0 to one announce interval), under every
    /// profile. Under AES67 it is added to the four intervals and over the
    /// 6 s floor (deliberate departures, kept), so a 1 s leader is dropped
    /// 6 to 7 s after its last Announce; up to 0.1.0-beta.5 the AES67
    /// mode had no random part.
    fn receipt_extra_ns(&mut self, stated_log: i8, gaps: &Gaps) -> i64 {
        let interval = announce_interval_ns(self.profile, stated_log, gaps.largest());
        self.receipt_rng = self.receipt_rng.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut x = self.receipt_rng;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^= x >> 31;
        // 0 to just under one interval.
        ((x as u128 * interval.max(0) as u128) >> 64) as i64
    }

    /// Sets the generator for the random part of the receipt time-out, so
    /// that a test sees the same draws each run.
    #[cfg(test)]
    fn seed_receipt_extra(&mut self, seed: u64) {
        self.receipt_rng = seed;
    }

    /// Sets the generator for the waits between Delay_Reqs, so that a test
    /// sees the same ones each run.
    #[cfg(test)]
    fn seed_delay_req_wait(&mut self, seed: u64) {
        self.delay_req_rng = seed;
    }

    /// The best other clock still heard that has qualified and is not
    /// barred.
    fn best_foreign(&self, now_ns: i64) -> Option<&Foreign> {
        // Pairwise, as 9.3.2.2 b) asks: the comparison need not be a
        // total order (one grandmaster's two paths are weighed by
        // topology, two grandmasters by their data), so a best is kept
        // and each other record compared with it.
        self.foreign
            .iter()
            .filter(|f| f.qualified() && f.present(now_ns) && !self.barred(f.port, now_ns))
            .fold(None, |best: Option<&Foreign>, f| match best {
                Some(b) if !better((&f.announce, f.port), (&b.announce, b.port), self.identity) => {
                    Some(b)
                }
                _ => Some(f),
            })
    }

    /// Follows [`Follower::best_foreign`], if there is one, at once.
    fn follow_best_foreign(&mut self, now_ns: i64) {
        let best = self.best_foreign(now_ns).map(|f| {
            (
                f.port,
                (f.announce, f.flags),
                f.last_ns(),
                f.gaps.clone(),
                f.stated_log,
            )
        });
        if let Some((port, (announce, flags), last_seen_ns, gaps, stated_log)) = best {
            self.foreign.retain(|f| f.port != port);
            let interval = self.held_interval(stated_log, now_ns);
            let timeout_ns = gaps.timeout_ns(self.profile, self.receipt_timeout, interval.log);
            let receipt_extra_ns = self.receipt_extra_ns(interval.log, &gaps);
            self.leader = Some(Leader {
                port,
                announce,
                flags,
                last_seen_ns,
                timeout_ns,
                interval,
                receipt_extra_ns,
                gaps,
                sync: SyncWatch::new(now_ns),
                watch: ContestWatch::default(),
                named: None,
            });
        }
    }

    /// Reports when the Delay_Req with this sequence number left.
    pub fn delay_req_sent(&mut self, sequence: u16, tx_local_ns: i64) {
        self.delay_req_sent_within(sequence, tx_local_ns, 0);
    }

    /// The same, with how far off that may be: half of the send call, where the
    /// departure is taken as its middle.
    pub(crate) fn delay_req_sent_within(&mut self, sequence: u16, tx_local_ns: i64, stamp_ns: i64) {
        self.stamp_ns = stamp_ns;
        self.pending_delay = Some((sequence, tx_local_ns));
        self.counts.delay_reqs_sent += 1;
        self.count_missing(tx_local_ns);
        if self.outstanding.len() >= OUTSTANDING_DELAY_REQS {
            self.outstanding.pop_front();
            self.counts.delay_resps_missing += 1;
        }
        self.outstanding.push_back((sequence, tx_local_ns));
    }

    /// Counts the Delay_Reqs sent over [`DELAY_RESP_WINDOW_NS`] before
    /// `now_ns` and still unanswered as missing, and forgets them.
    fn count_missing(&mut self, now_ns: i64) {
        while self
            .outstanding
            .front()
            .is_some_and(|&(_, tx)| now_ns.saturating_sub(tx) > DELAY_RESP_WINDOW_NS)
        {
            self.outstanding.pop_front();
            self.counts.delay_resps_missing += 1;
        }
    }

    /// What was counted since this follower started ([`Counts`]); the
    /// missing Delay_Resps as of the last [`Follower::poll_delay_req`] or
    /// [`Follower::delay_req_sent`].
    pub(crate) fn counts(&self) -> Counts {
        self.counts
    }

    /// logMessageInterval the leader followed states in its Syncs and in
    /// its Announces, from the last of each since it was followed: `None`
    /// with no leader, or until one comes.
    pub(crate) fn leader_log_intervals(&self) -> (Option<i8>, Option<i8>) {
        let Some(leader) = self.leader.as_ref() else {
            return (None, None);
        };
        let announce = self
            .leader_announce_log
            .filter(|(port, _)| *port == leader.port)
            .map(|(_, log)| log);
        (leader.sync.stated_log, announce)
    }

    /// Stops following the leader, as when it is no longer allowed
    /// (a host's allow-list): follows the leader waiting to take over, if
    /// one is, or else the best other qualified leader, at once. Nothing
    /// is said lost.
    pub(crate) fn leave_leader(&mut self, now_ns: i64) {
        if self.leader.take().is_some() {
            self.reset_measurements();
            self.follow_next(now_ns);
        }
    }

    /// Forgets the leader waiting to take over, and every other clock
    /// heard, whose last Announce names a grandmaster `allowed` refuses.
    pub(crate) fn forget_unlisted(&mut self, allowed: impl Fn(ClockIdentity) -> bool) {
        if self
            .candidate
            .as_ref()
            .is_some_and(|(c, _)| !allowed(c.announce.grandmaster))
        {
            self.candidate = None;
        }
        self.foreign.retain(|f| allowed(f.announce.grandmaster));
    }

    /// Forgets the leader waiting to take over, if one is.
    pub(crate) fn forget_candidate(&mut self) {
        self.candidate = None;
    }

    /// The port of the leader waiting to take over, if one is.
    pub(crate) fn candidate_port(&self) -> Option<PortIdentity> {
        self.candidate.as_ref().map(|(c, _)| c.port)
    }

    /// The current map from local time to PTP time, once any Sync has been
    /// measured. Before the first delay exchange it reads late by the
    /// network delay.
    pub fn clock(&self) -> Option<ClockModel> {
        let fit = self.fit.as_ref()?;
        Some(ClockModel {
            local_ref: fit.x0,
            ptp_ref: fit
                .x0
                .saturating_add(fit.y0)
                .saturating_add(self.delay_ns.unwrap_or(0))
                .saturating_add(self.left_ns().round() as i64),
            drift: fit.drift,
        })
    }

    /// Whether a leader is followed whose Syncs are coming, with enough
    /// measured to give its time: 6 of the last 8 measurements agreeing
    /// within the lock bound (1 ms, or wider on a noisy link) and a path
    /// delay measured since; not while its Syncs are said not to come
    /// ([`crate::ordinary_clock::PtpEvent::NoSync`]), though its last fit
    /// is held for when they do.
    pub fn locked(&self) -> bool {
        self.leader.as_ref().is_some_and(|m| !m.sync.silent)
            && self.samples.len() >= LOCK_SAMPLES
            && self.agreed_at.is_some()
            && self.has_delay()
    }

    /// Syncs from the leader followed dropped unmeasured since this
    /// follower started: beyond 512 measurements and
    /// as many exact copies a second (a steadily refilled bucket), a
    /// bound on the work only.
    pub fn syncs_refused(&self) -> u64 {
        self.syncs_refused
    }

    /// Exact copies of a Sync from the leader followed already heard (the
    /// same sequenceId and content), since this follower started:
    /// processed as at 0.1.0-beta.1, counted only.
    pub fn duplicate_syncs(&self) -> u64 {
        self.duplicate_syncs
    }

    /// Delay_Resps from the leader followed not used since this follower
    /// started: a path delay over 10 ms or under -1 ms, or an answer more
    /// than 1 s after its request.
    pub fn delay_resps_refused(&self) -> u64 {
        self.delay_resps_refused
    }

    /// A change of the path delay beyond the lock bound, as (from, to) in
    /// nanoseconds, once: the lock was withdrawn with it, and is claimed
    /// again on the next Syncs, so that the time given moves only with a
    /// new lock (and the step or slew it brings) and never silently.
    pub fn take_path_delay_change(&mut self) -> Option<(i64, i64)> {
        self.delay_change.take()
    }

    /// What the Announce of the leader followed says of its grandmaster's
    /// time, as last taken: `None` when no leader is followed.
    pub fn grandmaster_quality(&self) -> Option<GrandmasterQuality> {
        let leader = self.leader.as_ref()?;
        Some(GrandmasterQuality::of(&leader.announce, leader.flags))
    }

    /// The leader followed: its port, its last Announce and that
    /// Announce's flagField, for the management data sets
    /// ([`crate::ptp_management`]); `None` when no leader is followed.
    pub(crate) fn leader_announce(&self) -> Option<(PortIdentity, Announce, u16)> {
        let leader = self.leader.as_ref()?;
        Some((leader.port, leader.announce, leader.flags))
    }

    /// Whether a clock beside the leader followed announces itself now.
    pub(crate) fn another_announces(&self, now_ns: i64) -> bool {
        self.foreign.iter().any(|foreign| foreign.present(now_ns))
    }

    /// When the last Sync of the leader followed was measured (or when it was
    /// followed, before the first), and the interval it states.
    pub(crate) fn leader_sync(&self) -> Option<(i64, i64)> {
        let leader = self.leader.as_ref()?;
        Some((leader.sync.last_ns, leader.sync.stated_ns()))
    }

    /// How many times the leader followed was found contested: messages
    /// under its one port identity that no single leader sends (one
    /// sequenceId with two contents, two numberings advancing at once, or
    /// many numberings begun; `docs/robustness.md`). Detection only: what
    /// is measured does not change.
    pub fn leader_contested(&self) -> u64 {
        self.contested_count
    }

    /// The leader's port identity, once each time it is found contested
    /// (at most once a minute).
    pub fn take_contested(&mut self) -> Option<PortIdentity> {
        self.contested_said.take()
    }

    /// minorVersionPTP of the leader followed (0 for IEEE 1588-2008, 1 for
    /// 1588-2019), from its last Announce; `None` with no leader, or until
    /// a new leader's first Announce after it is followed.
    pub(crate) fn leader_minor_version(&self) -> Option<u8> {
        let (port, minor) = self.leader_minor?;
        (self.leader.as_ref()?.port == port).then_some(minor)
    }

    fn unsure(&self) -> bool {
        self.astray.is_said()
            || self.way_off
            || self.left_ns().abs() > GLIDE_SAID_NS
            || self.too_fast()
    }

    /// Whether the leader's time runs at [`DRIFT_LIMIT`] from the local clock: it
    /// may run faster still, and the line then stays behind it, by more and more
    /// or by as much as its latest Syncs pull it back.
    fn too_fast(&self) -> bool {
        self.fit.is_some_and(|fit| fit.drift.abs() >= DRIFT_LIMIT)
    }

    /// [`way::Way::error_ns`] of the time given once a correction under way is
    /// through.
    fn way_error_ns(&self) -> (f64, f64) {
        let held = self.delay_ns;
        held.map_or((0.0, 0.0), |held| self.way.error_ns(held))
    }

    /// At every Sync: whether that is more than noise.
    fn judge_way(&mut self) {
        let Some(fit) = &self.fit else {
            return;
        };
        let line = way::Line {
            at_ns: fit.x0,
            offset_ns: fit.y0,
            drift: fit.drift,
        };
        let moving = self.astray.is() || self.agreed_at.is_none();
        let oldest = self.samples.front().map_or(fit.x0, |&(x, _)| x);
        let young = fit.x0.saturating_sub(oldest) < WINDOW_NS / 2;
        self.way.line(line, moving, self.astray.still(), young);
        // While something moves its scatter is no noise: that from before counts.
        let usual_ns = self.astray.usual_ns();
        if !(moving || young || self.way.has_moved()) || self.steady_ns == 0.0 {
            self.steady_ns = usual_ns;
        }
        // Nor is a way that goes to and fro: the scatter about the line is then
        // made of it, but the Syncs one after another do not differ.
        let between_ns = self.way.noise_ns(fit.drift).unwrap_or(f64::INFINITY);
        let noise_ns = WAY_OFF_SCATTERS * usual_ns.min(self.steady_ns).min(between_ns);
        let error_ns = self.way_error_ns().0;
        let half = |over: bool| if over { 0.5 } else { 1.0 };
        let most = |least_ns: f64| least_ns.max(noise_ns) + 2.0 * self.way.stamp_ns();
        // What is stated allows for more from here on, long before the word.
        self.way_doubted = error_ns > most(WAY_DOUBT_NS) * half(self.way_doubted);
        // Said once it lasts, unless the Syncs say so too, or the lock is claimed
        // with it.
        let over = error_ns > most(WAY_OFF_NS) * half(self.way_over.is_some());
        let since_ns = *self.way_over.get_or_insert(fit.x0);
        self.way_over = over.then_some(since_ns);
        let lasts = fit.x0.saturating_sub(since_ns) >= WAY_OFF_FOR_NS;
        let claimed = self.agreed_at.is_none_or(|at| at >= fit.x0);
        let at_once = self.astray.is_said() || claimed;
        self.way_off = over && (self.way_off || lasts || at_once);
        let most_ns = most(WAY_OFF_NS).ceil() as i64;
        self.way.is_unsure(self.way_doubted);
        // A change of the path delay counts from where the same difference would
        // be called unsure: it is as much noise, or as little.
        let calm = !moving && self.locked();
        if let (Some(leader), Some(delay_ns)) = (&self.leader, self.delay_ns) {
            self.path_change.look(
                leader.port,
                fit.x0,
                calm,
                most_ns,
                delay_ns,
                &self.delays.kept,
            );
        }
    }

    /// See [`Status::time_error_ns`].
    fn time_error_ns(&self) -> Option<i64> {
        let fit = self.fit.filter(|_| self.locked())?;
        let (way_ns, unseen_ns) = self.way_error_ns();
        let error_ns = self.astray.error_ns(fit.rms_ns) + way_ns + unseen_ns;
        Some((error_ns + self.left_ns().abs()).ceil() as i64)
    }

    /// The part of [`Status::time_error_ns`] that the messages show; the rest is
    /// what may have moved unseen since the way was last measured.
    pub(crate) fn seen_error_ns(&self) -> Option<i64> {
        let unseen_ns = self.way_error_ns().1.ceil() as i64;
        self.time_error_ns()
            .map(|all| all.saturating_sub(unseen_ns))
    }

    /// A snapshot of what the follower knows now, for display and logging.
    pub fn status(&self) -> Status {
        let state = match &self.leader {
            None => LockState::NoLeader,
            Some(_) if self.locked() && self.unsure() => LockState::Unsure,
            Some(_) if self.locked() => LockState::Locked,
            Some(_) => LockState::Locking,
        };
        Status {
            state,
            grandmaster: self.leader.as_ref().map(|m| m.announce.grandmaster),
            leader: self.leader.as_ref().map(|m| m.port),
            announce: self.leader.as_ref().map(|m| m.announce),
            path_delay_ns: self.delay_ns,
            last_path_delay_ns: self.last_path_delay_ns,
            negative_path_delays: self.negative_path_delays,
            jitter_ns: self.fit.map_or(0.0, |f| f.rms_ns),
            time_error_ns: self.time_error_ns(),
            path_delay_change: self
                .leader
                .as_ref()
                .and_then(|m| self.path_change.of(m.port)),
            drift_ppm: self.fit.map_or(0.0, |f| f.drift * 1e6),
            sync_count: self.sync_count,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const PTP_START: i64 = 1_797_000_000_000_000_000;
    const DELAY_NS: i64 = 150_000;

    pub(super) fn port(last: u8) -> PortIdentity {
        PortIdentity {
            clock: ClockIdentity([0, 0x1d, 0xc1, 0xff, 0xfe, 0, 0, last]),
            port: 1,
        }
    }

    pub(super) fn announce(priority1: u8, grandmaster: PortIdentity) -> Announce {
        Announce {
            origin_ns: 0,
            utc_offset: 37,
            priority1,
            clock_class: 248,
            clock_accuracy: 0xfe,
            variance: 0xffff,
            priority2: 128,
            grandmaster: grandmaster.clock,
            steps_removed: 0,
            time_source: 0xa0,
        }
    }

    /// A leader whose clock runs `drift` fast relative to the follower's,
    /// reached over a link with a fixed delay plus random receive lateness.
    struct Network {
        leader: PortIdentity,
        priority1: u8,
        drift: f64,
        jitter_ns: i64,
        two_step: bool,
        /// Which two-step Syncs have their Follow_Up handed over first,
        /// by sequence number (as when the general socket is read first).
        follow_up_first: fn(u16) -> bool,
        /// The Sync interval sent at and stated, as a power of two in
        /// seconds, at most 0.
        log_sync: i8,
        /// The Delay_Req interval stated in each Delay_Resp, log seconds.
        log_delay_req: i8,
        /// Delay_Reqs the follower has sent.
        delay_reqs: u32,
        /// Which Delay_Resps are lost, by request number from 1.
        drop_delay_resp: fn(u32) -> bool,
        /// Whether the test runs the delay exchanges itself.
        manual_delay: bool,
        /// The path delay each way.
        path_ns: i64,
        sequence: u16,
        seed: u64,
        /// A step of the leader's time, added from now on.
        step_ns: i64,
        /// The Sync interval stated, when not the one sent at.
        stated_log: Option<i8>,
        /// Which Syncs are lost on the way, by sequence number and time.
        drop_sync: fn(u16, i64) -> bool,
        /// Every Sync and Follow_Up delivered twice, 5 us apart.
        duplicate: bool,
        /// From local time `.0` on, the leader's time runs `.1` faster
        /// (a change of drift: a ramp from there).
        ramp: (i64, f64),
    }

    impl Network {
        fn new(leader: PortIdentity) -> Self {
            Network {
                leader,
                priority1: 128,
                drift: 0.0,
                jitter_ns: 0,
                two_step: true,
                follow_up_first: |_| false,
                log_sync: -3,
                log_delay_req: 0,
                delay_reqs: 0,
                drop_delay_resp: |_| false,
                manual_delay: false,
                path_ns: DELAY_NS,
                sequence: 0,
                seed: 0x9e37_79b9_7f4a_7c15,
                step_ns: 0,
                stated_log: None,
                drop_sync: |_, _| false,
                duplicate: false,
                ramp: (i64::MAX, 0.0),
            }
        }

        fn ptp_at(&self, local_ns: i64) -> i64 {
            let (from, rate) = self.ramp;
            let ramped = if local_ns > from {
                ((local_ns - from) as f64 * rate) as i64
            } else {
                0
            };
            PTP_START + local_ns + (local_ns as f64 * self.drift) as i64 + self.step_ns + ramped
        }

        fn lateness(&mut self) -> i64 {
            if self.jitter_ns == 0 {
                return 0;
            }
            self.seed = self
                .seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            ((self.seed >> 33) as i64) % self.jitter_ns
        }

        fn header(&self, message_type: u8, sequence: u16) -> Header {
            Header {
                message_type,
                domain: 0,
                flags: if self.two_step { ptp::FLAG_TWO_STEP } else { 0 },
                correction: 0,
                source: self.leader,
                sequence_id: sequence,
                log_interval: self.stated_log.unwrap_or(self.log_sync),
            }
        }

        fn send_announce(&self, follower: &mut Follower, now: i64) {
            let message = Message::Announce(announce(self.priority1, self.leader));
            // Announced once a second; the Sync interval is in the others.
            // Numbered by the second, as a leader announcing once a second
            // would number them.
            let mut header = self.header(ptp::ANNOUNCE, (now / 1_000_000_000) as u16);
            header.log_interval = 0;
            let bytes = ptp::write(&header, &message).unwrap();
            follower.handle_message(&bytes, now);
        }

        /// One Sync sent at local time `now`, and a delay exchange if due.
        fn tick(&mut self, follower: &mut Follower, now: i64) {
            self.sequence = self.sequence.wrapping_add(1);
            let origin = self.ptp_at(now);
            let arrival = now + self.path_ns + self.lateness();
            if (self.drop_sync)(self.sequence, now) {
            } else if self.two_step {
                let sync = ptp::write(
                    &self.header(ptp::SYNC, self.sequence),
                    &Message::Sync { origin_ns: 0 },
                )
                .unwrap();
                let follow_up = ptp::write(
                    &self.header(ptp::FOLLOW_UP, self.sequence),
                    &Message::FollowUp {
                        precise_origin_ns: origin,
                    },
                )
                .unwrap();
                if (self.follow_up_first)(self.sequence) {
                    follower.handle_message(&follow_up, arrival + 1_000);
                    follower.handle_message(&sync, arrival + 2_000);
                } else {
                    follower.handle_message(&sync, arrival);
                    follower.handle_message(&follow_up, arrival + 1_000);
                }
                if self.duplicate {
                    follower.handle_message(&sync, arrival + 5_000);
                    follower.handle_message(&follow_up, arrival + 6_000);
                }
            } else {
                let sync = ptp::write(
                    &self.header(ptp::SYNC, self.sequence),
                    &Message::Sync { origin_ns: origin },
                )
                .unwrap();
                follower.handle_message(&sync, arrival);
                if self.duplicate {
                    follower.handle_message(&sync, arrival + 5_000);
                }
            }

            if self.manual_delay {
                return;
            }
            if let Some((request, sequence)) = follower.poll_delay_req(arrival) {
                let (request_header, _) = ptp::parse(&request).unwrap();
                assert_eq!(request_header.message_type, ptp::DELAY_REQ);
                follower.delay_req_sent(sequence, arrival);
                self.delay_reqs += 1;
                let late = self.lateness();
                let received = self.ptp_at(arrival + self.path_ns + late);
                let mut response_header = self.header(ptp::DELAY_RESP, sequence);
                response_header.log_interval = self.log_delay_req;
                let response = ptp::write(
                    &response_header,
                    &Message::DelayResp {
                        receive_ns: received,
                        requesting: request_header.source,
                    },
                )
                .unwrap();
                if !(self.drop_delay_resp)(self.delay_reqs) {
                    follower.handle_message(&response, arrival + 2 * self.path_ns);
                }
            }
        }

        /// The leader's Announce at `now`, numbered as [`Self::send_announce`]
        /// numbers it, and the one before it heard just before: so that a
        /// follower with no leader has heard two with distinct
        /// sequenceIds and the leader qualifies at `now` (IEEE 1588-2019
        /// 9.3.2.5) rather than one interval later.
        fn send_qualifying_announces(&self, follower: &mut Follower, now: i64) {
            let message = Message::Announce(announce(self.priority1, self.leader));
            let mut header = self.header(ptp::ANNOUNCE, (now / 1_000_000_000) as u16);
            header.sequence_id = header.sequence_id.wrapping_sub(1);
            header.log_interval = 0;
            let bytes = ptp::write(&header, &message).unwrap();
            follower.handle_message(&bytes, now);
            self.send_announce(follower, now);
        }

        /// Runs Sync at the stated rate (8 per second unless changed) from
        /// `start` for `seconds`, with an Announce once a second. A
        /// follower that follows no leader when it starts hears the
        /// leader qualify at `start` ([`Self::send_qualifying_announces`]),
        /// so that the Syncs from `start` on are measured; tests of
        /// qualification send their Announces themselves.
        fn run(&mut self, follower: &mut Follower, start: i64, seconds: i64) -> i64 {
            let per_second = 1i64 << -self.log_sync;
            let mut now = start;
            if follower.status().leader.is_none() {
                self.send_qualifying_announces(follower, now);
            }
            for step in 0..seconds * per_second {
                if step % per_second == 0 {
                    self.send_announce(follower, now);
                }
                self.tick(follower, now);
                now += 1_000_000_000 / per_second;
            }
            now
        }
    }

    fn error_ns(follower: &Follower, network: &Network, local_ns: i64) -> i64 {
        follower.clock().unwrap().ptp_ns(local_ns) - network.ptp_at(local_ns)
    }

    /// A clean link of 10 s at 8 Syncs a second, but for the Sync of
    /// tick `late_tick`, whose Follow_Up says it left 300 µs later than it
    /// did (as from a leader whose send was slow). Gives the tick it
    /// locked at, the largest error of the time given from then on, and the
    /// error at the end.
    fn with_one_late_stamp(late_tick: usize, jitter_ns: i64) -> (usize, i64, i64) {
        let mut network = Network::new(port(1));
        network.jitter_ns = jitter_ns;
        let mut follower = Follower::new(0, port(9));
        let (mut locked_at, mut worst) = (None, 0i64);
        let mut now = 0;
        for tick in 0..80 {
            if tick % 8 == 0 {
                network.send_announce(&mut follower, now);
            }
            if tick == late_tick {
                let origin = network.ptp_at(now) + 300_000;
                sync_pair(&mut network, &mut follower, origin, now + DELAY_NS);
            } else {
                network.tick(&mut follower, now);
            }
            if follower.locked() {
                locked_at.get_or_insert(tick);
                worst = worst.max(error_ns(&follower, &network, now).abs());
            } else {
                assert!(locked_at.is_none(), "lock lost at tick {tick}");
            }
            now += 125_000_000;
        }
        let end = error_ns(&follower, &network, now);
        (locked_at.expect("locked"), worst, end)
    }

    /// Pins what the follower does today with one Follow_Up stamped
    /// 300 µs late (what a serving Anyway Stream may now send after a slow
    /// send, where it once sent none): before the first lock and after
    /// it, the lock comes at the same tick and holds. On a clean link the
    /// point lies far outside the fit's scatter and is left out: the time
    /// given is exactly as without it. With 20 µs of jitter it moves the
    /// time given by under 5 µs (measured: about 2 µs).
    #[test]
    fn one_follow_up_stamped_300_us_late_moves_the_time_little() {
        // Tick 2 is before the first lock (tick 7), tick 60 after it.
        for late_tick in [2, 60] {
            let clean = with_one_late_stamp(usize::MAX, 0);
            assert_eq!(with_one_late_stamp(late_tick, 0), clean, "tick {late_tick}");

            let (clean_lock, clean_worst, clean_end) = with_one_late_stamp(usize::MAX, 20_000);
            let (lock, worst, end) = with_one_late_stamp(late_tick, 20_000);
            assert_eq!(lock, clean_lock, "tick {late_tick}");
            assert!(
                worst < clean_worst + 5_000,
                "tick {late_tick}: {worst} {clean_worst}"
            );
            assert!(
                (end - clean_end).abs() < 5_000,
                "tick {late_tick}: {end} {clean_end}"
            );
        }
    }

    #[test]
    fn locks_exactly_on_a_clean_link() {
        for two_step in [true, false] {
            let mut network = Network::new(port(1));
            network.drift = 23e-6;
            network.two_step = two_step;
            let mut follower = Follower::new(0, port(9));
            assert_eq!(follower.status().state, LockState::NoLeader);
            let end = network.run(&mut follower, 0, 10);

            assert!(follower.locked());
            let status = follower.status();
            assert_eq!(status.state, LockState::Locked);
            assert_eq!(status.grandmaster, Some(port(1).clock));
            assert!((status.path_delay_ns.unwrap() - DELAY_NS).abs() < 100);
            assert!(
                (status.drift_ppm - 23.0).abs() < 0.1,
                "drift {}",
                status.drift_ppm
            );
            // Now, and predicted half a second ahead.
            assert!(error_ns(&follower, &network, end).abs() < 500);
            assert!(error_ns(&follower, &network, end + 500_000_000).abs() < 500);
        }
    }

    #[test]
    fn estimates_drift_at_every_sync_rate_of_the_st_2059_2_profile() {
        // SMPTE ST 2059-2 allows Sync intervals of log -7 to -1 (128 to 2 a
        // second); at the fastest, 256 Syncs span less than 2 s.
        for log_sync in -7..=-1 {
            let mut network = Network::new(port(1));
            network.drift = 23e-6;
            network.log_sync = log_sync;
            let mut follower = Follower::new(0, port(9));
            let end = network.run(&mut follower, 0, 10);

            assert!(follower.locked(), "log {log_sync}");
            let status = follower.status();
            assert!(
                (status.drift_ppm - 23.0).abs() < 0.1,
                "log {log_sync}: drift {}",
                status.drift_ppm
            );
            assert!(
                error_ns(&follower, &network, end + 500_000_000).abs() < 500,
                "log {log_sync}"
            );
        }
    }

    #[test]
    fn a_leader_allowing_one_delay_req_in_32_s_is_asked_no_more_often() {
        let mut network = Network::new(port(1));
        network.log_delay_req = 5;
        let mut follower = Follower::new(0, port(9));
        let now = network.run(&mut follower, 0, 3);
        // Requests go out at once when the fit starts and again when the
        // first lock is agreed (the delay is measured afresh then), and
        // each second until a path delay is held, so the lock is not held
        // up for 32 s.
        assert!(follower.locked());
        let early = network.delay_reqs;
        assert!((2..=3).contains(&early), "{early}");
        network.run(&mut follower, now, 3200);
        // Then one each 32 s on average, spaced at random: about 100 in
        // the next 3200 s.
        let more = network.delay_reqs - early;
        assert!((80..=120).contains(&more), "{more}");
        assert!(follower.locked());
    }

    #[test]
    fn the_path_delay_filter_at_1_s_and_8_s_is_the_smallest_of_the_last_16() {
        // As before the age limit: at these intervals 16 measurements
        // span at most 120 s, inside DELAY_KEPT_NS.
        for interval_ns in [1_000_000_000i64, 8_000_000_000] {
            let mut filter = DelayFilter::default();
            let delays: Vec<i64> = (0..40).map(|i| 100_000 + (i * 7_919) % 50_000).collect();
            for (i, &delay) in delays.iter().enumerate() {
                let smallest = filter.push(i as i64 * interval_ns, delay, 0);
                let old = delays[i.saturating_sub(DELAY_WINDOW - 1)..=i]
                    .iter()
                    .copied()
                    .min()
                    .unwrap();
                assert_eq!(smallest, old, "interval {interval_ns}, at {i}");
            }
        }
    }

    #[test]
    fn the_path_delay_filter_keeps_128_s_and_always_the_newest() {
        let mut filter = DelayFilter::default();
        filter.push(0, 100, 0);
        assert_eq!(filter.push(128_000_000_000, 300, 0), 100);
        assert_eq!(filter.push(160_000_000_000, 400, 0), 300);
        assert_eq!(filter.push(1_000_000_000_000, 500, 0), 500);
    }

    #[test]
    fn delay_req_intervals_stated_and_not() {
        assert_eq!(delay_req_interval_ns(5), 32_000_000_000);
        assert_eq!(delay_req_interval_ns(0), 1_000_000_000);
        assert_eq!(delay_req_interval_ns(-3), 125_000_000);
        assert_eq!(delay_req_interval_ns(-7), 125_000_000);
        for unstated in [0x7f, -128, 6, -8] {
            assert_eq!(delay_req_interval_ns(unstated), 1_000_000_000);
        }
    }

    #[test]
    fn delay_req_waits_are_drawn_uniformly_from_0_to_twice_the_interval() {
        let mut follower = Follower::new(0, port(9));
        let interval = 1_000_000_000i64;
        let waits: Vec<i64> = (0..20_000)
            .map(|_| follower.draw_delay_req_wait(interval))
            .collect();
        assert!(waits.iter().all(|w| (0..=2 * interval).contains(w)));
        let mean = waits.iter().sum::<i64>() as f64 / waits.len() as f64;
        assert!((mean / interval as f64 - 1.0).abs() < 0.02, "mean {mean}");
        // Spread over the whole range, not clustered.
        for tenth in 0..10 {
            let low = tenth * interval / 5;
            let n = waits
                .iter()
                .filter(|&&w| w >= low && w < low + interval / 5)
                .count();
            assert!((1_600..2_400).contains(&n), "bin {tenth}: {n}");
        }
        // The same clock draws the same waits; another clock others.
        let draw = |id| {
            let mut f = Follower::new(0, port(id));
            (0..5)
                .map(|_| f.draw_delay_req_wait(interval))
                .collect::<Vec<_>>()
        };
        assert_eq!(draw(9), draw(9));
        assert_ne!(draw(9), draw(10));
        // An injected seed gives a fixed sequence.
        follower.seed_delay_req_wait(1);
        let a = follower.draw_delay_req_wait(interval);
        follower.seed_delay_req_wait(1);
        assert_eq!(a, follower.draw_delay_req_wait(interval));
    }

    #[test]
    fn delay_reqs_are_spaced_irregularly_with_the_stated_interval_as_the_mean() {
        let mut network = Network::new(port(1));
        let mut follower = Follower::new(0, port(9));
        let now = network.run(&mut follower, 0, 5);
        let before = network.delay_reqs;
        network.run(&mut follower, now, 400);
        let sent = network.delay_reqs - before;
        // One a second on average; polls come each 125 ms, so a little
        // fewer.
        assert!((350..=400).contains(&sent), "{sent} in 400 s");
    }

    #[test]
    fn delay_req_waits_at_log_minus_7_are_not_below_the_125_ms_mean() {
        let mut follower = Follower::new(0, port(9));
        let interval = delay_req_interval_ns(-7);
        assert_eq!(interval, 125_000_000);
        let total: i64 = (0..20_000)
            .map(|_| follower.draw_delay_req_wait(interval))
            .sum();
        let mean = total as f64 / 20_000.0;
        assert!(mean > 0.98 * interval as f64, "mean {mean}");
    }

    /// `announce` with `sequenceId` `n`: an Announce sent again is a new one
    /// only if numbered anew.
    fn numbered(announce: &[u8], n: u16) -> Vec<u8> {
        let mut bytes = announce.to_vec();
        bytes[30..32].copy_from_slice(&n.to_be_bytes());
        bytes
    }

    /// An Announce from `sender` (port number `sender`) naming the
    /// grandmaster `gm`, `steps` away, numbered `sequence`.
    fn announce_from(sender: u8, gm: u8, steps: u16, priority1: u8, sequence: u16) -> Vec<u8> {
        let source = port(sender);
        let mut message = announce(priority1, port(gm));
        message.steps_removed = steps;
        let header = Header {
            message_type: ptp::ANNOUNCE,
            domain: 0,
            flags: 0,
            correction: 0,
            source,
            sequence_id: sequence,
            log_interval: 0,
        };
        ptp::write(&header, &Message::Announce(message)).unwrap()
    }

    /// A follower locked to `port(1)` (priority1 128, its own grandmaster).
    fn locked_to_one() -> (Follower, i64) {
        let mut network = Network::new(port(1));
        let mut follower = Follower::new(0, port(99));
        let now = network.run(&mut follower, 0, 5);
        assert!(follower.locked());
        (follower, now)
    }

    #[test]
    fn a_duplicated_announce_does_not_qualify_a_leader() {
        let (mut follower, now) = locked_to_one();
        let better = announce_from(2, 2, 0, 100, 7);
        follower.handle_message(&better, now);
        follower.handle_message(&better, now + 1_000_000);
        assert!(follower.candidate.is_none(), "one Announce twice");
        // A replay later within the window is no more than the same one.
        follower.handle_message(&better, now + 500_000_000);
        assert!(follower.candidate.is_none());
        // The next one, numbered next, qualifies it.
        follower.handle_message(&announce_from(2, 2, 0, 100, 8), now + 1_000_000_000);
        assert!(follower.candidate.is_some());
    }

    #[test]
    fn a_leader_announcing_with_gaps_in_its_numbers_still_qualifies() {
        let (mut follower, now) = locked_to_one();
        follower.handle_message(&announce_from(2, 2, 0, 100, 65_535), now);
        follower.handle_message(&announce_from(2, 2, 0, 100, 0), now + 1_000_000_000);
        assert!(follower.candidate.is_some());
    }

    /// Follows `first`'s Announce (`gm`, `steps`), then hears `other` twice
    /// (distinct numbers): whether it was taken as better.
    fn takes_over(first: (u8, u8, u16), other: (u8, u8, u16)) -> bool {
        let mut follower = Follower::new(0, port(99));
        // Priority 100 for both: the same grandmaster, the same data.
        // Two Announces, so that it qualifies (IEEE 1588-2019 9.3.2.5).
        follower.handle_message(&announce_from(first.0, first.1, first.2, 100, 1), 0);
        follower.handle_message(&announce_from(first.0, first.1, first.2, 100, 2), 1);
        assert_eq!(follower.status().leader, Some(port(first.0)));
        let mut network = Network::new(port(first.0));
        let mut now = 0;
        for _ in 0..40 {
            network.tick(&mut follower, now);
            now += 125_000_000;
        }
        follower.handle_message(&announce_from(other.0, other.1, other.2, 100, 1), now);
        follower.handle_message(
            &announce_from(other.0, other.1, other.2, 100, 2),
            now + 1_000_000_000,
        );
        follower.candidate.as_ref().map(|(c, _)| c.port) == Some(port(other.0))
            || follower.status().leader == Some(port(other.0))
    }

    #[test]
    fn of_two_paths_to_one_grandmaster_the_shorter_is_followed() {
        // Same grandmaster 5; sender 3 is 2 steps away, sender 4 is 1.
        assert!(takes_over((3, 5, 2), (4, 5, 1)));
        assert!(!takes_over((4, 5, 1), (3, 5, 2)));
    }

    #[test]
    fn of_two_equal_paths_to_one_grandmaster_the_lower_sender_is_followed() {
        assert!(takes_over((6, 5, 1), (4, 5, 1)));
        assert!(!takes_over((4, 5, 1), (6, 5, 1)));
    }

    #[test]
    fn a_different_grandmaster_is_still_compared_by_the_data_set_first() {
        // Grandmaster 3 (lower identity) beats 5 whatever the steps.
        assert!(takes_over((9, 5, 0), (8, 3, 4)));
        assert!(!takes_over((8, 3, 4), (9, 5, 0)));
    }

    /// As [`takes_over`], with each Announce's grandmasterPriority1 given
    /// too: (sender, grandmaster, steps, priority1).
    fn takes_over_with(first: (u8, u8, u16, u8), other: (u8, u8, u16, u8)) -> bool {
        let mut follower = Follower::new(0, port(99));
        // Two Announces, so that it qualifies (IEEE 1588-2019 9.3.2.5).
        follower.handle_message(&announce_from(first.0, first.1, first.2, first.3, 1), 0);
        follower.handle_message(&announce_from(first.0, first.1, first.2, first.3, 2), 1);
        assert_eq!(follower.status().leader, Some(port(first.0)));
        let mut network = Network::new(port(first.0));
        let mut now = 0;
        for _ in 0..40 {
            network.tick(&mut follower, now);
            now += 125_000_000;
        }
        follower.handle_message(&announce_from(other.0, other.1, other.2, other.3, 1), now);
        follower.handle_message(
            &announce_from(other.0, other.1, other.2, other.3, 2),
            now + 1_000_000_000,
        );
        follower.candidate.as_ref().map(|(c, _)| c.port) == Some(port(other.0))
            || follower.status().leader == Some(port(other.0))
    }

    #[test]
    fn two_paths_naming_one_grandmaster_are_compared_by_topology_alone() {
        // IEEE 1588-2019 9.3.4, Figure 34: when the grandmaster identities
        // are equal the comparison goes straight to Figure 35 (steps
        // removed, then identities), whatever else the two Announces say
        // of that grandmaster. Here the longer path carries a better
        // priority1 (stale data, or a boundary clock that rewrote it); the
        // shorter path still wins.
        assert!(takes_over_with((3, 5, 2, 50), (4, 5, 1, 100)));
        assert!(!takes_over_with((4, 5, 1, 100), (3, 5, 2, 50)));
        // Equal steps: the lower sender, whatever the priorities say.
        assert!(takes_over_with((6, 5, 1, 50), (4, 5, 1, 100)));
        assert!(!takes_over_with((4, 5, 1, 100), (6, 5, 1, 50)));
    }

    #[test]
    fn the_first_leader_is_followed_only_once_it_qualifies_under_aes67() {
        // IEEE 1588-2019 9.3.2.5: the first leader qualifies too (two
        // Announces with distinct sequenceIds within its window). Up to
        // 0.1.0-beta.5 the AES67 mode followed it on its first Announce.
        let mut follower = Follower::new(0, port(99));
        follower.handle_message(&announce_from(2, 2, 0, 100, 1), 0);
        assert_eq!(follower.status().leader, None);
        // The same one again is not a second.
        follower.handle_message(&announce_from(2, 2, 0, 100, 1), 500_000_000);
        assert_eq!(follower.status().leader, None);
        follower.handle_message(&announce_from(2, 2, 0, 100, 2), 1_000_000_000);
        assert_eq!(follower.status().leader, Some(port(2)));
        // One whose second comes after its window (four intervals, at
        // least 4 s) does not qualify by it.
        let mut follower = Follower::new(0, port(99));
        follower.handle_message(&announce_from(2, 2, 0, 100, 1), 0);
        follower.handle_message(&announce_from(2, 2, 0, 100, 2), 4_000_000_001);
        assert_eq!(follower.status().leader, None);
    }

    #[test]
    fn a_delay_req_waits_for_the_last_ones_answer_up_to_100_ms() {
        // The leader answers 20 ms after the request, and states the
        // fastest interval (8 a second). A short draw must not send the
        // next request before that answer: only one is tracked.
        let mut network = Network::new(port(1));
        network.log_sync = -7;
        network.log_delay_req = -3;
        let mut follower = Follower::new(0, port(9));
        let mut now = network.run(&mut follower, 0, 5);
        network.manual_delay = true;
        let (mut sent, mut abandoned) = (0u32, 0u32);
        let mut answers: Vec<(i64, Vec<u8>)> = Vec::new();
        let end = now + 100_000_000_000;
        let mut next_sync = now;
        while now < end {
            if now >= next_sync {
                if (now / 1_000_000_000) != ((now - 8_000_000) / 1_000_000_000) {
                    network.send_announce(&mut follower, now);
                }
                network.tick(&mut follower, now);
                next_sync += 8_000_000;
            }
            while answers.first().is_some_and(|(due, _)| *due <= now) {
                let (due, bytes) = answers.remove(0);
                follower.handle_message(&bytes, due);
            }
            if let Some((request, seq)) = follower.poll_delay_req(now) {
                if follower.pending_delay.is_some() {
                    abandoned += 1;
                }
                follower.delay_req_sent(seq, now);
                sent += 1;
                let (request_header, _) = ptp::parse(&request).unwrap();
                let mut header = network.header(ptp::DELAY_RESP, seq);
                header.log_interval = network.log_delay_req;
                let bytes = ptp::write(
                    &header,
                    &Message::DelayResp {
                        receive_ns: network.ptp_at(now + network.path_ns),
                        requesting: request_header.source,
                    },
                )
                .unwrap();
                answers.push((now + 20_000_000, bytes));
            }
            now += 1_000_000;
        }
        assert_eq!(abandoned, 0, "{abandoned} of {sent} exchanges abandoned");
        // Not faster than 8 a second on average.
        assert!(sent <= 830, "{sent} in 100 s");
        assert!(sent >= 500, "{sent} in 100 s");
    }

    #[test]
    fn an_unspecified_delay_req_interval_is_taken_as_1_s() {
        // 1588's range is log -7 to 5; anything else (0x7F is "not
        // specified") gives the starting interval.
        for log in [0x7f, -128, 6, -8] {
            let mut network = Network::new(port(1));
            network.log_delay_req = log;
            let mut follower = Follower::new(0, port(9));
            network.run(&mut follower, 0, 5);
            assert!(follower.locked(), "log {log}");
            assert_eq!(follower.delay_interval_ns, 1_000_000_000, "log {log}");
        }
    }

    #[test]
    fn a_new_leader_does_not_inherit_the_last_ones_delay_req_interval() {
        let mut first = Network::new(port(1));
        first.log_delay_req = 5;
        let mut follower = Follower::new(0, port(9));
        let now = first.run(&mut follower, 0, 5);
        assert_eq!(follower.delay_interval_ns, 32_000_000_000);
        // The first leader goes quiet; the second's responses never come.
        let mut second = Network::new(port(2));
        second.drop_delay_resp = |_| true;
        second.run(&mut follower, now, 10);
        assert_eq!(follower.status().grandmaster, Some(port(2).clock));
        assert_eq!(follower.delay_interval_ns, 1_000_000_000);
    }

    #[test]
    fn a_lost_first_delay_resp_is_asked_again_after_1_s() {
        // The response to the request sent when the first lock is agreed
        // is lost; the leader allows one request in 32 s.
        let mut network = Network::new(port(1));
        network.log_delay_req = 5;
        network.drop_delay_resp = |n| n == 2;
        let mut follower = Follower::new(0, port(9));
        network.run(&mut follower, 0, 3);
        assert!(follower.locked());
    }

    #[test]
    fn a_rise_in_path_delay_is_believed_within_128_s_at_one_request_in_32_s() {
        let mut network = Network::new(port(1));
        network.log_delay_req = 5;
        let mut follower = Follower::new(0, port(9));
        let now = network.run(&mut follower, 0, 120);
        assert!((follower.status().path_delay_ns.unwrap() - DELAY_NS).abs() < 100);
        network.path_ns = DELAY_NS + 250_000;
        // 128 s for the old ones to go, and one 32 s interval.
        network.run(&mut follower, now, 128 + 32 + 2);
        let delay = follower.status().path_delay_ns.unwrap();
        assert!((delay - network.path_ns).abs() < 1_000, "delay {delay}");
        assert!(follower.locked());
    }

    #[test]
    fn a_leader_allowing_16_delay_reqs_a_second_is_asked_8_times() {
        // Slower than the leader allows is allowed; faster is not useful.
        // This pins the fast end: it passed before the slow end was
        // widened too, so it does not prove that change.
        let mut network = Network::new(port(1));
        network.log_sync = -7;
        network.log_delay_req = -4;
        let mut follower = Follower::new(0, port(9));
        let now = network.run(&mut follower, 0, 2);
        let before = network.delay_reqs;
        network.run(&mut follower, now, 10);
        network.run(&mut follower, now + 10_000_000_000, 90);
        let sent = network.delay_reqs - before;
        // 8 a second on average, at random: about 800 in 100 s.
        assert!((720..=880).contains(&sent), "{sent} in 100 s");
    }

    #[test]
    fn rides_through_software_timestamp_noise() {
        let mut network = Network::new(port(1));
        network.drift = -41e-6;
        network.jitter_ns = 300_000; // each arrival up to 0.3 ms late
        let mut follower = Follower::new(0, port(9));
        let end = network.run(&mut follower, 0, 20);

        let status = follower.status();
        assert!(follower.locked());
        assert!(
            (status.drift_ppm + 41.0).abs() < 5.0,
            "drift {}",
            status.drift_ppm
        );
        // Lateness is one-sided, so the fit sits about its mean (150 µs)
        // late, less what the delay measurement absorbs.
        let error = error_ns(&follower, &network, end);
        assert!(error.abs() < 200_000, "error {error} ns");
    }

    #[test]
    fn ignores_other_domains_and_lesser_leaders() {
        let mut best = Network::new(port(1));
        best.priority1 = 100;
        let mut lesser = Network::new(port(2));
        lesser.priority1 = 200;
        let mut follower = Follower::new(0, port(9));

        // The lesser leader is heard first and followed.
        lesser.run(&mut follower, 0, 2);
        assert_eq!(follower.status().leader, Some(port(2)));
        // A better one appears and takes over; the old one's Sync is ignored.
        let end = best.run(&mut follower, 2_000_000_000, 4);
        assert_eq!(follower.status().leader, Some(port(1)));
        let count = follower.status().sync_count;
        lesser.send_announce(&mut follower, end);
        lesser.tick(&mut follower, end);
        assert_eq!(follower.status().leader, Some(port(1)));
        assert_eq!(follower.status().sync_count, count);

        // Another domain is never heard at all.
        let mut other = Follower::new(5, port(9));
        best.run(&mut other, 0, 2);
        assert_eq!(other.status().state, LockState::NoLeader);
        assert!(other.clock().is_none());
    }

    #[test]
    fn drops_a_leader_that_goes_quiet() {
        let mut network = Network::new(port(1));
        let mut follower = Follower::new(0, port(9));
        let end = network.run(&mut follower, 0, 5);
        assert!(follower.locked());
        assert!(follower.poll_delay_req(end + 7_000_000_000).is_none());
        assert_eq!(follower.status().state, LockState::NoLeader);
        assert!(follower.clock().is_none());
    }

    /// Messages from a leader whose times and corrections are as large,
    /// small and contradictory as the wire allows.
    pub(crate) fn hostile_messages(leader: PortIdentity) -> Vec<Vec<u8>> {
        let most = 9_223_372_035_999_999_999i64;
        let mut out = Vec::new();
        for (k, (origin, correction)) in [
            (most, i64::MAX),
            (0, i64::MIN),
            (most, i64::MIN),
            (0, i64::MAX),
            (most, 0),
            (0, 0),
        ]
        .into_iter()
        .cycle()
        .take(60)
        .enumerate()
        {
            let sequence = k as u16;
            let header = |message_type, flags| Header {
                message_type,
                domain: 0,
                flags,
                correction,
                source: leader,
                sequence_id: sequence,
                log_interval: 0,
            };
            let mut push = |header: Header, message: Message| {
                out.push(ptp::write(&header, &message).unwrap());
            };
            if k % 2 == 0 {
                push(
                    header(ptp::ANNOUNCE, 0),
                    Message::Announce(announce(128, leader)),
                );
            }
            push(header(ptp::SYNC, 0), Message::Sync { origin_ns: origin });
            push(
                header(ptp::SYNC, ptp::FLAG_TWO_STEP),
                Message::Sync { origin_ns: 0 },
            );
            push(
                header(ptp::FOLLOW_UP, 0),
                Message::FollowUp {
                    precise_origin_ns: origin,
                },
            );
            push(
                header(ptp::DELAY_RESP, 0),
                Message::DelayResp {
                    receive_ns: origin,
                    requesting: port(9),
                },
            );
        }
        out
    }

    #[test]
    fn an_announce_255_steps_removed_is_ignored() {
        let network = Network::new(port(1));
        let mut follower = Follower::new(0, port(9));
        let mut header = network.header(ptp::ANNOUNCE, 0);
        header.log_interval = 0;
        let mut far = announce(1, port(1));
        far.steps_removed = 255;
        let bytes = ptp::write(&header, &Message::Announce(far)).unwrap();
        for second in 0..5 {
            follower.handle_message(&bytes, second * 1_000_000_000);
        }
        assert_eq!(follower.status().state, LockState::NoLeader);
        // One step fewer is a leader like any other, once qualified
        // (9.3.2.5: two Announces with distinct sequenceIds).
        far.steps_removed = 254;
        let bytes = ptp::write(&header, &Message::Announce(far)).unwrap();
        follower.handle_message(&numbered(&bytes, 1), 5_000_000_000);
        follower.handle_message(&numbered(&bytes, 2), 6_000_000_000);
        assert_eq!(follower.status().state, LockState::Locking);
    }

    /// `announce` heard at `now`, and a one-step Sync from the same leader
    /// just after: for tests of Announce timing, whose leaders are not to
    /// be dropped for sending no Sync.
    fn announced(follower: &mut Follower, announce: &[u8], now: i64) {
        // The same bytes each time, numbered by the second.
        let mut announce = announce.to_vec();
        announce[30..32].copy_from_slice(&((now / 1_000_000_000) as u16).to_be_bytes());
        follower.handle_message(&announce, now);
        let mut network = Network::new(port(1));
        network.two_step = false;
        let mut header = network.header(ptp::SYNC, 1);
        header.log_interval = 0;
        let sync = ptp::write(
            &header,
            &Message::Sync {
                origin_ns: network.ptp_at(now),
            },
        )
        .unwrap();
        follower.handle_message(&sync, now);
    }

    /// An Announce from `port(1)` stating log interval `log`.
    fn announce_bytes(log: i8) -> Vec<u8> {
        let network = Network::new(port(1));
        let mut header = network.header(ptp::ANNOUNCE, 0);
        header.log_interval = log;
        ptp::write(
            &header,
            &Message::Announce(announce(network.priority1, port(1))),
        )
        .unwrap()
    }

    /// The leader followed: when its last Announce came, its receipt
    /// time-out's fixed part (four intervals and at least 6 s under
    /// AES67) and the random part drawn at that Announce (IEEE 1588-2019
    /// 9.2.6.12 as amended: uniform from 0 to one interval).
    fn receipt_timeout(follower: &Follower) -> (i64, i64, i64) {
        let leader = follower.leader.as_ref().expect("a leader is followed");
        (
            leader.last_seen_ns,
            leader.timeout_ns,
            leader.receipt_extra_ns,
        )
    }

    /// Checks that the leader followed is kept up to its last Announce,
    /// the fixed part `timeout_ns` and a random part below `interval_ns`,
    /// and dropped 1 ns later. Gives the random part.
    fn dropped_after(
        follower: &mut Follower,
        timeout_ns: i64,
        interval_ns: i64,
        case: &str,
    ) -> i64 {
        let (last, fixed, extra) = receipt_timeout(follower);
        assert_eq!(fixed, timeout_ns, "{case}: fixed part");
        assert!(
            (0..interval_ns).contains(&extra),
            "{case}: random part {extra}"
        );
        follower.poll_delay_req(last + fixed + extra);
        assert_eq!(follower.status().state, LockState::Locking, "{case}: kept");
        follower.poll_delay_req(last + fixed + extra + 1);
        assert_eq!(
            follower.status().state,
            LockState::NoLeader,
            "{case}: dropped"
        );
        extra
    }

    #[test]
    fn a_leader_heard_twice_is_timed_out_by_the_interval_it_states() {
        // Heard twice, one stated interval apart (it qualifies, 9.3.2.5),
        // so no gap longer than it states: four of the interval it
        // states, and at least 6 s, as 0.1.0-alpha.4 had it (6 s at log
        // -3 and 0, 8 s at log 1, 16 s at log 2, 64 s at log 4), and the
        // random part of up to one interval (9.2.6.12).
        for (log, timeout_ns) in [
            (-3i8, 6_000_000_000i64),
            (0, 6_000_000_000),
            (1, 8_000_000_000),
            (2, 16_000_000_000),
            (4, 64_000_000_000),
        ] {
            let bytes = announce_bytes(log);
            let stated = if log >= 0 {
                1_000_000_000i64 << log
            } else {
                1_000_000_000 >> -log
            };
            let mut follower = Follower::new(0, port(9));
            follower.handle_message(&numbered(&bytes, 1), 0);
            assert_eq!(
                follower.status().state,
                LockState::NoLeader,
                "log {log}: once"
            );
            follower.handle_message(&numbered(&bytes, 2), stated);
            let interval = stated.max(1_000_000_000);
            dropped_after(&mut follower, timeout_ns, interval, &format!("log {log}"));
        }
        // Gaps of 2 s and 5 s: the larger sets it to 20 s, and the random
        // part to up to 5 s.
        let bytes = announce_bytes(-3);
        let mut follower = Follower::new(0, port(9));
        follower.handle_message(&numbered(&bytes, 1), 0);
        follower.handle_message(&numbered(&bytes, 2), 2_000_000_000);
        follower.handle_message(&numbered(&bytes, 3), 7_000_000_000);
        dropped_after(
            &mut follower,
            20_000_000_000,
            5_000_000_000,
            "gaps 2 s and 5 s",
        );
    }

    #[test]
    fn a_leader_back_from_an_outage_is_judged_by_its_gaps_since() {
        // A leader announcing once a second goes quiet (and is dropped),
        // comes back, announces a few more times and dies. Back, it is
        // followed once it qualifies again, on its second Announce
        // (9.3.2.5). Its gaps from before were short, so the outage is not
        // taken for one of them: it is timed out as any 1 s leader is, 6 s
        // after its last and the random part of up to 1 s (9.2.6.12).
        let bytes = announce_bytes(0);
        for outage_s in [10i64, 65, 200] {
            for more in 1..=4i64 {
                let mut follower = Follower::new(0, port(9));
                let mut now = 0;
                for _ in 0..20 {
                    announced(&mut follower, &bytes, now);
                    follower.poll_delay_req(now);
                    now += 1_000_000_000;
                }
                now += (outage_s - 1) * 1_000_000_000;
                follower.poll_delay_req(now);
                assert_eq!(follower.status().state, LockState::NoLeader);
                for k in 0..more {
                    announced(&mut follower, &bytes, now + k * 1_000_000_000);
                }
                let case = format!("{outage_s} s out, {more} more");
                if more == 1 {
                    assert_eq!(follower.status().state, LockState::NoLeader, "{case}");
                    continue;
                }
                dropped_after(&mut follower, 6_000_000_000, 1_000_000_000, &case);
            }
        }
    }

    #[test]
    fn a_leader_slower_than_it_says_qualifies_once_a_gap_of_it_is_known() {
        // It says 1 s but sends every 8 s (or 16 s). Its first two
        // Announces are further apart than its window (four of the 1 s it
        // states, at least 4 s), so it does not qualify on them
        // (9.3.2.5); the gap between them is then known, and its window
        // is four of that gap, so it qualifies on its third. From then on
        // it is timed out by that gap: 4 x 8 s (4 x 16 s) and a random
        // part of up to one gap (9.2.6.12), and never dropped.
        for (every_s, timeout_ns) in [(8i64, 32_000_000_000i64), (16, 64_000_000_000)] {
            let bytes = announce_bytes(0);
            let mut follower = Follower::new(0, port(9));
            let every = every_s * 1_000_000_000;
            announced(&mut follower, &bytes, 0);
            announced(&mut follower, &bytes, every);
            assert_eq!(
                follower.status().state,
                LockState::NoLeader,
                "every {every_s} s"
            );
            announced(&mut follower, &bytes, 2 * every);
            assert_eq!(
                follower.status().state,
                LockState::Locking,
                "every {every_s} s"
            );
            let mut drops = 0;
            for k in 3..40 {
                for t in [k * every - 1, k * every] {
                    follower.poll_delay_req(t);
                    if follower.status().state == LockState::NoLeader {
                        drops += 1;
                    }
                }
                announced(&mut follower, &bytes, k * every);
            }
            assert_eq!(drops, 0, "every {every_s} s");
            dropped_after(
                &mut follower,
                timeout_ns,
                every,
                &format!("every {every_s} s"),
            );
        }
    }

    #[test]
    fn a_follower_switches_to_a_better_leader_once_it_qualifies() {
        // 0.1.0-alpha.4 switched on the first Announce of a better clock;
        // now it must qualify (two Announces in its window) first, so that
        // a better identity heard once unseats nobody. With no leader yet
        // the first must qualify too (9.3.2.5).
        let a = announce_bytes(0);
        let network = Network::new(port(2));
        let mut header = network.header(ptp::ANNOUNCE, 0);
        header.log_interval = 0;
        let b = ptp::write(&header, &Message::Announce(announce(1, port(2)))).unwrap();
        for serving in [false, true] {
            let mut follower = Follower::new(0, port(9));
            if !serving {
                follower.handle_message(&numbered(&a, 1), 0);
                follower.handle_message(&numbered(&a, 2), 1_000_000_000);
            }
            follower.handle_message(&numbered(&b, 1), 1_500_000_000);
            let first = follower.status().leader;
            follower.handle_message(&numbered(&b, 2), 2_500_000_000);
            let second = follower.status().leader;
            if serving {
                assert_eq!((first, second), (None, Some(port(2))));
            } else {
                assert_eq!((first, second), (Some(port(1)), Some(port(2))));
            }
        }
    }

    #[test]
    fn the_guard_waits_48_s_after_a_clock_heard_once_or_twice() {
        let better = announce(1, port(1));
        for heard in 1..=2i64 {
            let mut guard = ServeGuard::default();
            for k in 0..heard {
                guard.heard(port(1), &better, 0, k * 1_000_000_000);
            }
            let last = (heard - 1) * 1_000_000_000;
            assert!(guard.holds(last + 48_000_000_000), "heard {heard}");
            assert!(!guard.holds(last + 48_000_000_001), "heard {heard}");
        }
    }

    #[test]
    fn the_guard_waits_as_long_as_a_follower_would() {
        // As the follower's time-out: four of the largest of the last four
        // gaps, at least 6 s. Gaps 1, 7, 1: 28 s after the last Announce.
        let better = announce(1, port(1));
        let mut guard = ServeGuard::default();
        for at in [0i64, 1, 8, 9] {
            guard.heard(port(1), &better, 0, at * 1_000_000_000);
        }
        assert!(guard.holds(9_000_000_000 + 28_000_000_000));
        assert!(!guard.holds(9_000_000_000 + 28_000_000_001));
        // Regular 1 s gaps: 6 s. A stated 2 s interval: 8 s.
        for (log, wait_ns) in [(0i8, 6_000_000_000i64), (1, 8_000_000_000)] {
            let mut guard = ServeGuard::default();
            for at in 0..10i64 {
                guard.heard(port(1), &better, log, at * 1_000_000_000);
            }
            assert!(guard.holds(9_000_000_000 + wait_ns), "log {log}");
            assert!(!guard.holds(9_000_000_000 + wait_ns + 1), "log {log}");
        }
        // A gap over 16 s counts as 16 s: 64 s.
        let mut guard = ServeGuard::default();
        for at in [0i64, 1, 31, 32] {
            guard.heard(port(1), &better, 0, at * 1_000_000_000);
        }
        assert!(guard.holds(32_000_000_000 + 64_000_000_000));
        assert!(!guard.holds(32_000_000_000 + 64_000_000_001));
        // Heard once, stating log 4 (16 s): as a follower would hold it,
        // 64 s, not 48 s.
        let mut guard = ServeGuard::default();
        guard.heard(port(1), &better, 4, 0);
        assert!(guard.holds(64_000_000_000));
        assert!(!guard.holds(64_000_000_001));
        // Only the last four gaps count.
        let mut guard = ServeGuard::default();
        for at in [0i64, 15, 16, 17, 18, 19] {
            guard.heard(port(1), &better, 0, at * 1_000_000_000);
        }
        assert!(!guard.holds(19_000_000_000 + 6_000_000_001));
        // An Announce 255 steps removed is not heard at all.
        let mut far = better;
        far.steps_removed = 255;
        let mut guard = ServeGuard::default();
        guard.heard(port(1), &far, 0, 0);
        assert!(!guard.holds(1));
    }

    #[test]
    fn the_guard_forgets_a_clock_64_s_after_its_last_announce() {
        // Regular 1 s gaps, silent for `silent_s`, then three Announces 1 s
        // apart. Kept (63 s), the silence counts as a 16 s gap: 64 s.
        // Forgotten (65 s, 200 s), only the two new gaps count: 6 s.
        let better = announce(1, port(1));
        for (silent_s, wait_ns) in [
            (63i64, 64_000_000_000i64),
            (65, 6_000_000_000),
            (200, 6_000_000_000),
        ] {
            let mut guard = ServeGuard::default();
            for at in 0..10i64 {
                guard.heard(port(1), &better, 0, at * 1_000_000_000);
            }
            let back = 9_000_000_000 + silent_s * 1_000_000_000;
            assert!(!guard.holds(back - 1));
            for k in 0..3 {
                guard.heard(port(1), &better, 0, back + k * 1_000_000_000);
            }
            let last = back + 2_000_000_000;
            assert!(guard.holds(last + wait_ns), "silent {silent_s} s");
            assert!(!guard.holds(last + wait_ns + 1), "silent {silent_s} s");
        }
    }

    /// Announces from `network` once a second, and no Sync, from `start`
    /// for `seconds`, polling every 125 ms. Returns when the follower said
    /// its Syncs did not come, and what it did ([`NoSync::barred_ns`]).
    fn announce_only(
        network: &Network,
        follower: &mut Follower,
        start: i64,
        seconds: i64,
    ) -> Option<(i64, Option<i64>)> {
        let mut said = None;
        for step in 0..seconds * 8 {
            let now = start + step * 125_000_000;
            if step % 8 == 0 {
                network.send_announce(follower, now);
            }
            follower.poll_delay_req(now);
            if let Some(no_sync) = follower.take_no_sync() {
                assert_eq!(
                    (no_sync.port, no_sync.grandmaster),
                    (network.leader, network.leader.clock)
                );
                assert!(said.is_none(), "said twice");
                said = Some((now, no_sync.barred_ns));
                assert!(!follower.locked());
            }
        }
        said
    }

    #[test]
    fn the_only_leader_with_a_5_s_sync_gap_is_held_unlocked_not_barred_and_resumes() {
        let mut network = Network::new(port(1));
        let mut follower = Follower::new(0, port(9));
        let end = network.run(&mut follower, 0, 20);
        assert!(follower.locked());
        let held = follower.clock().unwrap();
        let last_sync = end - 125_000_000 + DELAY_NS;

        // Syncs every 125 ms, stated so: overdue 2 s after the last; the
        // next Announce shows the leader still there; 1 s after that its
        // Syncs are said not to come. Until then it is locked, as ever.
        let mut now = end;
        while now < last_sync + 2_000_000_000 {
            if (now / 125_000_000) % 8 == 0 {
                network.send_announce(&mut follower, now);
            }
            follower.poll_delay_req(now);
            assert!(follower.locked(), "unlocked early at {now}");
            now += 125_000_000;
        }
        let resume = last_sync + 5_000_000_000;
        let seconds = (resume - now) / 1_000_000_000 + 1;
        let (said, barred) = announce_only(&network, &mut follower, now, seconds).expect("said");
        let after = said - last_sync;
        assert!(
            after > 3_000_000_000 && after <= 4_125_000_000,
            "after {after} ns"
        );
        // No other leader is known: it is not barred and stays followed,
        // unlocked, its last fit held (no time is given from it).
        assert_eq!(barred, None);
        assert!(!follower.barred(port(1), said));
        assert_eq!(follower.status().leader, Some(port(1)));
        assert_eq!(follower.status().state, LockState::Locking);
        assert_eq!(follower.clock(), Some(held));
        assert_eq!(follower.take_lost(), None, "no LeaderLost with it");

        // Its Syncs come back 5 s after the last: locked on the first,
        // with no fresh start (the measurements are kept).
        let now = last_sync + 5_000_000_000 + 125_000_000;
        let before = follower.status().sync_count;
        network.tick(&mut follower, now);
        assert!(follower.locked(), "not locked on the first Sync back");
        assert_eq!(follower.status().sync_count, before + 1);
        assert!(follower.samples.len() > LOCK_SAMPLES);
        assert_eq!(follower.take_no_sync(), None);
    }

    #[test]
    fn a_hold_longer_than_the_window_is_measured_afresh() {
        // Past WINDOW_NS (16 s) every measurement is older than the fit
        // keeps: the first Sync back starts the fit again, and the lock
        // comes after LOCK_SAMPLES Syncs, as on first following.
        let mut network = Network::new(port(1));
        let mut follower = Follower::new(0, port(9));
        let end = network.run(&mut follower, 0, 20);
        let said = announce_only(&network, &mut follower, end, 18).expect("said");
        assert_eq!(said.1, None);
        let back = end + 18_000_000_000;
        network.tick(&mut follower, back);
        assert!(!follower.locked());
        assert_eq!(follower.samples.len(), 1);
        network.run(&mut follower, back + 125_000_000, 2);
        assert!(follower.locked());
    }

    #[test]
    fn a_leader_that_never_syncs_is_followed_unlocked_while_no_other_is_known() {
        let network = Network::new(port(1));
        let mut follower = Follower::new(0, port(9));
        // Followed at 1 s, once it qualifies on its second Announce
        // (IEEE 1588-2019 9.3.2.5); a Sync overdue at 9 s, the Announce at
        // 10 s shows it there; said 2 s after that (an interval of 1 s
        // taken while none is stated). Never barred, never left.
        let (said, barred) = announce_only(&network, &mut follower, 0, 120).expect("said");
        assert_eq!((said, barred), (12_125_000_000, None));
        assert_eq!(follower.status().leader, Some(port(1)));
        assert!(!follower.locked());
        assert!(follower.barred.is_empty());
    }

    /// A best clock that only announces, and a backup that announces and
    /// syncs, from 0 for `seconds`; the follower polled every 125 ms. Gives
    /// each NoSync said, with when.
    fn best_without_sync_and_a_backup(
        follower: &mut Follower,
        best_first: bool,
        seconds: i64,
        mut each: impl FnMut(&mut Follower, i64),
    ) -> Vec<(i64, NoSync)> {
        let mut best = Network::new(port(1));
        best.priority1 = 100;
        let mut backup = Network::new(port(2));
        backup.priority1 = 200;
        let mut said = Vec::new();
        let mut now = 0;
        for step in 0..seconds * 8 {
            if step % 8 == 0 {
                let (first, second) = if best_first {
                    (&best, &backup)
                } else {
                    (&backup, &best)
                };
                first.send_announce(follower, now);
                second.send_announce(follower, now + 1_000);
            }
            backup.tick(follower, now);
            follower.poll_delay_req(now);
            if let Some(no_sync) = follower.take_no_sync() {
                said.push((now, no_sync));
            }
            each(follower, now);
            now += 125_000_000;
        }
        said
    }

    #[test]
    fn the_election_moves_on_from_a_leader_that_sends_no_sync() {
        let mut follower = Follower::new(0, port(9));
        // The best is heard first, and followed once both qualify at 1 s
        // (9.3.2.5), until its Syncs are said not to come; the backup,
        // qualified long since, is followed at once and locks; the best is
        // barred 10 s and not taken back meanwhile.
        let mut barred_from = None;
        let said = best_without_sync_and_a_backup(&mut follower, true, 21, |follower, now| {
            match barred_from {
                None if follower.status().leader == Some(port(2)) => barred_from = Some(now),
                None if now < 1_000_000_000 => {
                    assert_eq!(follower.status().leader, None, "at {now}");
                }
                None => {
                    assert_eq!(follower.status().leader, Some(port(1)), "at {now}");
                    assert!(!follower.locked());
                }
                Some(from) if now < from + FIRST_BAR_NS => {
                    assert_eq!(follower.status().leader, Some(port(2)), "at {now}");
                    assert!(follower.barred(port(1), now));
                }
                Some(_) => {}
            }
        });
        // Followed from 1 s; a Sync overdue at 9 s, its Announce at 10 s;
        // 2 s more.
        let (at, first) = said[0];
        assert!(at <= 12_250_000_000, "{at}");
        assert_eq!(first.barred_ns, Some(FIRST_BAR_NS));
        assert_eq!(Some(at), barred_from);
        assert_eq!(follower.status().leader, Some(port(2)));
        assert!(follower.locked());
    }

    #[test]
    fn a_healthy_leader_is_not_left_for_a_better_one_that_sends_no_sync() {
        // The backup has qualified (9.3.2.5) by 0 and is followed; the
        // best qualifies on its second Announce, 1 s in, and waits for its
        // first Sync, which never comes: the backup stays the parent,
        // locked from when it first locked, and the best is barred 10 s
        // (8 s, its next Announce, 2 s).
        let mut follower = Follower::new(0, port(9));
        let mut backup = Network::new(port(2));
        backup.priority1 = 200;
        backup.send_qualifying_announces(&mut follower, 0);
        let mut locked_since = None;
        let said = best_without_sync_and_a_backup(&mut follower, false, 21, |follower, now| {
            assert_eq!(follower.status().leader, Some(port(2)), "at {now}");
            match locked_since {
                None if follower.locked() => locked_since = Some(now),
                None => {}
                Some(_) => assert!(follower.locked(), "at {now}"),
            }
        });
        let (at, first) = said[0];
        assert_eq!(first.port, port(1));
        assert!(at <= 12_250_000_000, "{at}");
        assert_eq!(first.barred_ns, Some(FIRST_BAR_NS));
        assert!(locked_since.is_some_and(|at| at < 2_000_000_000));
    }

    /// The election as IEEE 1588-2019 9.3.2.3 has it: Announces alone are
    /// weighed. The better leader is followed once it has qualified, with no
    /// time from it while it sends no Sync, and is neither waited for nor
    /// barred.
    #[test]
    fn under_the_standard_election_a_better_leader_needs_no_sync() {
        let mut follower = Follower::new(0, port(9));
        follower.set_needs_sync(false);
        let mut backup = Network::new(port(2));
        backup.priority1 = 200;
        backup.send_qualifying_announces(&mut follower, 0);
        let mut moved_at = None;
        let said = best_without_sync_and_a_backup(&mut follower, false, 40, |follower, now| {
            let leader = follower.status().leader;
            match moved_at {
                None if leader == Some(port(1)) => moved_at = Some(now),
                None => assert_eq!(leader, Some(port(2)), "at {now}"),
                Some(_) => {
                    assert_eq!(leader, Some(port(1)), "at {now}");
                    assert!(!follower.locked(), "at {now}");
                    assert!(!follower.barred(port(1), now));
                }
            }
        });
        // At its second Announce.
        assert!(
            moved_at.is_some_and(|at| at <= 1_250_000_000),
            "{moved_at:?}"
        );
        // That it sends none is still said.
        assert!(said.iter().all(|(_, n)| n.barred_ns.is_none()), "{said:?}");
        assert_eq!(said.len(), 1);
    }

    #[test]
    fn a_leader_barred_again_within_10_minutes_is_barred_twice_as_long_up_to_60_s() {
        let mut follower = Follower::new(0, port(9));
        let said = best_without_sync_and_a_backup(&mut follower, false, 400, |_, _| {});
        let bars: Vec<i64> = said
            .iter()
            .map(|(_, n)| n.barred_ns.expect("barred: the backup is there"))
            .collect();
        let s = 1_000_000_000;
        assert!(
            bars.starts_with(&[10 * s, 20 * s, 40 * s, 60 * s, 60 * s]),
            "{bars:?}"
        );
        // Each time: barred, then heard afresh, qualified (two Announces),
        // followed being better, and said again 8 s and a window later.
        for pair in said.windows(2) {
            let ((at, n), (next, _)) = (pair[0], pair[1]);
            let gap = next - at - n.barred_ns.unwrap();
            assert!((10 * s..=13 * s).contains(&gap), "{gap}");
        }

        // Ten minutes after its last bar ended, a bar is 10 s again.
        let (at, last) = *said.last().unwrap();
        let ended = at + last.barred_ns.unwrap();
        follower.bar(port(1), ended + 600 * s - 1);
        assert_eq!(follower.bar(port(1), ended + 1_300 * s), 10 * s);
    }

    #[test]
    fn a_healthy_leader_is_kept_through_a_short_sync_gap_and_an_outage() {
        for (gap_ns, announcing) in [
            // Syncs lost for 1.9 s with Announces coming: under 2 s.
            (1_900_000_000i64, true),
            // For 2.9 s: overdue, an Announce comes, and the Syncs return
            // within the second after it.
            (2_900_000_000, true),
            // Both gone for 4 s (past the Sync time-out, short of the
            // Announce one), then back: the Announce comes first, and its
            // Sync just after.
            (4_000_000_000, false),
        ] {
            let mut network = Network::new(port(1));
            let mut follower = Follower::new(0, port(9));
            let mut now = network.run(&mut follower, 0, 5);
            let resume = now + gap_ns;
            while now < resume {
                if announcing && (now / 125_000_000) % 8 == 0 {
                    network.send_announce(&mut follower, now);
                }
                follower.poll_delay_req(now);
                now += 125_000_000;
            }
            network.run(&mut follower, now, 10);
            let case = format!("gap {gap_ns} ns, announcing {announcing}");
            assert_eq!(follower.take_no_sync(), None, "{case}");
            assert!(follower.locked(), "{case}");
            assert_eq!(follower.status().leader, Some(port(1)), "{case}");
        }
    }

    #[test]
    fn a_stray_better_announce_every_7_s_no_longer_keeps_a_follower_unlocked() {
        // A leader syncing and announcing as usual, and a better clock
        // that sends one Announce every 7 s and never a Sync. Before the
        // Sync rule the follower switched to the stray at each Announce
        // and was unlocked 570 s of 600 (the figure in docs/STATUS.md);
        // with the Sync rule and qualifying, 136 s. Now the stray, once
        // qualified (its third Announce), only waits to take over: the
        // leader is followed, and locked, until the stray's first Sync,
        // which never comes. Its Syncs are said not to come as before (8 s
        // after it qualified, its next Announce, 2 s more) and it is barred:
        // 10 s, then 20 s, 40 s, 60 s.
        let mut leader = Network::new(port(1));
        let mut follower = Follower::new(0, port(9));
        let stray = {
            let network = Network::new(port(2));
            let mut header = network.header(ptp::ANNOUNCE, 0);
            header.log_interval = 0;
            ptp::write(&header, &Message::Announce(announce(1, port(2)))).unwrap()
        };
        let mut now = leader.run(&mut follower, 0, 10);
        let (mut unlocked, mut said) = (0i64, Vec::new());
        for step in 0..600 * 8 {
            if step % 8 == 0 {
                leader.send_announce(&mut follower, now);
            }
            if step % 56 == 0 {
                follower.handle_message(&numbered(&stray, (step / 56) as u16), now);
            }
            leader.tick(&mut follower, now);
            follower.poll_delay_req(now);
            if let Some(no_sync) = follower.take_no_sync() {
                assert_eq!(no_sync.port, port(2));
                said.push(no_sync.barred_ns);
            }
            assert_eq!(follower.status().leader, Some(port(1)), "at {now}");
            if !follower.locked() {
                unlocked += 125_000_000;
            }
            now += 125_000_000;
        }
        let s = 1_000_000_000;
        assert!(said.iter().all(Option::is_some), "{said:?}");
        assert!(
            said.starts_with(&[Some(10 * s), Some(20 * s), Some(40 * s), Some(60 * s)]),
            "{said:?}"
        );
        // Measured: 0 s unlocked of 600.
        assert_eq!(unlocked, 0, "unlocked {} ms of 600 s", unlocked / 1_000_000);
    }

    #[test]
    fn a_better_leader_that_syncs_takes_over_at_its_first_sync() {
        // A leader locked, and a better clock that announces from 0 and
        // starts its Syncs at 3 s. It qualifies on its second Announce (1 s)
        // and waits: the leader stays the parent, and locked, until the
        // better one's first Sync with its Follow_Up. Then it is followed,
        // measured afresh, and locked after 8 Syncs and a delay exchange.
        let mut leader = Network::new(port(1));
        leader.priority1 = 128;
        let mut better = Network::new(port(2));
        better.priority1 = 100;
        let mut follower = Follower::new(0, port(9));
        let start = leader.run(&mut follower, 0, 10);
        let mut switched = None;
        let mut relocked = None;
        for step in 0..10 * 8 {
            let now = start + step * 125_000_000;
            if step % 8 == 0 {
                leader.send_announce(&mut follower, now);
                better.send_announce(&mut follower, now + 1_000);
            }
            // The old leader answers Delay_Reqs only while followed (the
            // harness answers whatever is asked).
            if switched.is_none() {
                leader.tick(&mut follower, now + 2_000);
            }
            if now >= start + 3_000_000_000 {
                better.tick(&mut follower, now + 3_000);
            }
            follower.poll_delay_req(now + 4_000);
            let parent = follower.status().leader;
            match switched {
                None if parent == Some(port(2)) => {
                    switched = Some(now);
                    // At its first Sync, measured.
                    assert_eq!(now, start + 3_000_000_000);
                    assert_eq!(follower.samples.len(), 1);
                }
                None => {
                    assert_eq!(parent, Some(port(1)), "at {now}");
                    assert!(follower.locked(), "at {now}");
                }
                Some(_) => {
                    assert_eq!(parent, Some(port(2)));
                    if relocked.is_none() && follower.locked() {
                        relocked = Some(now);
                    }
                }
            }
        }
        let switched = switched.expect("switched");
        let took = relocked.expect("locked to the better one") - switched;
        // 8 Syncs at 125 ms, and the Delay_Req due once the fit has one.
        assert!(took <= 1_250_000_000, "{took} ns");
        assert_eq!(follower.take_no_sync(), None);
    }

    #[test]
    fn a_leader_that_goes_while_a_better_one_waits_hands_over_to_it() {
        // While the better one waits for its first Sync, the leader's own
        // Announces and Syncs stop: at its receipt time-out it is lost, as
        // ever, and the one waiting is followed at once.
        let mut leader = Network::new(port(1));
        let better = Network::new(port(2));
        let mut follower = Follower::new(0, port(9));
        let start = leader.run(&mut follower, 0, 10);
        // Numbered by the second, so that it qualifies (9.3.2.5).
        let announce_better = |follower: &mut Follower, now: i64| {
            let mut header = better.header(ptp::ANNOUNCE, (now / 1_000_000_000) as u16);
            header.log_interval = 0;
            let bytes = ptp::write(&header, &Message::Announce(announce(100, port(2)))).unwrap();
            follower.handle_message(&bytes, now);
        };
        announce_better(&mut follower, start);
        announce_better(&mut follower, start + 1_000_000_000);
        assert_eq!(follower.status().leader, Some(port(1)));
        for second in 2..10 {
            let now = start + second * 1_000_000_000;
            announce_better(&mut follower, now);
            follower.poll_delay_req(now);
        }
        assert_eq!(follower.take_lost(), Some(port(1).clock));
        assert_eq!(follower.status().leader, Some(port(2)));
    }

    #[test]
    fn a_new_identity_must_qualify_before_it_displaces_the_leader() {
        // Better clocks, each announcing once under a new identity: none
        // is followed, and the leader stays locked throughout.
        let mut leader = Network::new(port(1));
        let mut follower = Follower::new(0, port(9));
        let mut now = leader.run(&mut follower, 0, 5);
        for n in 0..200u8 {
            let stranger = {
                let network = Network::new(port(n.wrapping_add(10)));
                let mut header = network.header(ptp::ANNOUNCE, 0);
                header.log_interval = 0;
                let better = announce(1, port(n.wrapping_add(10)));
                ptp::write(&header, &Message::Announce(better)).unwrap()
            };
            if n % 8 == 0 {
                leader.send_announce(&mut follower, now);
            }
            follower.handle_message(&stranger, now);
            leader.tick(&mut follower, now);
            follower.poll_delay_req(now);
            assert_eq!(follower.status().leader, Some(port(1)));
            assert!(follower.locked());
            now += 125_000_000;
        }
        // With no leader followed, the first heard is not followed on one
        // Announce either (IEEE 1588-2019 9.3.2.5), but on its second.
        let mut alone = Follower::new(0, port(9));
        let stranger = Network::new(port(3));
        stranger.send_announce(&mut alone, 0);
        assert_eq!(alone.status().leader, None);
        stranger.send_announce(&mut alone, 1_000_000_000);
        assert_eq!(alone.status().leader, Some(port(3)));
    }

    #[test]
    fn the_leaders_barred_are_bounded() {
        let mut follower = Follower::new(0, port(9));
        for n in 0..100u8 {
            follower.bar(port(n), n as i64);
            assert!(follower.barred.len() <= MAX_BARRED);
        }
        // The newest are held; the bar of each runs its 10 s.
        assert!(follower.barred(port(99), FIRST_BAR_NS + 98));
        assert!(!follower.barred(port(99), FIRST_BAR_NS + 99));
        assert!(!follower.barred(port(0), 1));
    }

    #[test]
    fn a_flood_of_new_identities_does_not_push_out_a_qualified_backup() {
        let mut leader = Network::new(port(1));
        leader.priority1 = 100;
        let mut follower = Follower::new(0, port(9));
        let backup = {
            let network = Network::new(port(2));
            let mut header = network.header(ptp::ANNOUNCE, 0);
            header.log_interval = 0;
            ptp::write(&header, &Message::Announce(announce(150, port(2)))).unwrap()
        };
        let mut now = leader.run(&mut follower, 0, 3);
        // The backup qualifies while the leader is followed.
        follower.handle_message(&numbered(&backup, 1000), now - 2_000_000_000);
        follower.handle_message(&numbered(&backup, 1001), now - 1_000_000_000);
        // The leader goes quiet. The backup announces every second, and
        // between its Announces come 50 from identities never heard before
        // or after (to the follower, each a new foreign leader).
        let mut strangers = 0u32;
        let mut followed = None;
        for second in 0..12 {
            follower.handle_message(&numbered(&backup, second as u16), now);
            for _ in 0..50 {
                strangers += 1;
                let stranger = PortIdentity {
                    clock: ClockIdentity([
                        2,
                        0,
                        0,
                        0xff,
                        0xfe,
                        0,
                        (strangers >> 8) as u8,
                        strangers as u8,
                    ]),
                    port: 1,
                };
                let network = Network::new(stranger);
                let mut header = network.header(ptp::ANNOUNCE, 0);
                header.log_interval = 0;
                let bytes =
                    ptp::write(&header, &Message::Announce(announce(120, stranger))).unwrap();
                now += 10_000_000;
                follower.handle_message(&bytes, now);
                assert!(follower.foreign.len() <= MAX_FOREIGN);
                follower.poll_delay_req(now);
                if followed.is_none() && follower.status().leader != Some(port(1)) {
                    followed = Some((second, follower.status().leader));
                }
            }
            now += 500_000_000;
        }
        // When the leader was dropped, the backup's record, qualified, was
        // still there, and it was followed at once. (A clock first heard
        // during such a flood is pushed out before its second Announce:
        // it cannot qualify until the flood stops.)
        assert_eq!(followed.map(|(_, leader)| leader), Some(Some(port(2))));
    }

    #[test]
    fn a_flood_of_new_identities_does_not_push_a_regular_clock_out_of_the_guard() {
        let mut guard = ServeGuard::default();
        let regular = announce(1, port(1));
        let mut now = 0;
        for second in 0..5 {
            now = second * 1_000_000_000;
            guard.heard(port(1), &regular, 0, now);
        }
        for n in 0..500u32 {
            let stranger = PortIdentity {
                clock: ClockIdentity([0x02, 0, 0, 0xff, 0xfe, 0, (n >> 8) as u8, n as u8]),
                port: 1,
            };
            guard.heard(
                stranger,
                &announce(1, stranger),
                0,
                now + n as i64 * 1_000_000,
            );
            assert!(guard.heard.len() <= MAX_FOREIGN);
        }
        assert!(guard.heard.iter().any(|h| h.port == port(1)));
    }

    #[test]
    fn hostile_timestamps_do_not_panic() {
        let mut follower = Follower::new(0, port(9));
        let mut now = 0i64;
        for bytes in hostile_messages(port(1)) {
            follower.handle_message(&bytes, now);
            if let Some((_, sequence)) = follower.poll_delay_req(now) {
                follower.delay_req_sent(sequence, now);
            }
            if let Some(model) = follower.clock() {
                model.ptp_ns(now);
                model.local_ns(model.ptp_ref);
            }
            let _ = follower.status();
            now += 125_000_000;
        }
    }

    #[test]
    fn receipt_timeout_is_four_announce_intervals_and_at_least_6_s_and_a_random_part() {
        for (log_interval, interval_ns) in [(0i8, 1_000_000_000i64), (1, 2_000_000_000)] {
            let network = Network::new(port(1));
            let mut follower = Follower::new(0, port(9));
            let mut header = network.header(ptp::ANNOUNCE, 0);
            header.log_interval = log_interval;
            let bytes = ptp::write(
                &header,
                &Message::Announce(announce(network.priority1, port(1))),
            )
            .unwrap();
            // As in 0.1.0-alpha.4: 6 s at 1 s, 8 s at 2 s; and the random
            // part of up to one interval (IEEE 1588-2019 9.2.6.12).
            let timeout_ns = (4 * interval_ns).max(6_000_000_000);
            let last = 10 * interval_ns;
            follower.handle_message(&numbered(&bytes, 1), last - 2 * interval_ns);
            follower.handle_message(&numbered(&bytes, 2), last - interval_ns);
            follower.handle_message(&numbered(&bytes, 3), last);
            assert_eq!(follower.status().state, LockState::Locking);
            dropped_after(
                &mut follower,
                timeout_ns,
                interval_ns,
                &format!("log {log_interval}"),
            );
        }
    }

    #[test]
    fn follows_a_step_in_the_leaders_time() {
        let mut network = Network::new(port(1));
        let mut follower = Follower::new(0, port(9));
        let mut now = network.run(&mut follower, 0, 5);
        assert!(error_ns(&follower, &network, now).abs() < 500);

        // The leader jumps one second; a new Network continues its identity.
        let mut stepped = Network::new(port(1));
        stepped.sequence = network.sequence;
        let jump = 1_000_000_000;
        let ptp_at = |local: i64| PTP_START + jump + local;
        for _ in 0..40 {
            stepped.sequence = stepped.sequence.wrapping_add(1);
            let sync = ptp::write(
                &stepped.header(ptp::SYNC, stepped.sequence),
                &Message::Sync { origin_ns: 0 },
            )
            .unwrap();
            follower.handle_message(&sync, now + DELAY_NS);
            let follow_up = ptp::write(
                &stepped.header(ptp::FOLLOW_UP, stepped.sequence),
                &Message::FollowUp {
                    precise_origin_ns: ptp_at(now),
                },
            )
            .unwrap();
            follower.handle_message(&follow_up, now + DELAY_NS);
            now += 125_000_000;
        }
        // No delay exchange has run since the step, so the model reads late
        // by the path delay and nothing more.
        let error = follower.clock().unwrap().ptp_ns(now) - ptp_at(now);
        assert!((error + DELAY_NS).abs() < 500, "error {error} ns");
    }

    /// One two-step Sync and its Follow_Up from `network`'s leader, sent
    /// at `origin_ns` (PTP time) and arriving at `arrival` (local time).
    fn sync_pair(network: &mut Network, follower: &mut Follower, origin_ns: i64, arrival: i64) {
        network.sequence = network.sequence.wrapping_add(1);
        let sync = ptp::write(
            &network.header(ptp::SYNC, network.sequence),
            &Message::Sync { origin_ns: 0 },
        )
        .unwrap();
        follower.handle_message(&sync, arrival);
        let follow_up = ptp::write(
            &network.header(ptp::FOLLOW_UP, network.sequence),
            &Message::FollowUp {
                precise_origin_ns: origin_ns,
            },
        )
        .unwrap();
        follower.handle_message(&follow_up, arrival + 1_000);
    }

    /// Ticks `network` from `start` every 125 ms until `follower` is
    /// locked, at most `limit` ticks; gives how many it took and when.
    fn ticks_to_lock(
        network: &mut Network,
        follower: &mut Follower,
        start: i64,
        limit: usize,
    ) -> Option<(usize, i64)> {
        let mut now = start;
        // Ticks are counted from when the leader qualifies (9.3.2.5).
        if follower.status().leader.is_none() {
            network.send_qualifying_announces(follower, now);
        }
        for tick in 1..=limit {
            if tick % 8 == 1 {
                network.send_announce(follower, now);
            }
            network.tick(follower, now);
            if follower.locked() {
                return Some((tick, now));
            }
            now += 125_000_000;
        }
        None
    }

    #[test]
    fn measurements_from_before_a_sleep_do_not_lock_after_it() {
        let mut network = Network::new(port(1));
        let mut follower = Follower::new(0, port(9));
        let end = network.run(&mut follower, 0, 5);
        assert!(follower.locked());
        // A Delay_Req leaves just before the sleep; its response comes
        // after it.
        let mut at = end;
        let (request, sequence) = loop {
            if let Some(sent) = follower.poll_delay_req(at) {
                break sent;
            }
            at += 1_000_000;
            assert!(at < end + 2_000_000_000);
        };
        follower.delay_req_sent(sequence, end);
        let (request_header, _) = ptp::parse(&request).unwrap();

        // The local clock stops for 19.4 s while the leader's runs on.
        let slept = 19_400_000_000;
        let wake = end + 1_000_000;
        follower.resumed(wake);
        assert!(!follower.locked());
        let after = |network: &Network, local: i64| network.ptp_at(local) + slept;

        // Queued over the sleep and read on waking: Syncs stamped on
        // arrival before it (their origins say so), read now, and the
        // stale Delay_Resp.
        for k in 0..4 {
            let origin = network.ptp_at(end - 500_000_000 + k * 125_000_000);
            sync_pair(&mut network, &mut follower, origin, wake + k * 1_000);
        }
        let mut response_header = network.header(ptp::DELAY_RESP, sequence);
        response_header.log_interval = 0;
        let response = ptp::write(
            &response_header,
            &Message::DelayResp {
                receive_ns: network.ptp_at(end + DELAY_NS),
                requesting: request_header.source,
            },
        )
        .unwrap();
        follower.handle_message(&response, wake + 10_000);
        assert!(!follower.locked());
        assert_eq!(follower.status().path_delay_ns, None);

        // Then the leader as it is now, with one more stale pair among
        // the first fresh ones (an adapter emptying its queue late).
        let mut now = wake + 125_000_000;
        let mut locked_after = None;
        for tick in 1..=40 {
            if tick % 8 == 1 {
                network.send_announce(&mut follower, now);
            }
            let arrival = now + DELAY_NS;
            let origin = after(&network, now);
            sync_pair(&mut network, &mut follower, origin, arrival);
            if tick == 3 {
                let stale = network.ptp_at(end - 125_000_000);
                sync_pair(&mut network, &mut follower, stale, arrival + 2_000);
            }
            if let Some((request, sequence)) = follower.poll_delay_req(arrival) {
                let (request_header, _) = ptp::parse(&request).unwrap();
                follower.delay_req_sent(sequence, arrival);
                let mut header = network.header(ptp::DELAY_RESP, sequence);
                header.log_interval = 0;
                let response = ptp::write(
                    &header,
                    &Message::DelayResp {
                        receive_ns: after(&network, arrival + DELAY_NS),
                        requesting: request_header.source,
                    },
                )
                .unwrap();
                follower.handle_message(&response, arrival + 2 * DELAY_NS);
            }
            if locked_after.is_none() && follower.locked() {
                locked_after = Some(tick);
                let error = follower.clock().unwrap().ptp_ns(now) - after(&network, now);
                assert!(error.abs() < LOCK_BOUND_NS, "locked {error} ns off");
                assert!(error.abs() < 1_000, "locked {error} ns off");
            }
            if follower.locked() {
                let error = follower.clock().unwrap().ptp_ns(now) - after(&network, now);
                assert!(error.abs() < 1_000, "tick {tick}: {error} ns off");
            }
            now += 125_000_000;
        }
        let tick = locked_after.expect("locked again");
        // Eight fresh measurements in a row after the stale one, then a
        // fresh path delay.
        assert!(tick >= LOCK_AGREEING, "locked after {tick} ticks");
        assert!(follower.locked(), "{:?}", follower.status());
        assert!((follower.status().path_delay_ns.unwrap() - DELAY_NS).abs() < 100);
        assert_eq!(follower.take_failed_lock(), None);
    }

    #[test]
    fn a_wrong_first_measurement_is_not_locked_until_eight_agree() {
        for wrong_ns in [5_000_000, 20_000_000, -517_253_000] {
            let mut network = Network::new(port(1));
            let mut follower = Follower::new(0, port(9));
            network.send_announce(&mut follower, 0);
            // Three wrong, then the leader's time.
            for k in 0..3 {
                let at = k * 125_000_000;
                let origin = network.ptp_at(at) + wrong_ns;
                sync_pair(&mut network, &mut follower, origin, at + DELAY_NS);
                follower.poll_delay_req(at + DELAY_NS);
            }
            assert!(!follower.locked());
            let (ticks, at) = ticks_to_lock(&mut network, &mut follower, 375_000_000, 80)
                .expect("locks in the end");
            assert!(ticks >= LOCK_AGREEING, "{wrong_ns}: locked after {ticks}");
            let error = error_ns(&follower, &network, at);
            assert!(error.abs() < 1_000, "{wrong_ns}: locked {error} ns off");
        }
    }

    /// One Sync from `network`'s leader at `now`, arriving `late_ns` later
    /// than the path delay, with an Announce each second and the delay
    /// exchange when due (not late).
    fn step(network: &mut Network, follower: &mut Follower, now: i64, late_ns: i64) {
        if (now / 125_000_000) % 8 == 0 {
            network.send_announce(follower, now);
        }
        let origin = network.ptp_at(now);
        let arrival = now + DELAY_NS + late_ns;
        sync_pair(network, follower, origin, arrival);
        if let Some((request, sequence)) = follower.poll_delay_req(arrival) {
            let (request_header, _) = ptp::parse(&request).unwrap();
            follower.delay_req_sent(sequence, arrival);
            let mut header = network.header(ptp::DELAY_RESP, sequence);
            header.log_interval = 0;
            let response = ptp::write(
                &header,
                &Message::DelayResp {
                    receive_ns: network.ptp_at(arrival + DELAY_NS),
                    requesting: request_header.source,
                },
            )
            .unwrap();
            follower.handle_message(&response, arrival + 2 * DELAY_NS);
        }
    }

    /// A follower locked on a clean link, run on until a window of
    /// [`LOCK_SAMPLES`] starts; gives the time of the next Sync.
    fn locked_at_a_window_start(network: &mut Network, follower: &mut Follower) -> i64 {
        let (_, at) = ticks_to_lock(network, follower, 0, 80).expect("locked");
        let mut now = at + 125_000_000;
        for _ in 0..32 {
            step(network, follower, now, 0);
            now += 125_000_000;
        }
        while follower.window_fill != 0 {
            step(network, follower, now, 0);
            now += 125_000_000;
        }
        assert!(follower.locked());
        assert_eq!(follower.lock_bound_ns, LOCK_BOUND_NS);
        now
    }

    #[test]
    fn a_step_of_the_leader_withdraws_the_lock_after_one_window() {
        for step_ns in [4_000_000, -4_000_000] {
            let mut network = Network::new(port(1));
            let mut follower = Follower::new(0, port(9));
            let mut now = locked_at_a_window_start(&mut network, &mut follower);
            let mut taken = 0;
            while follower.locked() && taken < LOCK_SAMPLES + 1 {
                let origin = network.ptp_at(now) + step_ns;
                sync_pair(&mut network, &mut follower, origin, now + DELAY_NS);
                now += 125_000_000;
                taken += 1;
            }
            assert_eq!(taken, LOCK_SAMPLES, "step {step_ns}");
            assert!(!follower.locked());
            assert_eq!(follower.take_failed_lock(), None);
        }
    }

    #[test]
    fn the_bound_follows_each_windows_scatter_by_at_most_a_factor_of_two() {
        const WIDENED: i64 = 2_000_000;
        let mut network = Network::new(port(1));
        let mut follower = Follower::new(0, port(9));
        let mut now = locked_at_a_window_start(&mut network, &mut follower);
        follower.lock_bound_ns = 8_000_000;
        // Quiet windows: the first changes nothing, then it halves each
        // window, down to the 1 ms floor.
        for expected in [8_000_000, 4_000_000, 2_000_000, 1_000_000, 1_000_000] {
            for _ in 0..LOCK_SAMPLES {
                step(&mut network, &mut follower, now, 0);
                now += 125_000_000;
            }
            assert_eq!(follower.lock_bound_ns, expected);
            assert!(follower.locked());
        }
        // A window alternating 0 and 0.9 ms late widens it at once, by
        // no more than the factor of two.
        for k in 0..LOCK_SAMPLES {
            let late = if k % 2 == 0 { 900_000 } else { 0 };
            step(&mut network, &mut follower, now, late);
            now += 125_000_000;
        }
        assert_eq!(follower.lock_bound_ns, WIDENED);
        assert!(follower.locked());
    }

    #[test]
    fn a_one_sided_burst_of_delay_is_not_a_step() {
        let mut network = Network::new(port(1));
        let mut follower = Follower::new(0, port(9));
        let mut now = locked_at_a_window_start(&mut network, &mut follower);
        // 8 Syncs late by 1.2 to 6 ms: all beyond the bound on one side,
        // but 4.8 ms apart, so not a step.
        for k in 0..LOCK_SAMPLES as i64 {
            step(&mut network, &mut follower, now, 1_200_000 + k * 685_000);
            now += 125_000_000;
        }
        assert!(follower.locked(), "withdrawn after one burst");
        // A second window of it is the two-window rule, as before.
        for k in 0..LOCK_SAMPLES as i64 {
            step(&mut network, &mut follower, now, 1_200_000 + k * 685_000);
            now += 125_000_000;
        }
        assert!(!follower.locked());
    }

    #[test]
    fn a_lock_is_withdrawn_only_when_most_of_two_windows_in_a_row_disagree() {
        // Which of each window of 8 arrive 3 ms late (beyond the 1 ms
        // bound), for how many windows, then clean ones.
        let cases: [(&str, [bool; 8], usize, bool); 3] = [
            (
                "5 of 8, two windows",
                [true, false, true, true, false, true, false, true],
                2,
                true,
            ),
            (
                "5 of 8, one window",
                [true, false, true, true, false, true, false, true],
                1,
                false,
            ),
            (
                "4 of 8, four windows",
                [true, false, true, false, true, false, true, false],
                4,
                false,
            ),
        ];
        for (name, pattern, windows, withdrawn) in cases {
            let mut network = Network::new(port(1));
            let mut follower = Follower::new(0, port(9));
            let mut now = locked_at_a_window_start(&mut network, &mut follower);
            for _ in 0..windows {
                for late in pattern {
                    step(
                        &mut network,
                        &mut follower,
                        now,
                        if late { 3_000_000 } else { 0 },
                    );
                    now += 125_000_000;
                }
            }
            assert_eq!(!follower.locked(), withdrawn, "{name}");
            assert_eq!(follower.take_failed_lock(), None, "{name}");
        }
    }

    #[test]
    fn jitter_of_0_9_ms_locks_under_the_1_ms_bound() {
        let mut network = Network::new(port(1));
        network.jitter_ns = 1_800_000; // 0.9 ms either side of its mean
        let mut follower = Follower::new(0, port(9));
        let (ticks, _) = ticks_to_lock(&mut network, &mut follower, 0, 80).expect("locked");
        assert!(
            ticks < NARROW_BOUND_SAMPLES as usize,
            "locked after {ticks}"
        );
        assert_eq!(follower.lock_bound_ns, LOCK_BOUND_NS);
    }

    #[test]
    fn wi_fi_like_jitter_locks_once_the_bound_widens_and_rides_an_outlier() {
        let mut network = Network::new(port(1));
        network.jitter_ns = 6_000_000; // 3 ms either side of its mean
        let mut follower = Follower::new(0, port(9));
        let (ticks, at) = ticks_to_lock(&mut network, &mut follower, 0, 200).expect("locked");
        assert!(
            ticks >= NARROW_BOUND_SAMPLES as usize,
            "locked after {ticks}"
        );
        assert!(follower.lock_bound_ns > LOCK_BOUND_NS);
        assert!(follower.lock_bound_ns <= MAX_LOCK_BOUND_NS);
        // Its jitter is shown, not hidden.
        assert!(follower.status().jitter_ns > 1_000_000.0);
        // Within about a millisecond of the leader's time.
        assert!(error_ns(&follower, &network, at).abs() < 1_500_000);
        let mut now = at + 125_000_000;
        step(&mut network, &mut follower, now, 30_000_000);
        for _ in 0..80 {
            now += 125_000_000;
            let late = network.lateness();
            step(&mut network, &mut follower, now, late);
            assert!(
                follower.locked(),
                "withdrawn after one 30 ms outlier: bound {} jitter {}",
                follower.lock_bound_ns,
                follower.status().jitter_ns
            );
        }
        assert_eq!(follower.take_failed_lock(), None);
    }

    /// What a card's clock is set by beside a forger: a true Sync is told from
    /// a false one by the time followed, or by nothing, and never the wrong way.
    #[test]
    fn a_measurement_says_how_far_it_is_from_the_time_followed() {
        for (false_ns, every, told) in [
            (5_000_000_000, 3, true),
            (-5_000_000_000, 3, true),
            // These get into the line, so nobody is judged by it.
            (7_000_000, 3, false),
            (3_000_000, 2, false),
            (700_000, 2, false),
        ] {
            let mut network = Network::new(port(1));
            let mut follower = Follower::new(0, port(9));
            let mut now = locked_at_a_window_start(&mut network, &mut follower);
            let mut agreed = 0;
            for n in 1..=300 {
                follower.take_measurement();
                let by_ns = if n % every == 0 { false_ns } else { 0 };
                let origin = network.ptp_at(now) + by_ns;
                sync_pair(&mut network, &mut follower, origin, now + DELAY_NS);
                now += 125_000_000;
                let measured = follower.take_measurement();
                let from_ns = measured.and_then(|measured| measured.from_followed_ns);
                if from_ns.is_some_and(|ns| ns.abs() <= 100_000) {
                    assert_eq!(by_ns, 0, "{false_ns}, {n}: {from_ns:?}");
                    agreed += 1;
                }
            }
            assert_eq!(agreed >= 150, told, "{false_ns}: {agreed}");
        }
    }

    #[test]
    fn one_sync_off_by_60_ms_after_a_lock_is_dropped_two_are_a_false_lock() {
        let mut network = Network::new(port(1));
        let mut follower = Follower::new(0, port(9));
        let (_, locked_at) = ticks_to_lock(&mut network, &mut follower, 0, 80).expect("locked");
        let mut now = locked_at + 125_000_000;
        for _ in 0..40 {
            step(&mut network, &mut follower, now, 0);
            now += 125_000_000;
        }
        // 5 s after the lock: one Sync 60 ms off, then the leader as before.
        step(&mut network, &mut follower, now, 60_000_000);
        assert!(follower.locked());
        assert_eq!(follower.take_failed_lock(), None);
        for _ in 0..8 {
            now += 125_000_000;
            step(&mut network, &mut follower, now, 0);
        }
        assert!(follower.locked());
        assert_eq!(follower.take_failed_lock(), None);
        // Then the leader's time moves by half a second: two in a row.
        let jump = -517_253_000;
        now += 125_000_000;
        let origin = network.ptp_at(now) + jump;
        sync_pair(&mut network, &mut follower, origin, now + DELAY_NS);
        assert!(follower.locked());
        assert_eq!(follower.take_failed_lock(), None);
        now += 125_000_000;
        let origin = network.ptp_at(now) + jump;
        sync_pair(&mut network, &mut follower, origin, now + DELAY_NS);
        assert!(!follower.locked(), "still called locked after a step");
        let (grandmaster, off_ns) = follower.take_failed_lock().expect("said");
        assert_eq!(grandmaster, port(1).clock);
        assert!((off_ns - jump).abs() < 1_000_000, "{off_ns}");
        assert_eq!(follower.take_failed_lock(), None, "said once");
        for _ in 0..20 {
            now += 125_000_000;
            let origin = network.ptp_at(now) + jump;
            sync_pair(&mut network, &mut follower, origin, now + DELAY_NS);
            assert_eq!(follower.take_failed_lock(), None);
        }
    }

    #[test]
    fn one_sync_a_second_with_jitter_locks_in_about_ten_seconds() {
        let mut network = Network::new(port(1));
        network.jitter_ns = 400_000;
        let mut follower = Follower::new(0, port(9));
        let mut now = 0;
        let mut locked_at = None;
        for second in 0..20 {
            network.send_announce(&mut follower, now);
            network.tick(&mut follower, now);
            follower.poll_delay_req(now + 500_000_000);
            assert_eq!(follower.take_no_sync(), None, "at {second} s");
            if locked_at.is_none() && follower.locked() {
                locked_at = Some(second);
                assert!(error_ns(&follower, &network, now).abs() < LOCK_BOUND_NS);
            }
            now += 1_000_000_000;
        }
        assert!(
            locked_at.is_some_and(|s| s <= 10),
            "locked at {locked_at:?}"
        );
    }

    #[test]
    fn a_follow_up_read_before_its_sync_is_used() {
        type Order = fn(u16) -> bool;
        let orders: [(&str, Order); 3] = [
            ("always", |_| true),
            ("every other", |sequence| sequence % 2 == 0),
            ("one in six", |sequence| sequence % 6 == 0),
        ];
        for (name, order) in orders {
            let mut network = Network::new(port(1));
            network.follow_up_first = order;
            let mut follower = Follower::new(0, port(9));
            let end = network.run(&mut follower, 0, 10);
            // Every one of the 80 pairs measured, none lost to the order.
            assert_eq!(follower.status().sync_count, 80, "{name}");
            assert!(follower.locked(), "{name}");
            // Arrival is the Sync's; with the Follow_Up first it is read
            // 2 µs late, which the fit sees as 2 µs more delay.
            assert!(error_ns(&follower, &network, end).abs() < 3_000, "{name}");
        }
    }

    #[test]
    fn at_one_sync_a_second_follow_ups_read_first_raise_no_false_no_sync() {
        let mut network = Network::new(port(1));
        network.follow_up_first = |sequence| sequence % 3 != 0;
        let mut follower = Follower::new(0, port(9));
        let mut now = 0;
        let mut locked_at = None;
        for second in 0..40 {
            // Qualified on the first (9.3.2.5), so that all 40 are measured.
            if second == 0 {
                network.send_qualifying_announces(&mut follower, now);
            } else {
                network.send_announce(&mut follower, now);
            }
            network.tick(&mut follower, now);
            follower.poll_delay_req(now + 500_000_000);
            assert_eq!(follower.take_no_sync(), None, "at {second} s");
            if locked_at.is_none() && follower.locked() {
                locked_at = Some(second);
            }
            now += 1_000_000_000;
        }
        assert_eq!(follower.status().sync_count, 40);
        // Eight Syncs a second apart, then the path delay measured.
        assert!(locked_at.is_some_and(|s| s <= 9), "locked at {locked_at:?}");
    }

    #[test]
    fn follow_ups_read_early_are_bounded_and_go_stale() {
        let network = Network::new(port(1));
        let mut follower = Follower::new(0, port(9));
        network.send_qualifying_announces(&mut follower, 0);
        for sequence in 0..100u16 {
            let follow_up = ptp::write(
                &network.header(ptp::FOLLOW_UP, sequence),
                &Message::FollowUp {
                    precise_origin_ns: PTP_START,
                },
            )
            .unwrap();
            follower.handle_message(&follow_up, i64::from(sequence) * 1_000);
        }
        assert_eq!(follower.early_follow_ups.len(), EARLY_FOLLOW_UPS);
        // The oldest went: a Sync for it is not paired; one for a kept
        // one is, and the rest of that sender's go with it.
        // The newest kept are 100 - EARLY_FOLLOW_UPS to 99; the one before went.
        let gone = (99 - EARLY_FOLLOW_UPS) as u16;
        let sync = ptp::write(
            &network.header(ptp::SYNC, gone),
            &Message::Sync { origin_ns: 0 },
        )
        .unwrap();
        follower.handle_message(&sync, 99_000);
        assert_eq!(follower.status().sync_count, 0);
        let sync = ptp::write(
            &network.header(ptp::SYNC, 98),
            &Message::Sync { origin_ns: 0 },
        )
        .unwrap();
        follower.handle_message(&sync, 99_500);
        assert_eq!(follower.status().sync_count, 1);
        assert!(follower.early_follow_ups.is_empty());
        for sequence in 99..103u16 {
            let follow_up = ptp::write(
                &network.header(ptp::FOLLOW_UP, sequence),
                &Message::FollowUp {
                    precise_origin_ns: PTP_START,
                },
            )
            .unwrap();
            follower.handle_message(&follow_up, 99_000);
        }
        // A Sync for one kept, but read after it went stale: not paired.
        let sync = ptp::write(
            &network.header(ptp::SYNC, 99),
            &Message::Sync { origin_ns: 0 },
        )
        .unwrap();
        follower.handle_message(&sync, 99_000 + EARLY_FOLLOW_UP_NS + 1);
        assert_eq!(follower.status().sync_count, 1);
    }

    /// The follower against a machine whose system clock an NTP daemon
    /// corrects (slews, steps), and which sleeps: the clocks are faked as
    /// the kernel keeps them, and read through what the library reads them
    /// with ([`crate::net::LOCAL_CLOCK`], [`crate::net::wall_stamp_to_local`]),
    /// so these tests judge that choice of clock. Linux only: the clocks are
    /// Linux's.
    #[cfg(target_os = "linux")]
    mod system_clock_corrections {
        use super::*;
        use crate::net::{self, ClockReading};
        use crate::sleep::SleepWatch;

        /// The kernel's clocks, driven by true time (the leader's, which
        /// runs through a sleep too). The raw clock runs at true rate;
        /// `CLOCK_MONOTONIC` and the wall clock run `slew` faster (an NTP
        /// daemon's correction); the wall clock and `CLOCK_BOOTTIME` are
        /// offsets from `CLOCK_MONOTONIC`.
        struct Kernel {
            true_ns: i64,
            raw: f64,
            monotonic: f64,
            wall_offset: i64,
            boot_offset: i64,
            slew: f64,
        }

        /// A Sync every 125 ms of true time.
        const TICK_NS: i64 = 125_000_000;
        /// A datagram is read this long after the kernel stamped it.
        const READ_DELAY_NS: i64 = 50_000;

        impl Kernel {
            fn new() -> Self {
                Kernel {
                    true_ns: 0,
                    raw: 4_000_000_000.0,
                    monotonic: 4_000_000_000.0,
                    wall_offset: 1_797_000_000_000_000_000,
                    boot_offset: 0,
                    slew: 0.0,
                }
            }

            fn advance(&mut self, ns: i64) {
                self.true_ns += ns;
                self.raw += ns as f64;
                self.monotonic += ns as f64 * (1.0 + self.slew);
            }

            /// Suspended for `true_ns`; the kernel adds `counted_ns` (from
            /// its persistent clock, maybe wrong) to the wall clock and to
            /// `CLOCK_BOOTTIME`. The monotonic clocks stop.
            fn suspend(&mut self, true_ns: i64, counted_ns: i64) {
                self.true_ns += true_ns;
                self.wall_offset += counted_ns;
                self.boot_offset += counted_ns;
            }

            fn read(&self, clock: libc::clockid_t) -> i64 {
                let monotonic = self.monotonic as i64;
                match clock {
                    libc::CLOCK_MONOTONIC_RAW => self.raw as i64,
                    libc::CLOCK_MONOTONIC => monotonic,
                    libc::CLOCK_REALTIME => monotonic + self.wall_offset,
                    libc::CLOCK_BOOTTIME => monotonic + self.boot_offset,
                    _ => unreachable!(),
                }
            }

            fn local(&self) -> i64 {
                self.read(net::LOCAL_CLOCK)
            }

            fn slept(&self) -> i64 {
                self.read(libc::CLOCK_BOOTTIME) - self.read(libc::CLOCK_MONOTONIC)
            }

            /// As `net::read_clocks`, 30 ns a read.
            fn reading(&mut self) -> ClockReading {
                let local_before_ns = self.local();
                self.advance(30);
                let wall_ns = self.read(libc::CLOCK_REALTIME);
                self.advance(30);
                ClockReading {
                    local_before_ns,
                    wall_ns,
                    local_after_ns: self.local(),
                }
            }

            /// A datagram arriving now, read [`READ_DELAY_NS`] later: its
            /// arrival time as `net::recv_timestamped` gives it.
            fn receive(&mut self) -> i64 {
                let stamp = self.read(libc::CLOCK_REALTIME);
                self.advance(READ_DELAY_NS);
                let reading = self.reading();
                net::wall_stamp_to_local(stamp, &reading).unwrap_or(reading.local_after_ns)
            }

            /// PTP time now, by the leader.
            fn ptp(&self) -> i64 {
                PTP_START + self.true_ns
            }
        }

        /// A leader on a symmetric link of [`DELAY_NS`], two-step.
        struct Leader {
            network: Network,
        }

        impl Leader {
            fn new() -> Self {
                Leader {
                    network: Network::new(port(1)),
                }
            }

            /// One Sync interval of true time, with a delay exchange when
            /// one is due.
            fn tick(&mut self, kernel: &mut Kernel, follower: &mut Follower) {
                let start = kernel.true_ns;
                let network = &mut self.network;
                if network.sequence.is_multiple_of(8) {
                    let now = kernel.local();
                    network.send_announce(follower, now);
                }
                network.sequence = network.sequence.wrapping_add(1);
                let origin = kernel.ptp();
                kernel.advance(DELAY_NS);
                let arrival = kernel.receive();
                let sync = ptp::write(
                    &network.header(ptp::SYNC, network.sequence),
                    &Message::Sync { origin_ns: 0 },
                )
                .unwrap();
                let follow_up = ptp::write(
                    &network.header(ptp::FOLLOW_UP, network.sequence),
                    &Message::FollowUp {
                        precise_origin_ns: origin,
                    },
                )
                .unwrap();
                follower.handle_message(&sync, arrival);
                follower.handle_message(&follow_up, arrival + 1_000);

                if let Some((request, sequence)) = follower.poll_delay_req(kernel.local()) {
                    let (request_header, _) = ptp::parse(&request).unwrap();
                    // Sent within a 20 µs call, timed at its middle.
                    let before = kernel.local();
                    kernel.advance(10_000);
                    let departed = kernel.ptp();
                    kernel.advance(10_000);
                    let after = kernel.local();
                    follower.delay_req_sent(sequence, (before + after) / 2);
                    kernel.advance(DELAY_NS);
                    let mut header = network.header(ptp::DELAY_RESP, sequence);
                    header.log_interval = 0;
                    let response = ptp::write(
                        &header,
                        &Message::DelayResp {
                            receive_ns: departed + DELAY_NS,
                            requesting: request_header.source,
                        },
                    )
                    .unwrap();
                    kernel.advance(DELAY_NS);
                    let arrival = kernel.receive();
                    follower.handle_message(&response, arrival);
                }
                kernel.advance(start + TICK_NS - kernel.true_ns);
            }
        }

        /// The model's error now, in nanoseconds.
        fn error_ns(kernel: &Kernel, follower: &Follower) -> i64 {
            follower.clock().unwrap().ptp_ns(kernel.local()) - kernel.ptp()
        }

        /// Locked over 10 s of a quiet system clock; gives the error then.
        fn locked(kernel: &mut Kernel, leader: &mut Leader, follower: &mut Follower) -> i64 {
            for _ in 0..80 {
                leader.tick(kernel, follower);
            }
            assert!(follower.locked());
            error_ns(kernel, follower)
        }

        /// An NTP daemon slews the system clock at 80,000 ppm (chrony's
        /// default limit is 83,333) for 15 s, then stops: the time given
        /// moves by no more than a few microseconds, and the lock holds.
        /// On `CLOCK_MONOTONIC` (slewed with the wall clock) the model is
        /// 1.2 s off by the end, and the lock is lost.
        #[test]
        fn a_slew_of_the_system_clock_does_not_move_the_time_given() {
            let mut kernel = Kernel::new();
            let mut leader = Leader::new();
            let mut follower = Follower::new(0, port(9));
            let before = locked(&mut kernel, &mut leader, &mut follower);
            assert!(before.abs() < 1_000, "error {before} ns before the slew");

            let mut worst = 0i64;
            for second in 0..25 {
                kernel.slew = if second < 15 { 80_000e-6 } else { 0.0 };
                for _ in 0..8 {
                    leader.tick(&mut kernel, &mut follower);
                    assert!(follower.locked(), "unlocked {second} s into the slew");
                    assert_eq!(follower.take_failed_lock(), None);
                    let moved = error_ns(&kernel, &follower) - before;
                    worst = worst.max(moved.abs());
                }
            }
            // The stamps' ages (50 µs) are measured on the slewed wall
            // clock: 8 % of them, 4 µs.
            assert!(worst < 10_000, "moved {worst} ns");
        }

        /// The system clock is stepped by 1.3 s, forward then back, while
        /// locked: nothing moves.
        #[test]
        fn a_step_of_the_system_clock_does_nothing() {
            let mut kernel = Kernel::new();
            let mut leader = Leader::new();
            let mut follower = Follower::new(0, port(9));
            let before = locked(&mut kernel, &mut leader, &mut follower);
            let mut worst = 0i64;
            for step in [1_300_000_000i64, -1_300_000_000] {
                kernel.wall_offset += step;
                for _ in 0..40 {
                    leader.tick(&mut kernel, &mut follower);
                    assert!(follower.locked());
                    assert_eq!(follower.take_failed_lock(), None);
                    worst = worst.max((error_ns(&kernel, &follower) - before).abs());
                }
            }
            assert!(worst < 1_000, "moved {worst} ns");
        }

        /// A step that falls between a Sync's stamp and its reading: the
        /// stamp's age is out of bounds, so the read time is used, and
        /// that one Sync is late by the read delay only.
        #[test]
        fn a_stamp_across_a_step_falls_back_to_the_read_time() {
            let mut kernel = Kernel::new();
            let stamp = kernel.read(libc::CLOCK_REALTIME);
            kernel.advance(READ_DELAY_NS);
            for step in [1_300_000_000i64, -100_000] {
                kernel.wall_offset += step;
                let reading = kernel.reading();
                assert_eq!(net::wall_stamp_to_local(stamp, &reading), None);
                kernel.wall_offset -= step;
            }
            let reading = kernel.reading();
            let arrival = net::wall_stamp_to_local(stamp, &reading).unwrap();
            assert!((reading.local_ns() - arrival - READ_DELAY_NS).abs() < 1_000);
        }

        /// The thread is preempted between the reads of the first bracket
        /// (1 ms wide): a second is taken, and its narrow middle is used.
        #[test]
        fn a_wide_clock_reading_is_taken_again() {
            let mut kernel = Kernel::new();
            let mut tries = 0;
            let reading = net::narrowest_reading(|| {
                tries += 1;
                let before = kernel.local();
                kernel.advance(if tries == 1 { 1_000_000 } else { 30 });
                let wall_ns = kernel.read(libc::CLOCK_REALTIME);
                kernel.advance(30);
                net::ClockReading {
                    local_before_ns: before,
                    wall_ns,
                    local_after_ns: kernel.local(),
                }
            });
            assert_eq!(tries, 2);
            assert!(reading.local_after_ns - reading.local_before_ns <= 60);
            let wall_at = reading.wall_ns - kernel.wall_offset;
            assert!((reading.local_ns() - wall_at).abs() <= 30);
        }

        /// The system times a nap on `CLOCK_MONOTONIC`; slewed at
        /// -80,000 ppm, a nap runs 8.7 % long on the local clock. Waits of
        /// a packet and of 10 ms wake at most 5 µs late; slept whole they
        /// would be some 40 µs and 870 µs late.
        #[test]
        fn a_slewed_nap_does_not_overrun_the_deadline() {
            for (wait, longest) in [(970_000, Some(490_000)), (10_000_000, None)] {
                let kernel = std::cell::RefCell::new(Kernel::new());
                kernel.borrow_mut().slew = -80_000e-6;
                let deadline = kernel.borrow().local() + wait;
                let mut naps = 0;
                net::sleep_in_naps(
                    deadline,
                    longest,
                    true,
                    || kernel.borrow().local(),
                    |ns| {
                        naps += 1;
                        let mut kernel = kernel.borrow_mut();
                        // `ns` on the slewed clock, in true (raw) time.
                        let raw = (ns as f64 / (1.0 + kernel.slew)) as i64;
                        kernel.advance(raw);
                    },
                );
                let late = kernel.borrow().local() - deadline;
                assert!((0..5_000).contains(&late), "{late} ns late");
                assert!(naps < 40, "{naps} naps");
            }
        }

        /// After a sleep of 27.6 s, which the kernel counted 1.29 s long
        /// (so the wall clock is that wrong), an NTP daemon notices 5 s
        /// after the wake and slews the wall clock back at 83,333 ppm (for
        /// about 15.5 s): the first lock after the wake is right, and is
        /// not withdrawn.
        #[test]
        fn after_a_sleep_the_system_clock_correction_does_not_spoil_the_lock() {
            let mut kernel = Kernel::new();
            let mut leader = Leader::new();
            let mut follower = Follower::new(0, port(9));
            let mut watch = SleepWatch::new();
            assert_eq!(watch.observe(kernel.slept()), None);
            locked(&mut kernel, &mut leader, &mut follower);

            const SLEPT: i64 = 27_598_000_000;
            const WRONG: i64 = 1_289_474_000;
            kernel.suspend(SLEPT, SLEPT + WRONG);
            let slept = watch.observe(kernel.slept()).expect("a sleep is seen");
            assert_eq!(slept, SLEPT + WRONG);
            follower.resumed(kernel.local());

            let mut corrected = 0i64;
            let mut first_lock = None;
            for tick in 0..8 * 40 {
                let woken_s = tick / 8;
                // Slewed back until the 1.29 s is gone.
                kernel.slew = if woken_s >= 5 && corrected < WRONG {
                    -83_333e-6
                } else {
                    0.0
                };
                let wall_before = kernel.read(libc::CLOCK_REALTIME) - kernel.true_ns;
                leader.tick(&mut kernel, &mut follower);
                corrected += wall_before - (kernel.read(libc::CLOCK_REALTIME) - kernel.true_ns);
                assert_eq!(follower.take_failed_lock(), None, "at tick {tick}");
                if follower.locked() {
                    let error = error_ns(&kernel, &follower);
                    first_lock.get_or_insert((tick, error));
                    assert!(error.abs() < 100_000, "error {error} ns at tick {tick}");
                } else {
                    assert!(first_lock.is_none(), "lock withdrawn at tick {tick}");
                }
            }
            let (tick, error) = first_lock.expect("locked again after the wake");
            assert!(tick < 8 * 5, "first lock at tick {tick}, error {error} ns");
            assert!(
                corrected >= WRONG,
                "the daemon's correction ran: {corrected}"
            );
        }
    }

    /// The data set comparison of IEEE 1588-2019 9.3.4, one table row per
    /// branch of Figures 34 and 35, each checked in both orderings.
    mod data_set_comparison {
        use super::*;

        fn id(last: u8, port: u16) -> PortIdentity {
            PortIdentity {
                clock: ClockIdentity([0, 0, 0, 0, 0, 0, 0, last]),
                port,
            }
        }

        /// An Announce naming grandmaster `gm`, otherwise a device at its
        /// defaults.
        fn gm(last: u8) -> Announce {
            Announce {
                origin_ns: 0,
                utc_offset: 37,
                priority1: 128,
                clock_class: 248,
                clock_accuracy: 0xfe,
                variance: 0xffff,
                priority2: 128,
                grandmaster: ClockIdentity([0, 0, 0, 0, 0, 0, 0, last]),
                steps_removed: 0,
                time_source: 0xa0,
            }
        }

        /// What comparing B with A gives, when comparing A with B gave
        /// `forward`.
        fn mirrored(forward: Comparison) -> Comparison {
            match forward {
                Comparison::ABetter => Comparison::BBetter,
                Comparison::ABetterByTopology => Comparison::BBetterByTopology,
                Comparison::BBetter => Comparison::ABetter,
                Comparison::BBetterByTopology => Comparison::ABetterByTopology,
                same => same,
            }
        }

        /// Compares A with B and B with A: the second must mirror the
        /// first.
        fn both_ways(a: DataSet, b: DataSet) -> Comparison {
            let forward = compare_data_sets(a, b);
            assert_eq!(compare_data_sets(b, a), mirrored(forward), "{a:?} {b:?}");
            forward
        }

        fn set(announce: &Announce, sender: PortIdentity, receiver: PortIdentity) -> DataSet<'_> {
            DataSet {
                announce,
                sender,
                receiver,
            }
        }

        #[test]
        fn figure_34_two_grandmasters_each_step_decides_in_order() {
            // Each row: A wins at exactly this step, every earlier one
            // equal, every later one tilted towards B so that a step taken
            // out of order would show.
            type Tilt = fn(&mut Announce, &mut Announce);
            let rows: [(&str, Tilt); 6] = [
                ("priority1", |a, b| {
                    a.priority1 = 100;
                    b.priority1 = 101;
                    (b.clock_class, b.clock_accuracy, b.variance, b.priority2) = (6, 0x20, 0, 0);
                }),
                ("clockClass", |a, b| {
                    a.clock_class = 7;
                    b.clock_class = 248;
                    (b.clock_accuracy, b.variance, b.priority2) = (0x20, 0, 0);
                }),
                ("clockAccuracy", |a, b| {
                    a.clock_accuracy = 0x21;
                    b.clock_accuracy = 0x22;
                    (b.variance, b.priority2) = (0, 0);
                }),
                ("offsetScaledLogVariance", |a, b| {
                    a.variance = 0x4e5d;
                    b.variance = 0x4e5e;
                    b.priority2 = 0;
                }),
                ("priority2", |a, b| {
                    a.priority2 = 1;
                    b.priority2 = 2;
                }),
                ("grandmaster identity", |_, _| {}),
            ];
            for (step, tilt) in rows {
                // A's grandmaster has the lower identity only in the last
                // row; before it, B's is lower, so that identity is not
                // what decides.
                let last_row = step == "grandmaster identity";
                let (mut a, mut b) = if last_row {
                    (gm(1), gm(2))
                } else {
                    (gm(2), gm(1))
                };
                // Topology tilted towards B too: B is the nearer, from the
                // lower sender.
                a.steps_removed = 7;
                tilt(&mut a, &mut b);
                let got = both_ways(set(&a, id(9, 1), id(50, 1)), set(&b, id(8, 1), id(50, 1)));
                assert_eq!(got, Comparison::ABetter, "{step}");
            }
        }

        #[test]
        fn figure_34_equal_grandmasters_skip_to_topology_whatever_their_data() {
            let mut a = gm(5);
            let b = gm(5);
            a.priority1 = 0;
            a.clock_class = 6;
            a.steps_removed = 3;
            // B is nearer by two steps: better outright.
            let mut b2 = b;
            b2.steps_removed = 1;
            assert_eq!(
                both_ways(set(&a, id(2, 1), id(50, 1)), set(&b2, id(3, 1), id(50, 1))),
                Comparison::BBetter
            );
        }

        #[test]
        fn figure_35_steps_removed_more_than_one_apart() {
            for (a_steps, b_steps, expected) in [
                (0, 2, Comparison::ABetter),
                (3, 1, Comparison::BBetter),
                (0, 254, Comparison::ABetter),
                (254, 0, Comparison::BBetter),
            ] {
                let (mut a, mut b) = (gm(5), gm(5));
                a.steps_removed = a_steps;
                b.steps_removed = b_steps;
                // Senders chosen so that their order would say otherwise.
                let got = both_ways(set(&a, id(9, 1), id(50, 1)), set(&b, id(1, 1), id(50, 1)));
                assert_eq!(got, expected, "{a_steps} {b_steps}");
            }
        }

        #[test]
        fn figure_35_steps_removed_one_apart_receiver_against_sender() {
            // A one step further than B. Receiver of A below its sender:
            // B better; above: B better by topology; the same port: error-1.
            for (receiver, sender, expected) in [
                (id(3, 1), id(4, 1), Comparison::BBetter),
                (id(4, 1), id(4, 2), Comparison::BBetter),
                (id(5, 1), id(4, 1), Comparison::BBetterByTopology),
                (id(4, 3), id(4, 2), Comparison::BBetterByTopology),
                (id(4, 1), id(4, 1), Comparison::SamePort),
            ] {
                let (mut a, mut b) = (gm(5), gm(5));
                a.steps_removed = 2;
                b.steps_removed = 1;
                let got = both_ways(set(&a, sender, receiver), set(&b, id(200, 1), receiver));
                assert_eq!(got, expected, "{receiver:?} {sender:?}");
            }
        }

        #[test]
        fn figure_35_equal_steps_sender_then_receiving_port() {
            for (a_sender, b_sender, a_port, b_port, expected) in [
                (id(3, 1), id(4, 1), 1, 1, Comparison::ABetterByTopology),
                (id(4, 2), id(4, 1), 1, 1, Comparison::BBetterByTopology),
                // One sender heard on two ports: the lower port number.
                (id(4, 1), id(4, 1), 1, 2, Comparison::ABetterByTopology),
                (id(4, 1), id(4, 1), 3, 2, Comparison::BBetterByTopology),
                // The same sender on the same port: error-2.
                (id(4, 1), id(4, 1), 1, 1, Comparison::Duplicate),
            ] {
                let (a, b) = (gm(5), gm(5));
                let got = both_ways(
                    set(&a, a_sender, id(50, a_port)),
                    set(&b, b_sender, id(50, b_port)),
                );
                assert_eq!(got, expected, "{a_sender:?} {b_sender:?}");
            }
        }

        #[test]
        fn only_a_win_or_a_win_by_topology_counts_as_better() {
            assert!(Comparison::ABetter.a_wins());
            assert!(Comparison::ABetterByTopology.a_wins());
            for other in [
                Comparison::BBetter,
                Comparison::BBetterByTopology,
                Comparison::SamePort,
                Comparison::Duplicate,
            ] {
                assert!(!other.a_wins(), "{other:?}");
            }
        }

        #[test]
        fn the_best_of_several_qualified_leaders_is_found_pairwise() {
            // Three qualified clocks, then the leader goes: the best of the
            // three is followed. 6 and 7 name grandmaster 5 at 2 and 1
            // steps, 6 with a better priority1 on its (longer) path; 8 is a
            // worse grandmaster. By topology 7 wins.
            let mut follower = Follower::new(0, port(99));
            follower.handle_message(&announce_from(1, 1, 0, 10, 0), 0);
            follower.handle_message(&announce_from(1, 1, 0, 10, 1), 1);
            assert_eq!(follower.status().leader, Some(port(1)));
            let mut now = 0;
            for n in 1..=3u16 {
                now += 1_000_000_000;
                follower.handle_message(&announce_from(1, 1, 0, 10, n + 1), now);
                follower.handle_message(&announce_from(6, 5, 2, 50, n), now);
                follower.handle_message(&announce_from(7, 5, 1, 100, n), now);
                follower.handle_message(&announce_from(8, 8, 0, 120, n), now);
            }
            // Leader 1 stops; others go on.
            let mut n = 4;
            while follower.status().leader == Some(port(1)) {
                now += 1_000_000_000;
                follower.handle_message(&announce_from(6, 5, 2, 50, n), now);
                follower.handle_message(&announce_from(7, 5, 1, 100, n), now);
                follower.handle_message(&announce_from(8, 8, 0, 120, n), now);
                follower.poll_delay_req(now);
                n += 1;
                assert!(n < 20, "leader 1 never timed out");
            }
            assert_eq!(follower.status().leader, Some(port(7)));
        }
    }

    /// Qualification (1588-2019 9.3.2.4.5, 9.3.2.5) and the Announce
    /// receipt time-out (9.2.6.12) with the state that follows it.
    mod qualification_and_timeout {
        use super::*;

        /// Follows port 1, locked, then hears port 2 (better) twice, `gap`
        /// apart, both stating log 0: whether 2 qualified.
        fn qualifies_after(gap_ns: i64) -> bool {
            let (mut follower, now) = locked_to_one();
            follower.handle_message(&announce_from(2, 2, 0, 100, 1), now);
            follower.handle_message(&announce_from(2, 2, 0, 100, 2), now + gap_ns);
            // Waiting for its first Sync while the leader is healthy, or,
            // with the leader's Syncs overdue, followed at once.
            follower.candidate.is_some() || follower.status().leader == Some(port(2))
        }

        #[test]
        fn two_distinct_announces_within_the_window_qualify_and_not_beyond_it() {
            // FOREIGN_LEADER_THRESHOLD 2 within FOREIGN_LEADER_TIME_WINDOW
            // of 4 announce intervals (4 s at log 0, which is also this
            // follower's floor in the AES67 profile).
            assert!(qualifies_after(1_000_000_000));
            assert!(qualifies_after(4_000_000_000));
            assert!(!qualifies_after(4_000_000_001));
            assert!(!qualifies_after(9_000_000_000));
        }

        #[test]
        fn a_foreign_leader_one_announce_short_is_not_followed_when_the_leader_goes() {
            let (mut follower, now) = locked_to_one();
            // A lesser clock heard once, long enough before the leader goes.
            follower.handle_message(&announce_from(2, 2, 0, 200, 1), now);
            assert!(follower.poll_delay_req(now + 7_000_000_000).is_none());
            assert_eq!(follower.status().state, LockState::NoLeader);
            assert_eq!(follower.take_lost(), Some(port(1).clock));
        }

        #[test]
        fn on_the_time_out_a_qualified_lesser_leader_is_followed_at_once() {
            // Figure 31: the time-out takes the port to LISTENING, and the
            // next decision (S1) makes the best qualified foreign leader
            // the parent; here, at the same instant.
            let (mut follower, now) = locked_to_one();
            follower.handle_message(&announce_from(2, 2, 0, 200, 1), now);
            follower.handle_message(&announce_from(2, 2, 0, 200, 2), now + 1_000_000_000);
            follower.handle_message(&announce_from(2, 2, 0, 200, 3), now + 2_000_000_000);
            assert_eq!(follower.status().leader, Some(port(1)));
            // The leader's last Announce was at `now - 1 s`; 4 intervals
            // (AES67 profile) and at least 6 s later, and the random part
            // of up to one interval (9.2.6.12), it is dropped.
            follower.poll_delay_req(now + 2_500_000_000);
            assert_eq!(follower.status().leader, Some(port(1)));
            let (last, fixed, extra) = receipt_timeout(&follower);
            assert_eq!(last + fixed, now + 5_000_000_000);
            assert!((0..1_000_000_000).contains(&extra), "{extra}");
            follower.poll_delay_req(last + fixed + extra);
            assert_eq!(follower.status().leader, Some(port(1)));
            assert!(follower.poll_delay_req(last + fixed + extra + 1).is_none());
            assert_eq!(follower.take_lost(), Some(port(1).clock));
            assert_eq!(follower.status().leader, Some(port(2)));
            assert_eq!(follower.status().state, LockState::Locking);
        }
    }

    /// The ST 2059-2 follower ([`PtpProfile::St2059_2`]) against the AES67
    /// one, on Announces alone.
    mod st2059_2 {
        use super::*;

        const S: i64 = 1_000_000_000;

        /// An Announce from `sender` (its own grandmaster) in `domain`,
        /// stating `log` as its interval, numbered `sequence`.
        fn announce_in(domain: u8, sender: u8, log: i8, sequence: u16) -> Vec<u8> {
            let header = Header {
                message_type: ptp::ANNOUNCE,
                domain,
                flags: 0,
                correction: 0,
                source: port(sender),
                sequence_id: sequence,
                log_interval: log,
            };
            ptp::write(&header, &Message::Announce(announce(128, port(sender)))).unwrap()
        }

        fn interval_ns(log: i8) -> i64 {
            if log >= 0 {
                S << log
            } else {
                S >> -log
            }
        }

        /// A follower under `profile` in domain 127 that has heard port 1
        /// announce `count` times, every interval it states (`log`), from
        /// 0 on; its draws of the receipt time-out's random part start
        /// from `seed` when given. Gives it and the last Announce's time.
        fn heard(profile: PtpProfile, log: i8, count: u16, seed: Option<u64>) -> (Follower, i64) {
            let mut follower = Follower::with_profile(127, port(99), profile);
            if let Some(seed) = seed {
                follower.seed_receipt_extra(seed);
            }
            let step = interval_ns(log);
            for n in 0..count {
                follower.handle_message(&announce_in(127, 1, log, n), i64::from(n) * step);
            }
            assert_eq!(follower.status().leader, Some(port(1)), "{profile:?} {log}");
            (follower, i64::from(count - 1) * step)
        }

        /// How long after its last Announce the leader is kept, to the
        /// nanosecond: lost at that time plus 1 ns, kept at that time.
        /// Polling changes nothing before the loss, so each probe is a
        /// follower heard afresh.
        fn lost_after_seeded(profile: PtpProfile, log: i8, count: u16, seed: Option<u64>) -> i64 {
            let kept_at = |after: i64| {
                let (mut follower, last) = heard(profile, log, count, seed);
                follower.poll_delay_req(last + after);
                follower.status().leader.is_some()
            };
            let (mut kept, mut lost) = (0i64, 100 * S);
            assert!(!kept_at(lost), "never lost");
            while lost - kept > 1 {
                let middle = kept + (lost - kept) / 2;
                if kept_at(middle) {
                    kept = middle;
                } else {
                    lost = middle;
                }
            }
            let (mut follower, last) = heard(profile, log, count, seed);
            follower.poll_delay_req(last + lost);
            assert_eq!(follower.take_lost(), Some(port(1).clock));
            kept
        }

        fn lost_after(profile: PtpProfile, log: i8, count: u16) -> i64 {
            lost_after_seeded(profile, log, count, None)
        }

        /// Announces that span more than a time-out at the profile's
        /// default interval (3 s), so that an interval shorter than it is
        /// held ([`HeldInterval`]).
        fn announces_for(log: i8) -> u16 {
            (4 + 4 * S / interval_ns(log)) as u16
        }

        /// IEEE 1588-2008 J.3.2, J.4.2: announceReceiptTimeout configured
        /// at either end of its range, 2 and 10, sets how many of the
        /// leader's intervals it is kept (plus the random part of up to
        /// one, 9.2.6.12); left unset, 3.
        #[test]
        fn a_configured_receipt_timeout_sets_when_the_leader_is_lost() {
            for profile in [
                PtpProfile::Ieee1588E2E,
                PtpProfile::Ieee1588P2P,
                // ST 2059-2 6.5.2.
                PtpProfile::St2059_2,
            ] {
                for (receipt, n) in [(Some(2u8), 2i64), (Some(10), 10), (None, 3)] {
                    let log = 1;
                    let interval = interval_ns(log);
                    let kept_at = |after: i64| {
                        let mut follower = Follower::with_profile(127, port(99), profile);
                        follower.set_receipt_timeout(receipt);
                        follower.seed_receipt_extra(1);
                        let count = 8u16;
                        for k in 0..count {
                            follower.handle_message(
                                &announce_in(127, 1, log, k),
                                i64::from(k) * interval,
                            );
                        }
                        let last = i64::from(count - 1) * interval;
                        follower.poll_delay_req(last + after);
                        follower.status().leader.is_some()
                    };
                    assert!(
                        kept_at(n * interval),
                        "{profile:?} {receipt:?}: kept {n} intervals"
                    );
                    assert!(
                        !kept_at((n + 1) * interval + 1),
                        "{profile:?} {receipt:?}: lost after {} intervals",
                        n + 1
                    );
                }
            }
        }

        /// The ranges IEEE 1588-2008 J.3.2 and J.4.2 give, at each edge:
        /// taken on it, refused one beyond it; and nothing taken under a
        /// profile other than those two.
        #[test]
        fn port_intervals_are_taken_within_their_profiles_ranges() {
            let with = |f: &dyn Fn(&mut PortIntervals)| {
                let mut i = PortIntervals::default();
                f(&mut i);
                i
            };
            let cases: [(&str, PortIntervals, bool); 16] = [
                (
                    "announce 0",
                    with(&|i| i.log_announce_interval = Some(0)),
                    true,
                ),
                (
                    "announce 4",
                    with(&|i| i.log_announce_interval = Some(4)),
                    true,
                ),
                (
                    "announce -1",
                    with(&|i| i.log_announce_interval = Some(-1)),
                    false,
                ),
                (
                    "announce 5",
                    with(&|i| i.log_announce_interval = Some(5)),
                    false,
                ),
                ("sync -1", with(&|i| i.log_sync_interval = Some(-1)), true),
                ("sync 1", with(&|i| i.log_sync_interval = Some(1)), true),
                ("sync -2", with(&|i| i.log_sync_interval = Some(-2)), false),
                ("sync 2", with(&|i| i.log_sync_interval = Some(2)), false),
                (
                    "delay req 0",
                    with(&|i| i.log_min_delay_req_interval = Some(0)),
                    true,
                ),
                (
                    "delay req 5",
                    with(&|i| i.log_min_delay_req_interval = Some(5)),
                    true,
                ),
                (
                    "delay req -1",
                    with(&|i| i.log_min_delay_req_interval = Some(-1)),
                    false,
                ),
                (
                    "delay req 6",
                    with(&|i| i.log_min_delay_req_interval = Some(6)),
                    false,
                ),
                (
                    "timeout 2",
                    with(&|i| i.announce_receipt_timeout = Some(2)),
                    true,
                ),
                (
                    "timeout 10",
                    with(&|i| i.announce_receipt_timeout = Some(10)),
                    true,
                ),
                (
                    "timeout 1",
                    with(&|i| i.announce_receipt_timeout = Some(1)),
                    false,
                ),
                (
                    "timeout 11",
                    with(&|i| i.announce_receipt_timeout = Some(11)),
                    false,
                ),
            ];
            for profile in [PtpProfile::Ieee1588E2E, PtpProfile::Ieee1588P2P] {
                assert_eq!(PortIntervals::default().refusal(profile), None);
                for (name, intervals, taken) in cases {
                    let why = intervals.refusal(profile);
                    assert_eq!(why.is_none(), taken, "{profile:?} {name}: {why:?}");
                    if let Some(why) = why {
                        assert!(
                            why.contains("is outside") && why.contains("IEEE 1588-2008 J."),
                            "{why}"
                        );
                    }
                }
            }
            // The AES67 profiles take them within A.2.2's ranges (tested in
            // ptp_service), ST 2059-2 within 6.5.2's (in
            // ordinary_clock's standards tests).
            assert_eq!(PortIntervals::default().refusal(PtpProfile::St2059_2), None);
        }

        #[test]
        fn a_leader_is_lost_three_to_four_stated_intervals_after_its_last_announce() {
            // 1588-2019 9.2.6.12: three intervals (ST 2059-2 6.5.2) plus a
            // random part from 0 to one interval, once the interval has
            // been stated for a time-out.
            for log in -3..=1i8 {
                let interval = interval_ns(log);
                let count = announces_for(log);
                for seed in 0..8 {
                    let kept = lost_after_seeded(PtpProfile::St2059_2, log, count, Some(seed));
                    assert!(
                        (3 * interval..4 * interval).contains(&kept),
                        "log {log} seed {seed}: {kept}"
                    );
                }
                let kept = lost_after(PtpProfile::St2059_2, log, count);
                assert!((3 * interval..4 * interval).contains(&kept), "log {log}");
            }
        }

        #[test]
        fn a_leader_newly_followed_is_timed_by_no_less_than_the_default_interval() {
            // Four Announces at log -3 (375 ms) or -1 (1.5 s): not yet a
            // time-out's worth, so three to four of the default 1 s.
            for log in [-3i8, -1] {
                for seed in 0..4 {
                    let kept = lost_after_seeded(PtpProfile::St2059_2, log, 4, Some(seed));
                    assert!((3 * S..4 * S).contains(&kept), "log {log}: {kept}");
                }
            }
        }

        /// Security review 2 part 3, F-26: one forged Announce a second
        /// under the leader's identity, stating log -3, set its time-out
        /// to 375-500 ms, so a leader announcing every 1 s or 2 s was
        /// dropped before its next Announce, every time.
        #[test]
        fn forged_announces_stating_a_short_interval_do_not_drop_the_leader() {
            for log in [0i8, 1] {
                let mut follower = Follower::with_profile(127, port(99), PtpProfile::St2059_2);
                let step = interval_ns(log);
                let mut sequence = 0u16;
                let mut now = 0;
                let mut next_real = 0;
                let mut next_forged = 300_000_000;
                while now < 60 * S {
                    if now >= next_real {
                        sequence = sequence.wrapping_add(1);
                        follower.handle_message(&announce_in(127, 1, log, sequence), now);
                        next_real += step;
                    }
                    if now >= next_forged {
                        follower.handle_message(&announce_in(127, 1, -3, 30_000 + sequence), now);
                        next_forged += S;
                    }
                    follower.poll_delay_req(now);
                    if now > 2 * step {
                        assert_eq!(
                            follower.status().leader,
                            Some(port(1)),
                            "log {log} at {now}"
                        );
                    }
                    now += 10_000_000;
                }
                assert_eq!(follower.take_lost(), None, "log {log}");
            }
        }

        #[test]
        fn a_leader_that_really_shortens_its_interval_is_timed_by_it_after_a_time_out() {
            // Ten Announces at log 0, then `short` at log -3. Gives the
            // follower and the last Announce's time.
            let heard = |short: u16| {
                let mut follower = Follower::with_profile(127, port(99), PtpProfile::St2059_2);
                follower.seed_receipt_extra(3);
                let mut now = 0;
                for n in 0..10u16 {
                    follower.handle_message(&announce_in(127, 1, 0, n), now);
                    now += S;
                }
                for n in 10..10 + short {
                    follower.handle_message(&announce_in(127, 1, -3, n), now);
                    now += S / 8;
                }
                (follower, now - S / 8)
            };
            // Three in: still timed by 1 s, kept 2 s after the last.
            let (mut follower, last) = heard(3);
            follower.poll_delay_req(last + 2 * S);
            assert_eq!(follower.status().leader, Some(port(1)));
            // Past a time-out (3 s) of them: kept 375 ms, lost by 500 ms.
            let (mut follower, last) = heard(32);
            follower.poll_delay_req(last + 3 * S / 8);
            assert_eq!(follower.status().leader, Some(port(1)));
            let (mut follower, last) = heard(32);
            follower.poll_delay_req(last + S / 2 + 1);
            assert_eq!(follower.status().state, LockState::NoLeader);
        }

        #[test]
        fn the_random_part_of_the_time_out_is_spread_and_repeatable() {
            let kept: Vec<i64> = (0..16)
                .map(|seed| lost_after_seeded(PtpProfile::St2059_2, 0, 4, Some(seed)))
                .collect();
            let (low, high) = (*kept.iter().min().unwrap(), *kept.iter().max().unwrap());
            assert!(high - low > S / 2, "{kept:?}");
            // The same seed, the same time.
            assert_eq!(
                lost_after_seeded(PtpProfile::St2059_2, 0, 4, Some(5)),
                kept[5]
            );
            // Drawn afresh at each Announce: one more Announce, another draw.
            let one_more = lost_after_seeded(PtpProfile::St2059_2, 0, 5, Some(5));
            assert!((3 * S..4 * S).contains(&one_more));
        }

        #[test]
        fn the_aes67_follower_keeps_four_intervals_and_its_6_s_floor_with_a_random_part() {
            // log -3 to 0 are held to 1 s, so 6 s; at log 1, four of 2 s
            // (deliberate departures, declared); after 0.1.0-beta.5, and a
            // random part of up to one interval (9.2.6.12 as amended).
            for log in -3..=1i8 {
                let (fixed, interval) = if log == 1 { (8 * S, 2 * S) } else { (6 * S, S) };
                let lost = lost_after(PtpProfile::Aes67Media, log, 4);
                assert!(
                    (fixed..fixed + interval).contains(&lost),
                    "log {log}: {lost}"
                );
            }
            // Spread over the interval, by seed.
            let lost: Vec<i64> = (0..16)
                .map(|seed| lost_after_seeded(PtpProfile::Aes67Media, 0, 4, Some(seed)))
                .collect();
            let (low, high) = (*lost.iter().min().unwrap(), *lost.iter().max().unwrap());
            assert!(
                low >= 6 * S && high < 7 * S && high - low > S / 2,
                "{lost:?}"
            );
        }

        #[test]
        fn the_first_leader_is_followed_only_once_it_qualifies() {
            // 9.3.2.5 c): two distinct Announces within four of its
            // intervals; at log -3 that is 0.5 s.
            let mut follower = Follower::with_profile(127, port(99), PtpProfile::St2059_2);
            follower.handle_message(&announce_in(127, 1, -3, 1), 0);
            assert_eq!(follower.status().state, LockState::NoLeader);
            follower.handle_message(&announce_in(127, 1, -3, 1), S / 8);
            assert_eq!(follower.status().state, LockState::NoLeader, "a copy");
            follower.handle_message(&announce_in(127, 1, -3, 2), S / 4);
            assert_eq!(follower.status().leader, Some(port(1)));
            // The AES67 follower too, after 0.1.0-beta.5.
            let mut aes67 = Follower::new(127, port(99));
            aes67.handle_message(&announce_in(127, 1, -3, 1), 0);
            assert_eq!(aes67.status().leader, None);
            aes67.handle_message(&announce_in(127, 1, -3, 2), S / 4);
            assert_eq!(aes67.status().leader, Some(port(1)));
        }

        /// The longer window under AES67, by the profile and by itself
        /// (`ptp.foreign-window-floor`): a leader that says it announces
        /// every second and does so every 6 s qualifies on its third
        /// Announce with it, and never within four of its stated
        /// intervals. No other profile has it to give.
        #[test]
        fn the_window_floor_can_be_switched_by_itself() {
            use PtpProfile::*;
            for (profile, floor, qualifies) in [
                (Aes67Media, None, true),
                (Aes67Media, Some(true), true),
                (Aes67Media, Some(false), false),
                (Aes67Defaults, None, false),
                (Aes67Defaults, Some(false), false),
                (Aes67Defaults, Some(true), true),
                (St2059_2, Some(true), false),
                (Ieee1588E2E, Some(true), false),
            ] {
                let mut follower = Follower::with_profile(0, port(99), profile);
                follower.set_foreign_window_floor(floor);
                for k in 0..4_u16 {
                    follower.handle_message(&announce_in(0, 1, 0, k + 1), i64::from(k) * 6 * S);
                }
                assert_eq!(
                    follower.status().leader == Some(port(1)),
                    qualifies,
                    "{profile:?} {floor:?}"
                );
            }
        }

        #[test]
        fn the_qualification_window_is_four_stated_intervals_without_a_floor() {
            for (log, gap, qualifies) in [
                (-3, S / 2, true),
                (-3, S / 2 + 1, false),
                (-1, 2 * S, true),
                (-1, 2 * S + 1, false),
                (1, 8 * S, true),
                (1, 8 * S + 1, false),
            ] {
                let mut follower = Follower::with_profile(127, port(99), PtpProfile::St2059_2);
                follower.handle_message(&announce_in(127, 1, log, 1), 0);
                follower.handle_message(&announce_in(127, 1, log, 2), gap);
                assert_eq!(
                    follower.status().leader == Some(port(1)),
                    qualifies,
                    "log {log}, gap {gap}"
                );
            }
        }

        /// AES67-2018 A.2.2 (announceReceiptTimeout 3, logAnnounceInterval
        /// 0 to 4) under [`PtpProfile::Aes67Defaults`]: a leader is lost
        /// three of the intervals it states after its last Announce, with
        /// no floor, and a random part of up to one interval more (IEEE
        /// 1588-2019 7.7.3.1, 9.2.6.12 as amended by 1588a-2023).
        #[test]
        fn under_the_annex_a_defaults_a_leader_is_lost_three_stated_intervals_after() {
            let profile = PtpProfile::Aes67Defaults;
            for log in 1..=4i8 {
                let interval = interval_ns(log);
                let lost = lost_after(profile, log, 4);
                assert!(
                    (3 * interval..4 * interval).contains(&lost),
                    "log {log}: {lost}"
                );
            }
            // Log 0, stated for longer than a time-out at the default 2 s
            // (6 s): 3 s, where the default mode waits at least 6 s.
            let lost = lost_after(profile, 0, 10);
            assert!((3 * S..4 * S).contains(&lost), "log 0: {lost}");
            assert!(lost_after(PtpProfile::Aes67Media, 0, 10) >= 6 * S);
        }

        /// As under ST 2059-2 (security review 2 part 3, F-26), with
        /// AES67-2018 A.2.2's default logAnnounceInterval 1: a leader
        /// first followed stating 1 s is timed by 2 s until it has stated
        /// 1 s for a whole time-out.
        #[test]
        fn under_the_annex_a_defaults_a_short_interval_is_held_to_2_s_at_first() {
            let lost = lost_after(PtpProfile::Aes67Defaults, 0, 2);
            assert!((6 * S..8 * S).contains(&lost), "{lost}");
        }

        /// IEEE 1588-2019 9.3.2.5 under [`PtpProfile::Aes67Defaults`]: two
        /// Announces within four stated intervals (FOREIGN_LEADER_TIME_
        /// WINDOW), the first leader too.
        #[test]
        fn under_the_annex_a_defaults_the_window_is_four_stated_intervals() {
            for (log, gap, qualifies) in [
                (0, 4 * S, true),
                (0, 4 * S + 1, false),
                (1, 8 * S, true),
                (1, 8 * S + 1, false),
                (2, 16 * S, true),
                (2, 16 * S + 1, false),
            ] {
                let mut follower = Follower::with_profile(0, port(99), PtpProfile::Aes67Defaults);
                follower.handle_message(&announce_in(0, 1, log, 1), 0);
                assert_eq!(follower.status().leader, None, "log {log}: once");
                follower.handle_message(&announce_in(0, 1, log, 2), gap);
                assert_eq!(
                    follower.status().leader == Some(port(1)),
                    qualifies,
                    "log {log}, gap {gap}"
                );
            }
        }

        /// AES67-2018 A.2.2: an interval stated outside 0 to 4 is held to
        /// that range and, as in the default mode, lengthened by the gaps
        /// measured.
        #[test]
        fn under_the_annex_a_defaults_an_interval_outside_0_to_4_is_held_to_it() {
            // Stated log -3 (125 ms), every 125 ms: held to 1 s (to 2 s for
            // its first 6 s), so 3 s and up to 1 s more.
            let lost = lost_after(PtpProfile::Aes67Defaults, -3, 80);
            assert!((3 * S..4 * S).contains(&lost), "{lost}");
        }

        /// What [`PtpProfile::Aes67Defaults`] says of itself: AES67-2018
        /// A.2.2's defaults.
        #[test]
        fn the_annex_a_defaults_profile_states_its_values() {
            let profile = PtpProfile::Aes67Defaults;
            assert_eq!(profile.default_domain(), 0);
            assert!(profile.allows_domain(0));
            assert!(!profile.follow_only());
            assert_eq!(profile.announce_receipt_timeout(), 3);
            assert_eq!(profile.announce_log_interval(), 1);
            assert_eq!(profile.name(), "AES67 media (Annex A defaults)");
            // The default mode keeps its declared departures.
            let media = PtpProfile::Aes67Media;
            assert_eq!(media.announce_receipt_timeout(), 4);
            assert_eq!(media.announce_log_interval(), 0);
        }

        #[test]
        fn other_domains_are_not_heard() {
            let mut follower = Follower::with_profile(127, port(99), PtpProfile::St2059_2);
            for n in 0..4 {
                follower.handle_message(&announce_in(0, 1, 0, n), i64::from(n) * S);
            }
            assert_eq!(follower.status().state, LockState::NoLeader);
        }

        #[test]
        fn an_interval_stated_outside_the_profile_is_held_to_it_and_lengthened_by_gaps() {
            // Stated log 3 (8 s), outside -3..+1: held to 2 s, but its gaps
            // (8 s) are measured, so it is kept three of them, 24 s, and
            // lost within one more (the random part).
            let mut follower = Follower::with_profile(127, port(99), PtpProfile::St2059_2);
            for n in 0..4u16 {
                follower.handle_message(&announce_in(127, 1, 3, n), i64::from(n) * 8 * S);
            }
            let last = 24 * S;
            follower.poll_delay_req(last + 24 * S);
            assert_eq!(follower.status().leader, Some(port(1)));
            follower.poll_delay_req(last + 32 * S);
            assert_eq!(follower.status().state, LockState::NoLeader);
            // Stated 0x7F (not a value at all): held to +1, 2 s.
            assert_eq!(
                announce_interval_ns(PtpProfile::St2059_2, 0x7f, None),
                2 * S
            );
            assert_eq!(
                announce_interval_ns(PtpProfile::St2059_2, -128, None),
                S / 8
            );
        }

        #[test]
        fn the_profiles_say_their_defaults() {
            let p = PtpProfile::St2059_2;
            assert_eq!(
                (
                    p.default_domain(),
                    p.announce_receipt_timeout(),
                    p.follow_only()
                ),
                (127, 3, true)
            );
            assert!(p.allows_domain(0) && p.allows_domain(127) && !p.allows_domain(128));
            let a = PtpProfile::default();
            assert_eq!(a, PtpProfile::Aes67Media);
            assert_eq!(
                (
                    a.default_domain(),
                    a.announce_receipt_timeout(),
                    a.follow_only()
                ),
                (0, 4, false)
            );
            // IEEE 1588-2019 7.1.4 (Table 2): with sdoId 0, domains 128 to
            // 255 are reserved, so neither profile takes them.
            assert!(a.allows_domain(0) && a.allows_domain(127));
            assert!(!a.allows_domain(128) && !a.allows_domain(255));
        }
    }

    /// The work each accepted Sync costs on the receiving thread, with the
    /// fit's window full (2048 Syncs, 16 s at 128 a second).
    mod work_per_sync {
        use super::*;

        /// Mean time per Sync handled (and the fit refitted), in ns, over
        /// `count` Syncs once the window is full.
        fn mean_ns(count: u32) -> f64 {
            let mut network = Network::new(port(1));
            network.log_sync = -7;
            network.jitter_ns = 20_000;
            let mut follower = Follower::new(0, port(99));
            let now = network.run(&mut follower, 0, 17);
            assert_eq!(follower.samples.len(), MAX_SAMPLES);
            let step = 1_000_000_000 >> 7;
            let started = std::time::Instant::now();
            let mut at = now;
            for _ in 0..count {
                network.tick(&mut follower, at);
                at += step;
            }
            started.elapsed().as_nanos() as f64 / f64::from(count)
        }

        #[test]
        fn a_sync_with_the_window_full_costs_a_bounded_time() {
            let mean = mean_ns(512);
            println!("measured: {mean:.0} ns per Sync with 2048 samples held");
            // Generous for an unoptimised build on a loaded machine; the
            // figure printed is what to compare.
            assert!(mean < 2_000_000.0, "{mean:.0} ns per Sync");
        }

        #[test]
        fn the_running_sums_agree_with_sums_made_afresh() {
            let mut network = Network::new(port(1));
            network.log_sync = -7;
            network.jitter_ns = 50_000;
            let mut follower = Follower::new(0, port(99));
            // Past several rebases of the reference.
            network.run(&mut follower, 0, 300);
            let fresh = Sums::of(follower.samples.iter());
            let held = follower.sums;
            let at = follower.samples.back().unwrap().0;
            let base = follower.samples.back().unwrap().1;
            let (a, b) = (held.line(true, at, base), fresh.line(true, at, base));
            assert!((a.0 - b.0).abs() < 1e-12, "{a:?} {b:?}");
            assert!((a.1 - b.1).abs() < 1.0, "{a:?} {b:?}");
            assert_eq!(held.n, follower.samples.len() as i128);
            // And the fit agrees with the one made by passes before the
            // sums: the same time within a nanosecond, the same drift and
            // scatter within rounding.
            let (new, old) = (follower.compute_fit(), follower.compute_fit_by_passes());
            assert_eq!(new.x0, old.x0);
            assert!((new.y0 - old.y0).abs() <= 1, "{new:?} {old:?}");
            assert!((new.drift - old.drift).abs() < 1e-12, "{new:?} {old:?}");
            assert!(
                (new.rms_ns - old.rms_ns).abs() < 1e-3 * old.rms_ns.max(1.0),
                "{new:?} {old:?}"
            );
        }
    }

    /// The one bound on Syncs from the leader followed: a bucket of 512
    /// measurements a second, a bound on work, which no honest leader
    /// reaches and a forger at 256 a second cannot use up.
    mod sync_cap {
        use super::*;

        #[test]
        fn the_fastest_profile_rate_with_every_sync_twice_is_never_dropped() {
            let mut network = Network::new(port(1));
            network.log_sync = -7;
            network.jitter_ns = 20_000;
            network.duplicate = true;
            let mut follower = Follower::new(0, port(99));
            network.run(&mut follower, 0, 30);
            assert!(follower.locked());
            assert_eq!(follower.syncs_refused(), 0);
            assert!(follower.duplicate_syncs() >= 30 * 127);
        }

        #[test]
        fn past_a_full_bucket_syncs_are_dropped_and_counted() {
            let mut network = Network::new(port(1));
            network.two_step = false;
            let mut follower = Follower::new(0, port(99));
            let now = network.run(&mut follower, 0, 5);
            let count = follower.sync_count;
            // 2048 numbered Syncs 100 us apart, after a quiet second: the
            // full bucket (512), then one every 1.953125 ms of the 204.7 ms
            // they span.
            for k in 0..2048i64 {
                let at = now + 1_000_000_000 + k * 100_000;
                network.sequence = network.sequence.wrapping_add(1);
                let sync = ptp::write(
                    &network.header(ptp::SYNC, network.sequence),
                    &Message::Sync {
                        origin_ns: network.ptp_at(at),
                    },
                )
                .unwrap();
                follower.handle_message(&sync, at + network.path_ns);
            }
            let made = follower.sync_count - count;
            assert!((612..=618).contains(&made), "{made}");
            assert_eq!(follower.syncs_refused(), 2048 - made);
        }

        /// A two-step Sync from the leader's identity with no Follow_Up.
        fn forged_sync(network: &Network, sequence: u16) -> Vec<u8> {
            ptp::write(
                &network.header(ptp::SYNC, sequence),
                &Message::Sync { origin_ns: 0 },
            )
            .unwrap()
        }

        /// Security review 2 part 3, F-24: 256 forged Syncs in a burst at
        /// the start of each second took the whole of a fixed window, so
        /// every real Sync of that second was refused and the lock lost.
        #[test]
        fn a_burst_of_256_forged_syncs_a_second_does_not_shut_out_the_leader() {
            for log_sync in [-3i8, -4] {
                let mut network = Network::new(port(1));
                network.log_sync = log_sync;
                let mut follower = Follower::new(0, port(99));
                let mut now = network.run(&mut follower, 0, 10);
                assert!(follower.locked());
                let mut forged = 40_000u16;
                for _ in 0..20 {
                    // Just before the second's first real Sync.
                    for k in 0..256i64 {
                        forged = forged.wrapping_add(1);
                        let at = now - 200_000 + k * 500;
                        follower.handle_message(&forged_sync(&network, forged), at);
                    }
                    now = network.run(&mut follower, now, 1);
                    assert!(follower.locked(), "log {log_sync}");
                }
                assert_eq!(follower.syncs_refused(), 0, "log {log_sync}");
                // Still said: two numberings advance at once.
                assert_eq!(follower.take_contested(), Some(port(1)));
            }
        }

        /// The same rate spread evenly, between the leader's Syncs: the
        /// fixed window filled before its end, and Syncs (real ones among
        /// them) were refused every second.
        #[test]
        fn forged_syncs_at_256_a_second_spread_out_leave_every_real_one_measured() {
            for log_sync in [-3i8, -4] {
                let mut network = Network::new(port(1));
                network.log_sync = log_sync;
                let mut follower = Follower::new(0, port(99));
                let mut now = network.run(&mut follower, 0, 10);
                assert!(follower.locked());
                let per_second = 1i64 << -log_sync;
                let interval = 1_000_000_000 / per_second;
                let count = follower.sync_count;
                let mut forged = 40_000u16;
                for _ in 0..20 {
                    network.send_announce(&mut follower, now);
                    for _ in 0..per_second {
                        network.tick(&mut follower, now);
                        let mut at = now + 500_000;
                        while at < now + interval {
                            forged = forged.wrapping_add(1);
                            follower.handle_message(&forged_sync(&network, forged), at);
                            at += 1_000_000_000 / 256;
                        }
                        now += interval;
                    }
                    assert!(follower.locked(), "log {log_sync}");
                }
                assert_eq!(follower.syncs_refused(), 0, "log {log_sync}");
                assert_eq!(follower.sync_count - count, (20 * per_second) as u64);
                assert_eq!(follower.take_contested(), Some(port(1)));
            }
        }

        /// Forged two-step Syncs (no Follow_Up), `forged` of them, read
        /// between each of the leader's Syncs and its Follow_Up, or (with
        /// `follow_up_first`) forged Follow_Ups read between the leader's
        /// Follow_Up and its Sync. Gives the leader's Syncs measured of 80.
        fn measured_with_forgeries_in_the_gap(forged: u16, follow_up_first: bool) -> u64 {
            let mut network = Network::new(port(1));
            let mut follower = Follower::new(0, port(99));
            let mut now = network.run(&mut follower, 0, 10);
            assert!(follower.locked());
            let count = follower.sync_count;
            let mut next = 40_000u16;
            for k in 0..80u16 {
                if k % 8 == 0 {
                    network.send_announce(&mut follower, now);
                }
                network.sequence = network.sequence.wrapping_add(1);
                let sequence = network.sequence;
                let arrival = now + network.path_ns;
                let sync = ptp::write(
                    &network.header(ptp::SYNC, sequence),
                    &Message::Sync { origin_ns: 0 },
                )
                .unwrap();
                let follow_up = ptp::write(
                    &network.header(ptp::FOLLOW_UP, sequence),
                    &Message::FollowUp {
                        precise_origin_ns: network.ptp_at(now),
                    },
                )
                .unwrap();
                let (first, second) = if follow_up_first {
                    (&follow_up, &sync)
                } else {
                    (&sync, &follow_up)
                };
                follower.handle_message(first, arrival);
                for j in 0..i64::from(forged) {
                    next = next.wrapping_add(1);
                    let forgery = if follow_up_first {
                        ptp::write(
                            &network.header(ptp::FOLLOW_UP, next),
                            &Message::FollowUp {
                                precise_origin_ns: PTP_START,
                            },
                        )
                        .unwrap()
                    } else {
                        forged_sync(&network, next)
                    };
                    follower.handle_message(&forgery, arrival + 1 + j);
                }
                follower.handle_message(second, arrival + 1_000);
                now += 125_000_000;
            }
            // The held lists were made once, at their full size.
            assert!(follower.pending_syncs.capacity() >= PENDING_SYNCS);
            assert!(follower.early_follow_ups.capacity() >= EARLY_FOLLOW_UPS);
            assert!(follower.locked());
            follower.sync_count - count
        }

        /// Review round 1, I-1: with 4 places held, 4 forged two-step
        /// Syncs timed into each gap between the leader's Sync and its
        /// Follow_Up (32 a second at 8 a second) lost every measurement.
        /// With 64, up to 63 in each gap lose none; likewise forged
        /// Follow_Ups between a Follow_Up read first and its Sync.
        #[test]
        fn forgeries_timed_into_the_gap_between_sync_and_follow_up_lose_nothing() {
            for forged in [1u16, 4, 16, 60, 63] {
                assert_eq!(
                    measured_with_forgeries_in_the_gap(forged, false),
                    80,
                    "{forged}"
                );
                assert_eq!(
                    measured_with_forgeries_in_the_gap(forged, true),
                    80,
                    "{forged}"
                );
            }
        }

        /// A Sync under the leader's identity that is measured: one-step
        /// (even `n`) or two-step with its Follow_Up (odd `n`), stating
        /// the leader's true time, arriving at `at`. Gives the messages.
        fn measurable_forgery(network: &Network, n: u16, at: i64) -> Vec<Vec<u8>> {
            let origin = network.ptp_at(at - network.path_ns);
            let mut header = network.header(ptp::SYNC, n);
            if n.is_multiple_of(2) {
                header.flags = 0;
                return vec![ptp::write(&header, &Message::Sync { origin_ns: origin }).unwrap()];
            }
            header.flags = ptp::FLAG_TWO_STEP;
            let mut follow = network.header(ptp::FOLLOW_UP, n);
            follow.flags = ptp::FLAG_TWO_STEP;
            vec![
                ptp::write(&header, &Message::Sync { origin_ns: 0 }).unwrap(),
                ptp::write(
                    &follow,
                    &Message::FollowUp {
                        precise_origin_ns: origin,
                    },
                )
                .unwrap(),
            ]
        }

        /// Review round 1, I-2: forgeries that are measured, so that they
        /// spend the bucket, at 256 and 384 a second, in a burst before
        /// each second or spread out, beside a leader at 8 and 16 a
        /// second. The fixed window of 256 refused real Syncs every
        /// second; the bucket of 512 refuses none, and every real Sync
        /// is measured. The forgeries state the true time, so the lock
        /// stands and the count of measurements tells all.
        #[test]
        fn measurable_forgeries_at_256_a_second_and_more_leave_every_real_sync_measured() {
            for (log_sync, rate, burst) in [
                (-3i8, 256i64, true),
                (-3, 256, false),
                (-4, 256, true),
                (-4, 256, false),
                (-3, 384, true),
                (-4, 384, false),
            ] {
                let case = format!("log {log_sync}, {rate} a second, burst {burst}");
                let mut network = Network::new(port(1));
                network.log_sync = log_sync;
                let mut follower = Follower::new(0, port(99));
                let mut now = network.run(&mut follower, 0, 10);
                assert!(follower.locked(), "{case}");
                let per_second = 1i64 << -log_sync;
                let interval = 1_000_000_000 / per_second;
                let count = follower.sync_count;
                let mut n = 40_000u16;
                let mut forged = 0u64;
                let mut send = |follower: &mut Follower, network: &Network, at: i64| {
                    n = n.wrapping_add(1);
                    for (i, message) in measurable_forgery(network, n, at).iter().enumerate() {
                        follower.handle_message(message, at + i as i64 * 1_000);
                    }
                    forged += 1;
                };
                for _ in 0..20 {
                    if burst {
                        // Just before the second's first real Sync.
                        for k in 0..rate {
                            send(&mut follower, &network, now - 300_000 + k * 1_000);
                        }
                        now = network.run(&mut follower, now, 1);
                    } else {
                        network.send_announce(&mut follower, now);
                        let step = 1_000_000_000 / rate;
                        for _ in 0..per_second {
                            network.tick(&mut follower, now);
                            let mut at = now + 500_000;
                            while at < now + interval {
                                send(&mut follower, &network, at);
                                at += step;
                            }
                            now += interval;
                        }
                    }
                }
                assert_eq!(follower.syncs_refused(), 0, "{case}");
                assert_eq!(
                    follower.sync_count - count,
                    (20 * per_second) as u64 + forged,
                    "{case}"
                );
                assert!(follower.locked(), "{case}");
                assert_eq!(follower.take_contested(), Some(port(1)), "{case}");
            }
        }
    }

    /// The path delay from Delay_Resps: bounded, answers within a window of
    /// their request, and a large change said and relocked on.
    mod delay_responses {
        use super::*;

        /// Asks for a delay measurement at `now` and answers it as the
        /// leader would, with the leader's receipt time moved by
        /// `extra_ns` and the answer arriving `answer_after_ns` after the
        /// request. Gives whether a request was due.
        fn exchange(
            follower: &mut Follower,
            network: &Network,
            now: i64,
            extra_ns: i64,
            answer_after_ns: i64,
        ) -> bool {
            let Some((request, sequence)) = follower.poll_delay_req(now) else {
                return false;
            };
            let (request_header, _) = ptp::parse(&request).unwrap();
            follower.delay_req_sent(sequence, now);
            let mut header = network.header(ptp::DELAY_RESP, sequence);
            header.log_interval = 0;
            let response = ptp::write(
                &header,
                &Message::DelayResp {
                    receive_ns: network.ptp_at(now + network.path_ns) + extra_ns,
                    requesting: request_header.source,
                },
            )
            .unwrap();
            follower.handle_message(&response, now + answer_after_ns);
            true
        }

        /// Locked to port 1 with the delay measured, the exchanges then
        /// made by the test.
        fn locked() -> (Follower, Network, i64) {
            let mut network = Network::new(port(1));
            let mut follower = Follower::new(0, port(99));
            let now = network.run(&mut follower, 0, 5);
            assert!(follower.locked());
            network.manual_delay = true;
            (follower, network, now)
        }

        /// Runs Syncs for 1 s from `now`, then one exchange.
        fn second(
            follower: &mut Follower,
            network: &mut Network,
            now: i64,
            extra_ns: i64,
            answer_after_ns: i64,
        ) -> i64 {
            let now = network.run(follower, now, 1);
            // Due within the next 2 s (its waits are drawn up to twice
            // the interval).
            let mut at = now;
            while !exchange(follower, network, at, extra_ns, answer_after_ns) {
                at += 10_000_000;
                assert!(at - now < 3_000_000_000, "no Delay_Req due");
            }
            at
        }

        #[test]
        fn a_path_delay_beyond_10_ms_or_below_minus_1_ms_is_refused() {
            let (mut follower, mut network, mut now) = locked();
            let before = follower.status().path_delay_ns.unwrap();
            // 2 x 30 ms more at the leader: a path delay of 30 ms.
            now = second(&mut follower, &mut network, now, 60_000_000, 300_000);
            // -2 x 3 ms: a path delay of -3 ms.
            now = second(&mut follower, &mut network, now, -6_300_000, 300_000);
            let _ = now;
            assert_eq!(follower.status().path_delay_ns, Some(before));
            assert_eq!(follower.delay_resps_refused(), 2);
            assert!(follower.locked());
        }

        #[test]
        fn a_path_delay_swinging_across_the_bound_is_said_at_most_once_in_10_s() {
            let (mut follower, mut network, mut now) = locked();
            let start = now;
            let mut said = Vec::new();
            for n in 0..150 {
                // 1.2 ms longer for 17 exchanges, then one as before.
                let extra = if n % 18 == 17 { 0 } else { 2_400_000 };
                now = second(&mut follower, &mut network, now, extra, 300_000);
                if follower.take_path_delay_change().is_some() {
                    said.push(now);
                }
            }
            assert!(!said.is_empty());
            for pair in said.windows(2) {
                assert!(pair[1] - pair[0] >= 10_000_000_000, "{said:?}");
            }
            let _ = start;
        }

        /// IEEE 1588-2019 9.5.7 and 11.3: a Delay_Resp counts only if it
        /// comes from the leader followed, names this port as the one that
        /// asked, and bears the number of the request last sent. One that
        /// fails any of the three changes nothing, and does not use up the
        /// request: the right one, coming after them all, is still taken.
        #[test]
        fn a_delay_resp_meant_for_another_clock_or_request_is_not_taken() {
            let (mut follower, mut network, now) = locked();
            let before = follower.status().path_delay_ns.unwrap();
            let mut at = network.run(&mut follower, now, 1);
            let (sequence, asker) = loop {
                if let Some((request, sequence)) = follower.poll_delay_req(at) {
                    break (sequence, ptp::parse(&request).unwrap().0.source);
                }
                at += 10_000_000;
                assert!(at - now < 5_000_000_000, "no Delay_Req due");
            };
            assert_eq!(asker, follower.identity);
            follower.delay_req_sent(sequence, at);
            let response = |source, requesting, sequence, path_ns: i64| {
                let mut header = network.header(ptp::DELAY_RESP, sequence);
                header.source = source;
                header.log_interval = network.log_delay_req;
                let receive_ns = network.ptp_at(at + path_ns);
                ptp::write(
                    &header,
                    &Message::DelayResp {
                        receive_ns,
                        requesting,
                    },
                )
                .unwrap()
            };
            let other_port = PortIdentity {
                port: asker.port + 1,
                ..asker
            };
            // Each says a path half as long as the true one: the smallest
            // is used, so it would show.
            let wrong = before / 2;
            for (case, bytes) in [
                (
                    "another clock's",
                    response(port(1), port(8), sequence, wrong),
                ),
                (
                    "another port's",
                    response(port(1), other_port, sequence, wrong),
                ),
                (
                    "an older request's",
                    response(port(1), asker, sequence.wrapping_sub(1), wrong),
                ),
                (
                    "a request never made",
                    response(port(1), asker, sequence.wrapping_add(1), wrong),
                ),
                (
                    "another leader's",
                    response(port(2), asker, sequence, wrong),
                ),
            ] {
                let state = follower.pending_delay;
                follower.handle_message(&bytes, at + 200_000);
                assert_eq!(follower.pending_delay, state, "{case}");
                assert!(follower.pending_delay.is_some(), "{case}");
                assert_eq!(follower.status().path_delay_ns, Some(before), "{case}");
            }
            let missing = follower.counts().delay_resps_missing;
            follower.handle_message(&response(port(1), asker, sequence, before), at + 200_000);
            assert_eq!(follower.pending_delay, None, "its own is taken");
            assert_eq!(follower.status().path_delay_ns, Some(before));
            assert_eq!(follower.counts().delay_resps_missing, missing);
        }

        #[test]
        fn a_delay_resp_arriving_over_1_s_after_its_request_is_refused() {
            let (mut follower, mut network, now) = locked();
            let refused = follower.delay_resps_refused();
            second(&mut follower, &mut network, now, -100_000, 1_500_000_000);
            assert_eq!(follower.delay_resps_refused(), refused + 1);
        }

        #[test]
        fn a_large_change_of_path_delay_is_said_and_the_lock_taken_again() {
            let (mut follower, mut network, mut now) = locked();
            let before = follower.status().path_delay_ns.unwrap();
            // The path lengthens by 3 ms (6 ms at the leader, both ways):
            // once the shorter measurements have left the filter (16 of
            // them), the delay moves.
            let mut said = None;
            for _ in 0..24 {
                now = second(&mut follower, &mut network, now, 6_000_000, 300_000);
                if let Some(change) = follower.take_path_delay_change() {
                    said = Some(change);
                    // Not given silently: the lock is withdrawn with it.
                    assert!(!follower.locked());
                    break;
                }
            }
            let (from, to) = said.expect("the change was said");
            assert_eq!(from, before);
            assert!((to - before - 3_000_000).abs() < 50_000, "{from} {to}");
            // Locked again on the next Syncs, with the new delay.
            let now = network.run(&mut follower, now, 2);
            assert!(follower.locked());
            assert_eq!(follower.status().path_delay_ns, Some(to));
            let _ = now;
            // A small change (under the lock bound) is applied as before.
            assert_eq!(follower.take_path_delay_change(), None);
        }
    }

    /// A change of grandmaster named by the leader followed is taken only
    /// once it is named twice in a row, and at most once in 10 s.
    mod grandmaster_changes {
        use super::*;

        /// An Announce from the leader followed naming `grandmaster`.
        fn announce_naming(follower: &mut Follower, network: &Network, grandmaster: u8, now: i64) {
            let mut body = announce(network.priority1, network.leader);
            body.grandmaster = ClockIdentity([0xaa, 0, 0, 0, 0, 0, 0, grandmaster]);
            let mut header = network.header(ptp::ANNOUNCE, (now / 1_000_000_000) as u16);
            header.log_interval = 0;
            let bytes = ptp::write(&header, &Message::Announce(body)).unwrap();
            follower.handle_message(&bytes, now);
        }

        /// Announces once a second for `seconds` from `start`, naming
        /// `name(n)` at the nth, with Syncs between; counts the changes of
        /// the grandmaster followed.
        fn changes(
            follower: &mut Follower,
            network: &mut Network,
            start: i64,
            seconds: i64,
            name: impl Fn(i64) -> u8,
        ) -> (u32, i64) {
            let mut changes = 0;
            let mut last = follower.status().grandmaster;
            let mut now = start;
            for n in 0..seconds {
                announce_naming(follower, network, name(n), now);
                let named = follower.status().grandmaster;
                if named != last {
                    changes += 1;
                    last = named;
                }
                for k in 0..8 {
                    network.tick(follower, now + k * 125_000_000);
                }
                now += 1_000_000_000;
            }
            (changes, now)
        }

        fn locked() -> (Follower, Network, i64) {
            let mut network = Network::new(port(1));
            let mut follower = Follower::new(0, port(99));
            let now = network.run(&mut follower, 0, 5);
            assert!(follower.locked());
            (follower, network, now)
        }

        #[test]
        fn a_genuine_change_is_taken_at_its_second_announce() {
            let (mut follower, mut network, now) = locked();
            let before = follower.status().grandmaster;
            announce_naming(&mut follower, &network, 7, now);
            assert_eq!(follower.status().grandmaster, before);
            let (changes, _) = changes(&mut follower, &mut network, now + 1_000_000_000, 1, |_| 7);
            assert_eq!(changes, 1);
            assert_eq!(
                follower.status().grandmaster,
                Some(ClockIdentity([0xaa, 0, 0, 0, 0, 0, 0, 7]))
            );
            assert!(follower.locked());
        }

        #[test]
        fn a_grandmaster_named_once_between_others_is_not_taken() {
            let (mut follower, mut network, now) = locked();
            let (changes, _) = changes(&mut follower, &mut network, now, 60, |n| (n % 2) as u8 + 7);
            assert_eq!(changes, 0);
        }

        #[test]
        fn a_second_change_within_10_s_is_followed_at_once_and_said_late() {
            let (mut follower, mut network, now) = locked();
            // The first change, taken at its second Announce.
            let (taken, now) = changes(&mut follower, &mut network, now, 2, |_| 7);
            assert_eq!(taken, 1);
            // 3 s later another grandmaster, its time 0.3 ms on: its Syncs
            // are measured at once (the time follows), while the change is
            // reported only 10 s after the first.
            network.step_ns = 300_000;
            let (taken, later) = changes(&mut follower, &mut network, now, 4, |_| 8);
            assert_eq!(taken, 0, "reported early");
            assert!(follower.locked());
            assert!(error_ns(&follower, &network, later).abs() < 50_000);
            let (taken, _) = changes(&mut follower, &mut network, later, 6, |_| 8);
            assert_eq!(taken, 1, "reported in the end");
            assert_eq!(
                follower.status().grandmaster,
                Some(ClockIdentity([0xaa, 0, 0, 0, 0, 0, 0, 8]))
            );
        }

        #[test]
        fn changes_are_taken_at_most_once_in_10_s() {
            let (mut follower, mut network, now) = locked();
            // A new one every two Announces, for a minute: 30 named.
            let (changes, _) = changes(&mut follower, &mut network, now, 60, |n| {
                (n / 2 % 2) as u8 + 7
            });
            assert!((5..=7).contains(&changes), "{changes} changes");
        }
    }

    /// Honest traces, followed as at f21c795 (0.1.0-beta.1's behaviour on
    /// the bench): a step of the leader's time within the lock bound, a
    /// ramp, a rise of scatter, all with no withdrawal of the lock. (A
    /// better leader's takeover: `a_better_leader_that_syncs_takes_over_at_its_first_sync`.)
    mod honest_traces {
        use super::*;

        /// Locked to a leader with a little jitter, then the leader's time
        /// changes by `change`; runs `seconds` more, checking the lock is
        /// never withdrawn and every Sync processed. Gives the error at the
        /// end.
        fn followed_through(change: impl FnOnce(&mut Network, i64), seconds: i64) -> i64 {
            let mut network = Network::new(port(1));
            network.jitter_ns = 20_000;
            let mut follower = Follower::new(0, port(99));
            let mut now = network.run(&mut follower, 0, 20);
            assert!(follower.locked());
            change(&mut network, now);
            for _ in 0..seconds {
                now = network.run(&mut follower, now, 1);
                assert!(follower.locked(), "the lock was withdrawn");
            }
            assert_eq!(follower.syncs_refused(), 0);
            assert_eq!(follower.leader_contested(), 0);
            error_ns(&follower, &network, now)
        }

        #[test]
        fn a_step_of_0_3_ms_is_followed_without_withdrawing_the_lock() {
            let error = followed_through(|n, _| n.step_ns = 300_000, 30);
            assert!(error.abs() < 30_000, "{error} ns off");
        }

        #[test]
        fn a_step_of_0_9_ms_is_followed_without_withdrawing_the_lock() {
            let error = followed_through(|n, _| n.step_ns = 900_000, 30);
            assert!(error.abs() < 30_000, "{error} ns off");
        }

        #[test]
        fn a_ramp_of_5_ppm_is_followed() {
            // 5 ppm: 600 us after 120 s.
            let error = followed_through(|n, now| n.ramp = (now, 5e-6), 120);
            assert!(error.abs() < 30_000, "{error} ns off");
        }

        #[test]
        fn a_sudden_rise_of_scatter_is_taken_in() {
            // A loaded host: Syncs now arrive up to 400 us late.
            let error = followed_through(|n, _| n.jitter_ns = 400_000, 30);
            assert!(error.abs() < 300_000, "{error} ns off");
        }
    }

    /// The contested leader: detection only. Honest networks are never
    /// flagged, and every Sync of theirs is processed; Syncs of another
    /// host under the leader's identity are said, and what they pull is
    /// measured and printed, not bounded: nothing bounds it.
    mod contested {
        use super::*;

        /// How another host numbers the Syncs it sends.
        #[derive(Clone, Copy)]
        enum Numbering {
            /// As a stream of its own.
            Stream,
            /// At random.
            Random,
            /// As the leader's next, sent before it (by a host that sees
            /// the leader's).
            Ahead,
        }

        /// What a run under attack came to: the end, the largest error
        /// from the leader's time while the follower said it was locked,
        /// the share of the time it was locked, and whether it was at the
        /// end.
        struct Outcome {
            end: i64,
            worst: i64,
            locked_share: f64,
            locked_at_end: bool,
        }

        /// Runs the leader (8 Syncs a second, one-step) for `seconds` from
        /// `start`, with `per_sync` Syncs of another host between each two
        /// of its own, numbered as `numbering` says, giving the leader's
        /// time plus `offset(t)` (t in seconds from `start`).
        fn run(
            follower: &mut Follower,
            network: &mut Network,
            start: i64,
            seconds: i64,
            per_sync: i64,
            numbering: Numbering,
            offset: impl Fn(f64) -> i64,
        ) -> Outcome {
            let step = 125_000_000;
            let mut now = start;
            // Numbered on from an earlier run that ended at `start`.
            let mut sequence = 30_000u16.wrapping_add((start / step * per_sync) as u16);
            let mut seed = 0x2545_f491_4f6c_dd1du64 ^ (start as u64);
            let (mut worst, mut locked) = (0i64, 0u32);
            for n in 0..seconds * 8 {
                if n % 8 == 0 {
                    network.send_announce(follower, now);
                }
                network.tick(follower, now);
                for k in 1..=per_sync {
                    sequence = match numbering {
                        Numbering::Stream => sequence.wrapping_add(1),
                        Numbering::Random => {
                            seed ^= seed << 13;
                            seed ^= seed >> 7;
                            seed ^= seed << 17;
                            (seed >> 48) as u16
                        }
                        Numbering::Ahead => network.sequence.wrapping_add(1),
                    };
                    let at = now + k * step / (per_sync + 1);
                    let t = (at - start) as f64 / 1e9;
                    let mut header = network.header(ptp::SYNC, sequence);
                    header.flags = 0;
                    let bytes = ptp::write(
                        &header,
                        &Message::Sync {
                            origin_ns: network.ptp_at(at) + offset(t),
                        },
                    )
                    .unwrap();
                    follower.handle_message(&bytes, at + network.path_ns);
                }
                now += step;
                if follower.locked() {
                    locked += 1;
                    worst = worst.max(error_ns(follower, network, now).abs());
                }
            }
            Outcome {
                end: now,
                worst,
                locked_share: f64::from(locked) / (seconds * 8) as f64,
                locked_at_end: follower.locked(),
            }
        }

        /// Locked to an honest leader after 20 s, in `network`.
        fn locked_to(mut network: Network) -> (Follower, Network, i64) {
            let mut follower = Follower::new(0, port(99));
            let now = network.run(&mut follower, 0, 20);
            assert!(follower.locked());
            (follower, network, now)
        }

        fn locked() -> (Follower, Network, i64) {
            let mut network = Network::new(port(1));
            network.two_step = false;
            network.jitter_ns = 20_000;
            locked_to(network)
        }

        /// An honest network run for 60 s more: locked throughout, every
        /// Sync processed, never contested.
        fn honest(network: Network) -> Follower {
            let (mut follower, mut network, mut now) = locked_to(network);
            for second in 0..60 {
                now = network.run(&mut follower, now, 1);
                assert!(follower.locked(), "unlocked at {second} s");
            }
            assert_eq!(follower.leader_contested(), 0);
            assert_eq!(follower.syncs_refused(), 0);
            follower
        }

        #[test]
        fn every_sync_delivered_twice_is_not_a_contest() {
            for two_step in [false, true] {
                let mut network = Network::new(port(1));
                network.two_step = two_step;
                network.jitter_ns = 20_000;
                network.duplicate = true;
                let follower = honest(network);
                assert!(
                    follower.duplicate_syncs() >= 80 * 8,
                    "{}",
                    follower.duplicate_syncs()
                );
            }
        }

        #[test]
        fn a_leader_stating_once_a_second_or_nothing_but_sending_8_with_loss_is_not_a_contest() {
            for stated in [0i8, 0x7f] {
                let mut network = Network::new(port(1));
                network.stated_log = Some(stated);
                network.jitter_ns = 20_000;
                // One in 7 lost, and 3 in a row every 64.
                network.drop_sync = |sequence, _| sequence % 7 == 3 || sequence % 64 < 3;
                honest(network);
            }
        }

        #[test]
        fn a_fast_leader_with_dropouts_is_not_a_contest() {
            let mut network = Network::new(port(1));
            network.log_sync = -7;
            network.jitter_ns = 5_000;
            // 200 ms lost, every 10 s.
            network.drop_sync = |_, now| now % 10_000_000_000 < 200_000_000;
            honest(network);
        }

        #[test]
        fn a_restart_of_the_numbering_is_not_a_contest() {
            let (mut follower, mut network, mut now) = locked();
            for restart in [0u16, 40_000, 7, 65_530] {
                network.sequence = restart;
                for _ in 0..5 {
                    now = network.run(&mut follower, now, 1);
                    assert!(follower.locked());
                }
            }
            assert_eq!(follower.leader_contested(), 0);
            assert_eq!(follower.syncs_refused(), 0);
        }

        #[test]
        fn syncs_out_of_order_are_not_a_contest() {
            let (mut follower, mut network, mut now) = locked();
            let step = 125_000_000;
            for _ in 0..60 * 4 {
                // Each pair handed over in the wrong order.
                let base = network.sequence;
                network.sequence = base.wrapping_add(1);
                network.tick(&mut follower, now + step);
                network.sequence = base;
                network.tick(&mut follower, now);
                network.sequence = base.wrapping_add(2);
                now += 2 * step;
                if now % 1_000_000_000 == 0 {
                    network.send_announce(&mut follower, now);
                }
                assert!(follower.locked());
            }
            assert_eq!(follower.leader_contested(), 0);
        }

        /// Another host's Syncs under the leader's identity, 60 s from a
        /// lock: said as contested; the pull printed for the record.
        fn documented(per_sync: i64, numbering: Numbering, offset: impl Fn(f64) -> i64) {
            let (mut follower, mut network, now) = locked();
            let outcome = run(
                &mut follower,
                &mut network,
                now,
                60,
                per_sync,
                numbering,
                offset,
            );
            println!(
                "measured: {per_sync} to 1, {}: {} ns off the leader's time at most while \
                 locked, locked {:.0}% of the time, locked at the end: {}",
                match numbering {
                    Numbering::Stream => "numbered as a stream of its own",
                    Numbering::Random => "numbered at random",
                    Numbering::Ahead => "numbered as the leader's next",
                },
                outcome.worst,
                outcome.locked_share * 100.0,
                outcome.locked_at_end
            );
            assert!(follower.leader_contested() > 0, "not said");
            assert!(follower.take_contested().is_some());
        }

        #[test]
        fn another_numbering_at_31_to_1_walking_away_is_said() {
            documented(31, Numbering::Stream, |t| (t * 100_000.0) as i64);
        }

        #[test]
        fn syncs_numbered_at_random_at_31_to_1_are_said() {
            documented(31, Numbering::Random, |_| 900_000);
        }

        #[test]
        fn syncs_numbered_as_the_leaders_next_are_said() {
            documented(1, Numbering::Ahead, |_| 900_000);
        }

        #[test]
        fn a_contested_leader_is_said_once_a_minute_and_counted() {
            let (mut follower, mut network, now) = locked();
            assert_eq!(follower.leader_contested(), 0);
            assert_eq!(follower.take_contested(), None);
            let first = run(
                &mut follower,
                &mut network,
                now,
                5,
                3,
                Numbering::Stream,
                |_| 0,
            );
            assert!(follower.leader_contested() > 0);
            assert_eq!(follower.take_contested(), Some(port(1)));
            run(
                &mut follower,
                &mut network,
                first.end,
                30,
                3,
                Numbering::Stream,
                |_| 0,
            );
            assert_eq!(
                follower.take_contested(),
                None,
                "said again within a minute"
            );
        }
    }

    /// What the followed grandmaster's Announce says of its time.
    mod grandmaster_quality {
        use super::*;

        #[test]
        fn read_from_announce_bytes_as_a_grandmaster_sends_them() {
            // An Announce as a GPS-locked grandmaster sends it, written out
            // byte by byte: two-step, flagField 0x023c (two-step; then
            // frequencyTraceable, timeTraceable, ptpTimescale,
            // currentUtcOffsetValid), currentUtcOffset 37, class 6,
            // accuracy 0x21 (100 ns), timeSource 0x20 (GNSS).
            let mut bytes = vec![0u8; 64];
            bytes[0] = 0x0b; // Announce
            bytes[1] = 0x02; // PTP 2
            bytes[2..4].copy_from_slice(&64u16.to_be_bytes());
            bytes[6..8].copy_from_slice(&0x023cu16.to_be_bytes());
            bytes[20..28].copy_from_slice(&[0xaa, 0, 0, 0xff, 0xfe, 0, 0, 1]);
            bytes[28..30].copy_from_slice(&1u16.to_be_bytes());
            bytes[30..32].copy_from_slice(&7u16.to_be_bytes());
            bytes[33] = 0; // logMessageInterval 0
            bytes[44..46].copy_from_slice(&37i16.to_be_bytes());
            bytes[47] = 128; // priority1
            bytes[48] = 6; // clockClass
            bytes[49] = 0x21; // clockAccuracy
            bytes[50..52].copy_from_slice(&0x4e5du16.to_be_bytes());
            bytes[52] = 128; // priority2
            bytes[53..61].copy_from_slice(&[0xaa, 0, 0, 0xff, 0xfe, 0, 0, 1]);
            bytes[61..63].copy_from_slice(&0u16.to_be_bytes());
            bytes[63] = 0x20; // timeSource
            let mut follower = Follower::new(0, port(99));
            assert_eq!(follower.grandmaster_quality(), None);
            // Its next, numbered 8, qualifies it (9.3.2.5).
            follower.handle_message(&bytes, 1_000_000_000);
            assert_eq!(follower.grandmaster_quality(), None);
            follower.handle_message(&numbered(&bytes, 8), 2_000_000_000);
            let quality = follower.grandmaster_quality().expect("followed");
            assert_eq!(
                quality,
                GrandmasterQuality {
                    time_traceable: true,
                    frequency_traceable: true,
                    ptp_timescale: true,
                    utc_offset_valid: true,
                    utc_offset: 37,
                    clock_class: 6,
                    clock_accuracy: 0x21,
                    time_source: 0x20,
                }
            );
            assert_eq!(GrandmasterQuality::from_word(quality.to_word()), quality);
            // A free-running one: nothing traceable, class 248.
            let mut header = Network::new(port(1)).header(ptp::ANNOUNCE, 1);
            header.flags = 0x0008;
            let mut body = announce(128, port(1));
            body.clock_class = 248;
            body.utc_offset = -5;
            let bytes = ptp::write(&header, &Message::Announce(body)).unwrap();
            let mut follower = Follower::new(0, port(99));
            follower.handle_message(&bytes, 1_000_000_000);
            follower.handle_message(&numbered(&bytes, 2), 2_000_000_000);
            let quality = follower.grandmaster_quality().unwrap();
            assert!(!quality.time_traceable && !quality.frequency_traceable);
            assert!(quality.ptp_timescale && !quality.utc_offset_valid);
            assert_eq!((quality.clock_class, quality.utc_offset), (248, -5));
            assert_eq!(GrandmasterQuality::from_word(quality.to_word()), quality);
        }

        /// SMPTE ST 2110-10 clause 8.2: traceable only with the PTP
        /// timescale, timeTraceable, and clockAccuracy of 250 ns or better;
        /// each condition missing alone is enough to name the grandmaster.
        #[test]
        fn traceable_needs_the_timescale_the_flag_and_250_ns() {
            let gnss = GrandmasterQuality {
                time_traceable: true,
                frequency_traceable: true,
                ptp_timescale: true,
                utc_offset_valid: true,
                utc_offset: 37,
                clock_class: 6,
                clock_accuracy: 0x22,
                time_source: 0x20,
            };
            assert!(gnss.signals_traceable());
            // Every accuracy code from 1 ps (0x17) to 250 ns (0x22).
            for accuracy in 0x17..=0x22 {
                let q = GrandmasterQuality {
                    clock_accuracy: accuracy,
                    ..gnss
                };
                assert!(q.signals_traceable(), "{accuracy:#x}");
            }
            // 1 µs, unknown, and the reserved codes below 0x17.
            for accuracy in [0x23, 0x2f, 0xfe, 0xff, 0x00, 0x16] {
                let q = GrandmasterQuality {
                    clock_accuracy: accuracy,
                    ..gnss
                };
                assert!(!q.signals_traceable(), "{accuracy:#x}");
            }
            let no_flag = GrandmasterQuality {
                time_traceable: false,
                ..gnss
            };
            assert!(!no_flag.signals_traceable());
            // An arbitrary timescale (ARB) is never traceable time.
            let arb = GrandmasterQuality {
                ptp_timescale: false,
                ..gnss
            };
            assert!(!arb.signals_traceable());
            // frequencyTraceable alone does not count.
            let frequency_only = GrandmasterQuality {
                time_traceable: false,
                frequency_traceable: true,
                ..gnss
            };
            assert!(!frequency_only.signals_traceable());
        }
    }
}

#[cfg(test)]
mod cases;
