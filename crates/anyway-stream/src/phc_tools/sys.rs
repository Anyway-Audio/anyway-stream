// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The system clock kept in step with a PHC, with no I/O: [`SysSync`]
//! takes readings of the PHC against the system clock ([`Reading`]) and
//! answers with [`Action`]s for the system clock and a [`SysStatus`].
//!
//! The offset handed to the servo is the system clock less the PHC's
//! time on the system clock's timescale (UTC): on a PHC that keeps TAI,
//! the PHC less TAI − UTC. Positive: the system clock is ahead.
//!
//! A reading brackets the PHC's time between two readings of the system
//! clock ([`best_of`] takes the narrowest of several brackets and its
//! middle), or has the card latch both at once (`PTP_SYS_OFFSET_PRECISE`,
//! a window of 0).

use anyway_ptp_servo::{
    BracketWatch, Sample, Servo, ServoKind, ServoState, StampSource, StepPolicy,
};

use super::utc_offset::UtcOffset;
use super::{make_servo, Action, Oscillator, Recent, Timescale};

/// How a reading was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    /// `PTP_SYS_OFFSET_PRECISE`: the card latched both clocks together.
    Precise,
    /// `PTP_SYS_OFFSET_EXTENDED`: system clock read by the driver just
    /// before and after the card's clock.
    Extended,
    /// `PTP_SYS_OFFSET`: system clock read by the kernel around the
    /// driver's read of the card's clock.
    Basic,
    /// A PTP follower's time ([`super::ptp_sys`]): the time it has fitted
    /// to the leader's Syncs, on the local clock, read between two
    /// readings of the local clock around one of the system clock.
    Follower,
}

impl Method {
    /// A short name for a status line.
    pub fn name(self) -> &'static str {
        match self {
            Method::Precise => "precise",
            Method::Extended => "extended",
            Method::Basic => "basic",
            Method::Follower => "ptp",
        }
    }
}

/// One reading of the PHC against the system clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reading {
    /// The system clock's time (`CLOCK_REALTIME`), ns since 1970.
    pub sys_ns: i64,
    /// The PHC's time at the same instant, ns.
    pub phc_ns: i64,
    /// The width of the bracket of system clock readings, ns (0 when
    /// latched together).
    pub window_ns: i64,
    /// How it was made.
    pub method: Method,
}

/// The narrowest of several brackets `(system before, PHC, system
/// after)`, as a reading at the bracket's middle. `None` with none, or
/// with none whose system readings are in order.
pub fn best_of(brackets: &[(i64, i64, i64)], method: Method) -> Option<Reading> {
    brackets
        .iter()
        .filter(|(before, _, after)| after >= before)
        .min_by_key(|(before, _, after)| after - before)
        .map(|&(before, phc, after)| Reading {
            sys_ns: before + (after - before) / 2,
            phc_ns: phc,
            window_ns: after - before,
            method,
        })
}

/// How one reading is made from several brackets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Estimator {
    /// The narrowest bracket's middle (as linuxptp's phc2sys: "only the
    /// fastest reading is used", phc2sys(8) `-N`).
    #[default]
    Narrowest,
    /// The mean of the brackets within a sixteenth of the narrowest
    /// width of it ([`mean_of_narrow`]): those not stretched by an
    /// interrupt or a bus stall. When each bracket's error is
    /// independent (where the card latches its clock inside the bracket,
    /// the system clock's own tick), the mean of `n` has `1/√n` of one's
    /// error; whether it is on a given card is what
    /// `scripts/phc-read-noise.py` measures.
    Mean,
}

impl Estimator {
    /// A short name.
    pub fn name(self) -> &'static str {
        match self {
            Estimator::Narrowest => "narrowest",
            Estimator::Mean => "mean",
        }
    }

    /// One reading from `brackets` `(system before, PHC, system after)`.
    pub fn reading(self, brackets: &[(i64, i64, i64)], method: Method) -> Option<Reading> {
        match self {
            Estimator::Narrowest => best_of(brackets, method),
            Estimator::Mean => mean_of_narrow(brackets, method),
        }
    }
}

/// The mean of the brackets whose width is within a sixteenth of the
/// narrowest's (plus 1 ns) of it, as a reading at their mean middle with
/// their mean offset; its window is the narrowest's. `None` as
/// [`best_of`].
pub fn mean_of_narrow(brackets: &[(i64, i64, i64)], method: Method) -> Option<Reading> {
    let narrowest = best_of(brackets, method)?;
    let limit = narrowest.window_ns + narrowest.window_ns / 16 + 1;
    // Sums of twice the middle (to keep the half nanosecond) from the
    // narrowest's, and of twice the offset: nothing overflows.
    let (mut n, mut mid2, mut off2) = (0_i128, 0_i128, 0_i128);
    for &(before, p, after) in brackets {
        if after < before || after - before > limit {
            continue;
        }
        let twice_mid = i128::from(before) + i128::from(after);
        mid2 += twice_mid - 2 * i128::from(narrowest.sys_ns);
        off2 += twice_mid - 2 * i128::from(p);
        n += 1;
    }
    // Rounded half away from zero.
    let mean = |sum2: i128| -> i64 {
        let d = 2 * n;
        ((sum2 + sum2.signum() * n) / d).try_into().unwrap_or(0)
    };
    let sys_ns = narrowest.sys_ns + mean(mid2);
    Some(Reading {
        sys_ns,
        phc_ns: sys_ns - mean(off2),
        window_ns: narrowest.window_ns,
        method,
    })
}

/// A reading's offset: the system clock less the PHC's time on UTC
/// (the PHC less TAI − UTC when it keeps TAI), ns. Positive: the system
/// clock is ahead.
pub fn system_minus_phc(r: &Reading, timescale: Timescale, utc_offset: &UtcOffset) -> i64 {
    let phc_utc = match timescale {
        Timescale::Tai => r.phc_ns - utc_offset.ns(),
        Timescale::Utc => r.phc_ns,
    };
    r.sys_ns - phc_utc
}

/// How it runs.
#[derive(Debug, Clone)]
pub struct SysConfig {
    /// TAI − UTC and its source (used when the PHC keeps TAI).
    pub utc_offset: UtcOffset,
    /// The PHC's timescale.
    pub timescale: Timescale,
    /// The servo.
    pub servo: ServoKind,
    /// The system clock's oscillator, for the Kalman servo's model.
    pub oscillator: Oscillator,
    /// Its step thresholds (as phc2sys: a first step beyond 20 µs).
    pub steps: StepPolicy,
    /// Seconds between readings.
    pub interval_s: f64,
    /// Locked: the last [`SysConfig::locked_count`] offsets within this,
    /// ns, and the servo locked.
    pub locked_within_ns: f64,
    /// See [`SysConfig::locked_within_ns`].
    pub locked_count: usize,
    /// Readings failing for this long, s: holdover.
    pub holdover_after_s: f64,
}

impl Default for SysConfig {
    fn default() -> Self {
        SysConfig {
            utc_offset: UtcOffset::built_in(),
            timescale: Timescale::Tai,
            servo: ServoKind::Kalman,
            oscillator: Oscillator::CRYSTAL,
            steps: StepPolicy {
                // CLOCK_REALTIME takes at most 500 ppm (the kernel's
                // MAXFREQ).
                max_freq_ppb: 500_000.0,
                ..StepPolicy::default()
            },
            interval_s: 1.0,
            locked_within_ns: 2_000.0,
            locked_count: 4,
            holdover_after_s: 3.0,
        }
    }
}

/// Where it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SysState {
    /// No reading yet.
    Starting,
    /// Pulling the system clock in.
    Locking,
    /// In step with the PHC.
    Locked,
    /// Readings failing: the system clock runs on the holdover frequency.
    Holdover,
}

impl SysState {
    /// A short name for a status line.
    pub fn name(self) -> &'static str {
        match self {
            SysState::Starting => "starting",
            SysState::Locking => "locking",
            SysState::Locked => "locked",
            SysState::Holdover => "holdover",
        }
    }
}

/// The state for a status line.
#[derive(Debug, Clone)]
pub struct SysStatus {
    /// Where it is.
    pub state: SysState,
    /// The last offset, system clock − PHC (on UTC), ns.
    pub offset_ns: Option<f64>,
    /// Mean and standard deviation of the last offsets, ns.
    pub mean_ns: Option<f64>,
    /// See [`SysStatus::mean_ns`].
    pub std_ns: Option<f64>,
    /// The frequency adjustment set on the system clock, ppb.
    pub freq_ppb: f64,
    /// The last reading's window and method.
    pub window_ns: Option<i64>,
    /// See [`SysStatus::window_ns`].
    pub method: Option<Method>,
    /// TAI − UTC in use and its source.
    pub utc_offset: UtcOffset,
    /// Readings taken, steps asked, readings that failed.
    pub readings: u64,
    /// See [`SysStatus::readings`].
    pub steps: u64,
    /// See [`SysStatus::readings`].
    pub failures: u64,
    /// Readings passed over at a leap second.
    pub passed_over: u64,
}

/// The discipline. See the module's documentation.
pub struct SysSync {
    cfg: SysConfig,
    servo: Box<dyn Servo + Send>,
    state: SysState,
    recent: Recent,
    /// Tells a bracket narrower than usual: the clock's rate is about to
    /// move.
    brackets: BracketWatch,
    offset_ns: Option<f64>,
    last: Option<Reading>,
    readings: u64,
    steps: u64,
    failures: u64,
    passed_over: u64,
    failing_since_s: Option<f64>,
}

impl SysSync {
    /// A discipline, the system clock's frequency adjustment set now being
    /// `current_freq_ppb`.
    pub fn new(cfg: SysConfig, current_freq_ppb: f64) -> Self {
        let mut servo = make_servo(
            cfg.servo,
            cfg.steps,
            StampSource::Hardware,
            cfg.oscillator,
            current_freq_ppb,
        );
        servo.set_interval(cfg.interval_s);
        SysSync {
            cfg,
            servo,
            state: SysState::Starting,
            recent: Recent::default(),
            brackets: BracketWatch::default(),
            offset_ns: None,
            last: None,
            readings: 0,
            steps: 0,
            failures: 0,
            passed_over: 0,
            failing_since_s: None,
        }
    }

    /// The offset of a reading: system clock − PHC on UTC, ns.
    pub fn offset_of(&self, r: &Reading) -> i64 {
        system_minus_phc(r, self.cfg.timescale, &self.cfg.utc_offset)
    }

    /// Takes a reading; returns what to do to the system clock, in order.
    pub fn reading(&mut self, r: Reading) -> Vec<Action> {
        self.readings += 1;
        self.failing_since_s = None;
        let offset = self.offset_of(&r);
        self.last = Some(r);
        if self.state == SysState::Holdover {
            self.state = SysState::Locking;
        }
        if self.brackets.warns(r.window_ns) {
            self.servo.expect_change();
        }
        let d = self.servo.sample(&Sample {
            local_ns: r.sys_ns,
            offset_ns: offset as f64,
            delay_ns: None,
            source: StampSource::Hardware,
        });
        let mut actions = Vec::new();
        let mut after = offset as f64;
        if d.state == ServoState::Jump && d.step_ns != 0.0 {
            let by = d.step_ns.round() as i64;
            actions.push(Action::Step(by));
            self.steps += 1;
            self.recent.clear();
            after += by as f64;
        }
        actions.push(Action::SetFrequency(d.freq_ppb));
        self.offset_ns = Some(offset as f64);
        self.recent.push(after);
        let n = self.cfg.locked_count;
        let tight = self.recent.len() >= n
            && self
                .recent
                .last(n)
                .all(|o| o.abs() <= self.cfg.locked_within_ns);
        self.state = if tight && d.state == ServoState::Locked {
            SysState::Locked
        } else {
            SysState::Locking
        };
        actions
    }

    /// A reading failed at time `now_s` (any steady count of seconds).
    /// Returns the holdover frequency to set when it is time to.
    pub fn failed(&mut self, now_s: f64) -> Vec<Action> {
        self.failures += 1;
        let since = *self.failing_since_s.get_or_insert(now_s);
        if self.state != SysState::Holdover
            && self.state != SysState::Starting
            && now_s - since >= self.cfg.holdover_after_s
        {
            self.state = SysState::Holdover;
            return vec![Action::SetFrequency(self.servo.enter_holdover())];
        }
        Vec::new()
    }

    /// The status now.
    pub fn status(&self) -> SysStatus {
        SysStatus {
            state: self.state,
            offset_ns: self.offset_ns,
            mean_ns: self.recent.mean(),
            std_ns: self.recent.std(),
            freq_ppb: self.servo.freq_ppb(),
            window_ns: self.last.map(|r| r.window_ns),
            method: self.last.map(|r| r.method),
            utc_offset: self.cfg.utc_offset.clone(),
            readings: self.readings,
            steps: self.steps,
            failures: self.failures,
            passed_over: self.passed_over,
        }
    }

    /// Takes a reading with TAI − UTC as it was at the reading's PHC time
    /// (`utc_offset`; see [`super::utc_offset::LeapTable::at_tai`]). The
    /// system clock is never stepped for a leap second here: the kernel
    /// inserts or deletes it, armed beforehand. A reading where the figure
    /// changed, or `near_leap` (within a second or two of a leap second's
    /// edge, where the two clocks' readings may straddle it), is passed
    /// over, so that the servo never sees the second.
    pub fn reading_with(
        &mut self,
        r: Reading,
        utc_offset: UtcOffset,
        near_leap: bool,
    ) -> Vec<Action> {
        let changed = utc_offset.seconds != self.cfg.utc_offset.seconds;
        self.cfg.utc_offset = utc_offset;
        if (changed || near_leap) && self.cfg.timescale == Timescale::Tai {
            self.passed_over += 1;
            return Vec::new();
        }
        self.reading(r)
    }

    /// Starts the servo afresh, as for a new reference (a new leader):
    /// everything learnt is forgotten but the frequency set now, and the
    /// next decision is a first one (a step past the first threshold).
    pub fn restart(&mut self) {
        let freq = self.servo.freq_ppb();
        self.servo = make_servo(
            self.cfg.servo,
            self.cfg.steps,
            StampSource::Hardware,
            self.cfg.oscillator,
            freq,
        );
        self.servo.set_interval(self.cfg.interval_s);
        self.recent.clear();
        self.offset_ns = None;
        self.failing_since_s = None;
        if self.state != SysState::Starting {
            self.state = SysState::Locking;
        }
    }

    /// The configuration's step policy.
    pub fn steps(&self) -> StepPolicy {
        self.cfg.steps
    }

    /// Passes over a reading (counted with those passed over at a leap
    /// second): one that straddles a step this program made, say.
    pub fn pass_over(&mut self) {
        self.passed_over += 1;
    }

    /// The frequency to leave set when it stops: the holdover frequency.
    pub fn leave(&mut self) -> f64 {
        self.servo.enter_holdover()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_narrowest_bracket_is_taken_at_its_middle() {
        let r = best_of(
            &[(100, 5_000, 180), (200, 6_000, 210), (300, 7_000, 250)],
            Method::Extended,
        )
        .unwrap();
        assert_eq!(
            r,
            Reading {
                sys_ns: 205,
                phc_ns: 6_000,
                window_ns: 10,
                method: Method::Extended
            }
        );
        assert_eq!(best_of(&[], Method::Basic), None);
        // Only a bracket out of order: nothing.
        assert_eq!(best_of(&[(300, 7_000, 250)], Method::Basic), None);
    }

    #[test]
    fn the_mean_leaves_out_a_stretched_bracket() {
        // Three of about 1 µs (offsets −40, 0 and +10 ns from the PHC's
        // time) and one stretched by an interrupt, which is left out.
        let b = [
            (1_000, 1_460, 2_000),
            (3_000, 3_500, 4_000),
            (5_000, 5_480, 5_980),
            (7_000, 9_000, 12_000),
        ];
        let narrowest = Estimator::Narrowest.reading(&b, Method::Extended).unwrap();
        assert_eq!(narrowest.sys_ns - narrowest.phc_ns, 10);
        let mean = Estimator::Mean.reading(&b, Method::Extended).unwrap();
        // (40 + 0 + 10) / 3 = 16.7, to the nearest ns.
        assert_eq!(mean.sys_ns - mean.phc_ns, 17);
        assert_eq!(mean.window_ns, 980);
        assert_eq!(Estimator::Mean.reading(&[], Method::Basic), None);
        // One bracket: the same as the narrowest.
        assert_eq!(
            Estimator::Mean.reading(&b[..1], Method::Basic),
            best_of(&b[..1], Method::Basic)
        );
    }

    #[test]
    fn the_mean_keeps_the_half_nanosecond_of_odd_windows() {
        // Two brackets 1 ns wide on either side: middles at .5 each.
        let b = [(0, 0, 1), (10, 10, 11)];
        let r = mean_of_narrow(&b, Method::Basic).unwrap();
        // Offsets 0.5 and 0.5: the mean rounds to 1 (half away from 0).
        assert_eq!(r.sys_ns - r.phc_ns, 1);
        // Large times do not overflow.
        let t = i64::MAX / 2;
        let b = [(t, t + 500, t + 1_000), (t + 2_000, t + 2_490, t + 3_000)];
        let r = mean_of_narrow(&b, Method::Basic).unwrap();
        assert_eq!(r.sys_ns - r.phc_ns, 5);
    }

    #[test]
    fn the_system_clock_s_servo_models_the_oscillator_given() {
        // The same readings (a steady clock, the PHC on TAI) into two
        // syncs that differ only in the oscillator: the servo's bound
        // 60 s on is the model's.
        let bound = |oscillator| {
            let mut sync = SysSync::new(
                SysConfig {
                    oscillator,
                    ..SysConfig::default()
                },
                0.0,
            );
            for i in 0..60_i64 {
                let t = 1_000_000_000_000 + i * 1_000_000_000;
                sync.reading(Reading {
                    sys_ns: t,
                    phc_ns: t + 37_000_000_000 + (i % 3) * 10,
                    window_ns: 0,
                    method: Method::Precise,
                });
            }
            sync.servo.uncertainty(60.0).unwrap()
        };
        let crystal = bound(Oscillator::CRYSTAL);
        let ocxo = bound(Oscillator::OCXO);
        assert!(ocxo < crystal / 2.0, "OCXO {ocxo} ns, crystal {crystal} ns");
        assert_eq!(SysConfig::default().oscillator, Oscillator::CRYSTAL);
    }

    #[test]
    fn offsets_have_the_system_clock_ahead_positive() {
        let sync = SysSync::new(SysConfig::default(), 0.0);
        let r = Reading {
            sys_ns: 1_000_000_000_000,
            phc_ns: 1_000_000_000_000 + 37_000_000_000 - 500,
            window_ns: 0,
            method: Method::Precise,
        };
        assert_eq!(sync.offset_of(&r), 500);
        let utc = SysSync::new(
            SysConfig {
                timescale: Timescale::Utc,
                ..SysConfig::default()
            },
            0.0,
        );
        assert_eq!(utc.offset_of(&r), 500 - 37_000_000_000);
    }

    #[test]
    fn a_fast_system_clock_is_stepped_then_locked() {
        for kind in [ServoKind::Pi, ServoKind::Kalman, ServoKind::Adaptive] {
            let mut sync = SysSync::new(
                SysConfig {
                    servo: kind,
                    ..SysConfig::default()
                },
                0.0,
            );
            let tai = 37_000_000_000_i64;
            let mut phc = 1_800_000_000_000_000_000_i64 + tai;
            let mut err = 3_000_000.0_f64; // 3 ms ahead
            let mut freq = 0.0_f64;
            let mut seed = 7_u64;
            let mut last = Vec::new();
            for i in 0..120 {
                phc += 1_000_000_000;
                // 25 ppm fast, less the frequency set.
                err += 25_000.0 + freq;
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                let jitter = ((seed >> 33) % 41) as f64 - 20.0;
                let sys = phc - tai + (err + jitter).round() as i64;
                for a in sync.reading(Reading {
                    sys_ns: sys,
                    phc_ns: phc,
                    window_ns: 60,
                    method: Method::Extended,
                }) {
                    match a {
                        Action::Step(by) => err += by as f64,
                        Action::SetFrequency(f) => freq = f,
                    }
                }
                if i >= 90 {
                    last.push(err);
                }
            }
            let s = sync.status();
            assert_eq!(s.state, SysState::Locked, "{kind:?}: {s:?}");
            assert!(s.steps >= 1, "{kind:?}");
            assert!(
                (freq + 25_000.0).abs() < 50.0,
                "{kind:?}: frequency {freq} ppb"
            );
            let worst = last.iter().map(|e| e.abs()).fold(0.0, f64::max);
            assert!(worst < 200.0, "{kind:?}: {worst} ns");
        }
    }

    #[test]
    fn the_kernel_s_leap_second_is_not_seen_by_the_servo() {
        use crate::phc_tools::utc_offset::LeapTable;
        // A leap second inserted at L: TAI − UTC 37 → 38.
        const NS: i64 = 1_000_000_000;
        let l = 2_000_000_000_i64;
        let table = LeapTable {
            entries: vec![(0, 37), (l, 38)],
            expires_unix: i64::MAX,
        };
        for kind in [ServoKind::Pi, ServoKind::Kalman, ServoKind::Adaptive] {
            let mut sync = SysSync::new(
                SysConfig {
                    servo: kind,
                    interval_s: 0.25,
                    utc_offset: UtcOffset::given(37),
                    ..SysConfig::default()
                },
                0.0,
            );
            // Readings every 250 ms from 60 s before to 60 s after; the
            // system clock on time, the kernel setting it back a
            // second at L.
            let mut phc = (l - 60 + 37) * NS;
            let mut steps = 0;
            let mut worst_freq = 0.0_f64;
            while phc < (l + 60 + 38) * NS {
                phc += NS / 4;
                let tai = phc.div_euclid(NS);
                let utc_true = phc - i64::from(table.at_tai(tai).unwrap()) * NS;
                let r = Reading {
                    sys_ns: utc_true,
                    phc_ns: phc,
                    window_ns: 50,
                    method: Method::Precise,
                };
                let o = UtcOffset::from_table_at_tai("f", &table, tai).unwrap();
                for a in sync.reading_with(r, o, table.near_leap(tai, 2)) {
                    match a {
                        Action::Step(by) => {
                            steps += 1;
                            assert!(by.abs() < NS / 2, "{kind:?}: a step of {by}");
                        }
                        Action::SetFrequency(f) => worst_freq = worst_freq.max(f.abs()),
                    }
                }
                if let Some(off) = sync.status().offset_ns {
                    assert!(off.abs() < 1e6, "{kind:?}: the servo saw {off} ns");
                }
            }
            let st = sync.status();
            assert_eq!(st.utc_offset.seconds, 38);
            assert!(st.passed_over >= 16, "{kind:?}: {}", st.passed_over);
            assert!(steps <= 1, "{kind:?}: only the first step, if any");
            assert!(worst_freq < 100.0, "{kind:?}: {worst_freq} ppb");
        }
    }

    /// |offset| median and 99th percentile after 60 s of a 600 s run on a
    /// crystal-like clock: random-walk FM of `rw_ppb` at 1 s and white
    /// reading noise of `noise_ns`, both servos as made here.
    fn wandering_clock(kind: ServoKind, rw_ppb: f64, noise_ns: f64, seed: u64) -> (f64, f64) {
        let mut sync = SysSync::new(
            SysConfig {
                servo: kind,
                utc_offset: UtcOffset::given(0),
                ..SysConfig::default()
            },
            0.0,
        );
        let mut seed = seed;
        let mut gauss = move || {
            // Box-Muller on a 64-bit LCG.
            let mut u = || {
                seed = seed
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                ((seed >> 11) as f64 + 0.5) / (1u64 << 53) as f64
            };
            let (a, b) = (u(), u());
            (-2.0 * a.ln()).sqrt() * (2.0 * std::f64::consts::PI * b).cos()
        };
        let (mut x, mut y, mut f) = (0.0_f64, -22_400.0_f64, 22_400.0_f64);
        let mut phc = 1_800_000_000_000_000_000_i64;
        let mut errs = Vec::new();
        for k in 0..600 {
            phc += 1_000_000_000;
            let r = Reading {
                sys_ns: phc + (x + noise_ns * gauss()).round() as i64,
                phc_ns: phc,
                window_ns: 1_000,
                method: Method::Extended,
            };
            for a in sync.reading(r) {
                match a {
                    Action::Step(by) => x += by as f64,
                    Action::SetFrequency(v) => f = v,
                }
            }
            if k >= 60 {
                errs.push(x.abs());
            }
            x += y + f;
            y += (3.0 * rw_ppb * rw_ppb).sqrt() * gauss();
        }
        errs.sort_by(f64::total_cmp);
        (errs[errs.len() / 2], errs[errs.len() * 99 / 100])
    }

    #[test]
    fn a_wandering_crystal_is_followed_as_closely_as_by_pi() {
        // The noise measured on a Raspberry Pi 5 (see
        // CRYSTAL_RWFM_ADEV_1S): 1.75 ppb random-walk FM, 18 ns readings.
        let (mut kalman, mut pi) = ((0.0, 0.0), (0.0, 0.0));
        for seed in 1..=4 {
            let k = wandering_clock(ServoKind::Kalman, 1.75, 18.0, seed);
            let p = wandering_clock(ServoKind::Pi, 1.75, 18.0, seed);
            kalman = (kalman.0 + k.0 / 4.0, kalman.1 + k.1 / 4.0);
            pi = (pi.0 + p.0 / 4.0, pi.1 + p.1 / 4.0);
        }
        // With the servo's default model it was 72/264 ns here, PI 13/48.
        assert!(
            kalman.0 <= pi.0 * 1.2,
            "median: Kalman {kalman:?}, PI {pi:?}"
        );
        assert!(kalman.1 <= pi.1 * 1.2, "p99: Kalman {kalman:?}, PI {pi:?}");
    }

    #[test]
    fn the_adaptive_servo_follows_a_wandering_crystal_more_closely_than_pi() {
        // The same clocks, with no model given: phc sys's default servo
        // (11/41 ns median/p99 against PI's 13/47 when written).
        let (mut adaptive, mut pi) = ((0.0, 0.0), (0.0, 0.0));
        for seed in 1..=8 {
            let a = wandering_clock(ServoKind::Adaptive, 1.75, 18.0, seed);
            let p = wandering_clock(ServoKind::Pi, 1.75, 18.0, seed);
            adaptive = (adaptive.0 + a.0 / 8.0, adaptive.1 + a.1 / 8.0);
            pi = (pi.0 + p.0 / 8.0, pi.1 + p.1 / 8.0);
        }
        assert!(
            adaptive.0 < pi.0,
            "median: adaptive {adaptive:?}, PI {pi:?}"
        );
        assert!(adaptive.1 < pi.1, "p99: adaptive {adaptive:?}, PI {pi:?}");
        // And on a clock wandering eight times as much (a Pi under changing load, say).
        let (mut adaptive, mut pi) = ((0.0, 0.0), (0.0, 0.0));
        for seed in 1..=8 {
            let a = wandering_clock(ServoKind::Adaptive, 14.0, 18.0, seed);
            let p = wandering_clock(ServoKind::Pi, 14.0, 18.0, seed);
            adaptive = (adaptive.0 + a.0 / 8.0, adaptive.1 + a.1 / 8.0);
            pi = (pi.0 + p.0 / 8.0, pi.1 + p.1 / 8.0);
        }
        // (27/97 ns against PI's 30/111 when written.)
        assert!(adaptive.1 < pi.1, "p99: adaptive {adaptive:?}, PI {pi:?}");
    }

    #[test]
    fn a_restarted_servo_steps_again_on_its_first_decision() {
        for kind in [ServoKind::Pi, ServoKind::Kalman, ServoKind::Adaptive] {
            let mut sync = SysSync::new(
                SysConfig {
                    servo: kind,
                    utc_offset: UtcOffset::given(0),
                    ..SysConfig::default()
                },
                0.0,
            );
            let read = |sync: &mut SysSync, k: i64, off: i64| {
                let t = 1_000_000_000_000 + k * 1_000_000_000;
                sync.reading(Reading {
                    sys_ns: t + off,
                    phc_ns: t,
                    window_ns: 0,
                    method: Method::Precise,
                })
            };
            for k in 0..10 {
                read(&mut sync, k, 0);
            }
            // 1 ms off now: a locked servo slews it (no later step policy).
            let slewed = read(&mut sync, 10, 1_000_000);
            assert!(
                !slewed.iter().any(|a| matches!(a, Action::Step(_))),
                "{kind:?}"
            );
            sync.restart();
            let steps: usize = (11..16)
                .map(|k| {
                    read(&mut sync, k, 1_000_000)
                        .iter()
                        .filter(|a| matches!(a, Action::Step(_)))
                        .count()
                })
                .sum();
            assert_eq!(steps, 1, "{kind:?}: one first step after the restart");
        }
    }

    /// The width of a reading's bracket reaches the servo: a rate that
    /// moves as the bracket narrows is followed more closely than one that
    /// moves with no such sign.
    #[test]
    fn a_narrow_bracket_warns_the_servo() {
        let worst = |narrow: i64| {
            let mut sync = SysSync::new(
                SysConfig {
                    servo: ServoKind::Adaptive,
                    utc_offset: UtcOffset::given(0),
                    ..SysConfig::default()
                },
                0.0,
            );
            let (mut x, mut y, mut f) = (0.0_f64, 0.0_f64, 0.0);
            let mut worst = 0.0_f64;
            for k in 0..330_i64 {
                let noise = [18.0, -9.0, 4.0, -21.0, 11.0, -3.0, 25.0, -25.0][(k % 8) as usize];
                let phc = 1_800_000_000_000_000_000 + k * 1_000_000_000;
                let window_ns = if (300..305).contains(&k) {
                    narrow
                } else {
                    1_055
                };
                for a in sync.reading(Reading {
                    sys_ns: phc + (x + noise).round() as i64,
                    phc_ns: phc,
                    window_ns,
                    method: Method::Extended,
                }) {
                    match a {
                        Action::Step(by) => x += by as f64,
                        Action::SetFrequency(v) => f = v,
                    }
                }
                if (302..308).contains(&k) {
                    y -= 80.0 / 6.0;
                }
                x += y + f;
                if k >= 300 {
                    worst = worst.max(x.abs());
                }
            }
            worst
        };
        let (warned, not) = (worst(1_000), worst(1_055));
        assert!(warned < 0.8 * not, "warned {warned}, not {not}");
    }

    #[test]
    fn failed_readings_bring_holdover() {
        let mut sync = SysSync::new(SysConfig::default(), 0.0);
        // Nothing to hold over before any reading.
        assert!(sync.failed(0.0).is_empty());
        sync.reading(Reading {
            sys_ns: 0,
            phc_ns: 37_000_000_000,
            window_ns: 0,
            method: Method::Precise,
        });
        assert!(sync.failed(10.0).is_empty());
        assert!(sync.failed(12.0).is_empty());
        let a = sync.failed(13.0);
        assert!(matches!(a[..], [Action::SetFrequency(_)]));
        assert_eq!(sync.status().state, SysState::Holdover);
        assert!(sync.failed(14.0).is_empty());
        assert_eq!(sync.status().failures, 5);
    }
}
