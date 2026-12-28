// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! What each side measures, as it crosses the control channel, and the
//! histogram the timing figures are taken from.

use anyway_stream::ordinary_clock::{PtpEvent, Timed};
use anyway_stream::proto::ptp::ClockIdentity;

use crate::wire::{self, Fields, WireError};

type Result<T> = std::result::Result<T, WireError>;

/// Values from `low` to `high` counted in steps of 1, with what falls
/// outside counted apart; the smallest and largest kept exactly. Fixed
/// in size however long a stream runs.
#[derive(Debug, Clone)]
pub struct Histogram {
    low: i64,
    bins: Vec<u64>,
    below: u64,
    above: u64,
    count: u64,
    min: i64,
    max: i64,
}

/// The smallest, middle, 99th percentile and largest of a set, in
/// microseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Spread {
    pub min: i64,
    pub median: i64,
    pub p99: i64,
    pub max: i64,
}

impl Histogram {
    pub fn new(low: i64, high: i64) -> Histogram {
        Histogram {
            low,
            bins: vec![0; (high - low + 1) as usize],
            below: 0,
            above: 0,
            count: 0,
            min: i64::MAX,
            max: i64::MIN,
        }
    }

    pub fn add(&mut self, value: i64) {
        self.count += 1;
        self.min = self.min.min(value);
        self.max = self.max.max(value);
        match value - self.low {
            at if at < 0 => self.below += 1,
            at if at as usize >= self.bins.len() => self.above += 1,
            at => self.bins[at as usize] += 1,
        }
    }

    pub fn count(&self) -> u64 {
        self.count
    }

    /// The value at fraction `q` (0 to 1) of the way through, to the step;
    /// one outside the range reads as the range's edge.
    fn quantile(&self, q: f64) -> i64 {
        let rank = ((self.count as f64 * q).ceil() as u64).clamp(1, self.count);
        if rank <= self.below {
            return self.min;
        }
        let mut seen = self.below;
        for (at, n) in self.bins.iter().enumerate() {
            seen += n;
            if seen >= rank {
                return self.low + at as i64;
            }
        }
        self.max
    }

    pub fn spread(&self) -> Option<Spread> {
        (self.count > 0).then(|| Spread {
            min: self.min,
            median: self.quantile(0.5),
            p99: self.quantile(0.99),
            max: self.max,
        })
    }
}

fn spread_text(spread: Option<Spread>) -> String {
    match spread {
        Some(s) => format!("{},{},{},{}", s.min, s.median, s.p99, s.max),
        None => "-".to_string(),
    }
}

fn read_spread(f: &mut Fields, key: &str) -> Result<Option<Spread>> {
    let values = f.list(key, 4, |item| {
        let (negative, digits) = match item.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, item),
        };
        if digits.is_empty() || digits.len() > 12 || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let value: i64 = digits.parse().ok()?;
        Some(if negative { -value } else { value })
    })?;
    match values.as_slice() {
        [] => Ok(None),
        [min, median, p99, max] => Ok(Some(Spread {
            min: *min,
            median: *median,
            p99: *p99,
            max: *max,
        })),
        _ => Err(WireError::BadValue {
            key: key.to_string(),
            why: "not four numbers".into(),
        }),
    }
}

fn number(item: &str) -> Option<u64> {
    (!item.is_empty() && item.len() <= 20 && item.bytes().all(|b| b.is_ascii_digit()))
        .then(|| item.parse().ok())
        .flatten()
}

/// One side's PTP clock, as it reports it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PtpFigures {
    /// Whether the clock has a time to give.
    pub locked: bool,
    /// `leader`, `follower` or `listening`.
    pub role: String,
    pub grandmaster: Option<ClockIdentity>,
    pub domain: u8,
    pub path_delay_ns: Option<i64>,
    pub jitter_ns: u64,
    /// Parts per billion.
    pub drift_ppb: i64,
    /// From the clock's start to its first time, to 0.1 s.
    pub lock_ms: Option<u64>,
    /// Why it does not serve, as a word, when it says.
    pub not_serving: Option<String>,
    pub kernel_stamps: bool,
    /// The clock could not be started: why.
    pub error: Option<String>,
    // Adding a key here, in `fields` and in `read` changes the wire:
    // bump `wire::PROTOCOL_VERSION` with it.
    /// What the library's receiving threads did with what came in
    /// (`PtpService::receive_counts`): datagrams read before any check.
    /// At rest it is the sum of `rx_off_link`, `rx_stale`, `rx_malformed`,
    /// `rx_other_domain`, `rx_not_for_us` and `rx_accepted` (a live
    /// snapshot may be ahead by the messages in flight).
    pub rx_received: u64,
    /// Passed the checks made by the receiving threads.
    pub rx_accepted: u64,
    /// Accepted Syncs, Follow_Ups and Delay_Resps from other clocks.
    pub rx_syncs: u64,
    pub rx_follow_ups: u64,
    pub rx_delay_resps: u64,
    /// Announces carrying this clock's own identity (not in `rx_announces`).
    pub rx_own_announces: u64,
    /// The interface index the last message came in on, and the one
    /// expected (from the interface's address).
    pub arrival_ifindex: Option<u32>,
    pub expected_ifindex: Option<u32>,
    /// The follower's view: Syncs measured, its lock state in words, and
    /// whether it holds a leader and that leader's Announce.
    pub sync_count: u64,
    pub lock_state: String,
    pub has_leader: bool,
    pub has_announce: bool,
    /// Discarded for coming in on another interface, or off the link.
    pub rx_off_link: u64,
    /// Heard with the arrival-interface check unmade (interface not found).
    pub rx_unchecked: u64,
    /// Read, then set aside unhandled during a sleep.
    pub rx_stale: u64,
    /// Not readable as PTP.
    pub rx_malformed: u64,
    /// For another PTP domain.
    pub rx_other_domain: u64,
    /// Not for this kind of clock.
    pub rx_not_for_us: u64,
    /// Announces of other clocks that passed those checks.
    pub rx_announces: u64,
    /// The last refusal's reason, in words, when there was one.
    pub last_refusal: Option<String>,
}

pub const ROLES: [&str; 3] = ["leader", "follower", "listening"];

/// The leader's role, whether a leader is held, and how often it was lost,
/// as this protocol version writes them: a peer up to 0.1.0-beta.17 reads
/// no other names. The names above are read too, so that a later version
/// can write those.
const WIRE_LEADER: &str = "master";
const WIRE_HAS_LEADER: &str = "has_master";
const WIRE_LEADER_LOST: &str = "master_lost";

impl PtpFigures {
    /// Discards other than off-link ones, in all.
    pub fn rx_other_discards(&self) -> u64 {
        self.rx_stale + self.rx_malformed + self.rx_other_domain + self.rx_not_for_us
    }

    /// The other discards by reason, as words (`none` when none).
    pub fn rx_other_by_reason(&self) -> String {
        let parts: Vec<String> = [
            ("after a sleep", self.rx_stale),
            ("unreadable", self.rx_malformed),
            ("other domain", self.rx_other_domain),
            ("not for this kind of clock", self.rx_not_for_us),
        ]
        .iter()
        .filter(|(_, n)| *n > 0)
        .map(|(why, n)| format!("{n} {why}"))
        .collect();
        if parts.is_empty() {
            "none".into()
        } else {
            parts.join(", ")
        }
    }

    /// One line of what the library's receivers did with what came in.
    pub fn rx_summary(&self) -> String {
        format!(
            "{} received ({} accepted), {} discarded off-link, {} unchecked, other discards: {}, \
             {} announces heard ({} own), {} syncs, {} follow-ups, {} delay responses; last \
             arrival on interface {}, expected {}; follower {} with {} syncs measured, leader {}, \
             announce {}; last refusal: {}",
            self.rx_received,
            self.rx_accepted,
            self.rx_off_link,
            self.rx_unchecked,
            self.rx_other_by_reason(),
            self.rx_announces,
            self.rx_own_announces,
            self.rx_syncs,
            self.rx_follow_ups,
            self.rx_delay_resps,
            self.arrival_ifindex.map_or("?".into(), |i| i.to_string()),
            self.expected_ifindex.map_or("?".into(), |i| i.to_string()),
            self.lock_state,
            self.sync_count,
            if self.has_leader { "held" } else { "none" },
            if self.has_announce { "held" } else { "none" },
            self.last_refusal.as_deref().unwrap_or("none")
        )
    }

    pub fn fields(&self) -> Vec<(&'static str, String)> {
        vec![
            ("locked", (self.locked as u8).to_string()),
            (
                "role",
                if self.role.is_empty() {
                    "listening".to_string()
                } else if self.role == "leader" {
                    WIRE_LEADER.to_string()
                } else {
                    self.role.clone()
                },
            ),
            ("gm", wire::opt(self.grandmaster)),
            ("domain", self.domain.to_string()),
            ("delay_ns", wire::opt(self.path_delay_ns)),
            ("jitter_ns", self.jitter_ns.to_string()),
            ("drift_ppb", self.drift_ppb.to_string()),
            ("lock_ms", wire::opt(self.lock_ms)),
            (
                "not_serving",
                self.not_serving
                    .as_deref()
                    .map_or("-".into(), wire::encode_text),
            ),
            ("kernel_stamps", (self.kernel_stamps as u8).to_string()),
            (
                "error",
                self.error.as_deref().map_or("-".into(), wire::encode_text),
            ),
            ("rx", self.rx_received.to_string()),
            ("rx_off_link", self.rx_off_link.to_string()),
            ("rx_unchecked", self.rx_unchecked.to_string()),
            ("rx_stale", self.rx_stale.to_string()),
            ("rx_malformed", self.rx_malformed.to_string()),
            ("rx_domain", self.rx_other_domain.to_string()),
            ("rx_not_for_us", self.rx_not_for_us.to_string()),
            ("rx_announces", self.rx_announces.to_string()),
            ("rx_accepted", self.rx_accepted.to_string()),
            ("rx_syncs", self.rx_syncs.to_string()),
            ("rx_follow_ups", self.rx_follow_ups.to_string()),
            ("rx_delay_resps", self.rx_delay_resps.to_string()),
            ("rx_own_announces", self.rx_own_announces.to_string()),
            ("arrival_ifindex", wire::opt(self.arrival_ifindex)),
            ("expected_ifindex", wire::opt(self.expected_ifindex)),
            ("sync_count", self.sync_count.to_string()),
            ("lock_state", wire::encode_text(&self.lock_state)),
            (WIRE_HAS_LEADER, (self.has_leader as u8).to_string()),
            ("has_announce", (self.has_announce as u8).to_string()),
            (
                "last_refusal",
                self.last_refusal
                    .as_deref()
                    .map_or("-".into(), wire::encode_text),
            ),
        ]
    }

    pub fn read(f: &mut Fields) -> Result<PtpFigures> {
        let grandmaster = match f.raw("gm") {
            None => return Err(WireError::MissingKey("gm".into())),
            Some(text) if text == "-" => None,
            Some(text) => Some(ClockIdentity::parse(&text).ok_or(WireError::BadValue {
                key: "gm".into(),
                why: "not a clock identity".into(),
            })?),
        };
        let text_or_none = |f: &mut Fields, key: &str| -> Result<Option<String>> {
            let text = f.text(key)?;
            Ok((!text.is_empty()).then_some(text))
        };
        let mut figures = PtpFigures {
            locked: f.flag("locked")?,
            role: match f.word("role", &[&ROLES[..], &[WIRE_LEADER]].concat())? {
                role if role == WIRE_LEADER => "leader".into(),
                role => role,
            },
            grandmaster,
            domain: f.ranged("domain", 0, 255)? as u8,
            path_delay_ns: f.opt_i64("delay_ns")?,
            jitter_ns: f.u64("jitter_ns")?,
            drift_ppb: f.i64("drift_ppb")?,
            lock_ms: f.opt_u64("lock_ms")?,
            not_serving: None,
            kernel_stamps: false,
            error: None,
            ..PtpFigures::default()
        };
        figures.not_serving = text_or_none(f, "not_serving")?;
        figures.kernel_stamps = f.flag("kernel_stamps")?;
        figures.error = text_or_none(f, "error")?;
        figures.rx_received = f.u64("rx")?;
        figures.rx_off_link = f.u64("rx_off_link")?;
        figures.rx_unchecked = f.u64("rx_unchecked")?;
        figures.rx_stale = f.u64("rx_stale")?;
        figures.rx_malformed = f.u64("rx_malformed")?;
        figures.rx_other_domain = f.u64("rx_domain")?;
        figures.rx_not_for_us = f.u64("rx_not_for_us")?;
        figures.rx_announces = f.u64("rx_announces")?;
        figures.rx_accepted = f.u64("rx_accepted")?;
        figures.rx_syncs = f.u64("rx_syncs")?;
        figures.rx_follow_ups = f.u64("rx_follow_ups")?;
        figures.rx_delay_resps = f.u64("rx_delay_resps")?;
        figures.rx_own_announces = f.u64("rx_own_announces")?;
        figures.arrival_ifindex = f.opt_u32("arrival_ifindex")?;
        figures.expected_ifindex = f.opt_u32("expected_ifindex")?;
        figures.sync_count = f.u64("sync_count")?;
        figures.lock_state = match f.text("lock_state")?.as_str() {
            // What a peer up to 0.1.0-beta.17 writes for "no leader".
            "nomaster" => "noleader".into(),
            other => other.into(),
        };
        figures.has_leader = f.flag(f.either("has_leader", WIRE_HAS_LEADER))?;
        figures.has_announce = f.flag("has_announce")?;
        figures.last_refusal = text_or_none(f, "last_refusal")?;
        Ok(figures)
    }

    #[cfg(test)]
    pub fn example() -> PtpFigures {
        PtpFigures {
            locked: true,
            role: "follower".into(),
            grandmaster: Some(ClockIdentity([0x02, 0, 0, 0xff, 0xfe, 0, 0, 0x01])),
            domain: 0,
            path_delay_ns: Some(-12),
            jitter_ns: 3_400,
            drift_ppb: -1_250,
            lock_ms: Some(4_100),
            not_serving: Some("follow only".into()),
            kernel_stamps: true,
            error: None,
            rx_received: 120,
            rx_off_link: 7,
            rx_unchecked: 1,
            rx_stale: 2,
            rx_malformed: 3,
            rx_other_domain: 4,
            rx_not_for_us: 5,
            rx_announces: 9,
            rx_accepted: 100,
            rx_syncs: 50,
            rx_follow_ups: 40,
            rx_delay_resps: 8,
            rx_own_announces: 2,
            arrival_ifindex: Some(7),
            expected_ifindex: Some(12),
            sync_count: 33,
            lock_state: "locking".into(),
            has_leader: true,
            has_announce: true,
            last_refusal: Some("came in on another interface".into()),
        }
    }
}

/// What one side's PTP clock did over a while, from the library's
/// events: how many of each, and the largest step and slew.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EventFigures {
    /// It became the grandmaster (took over).
    pub served: u64,
    /// It began following a leader (yielded to one, or found one).
    pub followed: u64,
    /// It locked to the leader's time (a second time: lock regained).
    pub locked: u64,
    /// The leader went quiet (lock lost).
    pub leader_lost: u64,
    pub slewed: u64,
    pub stepped: u64,
    pub stopped_serving: u64,
    /// Events the library no longer held when they were read.
    pub missed: u64,
    /// The largest step and slew, by size, signed (new time less old).
    pub largest_step_ns: Option<i64>,
    pub largest_slew_ns: Option<i64>,
    /// The machine slept, and the clock resumed after it
    /// (`PtpEvent::Resumed`); the longest sleep.
    pub resumed: u64,
    pub longest_sleep_ns: Option<i64>,
}

fn larger(held: Option<i64>, by: i64) -> Option<i64> {
    match held {
        Some(h) if h.unsigned_abs() >= by.unsigned_abs() => Some(h),
        _ => Some(by),
    }
}

impl EventFigures {
    /// Counts `events`; `last` is the sequence number of the last event
    /// counted before (0 for none), and moves on.
    pub fn take(&mut self, events: &[Timed], last: &mut u64) {
        for timed in events {
            if timed.sequence > *last + 1 {
                self.missed += timed.sequence - *last - 1;
            }
            *last = (*last).max(timed.sequence);
            match timed.event {
                PtpEvent::Serving { .. } => self.served += 1,
                PtpEvent::Following { .. } => self.followed += 1,
                PtpEvent::Locked { .. } => self.locked += 1,
                // A leader that announces but sends no Sync is lost too.
                PtpEvent::LeaderLost { .. } | PtpEvent::NoSync { .. } => self.leader_lost += 1,
                PtpEvent::Slewing { by_ns, .. } => {
                    self.slewed += 1;
                    self.largest_slew_ns = larger(self.largest_slew_ns, by_ns);
                }
                PtpEvent::TimeStepped { by_ns } => {
                    self.stepped += 1;
                    self.largest_step_ns = larger(self.largest_step_ns, by_ns);
                }
                PtpEvent::NotServing(_) => self.stopped_serving += 1,
                PtpEvent::Resumed { slept_ns } => {
                    self.resumed += 1;
                    self.longest_sleep_ns = larger(self.longest_sleep_ns, slept_ns);
                }
                // An event this version does not name.
                #[allow(unreachable_patterns)]
                _ => {}
            }
        }
    }

    /// The counts in words, those that are not 0: "1 took over, 2 locked";
    /// "none" if all are.
    pub fn words(&self) -> String {
        let counts = [
            (self.served, "took over (served)"),
            (self.followed, "followed a leader"),
            (self.locked, "locked"),
            (self.leader_lost, "lost its leader"),
            (self.slewed, "slewed"),
            (self.stepped, "stepped"),
            (self.stopped_serving, "stopped serving"),
            (self.missed, "not read in time"),
            (self.resumed, "resumed after a sleep"),
        ];
        let said: Vec<String> = counts
            .iter()
            .filter(|(n, _)| *n > 0)
            .map(|(n, what)| format!("{n} {what}"))
            .collect();
        if said.is_empty() {
            "none".into()
        } else {
            said.join(", ")
        }
    }

    pub fn fields(&self) -> Vec<(&'static str, String)> {
        vec![
            ("served", self.served.to_string()),
            ("followed", self.followed.to_string()),
            ("locked", self.locked.to_string()),
            (WIRE_LEADER_LOST, self.leader_lost.to_string()),
            ("slewed", self.slewed.to_string()),
            ("stepped", self.stepped.to_string()),
            ("stopped_serving", self.stopped_serving.to_string()),
            ("missed", self.missed.to_string()),
            ("largest_step_ns", wire::opt(self.largest_step_ns)),
            ("largest_slew_ns", wire::opt(self.largest_slew_ns)),
            ("resumed", self.resumed.to_string()),
            ("longest_sleep_ns", wire::opt(self.longest_sleep_ns)),
        ]
    }

    pub fn read(f: &mut Fields) -> Result<EventFigures> {
        Ok(EventFigures {
            served: f.u64("served")?,
            followed: f.u64("followed")?,
            locked: f.u64("locked")?,
            leader_lost: f.u64(f.either("leader_lost", WIRE_LEADER_LOST))?,
            slewed: f.u64("slewed")?,
            stepped: f.u64("stepped")?,
            stopped_serving: f.u64("stopped_serving")?,
            missed: f.u64("missed")?,
            largest_step_ns: f.opt_i64("largest_step_ns")?,
            largest_slew_ns: f.opt_i64("largest_slew_ns")?,
            resumed: f.u64("resumed")?,
            longest_sleep_ns: f.opt_i64("longest_sleep_ns")?,
        })
    }

    #[cfg(test)]
    pub fn example() -> EventFigures {
        EventFigures {
            served: 1,
            followed: 2,
            locked: 2,
            leader_lost: 1,
            slewed: 1,
            stepped: 1,
            stopped_serving: 1,
            missed: 0,
            largest_step_ns: Some(-2_500_000),
            largest_slew_ns: Some(40_000),
            resumed: 1,
            longest_sleep_ns: Some(42_000_000_000),
        }
    }
}

/// What a sender measured of the stream it sent.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SendFigures {
    /// Packets sent (handed to the network).
    pub sent: u64,
    /// Packets the network would not take.
    pub failed: u64,
    /// Times this machine stalled, or the clock stepped, and sending
    /// rejoined the present, skipping audio.
    pub resyncs: u64,
    /// The RTP timestamp of the first frame sent, and one past the last.
    pub first: Option<u32>,
    pub end: Option<u32>,
    /// How late each packet left against when it was due, microseconds.
    pub late_us: Option<Spread>,
    /// Packets that left more than 1 ms late.
    pub late_over_1ms: u64,
    /// Whether real-time scheduling was granted to the sending thread.
    pub realtime: bool,
    pub grandmaster_changes: u64,
    /// Sleeps of this machine the sending session acted on
    /// (`SendSession::resumes`), and the packets it held back for them
    /// (`SendSession::held`).
    pub resumes: u64,
    pub held: u64,
}

impl SendFigures {
    pub fn fields(&self) -> Vec<(&'static str, String)> {
        vec![
            ("sent", self.sent.to_string()),
            ("failed", self.failed.to_string()),
            ("resyncs", self.resyncs.to_string()),
            ("first", wire::opt(self.first)),
            ("end", wire::opt(self.end)),
            ("late_us", spread_text(self.late_us)),
            ("late_over_1ms", self.late_over_1ms.to_string()),
            ("realtime", (self.realtime as u8).to_string()),
            ("gm_changes", self.grandmaster_changes.to_string()),
            ("resumes", self.resumes.to_string()),
            ("held", self.held.to_string()),
        ]
    }

    pub fn read(f: &mut Fields) -> Result<SendFigures> {
        Ok(SendFigures {
            sent: f.u64("sent")?,
            failed: f.u64("failed")?,
            resyncs: f.u64("resyncs")?,
            first: f.opt_u32("first")?,
            end: f.opt_u32("end")?,
            late_us: read_spread(f, "late_us")?,
            late_over_1ms: f.u64("late_over_1ms")?,
            realtime: f.flag("realtime")?,
            grandmaster_changes: f.u64("gm_changes")?,
            resumes: f.u64("resumes")?,
            held: f.u64("held")?,
        })
    }

    #[cfg(test)]
    pub fn example() -> SendFigures {
        SendFigures {
            sent: 30_000,
            failed: 1,
            resyncs: 0,
            first: Some(u32::MAX - 100),
            end: Some(1_439_899),
            late_us: Some(Spread {
                min: 0,
                median: 55,
                p99: 140,
                max: 2_100,
            }),
            late_over_1ms: 2,
            realtime: true,
            grandmaster_changes: 0,
            resumes: 1,
            held: 40,
        }
    }
}

/// What a receiver measured of a stream: the check of every frame, what a
/// player would have played, the packets, and their arrival.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RecvFigures {
    /// What the stream was timed by: `ptp`, or `stream` (from its own
    /// packets, because PTP could not be used).
    pub timing: String,
    /// Frames checked so far (while running).
    pub checked: u64,
    // The window the sender reported, once it has (zero before).
    pub expected: u64,
    pub correct: u64,
    pub wrong: u64,
    pub missing: u64,
    pub head_missing: u64,
    pub tail_missing: u64,
    pub unaccounted: i64,
    // What the wrong frames held.
    pub slipped: u64,
    pub slip_offset: Option<i64>,
    pub swapped: u64,
    pub corrupt: u64,
    pub unclassified: u64,
    /// The first wrong positions: (RTP timestamp, channel).
    pub wrong_at: Vec<(u32, u16)>,
    pub missing_runs: u64,
    pub longest_missing: u64,
    /// The first runs of missing frames: (RTP timestamp, frames).
    pub missing_at: Vec<(u32, u64)>,
    // What a player would have played (the library's delivery counts),
    // in frames at 48 kHz, of the runs of silence that ended.
    pub startup_silence: u64,
    pub silent_missing: u64,
    pub silent_late: u64,
    pub silent_resync: u64,
    pub silent_restart: u64,
    /// Held while the stream's timestamps did not agree with its
    /// description (the library's `SilenceCause::AwaitingDescription`).
    pub silent_held: u64,
    /// Held after this machine slept, until the stream was checked
    /// against its clock again (`SilenceCause::Sleep`): the sleep's, not
    /// the network's, so not in [`RecvFigures::silence_after_startup`].
    pub silent_sleep: u64,
    /// The silence still under way when the check stopped (after the end
    /// of the stream, normally).
    pub open_silence: u64,
    /// Runs of silence at least `long_threshold` frames long, start-up
    /// left out, and the lengths of the first few.
    pub long_runs: u64,
    pub long_threshold: u64,
    pub long_lengths: Vec<u64>,
    pub arrived_late: u64,
    // The packets, as the library counted them.
    pub packets: u64,
    pub lost: u64,
    /// Packets that fell in a gap while this machine slept
    /// (`ReceiveCounts::slept`): not counted lost.
    pub slept: u64,
    pub late: u64,
    pub duplicates: u64,
    pub reordered: u64,
    pub too_late: u64,
    pub other_senders: u64,
    pub restarts: u64,
    /// Packets left out because they did not come from the peer's
    /// address: never checked, timed or counted otherwise.
    pub foreign: u64,
    /// Arrival against each packet's RTP timestamp on this side's PTP
    /// clock, microseconds, over `arrivals` packets.
    pub arrivals: u64,
    pub arrival_us: Option<Spread>,
    pub kernel_stamps: bool,
    /// Whether the receiving thread failed at some point, and why.
    pub failure: Option<String>,
}

fn pair_item<A: TryFrom<u64>, B: TryFrom<u64>>(item: &str) -> Option<(A, B)> {
    let (a, b) = item.split_once('/')?;
    Some((A::try_from(number(a)?).ok()?, B::try_from(number(b)?).ok()?))
}

impl RecvFigures {
    pub fn fields(&self) -> Vec<(&'static str, String)> {
        vec![
            (
                "timing",
                if self.timing.is_empty() {
                    "-".into()
                } else {
                    self.timing.clone()
                },
            ),
            ("checked", self.checked.to_string()),
            ("expected", self.expected.to_string()),
            ("correct", self.correct.to_string()),
            ("wrong", self.wrong.to_string()),
            ("missing", self.missing.to_string()),
            ("head_missing", self.head_missing.to_string()),
            ("tail_missing", self.tail_missing.to_string()),
            ("unaccounted", self.unaccounted.to_string()),
            ("slipped", self.slipped.to_string()),
            ("slip_offset", wire::opt(self.slip_offset)),
            ("swapped", self.swapped.to_string()),
            ("corrupt", self.corrupt.to_string()),
            ("unclassified", self.unclassified.to_string()),
            (
                "wrong_at",
                wire::list(&self.wrong_at, |(at, c)| format!("{at}/{c}")),
            ),
            ("missing_runs", self.missing_runs.to_string()),
            ("longest_missing", self.longest_missing.to_string()),
            (
                "missing_at",
                wire::list(&self.missing_at, |(at, n)| format!("{at}/{n}")),
            ),
            ("startup_silence", self.startup_silence.to_string()),
            ("silent_missing", self.silent_missing.to_string()),
            ("silent_late", self.silent_late.to_string()),
            ("silent_resync", self.silent_resync.to_string()),
            ("silent_restart", self.silent_restart.to_string()),
            ("silent_held", self.silent_held.to_string()),
            ("silent_sleep", self.silent_sleep.to_string()),
            ("open_silence", self.open_silence.to_string()),
            ("long_runs", self.long_runs.to_string()),
            ("long_threshold", self.long_threshold.to_string()),
            (
                "long_lengths",
                wire::list(&self.long_lengths, u64::to_string),
            ),
            ("arrived_late", self.arrived_late.to_string()),
            ("packets", self.packets.to_string()),
            ("lost", self.lost.to_string()),
            ("slept", self.slept.to_string()),
            ("late", self.late.to_string()),
            ("duplicates", self.duplicates.to_string()),
            ("reordered", self.reordered.to_string()),
            ("too_late", self.too_late.to_string()),
            ("other_senders", self.other_senders.to_string()),
            ("restarts", self.restarts.to_string()),
            ("foreign", self.foreign.to_string()),
            ("arrivals", self.arrivals.to_string()),
            ("arrival_us", spread_text(self.arrival_us)),
            ("kernel_stamps", (self.kernel_stamps as u8).to_string()),
            (
                "failure",
                self.failure
                    .as_deref()
                    .map_or("-".into(), wire::encode_text),
            ),
        ]
    }

    pub fn read(f: &mut Fields) -> Result<RecvFigures> {
        let timing = f.word("timing", &["-", "ptp", "stream"])?;
        let mut r = RecvFigures {
            timing: if timing == "-" { String::new() } else { timing },
            checked: f.u64("checked")?,
            expected: f.u64("expected")?,
            correct: f.u64("correct")?,
            wrong: f.u64("wrong")?,
            missing: f.u64("missing")?,
            head_missing: f.u64("head_missing")?,
            tail_missing: f.u64("tail_missing")?,
            unaccounted: f.i64("unaccounted")?,
            slipped: f.u64("slipped")?,
            slip_offset: f.opt_i64("slip_offset")?,
            swapped: f.u64("swapped")?,
            corrupt: f.u64("corrupt")?,
            unclassified: f.u64("unclassified")?,
            ..RecvFigures::default()
        };
        r.wrong_at = f.list("wrong_at", crate::pattern::KEPT, pair_item)?;
        r.missing_runs = f.u64("missing_runs")?;
        r.longest_missing = f.u64("longest_missing")?;
        r.missing_at = f.list("missing_at", crate::pattern::KEPT, pair_item)?;
        r.startup_silence = f.u64("startup_silence")?;
        r.silent_missing = f.u64("silent_missing")?;
        r.silent_late = f.u64("silent_late")?;
        r.silent_resync = f.u64("silent_resync")?;
        r.silent_restart = f.u64("silent_restart")?;
        r.silent_held = f.u64("silent_held")?;
        r.silent_sleep = f.u64("silent_sleep")?;
        r.open_silence = f.u64("open_silence")?;
        r.long_runs = f.u64("long_runs")?;
        r.long_threshold = f.u64("long_threshold")?;
        r.long_lengths = f.list("long_lengths", LONG_KEPT, number)?;
        r.arrived_late = f.u64("arrived_late")?;
        r.packets = f.u64("packets")?;
        r.lost = f.u64("lost")?;
        r.slept = f.u64("slept")?;
        r.late = f.u64("late")?;
        r.duplicates = f.u64("duplicates")?;
        r.reordered = f.u64("reordered")?;
        r.too_late = f.u64("too_late")?;
        r.other_senders = f.u64("other_senders")?;
        r.restarts = f.u64("restarts")?;
        r.foreign = f.u64("foreign")?;
        r.arrivals = f.u64("arrivals")?;
        r.arrival_us = read_spread(f, "arrival_us")?;
        r.kernel_stamps = f.flag("kernel_stamps")?;
        let failure = f.text("failure")?;
        r.failure = (!failure.is_empty()).then_some(failure);
        Ok(r)
    }

    /// Silence a player would have played after the stream began, of
    /// every cause but this machine's sleep.
    pub fn silence_after_startup(&self) -> u64 {
        self.silent_missing
            + self.silent_late
            + self.silent_resync
            + self.silent_restart
            + self.silent_held
    }

    #[cfg(test)]
    pub fn example() -> RecvFigures {
        RecvFigures {
            timing: "ptp".into(),
            checked: 1_440_100,
            expected: 1_440_000,
            correct: 1_439_903,
            wrong: 1,
            missing: 96,
            head_missing: 0,
            tail_missing: 48,
            unaccounted: 0,
            slipped: 0,
            slip_offset: Some(-48),
            swapped: 0,
            corrupt: 1,
            unclassified: 0,
            wrong_at: vec![(48_007, 1)],
            missing_runs: 2,
            longest_missing: 48,
            missing_at: vec![(96_000, 48), (u32::MAX - 47, 48)],
            startup_silence: 480,
            silent_missing: 48,
            silent_late: 0,
            silent_resync: 0,
            silent_restart: 0,
            silent_held: 96,
            silent_sleep: 144,
            open_silence: 240,
            long_runs: 0,
            long_threshold: 960,
            long_lengths: vec![1_200, 4_800],
            arrived_late: 0,
            packets: 29_999,
            lost: 1,
            slept: 3,
            late: 0,
            duplicates: 0,
            reordered: 0,
            too_late: 0,
            other_senders: 0,
            restarts: 0,
            foreign: 12,
            arrivals: 29_999,
            arrival_us: Some(Spread {
                min: -40,
                median: 1_130,
                p99: 1_300,
                max: 4_000,
            }),
            kernel_stamps: true,
            failure: Some("Connection refused (os error 111)".into()),
        }
    }
}

/// How many long runs' lengths are kept.
pub const LONG_KEPT: usize = 8;

#[cfg(test)]
mod tests {
    use super::*;

    /// A peer up to 0.1.0-beta.17 writes and reads only the old names; a
    /// later one may write the new ones.
    #[test]
    fn the_wire_keeps_the_names_older_peers_read_and_both_are_taken() {
        let figures = PtpFigures {
            role: "leader".into(),
            has_leader: true,
            ..PtpFigures::example()
        };
        let events = EventFigures {
            leader_lost: 3,
            ..EventFigures::example()
        };
        let line = |fields: Vec<(&str, String)>| {
            let fields: Vec<String> = fields.iter().map(|(k, v)| format!("{k}={v}")).collect();
            format!("X {}", fields.join(" "))
        };
        let read = |text: &str| Fields::new(wire::split(text.as_bytes()).unwrap());

        let old = line(figures.fields());
        assert!(old.contains(" role=master ") && old.contains(" has_master=1 "));
        assert_eq!(PtpFigures::read(&mut read(&old)).unwrap(), figures);
        // A peer up to 0.1.0-beta.17 writes "nomaster" where we say "noleader".
        let beta17 = old.replace("lock_state=locking", "lock_state=nomaster");
        assert!(beta17.contains("lock_state=nomaster"));
        let read_back = PtpFigures::read(&mut read(&beta17)).unwrap();
        assert_eq!(read_back.lock_state, "noleader");
        let new = old
            .replace("role=master", "role=leader")
            .replace("has_master", "has_leader");
        assert_eq!(PtpFigures::read(&mut read(&new)).unwrap(), figures);

        let old = line(events.fields());
        assert!(old.contains(" master_lost=3 "));
        assert_eq!(EventFigures::read(&mut read(&old)).unwrap(), events);
        let new = old.replace("master_lost", "leader_lost");
        assert_eq!(EventFigures::read(&mut read(&new)).unwrap(), events);
    }

    #[test]
    fn a_resume_after_a_sleep_is_counted_with_the_longest_sleep() {
        let at = |sequence, event| Timed {
            at_local_ns: 0,
            sequence,
            event,
        };
        let mut figures = EventFigures::default();
        let mut last = 0;
        figures.take(
            &[
                at(
                    1,
                    PtpEvent::Resumed {
                        slept_ns: 2_000_000_000,
                    },
                ),
                at(
                    2,
                    PtpEvent::TimeStepped {
                        by_ns: 2_000_000_000,
                    },
                ),
                at(
                    3,
                    PtpEvent::Resumed {
                        slept_ns: 61_500_000_000,
                    },
                ),
            ],
            &mut last,
        );
        assert_eq!(figures.resumed, 2);
        assert_eq!(figures.longest_sleep_ns, Some(61_500_000_000));
        assert_eq!(figures.stepped, 1);
        assert_eq!(figures.words(), "1 stepped, 2 resumed after a sleep");
    }

    #[test]
    fn events_are_counted_with_the_largest_step_and_what_was_missed() {
        use anyway_stream::ordinary_clock::NotServing;
        let gm = ClockIdentity([2, 0, 0, 0xff, 0xfe, 0, 0, 1]);
        let at = |sequence, event| Timed {
            at_local_ns: 0,
            sequence,
            event,
        };
        let mut figures = EventFigures::default();
        let mut last = 0;
        figures.take(
            &[
                at(1, PtpEvent::Following { grandmaster: gm }),
                at(2, PtpEvent::Locked { grandmaster: gm }),
                at(3, PtpEvent::TimeStepped { by_ns: 3_000 }),
                at(4, PtpEvent::TimeStepped { by_ns: -9_000 }),
                at(5, PtpEvent::TimeStepped { by_ns: 5_000 }),
            ],
            &mut last,
        );
        figures.take(
            &[
                at(8, PtpEvent::LeaderLost { grandmaster: gm }),
                at(9, PtpEvent::Serving { carried_on: true }),
                at(10, PtpEvent::NotServing(NotServing::HeardBetterClock)),
            ],
            &mut last,
        );
        assert_eq!(last, 10);
        assert_eq!(
            (
                figures.followed,
                figures.locked,
                figures.stepped,
                figures.leader_lost
            ),
            (1, 1, 3, 1)
        );
        assert_eq!(
            (figures.served, figures.stopped_serving, figures.missed),
            (1, 1, 2)
        );
        assert_eq!(figures.largest_step_ns, Some(-9_000));
        assert_eq!(
            figures.words(),
            "1 took over (served), 1 followed a leader, 1 locked, 1 lost its leader, \
             3 stepped, 1 stopped serving, 2 not read in time"
        );
        assert_eq!(EventFigures::default().words(), "none");
    }

    #[test]
    fn a_histogram_gives_its_quantiles_to_the_step() {
        let mut h = Histogram::new(-10, 100);
        assert_eq!(h.spread(), None);
        for v in 1..=100 {
            h.add(v);
        }
        let s = h.spread().unwrap();
        assert_eq!((s.min, s.median, s.p99, s.max), (1, 50, 99, 100));
        // Outside the range: still the true extremes, and counted.
        h.add(-500);
        h.add(10_000);
        let s = h.spread().unwrap();
        assert_eq!((s.min, s.max), (-500, 10_000));
        assert_eq!(h.count(), 102);
        let mut one = Histogram::new(0, 10);
        one.add(7);
        assert_eq!(
            one.spread(),
            Some(Spread {
                min: 7,
                median: 7,
                p99: 7,
                max: 7
            })
        );
    }
}
