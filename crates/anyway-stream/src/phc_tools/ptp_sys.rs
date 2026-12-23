// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The system clock kept on a PTP leader's time on a machine with no PTP
//! hardware clock to steer: the role linuxptp's `ptp4l -S` (software
//! timestamps, the system clock as the port's clock) plays, written from
//! IEEE 1588 and the kernel's interface, not from linuxptp's code.
//!
//! Nothing here measures PTP itself. The engine's follower
//! ([`crate::follower`], run on sockets by [`crate::ptp_service`] with
//! [`follow_only`]) fits the leader's time to this machine's local clock
//! (`CLOCK_MONOTONIC_RAW` on Linux, which no clock discipline moves),
//! from software or hardware timestamps as the card allows. That fitted
//! time stands in for a card's clock: it is read against the system clock
//! ([`follower_reading`]: the system clock read between two readings of
//! the local clock) and handed to [`SysSync`], the same discipline
//! `anyway phc sys` drives from a card's clock. The servo, the step
//! policy, holdover and the leap second are all that one's.
//!
//! Because the fit runs on the local clock, steering the system clock
//! does not feed back into what is measured: the servo is the only loop.
//!
//! **Observing** ([`PtpSys::new`] with `observe`): nothing is steered.
//! The servo steers a copy of the system clock kept here instead
//! ([`VirtualClock`]: the local clock, which runs at the rate of the
//! system clock's oscillator with no adjustment, plus what the servo has
//! asked for), so that what it would do is shown on the real network's
//! noise, and the real system clock's offset from the leader is measured
//! beside it ([`PtpSysStatus::system_offset_ns`]), whatever else steers it.
//!
//! **Follower only.** [`follow_only`] makes any configuration a
//! follower's: [`Serve::Never`], so that the clock never announces, never
//! sends a Sync and never answers a Delay_Req; no management answers; the
//! card's clock left alone. The only messages it sends are its own
//! Delay_Reqs (or, on a P2P port, the peer delay exchange the link needs).

use crate::clock::ClockModel;
use crate::follower::{GrandmasterQuality, LockState};
use crate::net::ClockReading;
use crate::proto::ptp::{quality, ClockIdentity, PortIdentity};
use crate::ptp_service::{PtpConfig, Serve};

use anyway_ptp_servo::Filtered;

use super::sys::{Method, Reading, SysConfig, SysState, SysStatus, SysSync};
use super::utc_offset::UtcOffset;
use super::Action;

/// `config` as a follower's, whatever it asked: never serving
/// ([`Serve::Never`]: no Announce, no Sync, no Delay_Resp, ever), no
/// answers to management, the card's clock not steered. What
/// `anyway ptp sys` runs the engine with.
pub fn follow_only(mut config: PtpConfig) -> PtpConfig {
    config.serve = Serve::Never;
    config.answers_management = false;
    config.steer_card_clock = false;
    config
}

/// A reading of the follower's time against the system clock: the system
/// clock (`clocks.wall_ns`) against the follower's time at the local
/// clock's reading (the middle of the bracket around it), the bracket's
/// width as the window.
pub fn follower_reading(model: &ClockModel, clocks: &ClockReading) -> Reading {
    Reading {
        sys_ns: clocks.wall_ns,
        phc_ns: model.ptp_ns(clocks.local_ns()),
        window_ns: clocks.local_after_ns.saturating_sub(clocks.local_before_ns),
        method: Method::Follower,
    }
}

/// A copy of the system clock steered only here, for observing: the
/// local clock (the system clock's oscillator with no adjustment) plus
/// the steps asked for and the frequency set, integrated over local time.
#[derive(Debug, Clone, Copy, Default)]
pub struct VirtualClock {
    /// Whole nanoseconds added so far.
    added_ns: i64,
    /// The part of a nanosecond added so far, 0 to 1.
    fraction_ns: f64,
    /// The frequency set, ppb.
    freq_ppb: f64,
    /// The local time up to which the frequency has been added.
    since_local_ns: Option<i64>,
}

impl VirtualClock {
    /// Its time at local time `local_ns`.
    pub fn at(&self, local_ns: i64) -> i64 {
        let run = self.since_local_ns.map_or(0.0, |since| {
            (local_ns - since) as f64 * self.freq_ppb * 1e-9
        });
        local_ns
            .saturating_add(self.added_ns)
            .saturating_add((self.fraction_ns + run).floor() as i64)
    }

    /// Takes `action` at local time `local_ns`.
    pub fn apply(&mut self, action: Action, local_ns: i64) {
        if let Some(since) = self.since_local_ns {
            let run = self.fraction_ns + (local_ns - since) as f64 * self.freq_ppb * 1e-9;
            let whole = run.floor();
            self.added_ns = self.added_ns.saturating_add(whole as i64);
            self.fraction_ns = run - whole;
        }
        self.since_local_ns = Some(local_ns);
        match action {
            Action::Step(by) => self.added_ns = self.added_ns.saturating_add(by),
            Action::SetFrequency(f) => self.freq_ppb = f,
        }
    }

    /// The frequency set, ppb.
    pub fn freq_ppb(&self) -> f64 {
        self.freq_ppb
    }
}

/// The leader followed, as the follower last said.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Leader {
    /// The grandmaster's identity.
    pub grandmaster: ClockIdentity,
    /// The port of the master followed (the grandmaster's, or a boundary
    /// clock's).
    pub master: PortIdentity,
    /// What its Announce says of its time.
    pub quality: GrandmasterQuality,
    /// The path delay to the master, ns.
    pub path_delay_ns: Option<i64>,
    /// The estimated error of the follower's time, ns
    /// ([`crate::follower::Follower::time_error_ns`]).
    pub time_error_ns: Option<i64>,
    /// How long ago the follower took its last Sync, ns; `None` before any.
    pub sync_age_ns: Option<i64>,
    /// Whether the Syncs since then were refused, being too far from the
    /// time it gives.
    pub refusing_syncs: bool,
    /// The likely error of the follower's time, one standard deviation, ns
    /// ([`crate::follower::Follower::time_std_ns`]).
    pub time_std_ns: Option<f64>,
    /// The likely error of the leader's rate it gives, one standard
    /// deviation, ppb; `None` while it has not measured it.
    pub rate_std_ppb: Option<f64>,
    /// Whether the network card stamps the event messages; the kernel or
    /// the program does otherwise.
    pub card_stamps: bool,
}

/// What the follower gives at one moment.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Followed {
    /// Its time on the local clock, once locked (`None` before).
    pub model: Option<ClockModel>,
    /// Its lock.
    pub state: LockState,
    /// The leader, when one is followed.
    pub leader: Option<Leader>,
}

/// Why there is no reading of the leader's time this time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoReading {
    /// The follower has no time to give (no leader, or not locked).
    NotLocked,
    /// The leader keeps an arbitrary timescale (flagField ptpTimescale
    /// clear: IEEE 1588-2019 7.2.2), not TAI: its time says nothing of
    /// UTC. Not followed unless [`Trust::untraceable`].
    Arbitrary,
    /// The leader does not say its time is traceable to a primary
    /// reference (flagField timeTraceable clear: a free-running clock,
    /// whose time of day may be anything). Not followed unless
    /// [`Trust::untraceable`].
    Untraceable,
    /// Following an untraceable leader (allowed), the system clock is
    /// further from it than [`Trust::untraceable_limit_ns`]: it is not
    /// moved that far to a time nothing vouches for.
    TooFar,
    /// The first reading after a step this program made, passed over: its
    /// measurement may straddle the step.
    AfterStep,
    /// After the first update, the clock is further from the leader than
    /// [`Trust::max_step_ns`], or the leader's time has moved further
    /// than that (and [`WALK_DRIFT`] of the time run) against the local
    /// steady clock since the start: it is not followed that far,
    /// whatever the leader says of its time. The old time is kept
    /// (holding over).
    StepRefused,
    /// The follower has locked, but not yet measured the leader's rate (it
    /// needs 2 s of Syncs for that): the servo starts from that rate, so
    /// its first reading waits for it.
    Settling,
    /// The machine slept since the last reading ([`PtpSys::slept`]): the
    /// follower's time is from before the sleep until it has measured
    /// afresh, so this reading is passed over.
    AfterSleep,
}

impl NoReading {
    /// A short name for a status line.
    pub fn name(self) -> &'static str {
        match self {
            NoReading::NotLocked => "not-locked",
            NoReading::Arbitrary => "arbitrary-timescale",
            NoReading::Untraceable => "untraceable",
            NoReading::TooFar => "too-far",
            NoReading::AfterStep => "after-step",
            NoReading::StepRefused => "step-refused",
            NoReading::AfterSleep => "after-sleep",
            NoReading::Settling => "settling",
        }
    }

    /// What to tell the user once, when it starts, if anything.
    pub fn explain(self) -> Option<&'static str> {
        match self {
            NoReading::NotLocked
            | NoReading::AfterStep
            | NoReading::AfterSleep
            | NoReading::Settling => None,
            NoReading::StepRefused => Some(
                "ALARM: the leader's time is further from the system clock than \
                 --max-step-ms, or has moved further than that (and 100 ppm of the time \
                 run) against this machine's own steady clock since the start, and this is \
                 not the first update: the step is refused and \
                 the system clock keeps its time (holding over) until the leader is within \
                 the limit again. A machine clock more than 100 ppm off (a virtual \
                 machine's, a badly calibrated TSC) is refused in the same way after a \
                 time, with an honest leader. If the leader is right and this clock wrong, restart this \
                 program (its first update may step any distance); --max-step-ms 0 follows \
                 any step",
            ),
            NoReading::Arbitrary => Some(
                "the leader keeps an arbitrary timescale (ptpTimescale clear): its time says \
                 nothing of UTC, so the system clock is not steered to it (holding over); \
                 --untraceable follows it anyway",
            ),
            NoReading::Untraceable => Some(
                "the leader does not say its time is traceable (timeTraceable clear: a \
                 free-running clock such as a Dante unit's, class 248): the system clock is \
                 not steered to it (holding over); --untraceable follows it anyway",
            ),
            NoReading::TooFar => Some(
                "the system clock is further from this untraceable leader than \
                 --untraceable-limit-ms: not moved that far (holding over); raise the limit, \
                 or 0 for none",
            ),
        }
    }
}

/// Which leaders' time the system clock is steered to.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Trust {
    /// Follow a leader that does not say its time is traceable
    /// (timeTraceable clear) or keeps an arbitrary timescale. Off by
    /// default: only a leader with timeTraceable set is followed.
    pub untraceable: bool,
    /// With `untraceable`: never move the system clock to such a leader
    /// when it is further than this from it, ns (0: no limit). The bound
    /// is on the real system clock's offset, observing too, and is
    /// judged at each reading by itself: it does not bound how far the
    /// clock moves over a run, following a leader that drifts.
    pub untraceable_limit_ns: f64,
    /// After the first update, never step the system clock further than
    /// this to any leader, traceable or not, ns (0: no limit): PTP is
    /// not authenticated, and any clock on the domain can win the
    /// election saying its time is traceable. The first update may step
    /// any distance (a clock not yet set may be years off). Judged at
    /// each reading, and over the run too: a leader whose time has
    /// moved further than this, and [`WALK_DRIFT`] of the time run, from
    /// where the local steady clock puts it since the start is not
    /// followed either, however small each of its moves. Beyond it the
    /// reading is refused ([`NoReading::StepRefused`]) and the clock
    /// holds over.
    pub max_step_ns: f64,
}

/// [`Trust::max_step_ns`] by default: 1 s.
///
/// Why 1 s. It has to be above anything an honest network does after
/// the start: a grandmaster change between two GNSS-locked clocks moves
/// time by microseconds; a boundary clock rerouting, less; a laptop
/// waking finds its clock where the battery-backed clock left it, tens
/// of milliseconds off after a night (20 ppm is 0.6 s in 8 h). And it
/// has to be below what harms: certificate validity, log order, file
/// times and timers are counted in seconds and up. One second is also
/// the size of the one honest large step there is, a leap second
/// mishandled somewhere, and is the limit `--untraceable-limit-ms`
/// already has.
pub const DEFAULT_MAX_STEP_NS: f64 = 1e9;

/// The readings within which the start's one step of any size is made:
/// the PI servo decides on its second reading (the first gives it a
/// frequency), the Kalman servo once it has seen that a far reading is
/// no outlier. After a step, or this many readings without one, the
/// start is over.
pub const START_READINGS: u32 = 4;

/// What a hardware (battery-backed) clock is taken to drift at most
/// while the machine sleeps, as a fraction: 100 ppm, five times a common
/// crystal's 20 ppm. The step limit is raised by this much of the time
/// slept for the first reading after a sleep: 0.36 s for an hour, 8.6 s
/// for a day.
pub const SLEEP_DRIFT: f64 = 100e-6;

/// What the leader's time may move against this machine's own steady
/// clock (`CLOCK_MONOTONIC_RAW`) over a run and still be followed, as a
/// fraction of the time run: 100 ppm. A crystal is within 20 to 50 ppm
/// and a traceable leader keeps the second, so an honest pair differs
/// by this machine's own error alone; 100 ppm is 0.36 s in an hour,
/// 8.6 s in a day. With [`Trust::max_step_ns`] it bounds how far a
/// leader can walk the clock in steps or slews each small enough.
pub const WALK_DRIFT: f64 = 100e-6;

/// How many times the follower's estimated error the kernel's maximum error
/// has in it. A margin, not a proof: an estimate covers most readings only,
/// and no figure covers what no Sync shows.
const MAX_OF_ESTIMATE: f64 = 3.0;
/// The kernel's own allowance for a clock not updated: 500 ppm.
const KERNEL_DRIFT: f64 = 500e-6;
/// The leader's time and rate are never taken to be known better than this,
/// ns and ppb, on the card's stamps. TO VERIFY on a card.
const CARD_STD: (f64, f64) = (0.0, 5.0);
/// And on software's: how late the machine takes a packet up wavers over 10
/// to 15 s, and the follower, which sees each packet against the others,
/// states a tenth of that. Measured between network namespaces on a desktop
/// (2026-12-22).
const SOFTWARE_STD: (f64, f64) = (5_000.0, 300.0);

impl Default for Trust {
    /// Traceable leaders only; with `untraceable`, at most 1 s away;
    /// after the first update, no step over 1 s.
    fn default() -> Self {
        Trust {
            untraceable: false,
            untraceable_limit_ns: 1e9,
            max_step_ns: DEFAULT_MAX_STEP_NS,
        }
    }
}

/// What to tell the kernel of the system clock ([`PtpSys::kernel_sync`]):
/// on Linux, `STA_UNSYNC` and the two error figures of adjtimex(2), which
/// `timedatectl`, the kernel's own writing of the hardware clock and any
/// program that asks `adjtimex` go by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelSync {
    /// Not known to be on a traceable time now.
    Unsynchronised,
    /// Steered and locked to a leader whose time is traceable.
    Synchronised {
        /// The offset left, µs, rounded up (at least 1).
        est_error_us: i64,
        /// The most the clock may be off, µs: the offset left, the
        /// accuracy the leader states, and the whole path delay (what an
        /// asymmetric path can hide).
        max_error_us: i64,
        /// TAI − UTC to set in the kernel, s: the leader's
        /// currentUtcOffset when it says it is valid and it is the
        /// figure this run converts with; otherwise nothing is set.
        tai_offset: Option<i32>,
    },
}

/// The state for a status line.
#[derive(Debug, Clone)]
pub struct PtpSysStatus {
    /// The discipline's own: its state, the servo's offset (the system
    /// clock, or observing its copy, less the leader's time on UTC), its
    /// frequency, steps and failures.
    pub sys: SysStatus,
    /// Observing: nothing steered.
    pub observe: bool,
    /// The follower's lock.
    pub follower: LockState,
    /// The leader followed.
    pub leader: Option<Leader>,
    /// The real system clock less the leader's time on UTC, ns, at the
    /// last reading: the same as the servo's offset when steering; when
    /// observing, how far whatever steers the system clock keeps it from
    /// the leader.
    pub system_offset_ns: Option<i64>,
    /// What the servo asked at the last reading (observing: what it would
    /// have done to the system clock).
    pub actions: Vec<Action>,
    /// Why the last tick had no reading, if it had none.
    pub no_reading: Option<NoReading>,
    /// Times the leader (grandmaster or master port) changed, each
    /// restarting the servo.
    pub leader_changes: u64,
}

/// The discipline: see the module's documentation.
pub struct PtpSys {
    sync: SysSync,
    trust: Trust,
    /// Observing: the copy steered instead of the system clock.
    copy: Option<VirtualClock>,
    follower: LockState,
    leader: Option<Leader>,
    system_offset_ns: Option<i64>,
    actions: Vec<Action>,
    no_reading: Option<NoReading>,
    leader_changes: u64,
    /// A step was made at the last reading: pass the next over.
    stepped: bool,
    /// Readings the servo has taken, up to [`START_READINGS`], and
    /// whether it has stepped: the start is over, and
    /// [`Trust::max_step_ns`] holds, from the first step or after
    /// [`START_READINGS`] readings, whichever comes first.
    start_readings: u32,
    start_stepped: bool,
    /// A reading was taken with the clock within [`Trust::max_step_ns`]
    /// of the leader: it needs no step of any size, so the start is over.
    start_within: bool,
    /// Where the leader's time stood against the local steady clock at
    /// the first reading taken once the start was over (or since a
    /// sleep, which that clock does not count): the leader's time less
    /// the local clock's, ns, and the local time, ns. The leader is held
    /// to it ([`WALK_DRIFT`]).
    anchor: Option<(i64, i64)>,
    /// The machine slept since the last reading ([`PtpSys::slept`]).
    woke: bool,
    /// What the step limit is raised by for the sleeps since the clock
    /// was last stepped or within the limit, ns ([`SLEEP_DRIFT`]).
    sleep_allowance_ns: f64,
    /// The last update took a reading (it was not refused or missing).
    taken: bool,
    /// The servo is to start (at the first reading, or after a restart).
    fresh: bool,
}

impl PtpSys {
    /// A discipline. Steering, the system clock's frequency adjustment set
    /// now is `current_freq_ppb`; observing (`observe`), the copy starts
    /// on the local clock with none, and `current_freq_ppb` is not used.
    pub fn new(cfg: SysConfig, trust: Trust, observe: bool, current_freq_ppb: f64) -> Self {
        let freq = if observe { 0.0 } else { current_freq_ppb };
        PtpSys {
            sync: SysSync::new(cfg, freq),
            trust,
            copy: observe.then(VirtualClock::default),
            follower: LockState::NoMaster,
            leader: None,
            system_offset_ns: None,
            actions: Vec::new(),
            no_reading: None,
            leader_changes: 0,
            stepped: false,
            start_readings: 0,
            start_stepped: false,
            start_within: false,
            anchor: None,
            woke: false,
            sleep_allowance_ns: 0.0,
            taken: false,
            fresh: true,
        }
    }

    /// Whether the start is over: the one step of any size has been
    /// made, or the clock was found within the limit and needs none, or
    /// the servo has had the readings it needs to decide on one.
    fn settled(&self) -> bool {
        self.start_stepped || self.start_within || self.start_readings >= START_READINGS
    }

    /// Says that the machine slept `slept_ns` since the last reading. The next
    /// reading is passed over ([`NoReading::AfterSleep`]): the follower's
    /// model is wrong by the time slept until its service has acted on
    /// the sleep, and it may still say it is locked. The servo starts
    /// afresh after it, as for a new leader (the system clock comes back
    /// from a sleep wherever the hardware clock put it). For that the
    /// step limit is raised, until the clock is stepped or found within
    /// the limit, by what a
    /// hardware clock may drift in the time slept ([`SLEEP_DRIFT`]): a
    /// machine asleep for a week is put right, and a leader years off is
    /// still refused.
    pub fn slept(&mut self, slept_ns: i64) {
        self.woke = true;
        // The steady clock does not count the sleep: held to it afresh.
        self.anchor = None;
        self.sleep_allowance_ns += slept_ns.max(0) as f64 * SLEEP_DRIFT;
    }

    /// What to tell the kernel of the system clock now, with `utc_in_use`
    /// the TAI − UTC this run converts the leader's time with.
    /// [`KernelSync::Synchronised`] only while all of these hold: the
    /// system clock is steered (not observing); the last update took a
    /// reading and the discipline is locked; the leader says its time is
    /// traceable, on the PTP timescale (one followed only because
    /// [`Trust::untraceable`] allows it never counts); and it states an
    /// accuracy and the path delay to it is measured, so that there is a
    /// bound to give. Truthful clock
    /// quality: nothing better is claimed than the source gives.
    pub fn kernel_sync(&self, utc_in_use: i32) -> KernelSync {
        let status = self.sync.status();
        let (true, false, SysState::Locked) = (self.taken, self.observing(), status.state) else {
            return KernelSync::Unsynchronised;
        };
        let (Some(leader), Some(offset)) = (self.leader, status.offset_ns) else {
            return KernelSync::Unsynchronised;
        };
        // The leader's time has stepped, it seems, or nothing is known of it.
        let (false, Some(age), Some(error)) = (
            leader.refusing_syncs,
            leader.sync_age_ns,
            leader.time_error_ns,
        ) else {
            return KernelSync::Unsynchronised;
        };
        let q = leader.quality;
        let accuracy = quality::accuracy_bound_ns(q.clock_accuracy).filter(|b| b.is_finite());
        let (true, true, Some(accuracy)) = (q.time_traceable, q.ptp_timescale, accuracy) else {
            return KernelSync::Unsynchronised;
        };
        let us = |ns: f64| (ns / 1e3).ceil().max(1.0) as i64;
        // The whole path delay: an asymmetric path can hide all of it
        // (every nanosecond of it one way), and one not measured hides
        // an unknown amount, so there is then no bound to give.
        let Some(path) = leader.path_delay_ns else {
            return KernelSync::Unsynchronised;
        };
        // What the servo has left, and what the follower's own time is
        // estimated to be off by: while the leader's clock is slewed that is
        // most of it. That is no bound: the maximum has it three times.
        let (offset, error) = (offset.abs(), error.max(0) as f64);
        let known = offset + MAX_OF_ESTIMATE * error + accuracy + path.max(0) as f64;
        KernelSync::Synchronised {
            est_error_us: us(offset + error),
            max_error_us: us(known + KERNEL_DRIFT * age.max(0) as f64),
            tai_offset: (q.utc_offset_valid && i32::from(q.utc_offset) == utc_in_use)
                .then_some(utc_in_use),
        }
    }

    /// Whether it only observes.
    pub fn observing(&self) -> bool {
        self.copy.is_some()
    }

    /// The reading to hand to [`PtpSys::take`] at `clocks`, from what the
    /// follower gives (`followed`, which is remembered for the status), or
    /// why there is none. Also measures the real system clock's offset
    /// from the leader. A new leader (another grandmaster or master port)
    /// restarts the servo, so that its first decision may step
    /// ([`SysSync::restart`]). The same rules hold observing, for what
    /// the servo would do; the real offset is measured whatever they say.
    pub fn reading(
        &mut self,
        followed: &Followed,
        clocks: &ClockReading,
    ) -> Result<Reading, NoReading> {
        self.follower = followed.state;
        if let (Some(was), Some(now)) = (self.leader, followed.leader) {
            if (was.grandmaster, was.master) != (now.grandmaster, now.master) {
                self.sync.restart();
                self.fresh = true;
                self.leader_changes += 1;
            }
        }
        if followed.leader.is_some() {
            self.leader = followed.leader;
        }
        let result = if std::mem::take(&mut self.woke) {
            self.sync.restart();
            self.fresh = true;
            Err(NoReading::AfterSleep)
        } else {
            self.check(followed, clocks)
        };
        self.no_reading = result.err();
        self.taken = false;
        result
    }

    fn check(&mut self, followed: &Followed, clocks: &ClockReading) -> Result<Reading, NoReading> {
        let Some(model) = followed
            .model
            .filter(|_| followed.state == LockState::Locked)
        else {
            return Err(NoReading::NotLocked);
        };
        let real = follower_reading(&model, clocks);
        let offset = self.sync.offset_of(&real);
        self.system_offset_ns = Some(offset);
        let quality = followed.leader.map(|l| l.quality);
        let untrusted = if quality.is_some_and(|q| !q.ptp_timescale) {
            Some(NoReading::Arbitrary)
        } else if quality.is_none_or(|q| !q.time_traceable) {
            Some(NoReading::Untraceable)
        } else {
            None
        };
        if let Some(why) = untrusted {
            if !self.trust.untraceable {
                return Err(why);
            }
            let limit = self.trust.untraceable_limit_ns;
            if limit > 0.0 && (offset as f64).abs() > limit {
                return Err(NoReading::TooFar);
            }
        }
        if std::mem::take(&mut self.stepped) {
            self.sync.pass_over();
            return Err(NoReading::AfterStep);
        }
        let reading = match &self.copy {
            None => real,
            Some(copy) => {
                let local = clocks.local_ns();
                Reading {
                    sys_ns: copy.at(local),
                    phc_ns: real.phc_ns,
                    window_ns: 0,
                    method: Method::Follower,
                }
            }
        };
        // The step guard, on the clock the servo steers (observing, its
        // copy): past the first update no leader is stepped to beyond the
        // limit.
        let limit = self.trust.max_step_ns;
        let off = (self.sync.offset_of(&reading) as f64).abs();
        if off <= limit {
            // Back within the limit: the sleep's allowance is spent.
            self.sleep_allowance_ns = 0.0;
        }
        if self.settled() && limit > 0.0 {
            if off > limit + self.sleep_allowance_ns {
                return Err(NoReading::StepRefused);
            }
            // And over the run: each reading within the limit by itself,
            // a leader could still walk the clock anywhere. Its time is
            // held to where the local steady clock puts it since the
            // start.
            let local = clocks.local_ns();
            let stands = real.phc_ns.wrapping_sub(local);
            match self.anchor {
                None => self.anchor = Some((stands, local)),
                Some((stood, since)) => {
                    let run = local.saturating_sub(since).max(0) as f64;
                    let walked = stands.wrapping_sub(stood) as f64;
                    if walked.abs() > limit + run * WALK_DRIFT {
                        return Err(NoReading::StepRefused);
                    }
                }
            }
        }
        self.prepare(&model)?;
        Ok(reading)
    }

    /// Tells the servo the leader's rate as the follower has measured it,
    /// against the oscillator the system clock runs on (so it is the
    /// adjustment the system clock needs), and how good both are. A new
    /// leader's is measured afresh: nothing of the last one's is used.
    fn prepare(&mut self, model: &ClockModel) -> Result<(), NoReading> {
        let stated = self.leader.and_then(|l| {
            let least = if l.card_stamps {
                CARD_STD
            } else {
                SOFTWARE_STD
            };
            Some((l.time_std_ns?.max(least.0), l.rate_std_ppb?.max(least.1)))
        });
        match stated {
            Some((offset_std_ns, freq_std_ppb)) => self.sync.set_filtered(Filtered {
                freq_ppb: model.drift * 1e9,
                freq_std_ppb,
                offset_std_ns,
            }),
            None if self.fresh => return Err(NoReading::Settling),
            None => {}
        }
        self.fresh = false;
        Ok(())
    }

    /// Takes a reading made by [`PtpSys::reading`], with TAI − UTC at its
    /// time and whether it is near a leap second (see
    /// [`SysSync::reading_with`]), at local time `local_ns`. Returns what
    /// to do to the system clock: nothing when observing (the copy takes
    /// it instead; [`PtpSysStatus::actions`] says what).
    pub fn take(
        &mut self,
        r: Reading,
        utc_offset: UtcOffset,
        near_leap: bool,
        local_ns: i64,
    ) -> Vec<Action> {
        let actions = self.sync.reading_with(r, utc_offset, near_leap);
        self.stepped = actions.iter().any(|a| matches!(a, Action::Step(_)));
        self.start_stepped |= self.stepped;
        let limit = self.trust.max_step_ns;
        self.start_within |= (self.sync.offset_of(&r) as f64).abs() <= limit;
        self.start_readings = (self.start_readings + 1).min(START_READINGS);
        if self.stepped {
            self.sleep_allowance_ns = 0.0;
        }
        self.taken = true;
        self.after(actions, local_ns)
    }

    /// No reading this time, at `now_s` (any steady count of seconds):
    /// after a few, holdover. Returns what to do to the system clock, as
    /// [`PtpSys::take`].
    pub fn failed(&mut self, now_s: f64, local_ns: i64) -> Vec<Action> {
        let actions = self.sync.failed(now_s);
        self.after(actions, local_ns)
    }

    fn after(&mut self, actions: Vec<Action>, local_ns: i64) -> Vec<Action> {
        self.actions.clone_from(&actions);
        match &mut self.copy {
            None => actions,
            Some(copy) => {
                for a in actions {
                    copy.apply(a, local_ns);
                }
                Vec::new()
            }
        }
    }

    /// The frequency to leave set when it stops (steering): the holdover
    /// frequency.
    pub fn leave(&mut self) -> f64 {
        self.sync.leave()
    }

    /// The status now.
    pub fn status(&self) -> PtpSysStatus {
        PtpSysStatus {
            sys: self.sync.status(),
            observe: self.observing(),
            follower: self.follower,
            leader: self.leader,
            system_offset_ns: self.system_offset_ns,
            actions: self.actions.clone(),
            no_reading: self.no_reading,
            leader_changes: self.leader_changes,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::phc_tools::sys::SysState;
    use crate::ptp_service::PtpConfig;
    use anyway_ptp_servo::{ServoKind, StepPolicy};

    const S: i64 = 1_000_000_000;
    /// TAI − UTC.
    const TAI: i64 = 37 * S;

    fn quality(ptp_timescale: bool) -> GrandmasterQuality {
        GrandmasterQuality {
            time_traceable: true,
            frequency_traceable: true,
            ptp_timescale,
            utc_offset_valid: true,
            utc_offset: 37,
            clock_class: 6,
            clock_accuracy: 0x21,
            time_source: 0x20,
        }
    }

    fn leader(ptp_timescale: bool) -> Leader {
        let clock = ClockIdentity([0x02, 0, 0, 0xff, 0xfe, 0, 0, 1]);
        Leader {
            grandmaster: clock,
            master: PortIdentity { clock, port: 1 },
            quality: quality(ptp_timescale),
            path_delay_ns: Some(40_000),
            time_error_ns: Some(1_000),
            sync_age_ns: Some(100_000_000),
            refusing_syncs: false,
            time_std_ns: Some(300.0),
            rate_std_ppb: Some(200.0),
            card_stamps: false,
        }
    }

    fn locked(model: ClockModel, ptp_timescale: bool) -> Followed {
        Followed {
            model: Some(model),
            state: LockState::Locked,
            leader: Some(leader(ptp_timescale)),
        }
    }

    /// One update: the reading taken, or a failure counted.
    fn tick(ptp: &mut PtpSys, f: &Followed, clocks: &ClockReading, local: i64) -> Vec<Action> {
        match ptp.reading(f, clocks) {
            Ok(r) => ptp.take(r, UtcOffset::given(37), false, local),
            Err(_) => ptp.failed(local as f64 / 1e9, local),
        }
    }

    fn at(local: i64, wall: i64) -> ClockReading {
        ClockReading {
            local_before_ns: local - 20,
            wall_ns: wall,
            local_after_ns: local + 20,
        }
    }

    #[test]
    fn whatever_is_asked_the_engine_only_follows() {
        for asked in [
            PtpConfig::serve_by_quality(110),
            PtpConfig::prefer(111, 1),
            PtpConfig::serve_if_alone(112),
            PtpConfig::follow(113),
        ] {
            let mut asked = asked;
            asked.steer_card_clock = true;
            let c = follow_only(asked);
            assert_eq!(c.serve, Serve::Never);
            assert!(!c.answers_management);
            assert!(!c.steer_card_clock);
            assert_eq!(c.domain, asked.domain);
        }
    }

    #[test]
    fn the_reading_is_the_follower_s_time_at_the_bracket_s_middle() {
        // The leader 2 ppm faster than the local clock, 1 ms ahead of it
        // at local 10 s; the wall clock read at local 12 s.
        let model = ClockModel {
            local_ref: 10 * S,
            ptp_ref: 10 * S + 1_000_000,
            drift: 2e-6,
        };
        let clocks = ClockReading {
            local_before_ns: 12 * S - 30,
            wall_ns: 1_800_000_000 * S,
            local_after_ns: 12 * S + 30,
        };
        let r = follower_reading(&model, &clocks);
        assert_eq!(r.sys_ns, 1_800_000_000 * S);
        assert_eq!(r.phc_ns, 12 * S + 1_000_000 + 4_000);
        assert_eq!(r.window_ns, 60);
        assert_eq!(r.method, Method::Follower);
        assert_eq!(r.method.name(), "ptp");
    }

    /// The slope of the real offset over 600 s, ppb, with the system
    /// clock `wall_ppb` fast of the raw clock (what chronyd sets) and the
    /// leader `leader_ppb` fast of it, the follower's fit exact.
    fn offset_slope_ppb(wall_ppb: f64, leader_ppb: f64) -> (f64, i64) {
        let mut p = PtpSys::new(SysConfig::default(), Trust::default(), true, 0.0);
        let local0 = 5_000 * S;
        let utc0 = 1_800_000_000 * S;
        let model = ClockModel {
            local_ref: local0,
            ptp_ref: utc0 + TAI,
            drift: leader_ppb * 1e-9,
        };
        let offset_at = |p: &mut PtpSys, k: i64| {
            let local = local0 + k * S;
            let wall = utc0 + (k as f64 * 1e9 * (1.0 + wall_ppb * 1e-9)).round() as i64;
            let _ = p.reading(&locked(model, true), &at(local, wall));
            p.status().system_offset_ns.unwrap()
        };
        let (a, b) = (offset_at(&mut p, 0), offset_at(&mut p, 600));
        ((b - a) as f64 / 600.0, a)
    }

    #[test]
    fn the_real_offset_moves_only_by_the_two_clocks_rates() {
        // A leader on this machine's system clock (both 2.2 ppm off the
        // raw clock, as chronyd set it on the bench): no slope at all,
        // nothing left of the raw clock's rate.
        let (slope, start) = offset_slope_ppb(-2_196.0, -2_196.0);
        assert!(slope.abs() < 1.0, "{slope} ppb");
        assert_eq!(start, 0);
        // A leader 14.84 ppm fast of the raw clock, the system clock 2.196
        // ppm slow of it: the offset falls at their difference, 17.04 ppm.
        let (slope, _) = offset_slope_ppb(-2_196.0, 14_840.0);
        assert!((slope + 17_036.0).abs() < 1.0, "{slope} ppb");
    }

    #[test]
    fn the_copy_adds_steps_and_integrates_the_frequency() {
        let mut c = VirtualClock::default();
        assert_eq!(c.at(5 * S), 5 * S);
        c.apply(Action::Step(-1_000), 5 * S);
        c.apply(Action::SetFrequency(250.0), 5 * S);
        // 250 ppb for 4 s: 1 µs.
        assert_eq!(c.at(9 * S), 9 * S - 1_000 + 1_000);
        c.apply(Action::SetFrequency(-0.5), 9 * S);
        // -0.5 ppb for 3 s: -1.5 ns, floored.
        assert_eq!(c.at(12 * S), 12 * S - 2);
        assert_eq!(c.freq_ppb(), -0.5);
    }

    /// A leader on TAI, a wall clock `wall_err_ns` ahead of UTC and
    /// `wall_ppm` fast (or the copy, observing), read once a second for
    /// `n` s: the servo's offsets after `settle` s, and the discipline.
    fn run(observe: bool, n: i64, wall_err_ns: f64, wall_ppm: f64) -> (Vec<f64>, PtpSys) {
        let mut ptp = PtpSys::new(
            SysConfig {
                servo: ServoKind::Pi,
                utc_offset: UtcOffset::given(37),
                steps: StepPolicy {
                    step_threshold_ns: 128e6,
                    ..SysConfig::default().steps
                },
                ..SysConfig::default()
            },
            Trust::default(),
            observe,
            0.0,
        );
        // The local clock's origin and the leader's time on it.
        let local0 = 3_000 * S;
        let ptp0 = 1_800_000_000 * S + TAI;
        let model = ClockModel {
            local_ref: local0,
            ptp_ref: ptp0,
            drift: 0.0,
        };
        let mut err = wall_err_ns;
        let mut freq = 0.0;
        let mut offsets = Vec::new();
        for k in 0..n {
            let local = local0 + k * S;
            let utc = ptp0 - TAI + k * S;
            let wall = utc + err.round() as i64;
            for a in tick(&mut ptp, &locked(model, true), &at(local, wall), local) {
                match a {
                    Action::Step(by) => err += by as f64,
                    Action::SetFrequency(f) => freq = f,
                }
            }
            if k >= 60 {
                offsets.push(ptp.status().sys.offset_ns.unwrap());
            }
            // The wall clock runs wall_ppm fast, less what is set.
            err += wall_ppm * 1_000.0 + freq;
        }
        (offsets, ptp)
    }

    #[test]
    fn steering_steps_once_then_slews_to_the_leader() {
        let (offsets, ptp) = run(false, 180, 3e6, 20.0);
        let s = ptp.status();
        assert_eq!(s.sys.state, SysState::Locked, "{s:?}");
        assert_eq!(s.sys.steps, 1, "a step at the start only");
        assert!((s.sys.freq_ppb + 20_000.0).abs() < 50.0, "{s:?}");
        let worst = offsets.iter().map(|o| o.abs()).fold(0.0, f64::max);
        assert!(worst < 200.0, "{worst} ns");
        // Steering, the real clock's offset is the servo's.
        assert_eq!(s.system_offset_ns.map(|o| o as f64), s.sys.offset_ns);
        assert!(!s.observe);
    }

    #[test]
    fn observing_steers_nothing_and_measures_the_real_clock() {
        // The real wall clock 2 ms ahead and 20 ppm fast, never corrected:
        // nothing comes back to steer it, while the copy is locked.
        let mut ptp = PtpSys::new(
            SysConfig {
                servo: ServoKind::Pi,
                utc_offset: UtcOffset::given(37),
                ..SysConfig::default()
            },
            Trust::default(),
            true,
            12_345.0,
        );
        let local0 = 3_000 * S;
        let ptp0 = 1_800_000_000 * S + TAI;
        let model = ClockModel {
            local_ref: local0,
            ptp_ref: ptp0,
            drift: 3e-6,
        };
        for k in 0..120 {
            let local = local0 + k * S;
            let utc = model.ptp_ns(local) - TAI;
            let wall = utc + 2_000_000 + k * 20_000;
            assert!(tick(&mut ptp, &locked(model, true), &at(local, wall), local).is_empty());
            let s = ptp.status();
            assert_eq!(s.system_offset_ns, Some(2_000_000 + k * 20_000));
        }
        // The copy, steered from the local clock with no adjustment, took
        // a first step and the leader's 3 ppm.
        let mut ptp2 = PtpSys::new(
            SysConfig {
                servo: ServoKind::Pi,
                utc_offset: UtcOffset::given(37),
                ..SysConfig::default()
            },
            Trust::default(),
            true,
            0.0,
        );
        for k in 0..120 {
            let local = local0 + k * S;
            tick(&mut ptp2, &locked(model, true), &at(local, 0), local);
        }
        let s = ptp2.status();
        assert!(s.observe);
        assert_eq!(s.sys.state, SysState::Locked, "{s:?}");
        assert_eq!(s.sys.steps, 1);
        assert!((s.sys.freq_ppb - 3_000.0).abs() < 20.0, "{s:?}");
        assert!(s.sys.offset_ns.unwrap().abs() < 100.0, "{s:?}");
        assert!(!s.actions.is_empty(), "what it would do is said");
    }

    #[test]
    fn no_lock_no_reading_then_holdover() {
        let mut ptp = PtpSys::new(SysConfig::default(), Trust::default(), false, 0.0);
        let unlocked = Followed {
            model: Some(ClockModel::fixed(0, 0)),
            state: LockState::Locking,
            leader: Some(leader(true)),
        };
        assert_eq!(ptp.reading(&unlocked, &at(S, S)), Err(NoReading::NotLocked));
        let none = Followed {
            model: None,
            state: LockState::NoMaster,
            leader: None,
        };
        assert_eq!(ptp.reading(&none, &at(S, S)), Err(NoReading::NotLocked));
        assert_eq!(ptp.status().no_reading, Some(NoReading::NotLocked));
        // Locked once, then lost: holdover after the discipline's 3 s.
        let model = ClockModel::fixed(0, TAI);
        let r = ptp.reading(&locked(model, true), &at(S, S)).unwrap();
        ptp.take(r, UtcOffset::given(37), false, S);
        assert!(ptp.failed(10.0, 10 * S).is_empty());
        let held = ptp.failed(13.0, 13 * S);
        assert!(matches!(held[..], [Action::SetFrequency(_)]));
        assert_eq!(ptp.status().sys.state, SysState::Holdover);
    }

    #[test]
    fn an_arbitrary_or_untraceable_leader_is_measured_but_not_followed() {
        let model = ClockModel::fixed(0, 5 * S);
        for observe in [false, true] {
            let mut p = PtpSys::new(SysConfig::default(), Trust::default(), observe, 0.0);
            assert_eq!(
                p.reading(&locked(model, false), &at(S, 9 * S)),
                Err(NoReading::Arbitrary)
            );
            // Its offset is still measured, for the status.
            assert!(p.status().system_offset_ns.is_some());
            let mut free = locked(model, true);
            free.leader.as_mut().unwrap().quality.time_traceable = false;
            assert_eq!(p.reading(&free, &at(S, 9 * S)), Err(NoReading::Untraceable));
            // Frequency traceability alone is not time traceability.
            free.leader.as_mut().unwrap().quality.frequency_traceable = true;
            assert_eq!(p.reading(&free, &at(S, 9 * S)), Err(NoReading::Untraceable));
            assert!(NoReading::Untraceable
                .explain()
                .unwrap()
                .contains("--untraceable"));
        }
    }

    /// A free-running leader (class 248, timeTraceable clear) whose time
    /// is `ahead_ns` ahead of UTC, followed with `trust` for 30 s: the
    /// steps made, and the last reason for no reading.
    fn free_leader(trust: Trust, ahead_ns: i64) -> (Vec<i64>, Option<NoReading>) {
        let mut p = PtpSys::new(
            SysConfig {
                servo: ServoKind::Pi,
                utc_offset: UtcOffset::given(37),
                ..SysConfig::default()
            },
            trust,
            false,
            0.0,
        );
        let (mut err, mut freq, mut steps) = (0.0_f64, 0.0, Vec::new());
        for k in 0..30_i64 {
            let local = 3_000 * S + k * S;
            let mut f = locked(ClockModel::fixed(local, local + TAI + ahead_ns), true);
            let q = &mut f.leader.as_mut().unwrap().quality;
            (q.time_traceable, q.frequency_traceable, q.clock_class) = (false, false, 248);
            for a in tick(&mut p, &f, &at(local, local + err.round() as i64), local) {
                match a {
                    Action::Step(by) => {
                        steps.push(by);
                        err += by as f64;
                    }
                    Action::SetFrequency(v) => freq = v,
                }
            }
            err += freq;
        }
        (steps, p.status().no_reading)
    }

    #[test]
    fn a_free_running_leader_years_off_never_moves_the_clock() {
        let years = 3 * 365 * 86_400 * S;
        // By default: not followed at all.
        assert_eq!(
            free_leader(Trust::default(), years),
            (vec![], Some(NoReading::Untraceable))
        );
        // Allowed, but beyond the limit: still not moved.
        let allowed = Trust {
            untraceable: true,
            ..Trust::default()
        };
        assert_eq!(
            free_leader(allowed, years),
            (vec![], Some(NoReading::TooFar))
        );
        // Within the limit it is followed: one first step.
        let (steps, why) = free_leader(allowed, 400_000_000);
        assert_eq!(steps, [400_000_000], "{why:?}");
        // With no limit, even years.
        let unbounded = Trust {
            untraceable: true,
            untraceable_limit_ns: 0.0,
            ..Trust::default()
        };
        assert_eq!(free_leader(unbounded, years).0, [years]);
    }

    /// A discipline on the PI servo (which steps at once, where the
    /// Kalman servo gates one outlier), steering, under `trust`.
    fn pi(trust: Trust) -> PtpSys {
        PtpSys::new(
            SysConfig {
                servo: ServoKind::Pi,
                utc_offset: UtcOffset::given(37),
                // As `anyway ptp sys` runs: 20 µs at first, 128 ms after.
                steps: StepPolicy {
                    first_step_threshold_ns: 20_000.0,
                    step_threshold_ns: 128e6,
                    ..SysConfig::default().steps
                },
                ..SysConfig::default()
            },
            trust,
            false,
            0.0,
        )
    }

    /// One update a second from local second `from` to `to`, the leader
    /// `ahead` ns ahead of a system clock that takes every step asked of
    /// it; the steps made, and why the last update had no reading.
    fn follow(
        p: &mut PtpSys,
        err: &mut i64,
        (from, to): (i64, i64),
        ahead: i64,
        change: impl Fn(&mut Followed),
    ) -> (Vec<i64>, Option<NoReading>) {
        let mut steps = Vec::new();
        for k in from..to {
            let local = 3_000 * S + k * S;
            let mut f = locked(ClockModel::fixed(local, local + TAI + ahead), true);
            change(&mut f);
            for a in tick(p, &f, &at(local, local + *err), local) {
                if let Action::Step(by) = a {
                    *err += by;
                    steps.push(by);
                }
            }
        }
        (steps, p.status().no_reading)
    }

    /// System review I2. A leader that says its time is traceable is
    /// believed for one step at the start, of any size (the clock may be
    /// years off before it is first set). After that a step further than
    /// [`Trust::max_step_ns`] is refused, whoever asks: the same leader
    /// jumping, or another clock that took the role over with a time of
    /// its own. The clock holds over on the old time and the status says
    /// why. Within the limit, steps are made as before.
    #[test]
    fn after_the_first_step_a_step_past_the_limit_is_refused_and_the_old_time_kept() {
        let years = 10 * 365 * 86_400 * S;
        let other = |f: &mut Followed| {
            let l = f.leader.as_mut().unwrap();
            l.grandmaster = ClockIdentity([0x02, 0, 0, 0xff, 0xfe, 0, 0, 2]);
            l.master.clock = l.grandmaster;
        };
        assert_eq!(Trust::default().max_step_ns, 1e9);
        for rogue in [false, true] {
            let change = |f: &mut Followed| {
                if rogue {
                    other(f)
                }
            };
            let mut p = pi(Trust::default());
            let mut err = 0;
            // At the start: years off, stepped there, once.
            let (steps, why) = follow(&mut p, &mut err, (0, 20), years, |_| {});
            assert_eq!((steps, why), (vec![years], None));
            // Then ten years on: refused at every reading, nothing moved.
            let (steps, why) = follow(&mut p, &mut err, (20, 40), 2 * years, change);
            assert_eq!((steps, why), (vec![], Some(NoReading::StepRefused)));
            assert_eq!(err, years);
            assert_eq!(p.status().sys.state, SysState::Holdover);
            let words = NoReading::StepRefused.explain().unwrap();
            assert!(words.contains("--max-step-ms"), "{words}");
            // The leader back on the old time: followed again.
            let (steps, why) = follow(&mut p, &mut err, (40, 60), years, |_| {});
            assert_eq!(why, None);
            assert!(steps.iter().all(|s| s.abs() < 1_000_000), "{steps:?}");
            // 0.4 s off, within the limit: stepped, as ever.
            let near = years + 400_000_000;
            let (steps, why) = follow(&mut p, &mut err, (60, 80), near, change);
            assert_eq!(why, None);
            assert_eq!(steps.len(), 1, "{steps:?}");
            assert!((err - near).abs() < 1_000_000, "{}", err - near);
        }
        // With no limit (0), any step, as before.
        let mut p = pi(Trust {
            max_step_ns: 0.0,
            ..Trust::default()
        });
        let mut err = 0;
        follow(&mut p, &mut err, (0, 20), years, |_| {});
        let (steps, why) = follow(&mut p, &mut err, (20, 40), 2 * years, |_| {});
        assert_eq!(why, None);
        assert_eq!(steps.len(), 1, "{steps:?}");
    }

    /// Review of #161, 1. The step limit judged at each reading alone
    /// lets a leader walk the clock away in steps each within it: 0.9 s
    /// every 30 s is 108 s in an hour. The leader's time is also held
    /// against this machine's own steady clock since the start: further
    /// from where that puts it than the limit and 100 ppm of the time
    /// run, it is refused.
    #[test]
    fn a_leader_walking_away_in_steps_within_the_limit_is_refused_past_it_in_all() {
        let mut p = pi(Trust::default());
        let mut err = 0;
        follow(&mut p, &mut err, (0, 30), 0, |_| {});
        let mut moved = Vec::new();
        for hop in 1..=120_i64 {
            let (from, to) = (hop * 30, hop * 30 + 30);
            let (steps, _) = follow(&mut p, &mut err, (from, to), hop * 900_000_000, |_| {});
            moved.extend(steps);
        }
        // One hop of 0.9 s is followed; no more: the clock is within the
        // limit and the drift allowed of where it started, not 108 s off.
        let bound = S + (3_630.0 * 1e9 * WALK_DRIFT) as i64;
        assert!(err.abs() <= bound, "moved {err} ns in all: {moved:?}");
        assert!(err >= 800_000_000, "the first hop is followed: {err}");
        assert_eq!(p.status().no_reading, Some(NoReading::StepRefused));
        assert_eq!(p.kernel_sync(37), KernelSync::Unsynchronised);
        // A leader that drifts within 100 ppm of the steady clock is
        // followed for as long as it likes (60 ppm, 0.2 s in the hour).
        let mut p = pi(Trust::default());
        let mut err = 0;
        for k in 0..3_600_i64 {
            follow(&mut p, &mut err, (k, k + 1), k * 60_000, |_| {});
            let why = p.status().no_reading;
            assert_ne!(why, Some(NoReading::StepRefused), "at {k} s");
        }
        // (Only steps move the clock here, so it trails by up to the
        // 128 ms at which the servo steps.)
        assert!((err - 3_599 * 60_000).abs() < 130_000_000, "{err}");
        // With no limit (0), walked anywhere, as asked.
        let mut p = pi(Trust {
            max_step_ns: 0.0,
            ..Trust::default()
        });
        let mut err = 0;
        for hop in 0..=5_i64 {
            let (from, to) = (hop * 30, hop * 30 + 30);
            follow(&mut p, &mut err, (from, to), hop * 900_000_000, |_| {});
        }
        assert!(err > 4 * S, "{err}");
    }

    /// Review of #161, 3. The start's one step of any size is for a
    /// clock found far off. One found within the limit needs none, so
    /// the start is over at that reading: a leader with a time of its
    /// own arriving at the third reading is refused, on the PI servo as
    /// on the Kalman.
    #[test]
    fn a_clock_found_within_the_limit_has_no_free_step_left() {
        let years = 10 * 365 * 86_400 * S;
        for servo in [ServoKind::Pi, ServoKind::Kalman] {
            let mut p = pi(Trust::default());
            if servo == ServoKind::Kalman {
                p = PtpSys::new(
                    SysConfig {
                        utc_offset: UtcOffset::given(37),
                        ..SysConfig::default()
                    },
                    Trust::default(),
                    false,
                    0.0,
                );
            }
            let mut err = 0;
            follow(&mut p, &mut err, (0, 2), 0, |_| {});
            let (steps, why) = follow(&mut p, &mut err, (2, 30), years, |f| {
                let l = f.leader.as_mut().unwrap();
                l.grandmaster = ClockIdentity([0x02, 0, 0, 0xff, 0xfe, 0, 0, 2]);
                l.master.clock = l.grandmaster;
            });
            assert_eq!(why, Some(NoReading::StepRefused), "{servo:?}");
            assert!(steps.iter().all(|s| s.abs() < S), "{servo:?}: {steps:?}");
            assert!(err.abs() < S, "{servo:?}: {err}");
        }
    }

    /// System review I5. After a suspend the follower's model is wrong by
    /// the time slept until its service has acted on the sleep. Told of
    /// the sleep, the discipline passes that reading over (the PI servo
    /// would step back by the sleep at once) and starts afresh.
    #[test]
    fn a_reading_taken_across_a_sleep_is_passed_over_not_stepped_to() {
        let hour = 3_600 * S;
        for told in [true, false] {
            // No step limit: only the sleep's own handling is tried.
            let mut p = pi(Trust {
                max_step_ns: 0.0,
                ..Trust::default()
            });
            let mut err = 0;
            follow(&mut p, &mut err, (0, 20), 0, |_| {});
            // Awake again: the wall clock an hour on, the model as it
            // was, the follower still saying Locked.
            let local = 3_000 * S + 20 * S;
            let stale = locked(ClockModel::fixed(local, local + TAI), true);
            let clocks = at(local, local + hour);
            if told {
                p.slept(hour);
            }
            let actions = tick(&mut p, &stale, &clocks, local);
            let stepped = actions.iter().any(|a| matches!(a, Action::Step(_)));
            if told {
                assert!(!stepped, "{actions:?}");
                assert_eq!(p.status().no_reading, Some(NoReading::AfterSleep));
                // Only that reading: the next, from a follower that has
                // measured afresh, is taken.
                let fresh = locked(ClockModel::fixed(local + S, local + S + TAI + hour), true);
                assert!(p.reading(&fresh, &at(local + S, local + S + hour)).is_ok());
            } else {
                // What it is told of the sleep for.
                assert!(stepped, "{actions:?}");
            }
        }
        // With the step limit: after a day asleep the clock is put right
        // by what a hardware clock may have drifted (8.64 s at 100 ppm),
        // and no further.
        let day = 86_400 * S;
        for (off, taken) in [(5 * S, true), (60 * S, false)] {
            let mut p = pi(Trust::default());
            let mut err = 0;
            follow(&mut p, &mut err, (0, 20), 0, |_| {});
            p.slept(day);
            let (steps, why) = follow(&mut p, &mut err, (20, 30), off, |_| {});
            if taken {
                assert_eq!((steps, why), (vec![off], None));
            } else {
                assert_eq!((steps, why), (vec![], Some(NoReading::StepRefused)));
            }
        }
    }

    /// System review I3. The kernel is told its clock is synchronised
    /// only while the clock is steered and locked to a leader that says
    /// its time is traceable, on the PTP timescale, with an accuracy it
    /// states: never observing, in holdover, or behind an untraceable
    /// leader followed by `--untraceable`. The errors stated are the
    /// offset left, and with it the leader's stated accuracy and the
    /// whole path delay (the most an asymmetric path can hide: all of it
    /// one way), which has to be known.
    #[test]
    fn the_kernel_is_told_synchronised_only_while_locked_to_a_traceable_leader() {
        let mut p = pi(Trust::default());
        let mut err = 0;
        assert_eq!(p.kernel_sync(37), KernelSync::Unsynchronised);
        follow(&mut p, &mut err, (0, 40), 5_000_000, |_| {});
        assert_eq!(p.status().sys.state, SysState::Locked);
        let KernelSync::Synchronised {
            est_error_us,
            max_error_us,
            tai_offset,
        } = p.kernel_sync(37)
        else {
            panic!("{:?}", p.kernel_sync(37))
        };
        // The estimate here is 1 µs. The maximum: that three times, accuracy
        // 0x21 (100 ns), all of the path delay (40 µs), and 500 ppm of the
        // last Sync's age (100 ms: 50 µs).
        assert!((1..=5).contains(&est_error_us), "{est_error_us}");
        let more = max_error_us - est_error_us;
        assert!((92..=93).contains(&more), "{more}");
        // While Syncs are refused the leader's time may have stepped.
        let kept = p.leader;
        p.leader.as_mut().unwrap().refusing_syncs = true;
        assert_eq!(p.kernel_sync(37), KernelSync::Unsynchronised);
        p.leader = kept;
        // The leader's currentUtcOffset is valid and is the one in use.
        assert_eq!(tai_offset, Some(37));
        // Another figure in use than the leader states: not set.
        assert!(matches!(
            p.kernel_sync(36),
            KernelSync::Synchronised {
                tai_offset: None,
                ..
            }
        ));
        // An offset the leader does not vouch for: not set.
        follow(&mut p, &mut err, (40, 42), 5_000_000, |f| {
            f.leader.as_mut().unwrap().quality.utc_offset_valid = false
        });
        assert!(matches!(
            p.kernel_sync(37),
            KernelSync::Synchronised {
                tai_offset: None,
                ..
            }
        ));
        // An accuracy the leader does not state: no bound, so no claim.
        follow(&mut p, &mut err, (42, 44), 5_000_000, |f| {
            f.leader.as_mut().unwrap().quality.clock_accuracy = 0xFE
        });
        assert_eq!(p.kernel_sync(37), KernelSync::Unsynchronised);
        follow(&mut p, &mut err, (44, 46), 5_000_000, |_| {});
        assert!(matches!(p.kernel_sync(37), KernelSync::Synchronised { .. }));
        // A path delay not known: nothing bounds what it hides, so no claim.
        follow(&mut p, &mut err, (46, 48), 5_000_000, |f| {
            f.leader.as_mut().unwrap().path_delay_ns = None
        });
        assert_eq!(p.kernel_sync(37), KernelSync::Unsynchronised);
        follow(&mut p, &mut err, (48, 50), 5_000_000, |_| {});
        assert!(matches!(p.kernel_sync(37), KernelSync::Synchronised { .. }));
        // The leader lost: unsynchronised from the first failed reading.
        let none = Followed {
            model: None,
            state: LockState::NoMaster,
            leader: None,
        };
        tick(&mut p, &none, &at(4_000 * S, 4_000 * S), 4_000 * S);
        assert_eq!(p.kernel_sync(37), KernelSync::Unsynchronised);

        // An untraceable leader, followed because asked: never claimed.
        let mut p = pi(Trust {
            untraceable: true,
            ..Trust::default()
        });
        let mut err = 0;
        follow(&mut p, &mut err, (0, 40), 5_000_000, |f| {
            f.leader.as_mut().unwrap().quality.time_traceable = false
        });
        assert_eq!(p.status().sys.state, SysState::Locked);
        assert_eq!(p.kernel_sync(37), KernelSync::Unsynchronised);

        // Observing: nothing is steered, so nothing is claimed.
        let mut p = PtpSys::new(SysConfig::default(), Trust::default(), true, 0.0);
        let mut err = 0;
        follow(&mut p, &mut err, (0, 40), 0, |_| {});
        assert_eq!(p.kernel_sync(37), KernelSync::Unsynchronised);
    }

    #[test]
    fn a_new_leader_restarts_the_servo_and_may_step_again() {
        let mut p = PtpSys::new(
            SysConfig {
                servo: ServoKind::Pi,
                utc_offset: UtcOffset::given(37),
                ..SysConfig::default()
            },
            Trust::default(),
            false,
            0.0,
        );
        let (mut err, mut freq, mut steps) = (0.0_f64, 0.0, 0);
        for k in 0..60_i64 {
            let local = 3_000 * S + k * S;
            // At 30 s another grandmaster, 5 ms off the first.
            let (other, off) = if k >= 30 {
                (true, 5_000_000)
            } else {
                (false, 0)
            };
            let mut f = locked(ClockModel::fixed(local, local + TAI + off), true);
            if other {
                let l = f.leader.as_mut().unwrap();
                l.grandmaster = ClockIdentity([0x02, 0, 0, 0xff, 0xfe, 0, 0, 2]);
                l.master.clock = l.grandmaster;
            }
            for a in tick(&mut p, &f, &at(local, local + err.round() as i64), local) {
                match a {
                    Action::Step(by) => {
                        steps += 1;
                        err += by as f64;
                    }
                    Action::SetFrequency(v) => freq = v,
                }
            }
            err += freq;
        }
        let s = p.status();
        assert_eq!(s.leader_changes, 1);
        // 5 ms is under the 128 ms later-step limit (off here): only a
        // restarted servo's first decision steps it.
        assert_eq!(steps, 1, "{s:?}");
        // The system clock (err from the local clock) on the new leader.
        assert!((err - 5e6).abs() < 1_000.0, "{err} ns");
    }

    #[test]
    fn the_reading_after_a_step_is_passed_over() {
        let mut p = PtpSys::new(
            SysConfig {
                servo: ServoKind::Pi,
                utc_offset: UtcOffset::given(37),
                ..SysConfig::default()
            },
            Trust::default(),
            false,
            0.0,
        );
        let model = ClockModel::fixed(0, TAI);
        let mut stepped_at = None;
        for k in 0..6_i64 {
            let local = k * S;
            let f = locked(model, true);
            let r = p.reading(&f, &at(local, local + 3_000_000));
            if stepped_at == Some(k - 1) {
                assert_eq!(r, Err(NoReading::AfterStep));
                break;
            }
            if let Ok(r) = r {
                let a = p.take(r, UtcOffset::given(37), false, local);
                if a.iter().any(|a| matches!(a, Action::Step(_))) {
                    stepped_at = Some(k);
                }
            }
        }
        assert!(stepped_at.is_some());
        assert_eq!(p.status().sys.passed_over, 1);
    }

    #[test]
    fn a_leader_step_past_the_limit_is_stepped_a_small_one_slewed() {
        for (jump, steps) in [(500_000_i64, 1), (200_000_000, 2)] {
            let mut ptp = PtpSys::new(
                SysConfig {
                    servo: ServoKind::Pi,
                    utc_offset: UtcOffset::given(37),
                    steps: StepPolicy {
                        step_threshold_ns: 128e6,
                        ..SysConfig::default().steps
                    },
                    ..SysConfig::default()
                },
                Trust::default(),
                false,
                0.0,
            );
            let mut err = 1e6_f64;
            let mut freq = 0.0;
            for k in 0..60_i64 {
                // The leader's time moves by `jump` at 30 s.
                let lead = if k >= 30 { jump } else { 0 };
                let local = 3_000 * S + k * S;
                let model = ClockModel::fixed(local, local + TAI + lead);
                let wall = local + err.round() as i64;
                for a in tick(&mut ptp, &locked(model, true), &at(local, wall), local) {
                    match a {
                        Action::Step(by) => err += by as f64,
                        Action::SetFrequency(f) => freq = f,
                    }
                }
                err += freq;
            }
            assert_eq!(ptp.status().sys.steps, steps, "a jump of {jump} ns");
        }
    }
}
