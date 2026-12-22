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
use crate::proto::ptp::{ClockIdentity, PortIdentity};
use crate::ptp_service::{PtpConfig, Serve};

use super::sys::{Method, Reading, SysConfig, SysStatus, SysSync};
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
    /// UTC, and the system clock is not steered to it. Observing still
    /// measures it.
    Arbitrary,
}

impl NoReading {
    /// A short name for a status line.
    pub fn name(self) -> &'static str {
        match self {
            NoReading::NotLocked => "not-locked",
            NoReading::Arbitrary => "arbitrary-timescale",
        }
    }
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
}

/// The discipline: see the module's documentation.
pub struct PtpSys {
    sync: SysSync,
    /// Observing: the copy steered instead of the system clock.
    copy: Option<VirtualClock>,
    follower: LockState,
    leader: Option<Leader>,
    system_offset_ns: Option<i64>,
    actions: Vec<Action>,
    no_reading: Option<NoReading>,
}

impl PtpSys {
    /// A discipline. Steering, the system clock's frequency adjustment set
    /// now is `current_freq_ppb`; observing (`observe`), the copy starts
    /// on the local clock with none, and `current_freq_ppb` is not used.
    pub fn new(cfg: SysConfig, observe: bool, current_freq_ppb: f64) -> Self {
        let freq = if observe { 0.0 } else { current_freq_ppb };
        PtpSys {
            sync: SysSync::new(cfg, freq),
            copy: observe.then(VirtualClock::default),
            follower: LockState::NoMaster,
            leader: None,
            system_offset_ns: None,
            actions: Vec::new(),
            no_reading: None,
        }
    }

    /// Whether it only observes.
    pub fn observing(&self) -> bool {
        self.copy.is_some()
    }

    /// The reading to hand to [`PtpSys::take`] at `clocks`, from what the
    /// follower gives (`followed`, which is remembered for the status), or
    /// why there is none. Also measures the real system clock's offset
    /// from the leader, at `utc_offset` (TAI − UTC as last used).
    pub fn reading(
        &mut self,
        followed: &Followed,
        clocks: &ClockReading,
    ) -> Result<Reading, NoReading> {
        self.follower = followed.state;
        self.leader = followed.leader;
        let Some(model) = followed
            .model
            .filter(|_| followed.state == LockState::Locked)
        else {
            self.no_reading = Some(NoReading::NotLocked);
            return Err(NoReading::NotLocked);
        };
        let real = follower_reading(&model, clocks);
        self.system_offset_ns = Some(self.sync.offset_of(&real));
        let arbitrary = followed.leader.is_some_and(|l| !l.quality.ptp_timescale);
        if arbitrary && !self.observing() {
            self.no_reading = Some(NoReading::Arbitrary);
            return Err(NoReading::Arbitrary);
        }
        self.no_reading = None;
        Ok(match &self.copy {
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
        })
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
        }
    }

    fn locked(model: ClockModel, ptp_timescale: bool) -> Followed {
        Followed {
            model: Some(model),
            state: LockState::Locked,
            leader: Some(leader(ptp_timescale)),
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
            let r = ptp.reading(&locked(model, true), &at(local, wall)).unwrap();
            for a in ptp.take(r, UtcOffset::given(37), false, local) {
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
            let r = ptp.reading(&locked(model, true), &at(local, wall)).unwrap();
            assert!(ptp.take(r, UtcOffset::given(37), false, local).is_empty());
            assert!(ptp.failed(k as f64, local).is_empty());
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
            true,
            0.0,
        );
        for k in 0..120 {
            let local = local0 + k * S;
            let r = ptp2.reading(&locked(model, true), &at(local, 0)).unwrap();
            ptp2.take(r, UtcOffset::given(37), false, local);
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
        let mut ptp = PtpSys::new(SysConfig::default(), false, 0.0);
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
    fn an_arbitrary_timescale_is_measured_but_never_steered_to() {
        let model = ClockModel::fixed(0, 5 * S);
        let mut steer = PtpSys::new(SysConfig::default(), false, 0.0);
        assert_eq!(
            steer.reading(&locked(model, false), &at(S, 9 * S)),
            Err(NoReading::Arbitrary)
        );
        // Its offset is still measured, for the status.
        assert!(steer.status().system_offset_ns.is_some());
        let mut observe = PtpSys::new(SysConfig::default(), true, 0.0);
        assert!(observe
            .reading(&locked(model, false), &at(S, 9 * S))
            .is_ok());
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
                let r = ptp.reading(&locked(model, true), &at(local, wall)).unwrap();
                for a in ptp.take(r, UtcOffset::given(37), false, local) {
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
